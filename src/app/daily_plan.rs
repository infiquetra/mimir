//! Today's plan on the Command Deck: what every linked pilot brought this
//! morning, turned into the input of [`crate::daily_plan`].
//!
//! The pilot asks for a plan; nothing is fetched before that. The shell
//! reads each pilot and the home market ([`Readings`]), and [`compose`]
//! does the rest without a network or a database. What could not be read
//! is named and left out, never guessed: a pilot whose orders are unread
//! gets no new orders, one whose jobs are unread gets no new jobs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::basket::{Hub, HUBS};
use crate::daily_plan::{
    job_time_factor, order_slots, plan, Account, Away, Day, Holding, InProduction, Market,
    OpenOrder, OwnedBlueprint, Pilot, Plan, Policy, Quote, Side,
};
use crate::esi::models::{
    AssetItem, CharacterBlueprint, CharacterOrder, CharacterSkills, IndustryJob,
    MarketHistoryEntry, RegionalOrder, WalletTransactionItem,
};
use crate::industry_dag::make_vs_buy::{BookLevel, JobFeeRates};
use crate::names::industry_ref::{IndustryRef, MANUFACTURING_ACTIVITY_ID};
use crate::names::FittingTypes;
use crate::trade_calculator::{sales_tax_rate, station_broker_percent, SaleFees};

const TRADE: i64 = 3443;
const RETAIL: i64 = 3444;
const WHOLESALE: i64 = 16596;
const TYCOON: i64 = 18580;
const ACCOUNTING: i64 = 16622;
const BROKER_RELATIONS: i64 = 3446;
const ADVANCED_BROKER_RELATIONS: i64 = 16597;
const INDUSTRY: i64 = 3380;
const ADVANCED_INDUSTRY: i64 = 3388;
const MASS_PRODUCTION: i64 = 3387;
const ADVANCED_MASS_PRODUCTION: i64 = 24625;

/// Days of history one quote reads.
const HISTORY_DAYS: i64 = 14;
/// Goods bought longer ago than this are taken as kept, not for sale.
const BOUGHT_DAYS: i64 = 30;
/// Items one plan may look up, so a large blueprint library cannot turn
/// into thousands of requests.
pub const MAX_ITEMS: usize = 900;
/// Job cost index used until the pilot enters one on the Industry view.
pub const USUAL_INDEX: f64 = 0.04;
/// A quote this old no longer says what to do now.
pub const FRESH_SECS: i64 = 3_600;

/// Items watched for trading and hauling. Chosen from replays of January
/// and March 2025 as the ones where a patient trader most often earned
/// something; see `docs/engineering-journal/DECISIONS.md`.
pub fn watched() -> BTreeSet<i64> {
    serde_json::from_str(include_str!("../../assets/plan/watch.json")).unwrap_or_default()
}

/// One pilot as read for this plan. `None` means that part is unread.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PilotRead {
    pub id: i64,
    pub name: String,
    pub skills: Option<CharacterSkills>,
    pub cash: Option<f64>,
    pub orders: Option<Vec<CharacterOrder>>,
    pub blueprints: Option<Vec<CharacterBlueprint>>,
    pub jobs: Option<Vec<IndustryJob>>,
    pub assets: Option<Vec<AssetItem>>,
    pub bought: Option<Vec<WalletTransactionItem>>,
}

/// One item at one hub: price and units per order, best first, without the
/// pilots' own orders, and up to 14 finished days, oldest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ItemRead {
    pub asks: Vec<(f64, i64)>,
    pub bids: Vec<(f64, i64)>,
    /// Average, highest, lowest and units of each day with trade.
    pub days: Vec<(f64, f64, f64, i64)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Readings {
    pub pilots: Vec<PilotRead>,
    pub home: BTreeMap<i64, ItemRead>,
    pub away: BTreeMap<i64, ItemRead>,
    /// Items the market did not answer for.
    pub missing: usize,
}

/// What the pilot chose above the plan.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub hub: Hub,
    pub minutes: f64,
    pub hold_m3: f64,
    /// A second hub for today's round trip, and the gate jumps to it.
    pub trip: Option<(Hub, u32)>,
    /// System cost index as a fraction.
    pub job_index: f64,
}

/// A plan ready to show.
#[derive(Clone, Debug)]
pub struct Ready {
    pub plan: Plan,
    pub names: BTreeMap<i64, String>,
    pub hub: Hub,
    pub trip: Option<Hub>,
    pub at: i64,
    pub gaps: Vec<String>,
    pub missing: usize,
    /// Steps the pilot ticked off.
    pub done: BTreeSet<usize>,
}

#[derive(Debug)]
pub(crate) struct Pending {
    pub rx: tokio::sync::oneshot::Receiver<Result<Ready, &'static str>>,
    pub task: tokio::task::JoinHandle<()>,
    pub progress: Arc<Progress>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Trade history by region and item, with the day it belongs to. It changes
/// once a day, so a second plan on the same day asks for prices only.
pub type History = Arc<Mutex<HashMap<(i64, i64), (NaiveDate, Arc<Vec<MarketHistoryEntry>>)>>>;

/// Lookups finished and planned, for the progress bar.
#[derive(Debug, Default)]
pub struct Progress {
    pub done: AtomicUsize,
    pub total: AtomicUsize,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed).max(1);
        (self.done.load(Ordering::Relaxed) as f32 / total as f32).clamp(0.0, 1.0)
    }
}

#[derive(Debug)]
pub struct DailyPlanState {
    pub open: bool,
    pub hub: Hub,
    pub trip: Option<Hub>,
    pub minutes: f64,
    pub hold_m3: f64,
    pub requested: bool,
    pub(crate) pending: Option<Pending>,
    /// Public trade history already read today.
    pub(crate) history: History,
    pub ready: Option<Ready>,
    pub notice: Option<&'static str>,
}

impl Default for DailyPlanState {
    fn default() -> Self {
        Self {
            open: false,
            hub: HUBS[0],
            trip: None,
            minutes: 30.0,
            hold_m3: 5_000.0,
            requested: false,
            pending: None,
            history: History::default(),
            ready: None,
            notice: None,
        }
    }
}

impl DailyPlanState {
    pub fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn progress(&self) -> f32 {
        self.pending.as_ref().map_or(0.0, |p| p.progress.fraction())
    }

    /// A pilot left, or the app changed mode: nothing read before counts.
    pub fn forget(&mut self) {
        *self = Self {
            open: self.open,
            hub: self.hub,
            minutes: self.minutes,
            hold_m3: self.hold_m3,
            history: self.history.clone(),
            ..Self::default()
        };
    }
}

fn level(skills: &CharacterSkills, id: i64) -> i64 {
    skills
        .skills
        .iter()
        .find(|s| s.skill_id == id)
        .map_or(0, |s| i64::from(s.active_skill_level))
}

/// Fees of this pilot at an NPC hub. Standings can only lower them.
fn fees(skills: &CharacterSkills) -> SaleFees {
    SaleFees {
        accounting_level: level(skills, ACCOUNTING),
        broker_percent: station_broker_percent(level(skills, BROKER_RELATIONS)),
        scc_percent: 0.0,
        advanced_broker_relations: level(skills, ADVANCED_BROKER_RELATIONS),
        relists: 0,
    }
}

fn running(job: &IndustryJob) -> bool {
    matches!(job.status.as_str(), "active" | "paused" | "ready")
}

fn builds(job: &IndustryJob) -> bool {
    job.activity_id == MANUFACTURING_ACTIVITY_ID
}

fn age_days(date: &str, now: DateTime<Utc>) -> f64 {
    DateTime::parse_from_rfc3339(date)
        .map(|at| (now - at.with_timezone(&Utc)).num_minutes() as f64 / 1_440.0)
        .unwrap_or(0.0)
        .max(0.0)
}

/// Items made by the pilots' own blueprints.
fn own_products(pilots: &[PilotRead], industry: &IndustryRef) -> BTreeSet<i64> {
    pilots
        .iter()
        .flat_map(|p| p.blueprints.iter().flatten())
        .filter_map(|b| industry.manufacturing_products(b.type_id))
        .flatten()
        .map(|p| p.product_type_id)
        .collect()
}

/// Items whose market the plan needs, most useful first when there are too
/// many: what the pilots hold and have on order, what they can build and
/// its materials, then the watch list.
pub fn wanted(pilots: &[PilotRead], industry: &IndustryRef, station: i64) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut add = |id: i64, out: &mut Vec<i64>| {
        if id > 0 && seen.insert(id) {
            out.push(id);
        }
    };
    let watch = watched();
    for pilot in pilots {
        for order in pilot
            .orders
            .iter()
            .flatten()
            .filter(|o| o.location_id == station)
        {
            add(order.type_id, &mut out);
        }
    }
    let products = own_products(pilots, industry);
    for pilot in pilots {
        let Some(skills) = &pilot.skills else {
            continue;
        };
        for blueprint in pilot.blueprints.iter().flatten() {
            let able = industry
                .job_skills(blueprint.type_id, MANUFACTURING_ACTIVITY_ID)
                .is_some_and(|needs| needs.iter().all(|(id, need)| level(skills, *id) >= *need));
            if !able {
                continue;
            }
            for row in industry
                .manufacturing_products(blueprint.type_id)
                .into_iter()
                .flatten()
            {
                add(row.product_type_id, &mut out);
            }
            for row in industry
                .manufacturing_materials(blueprint.type_id)
                .into_iter()
                .flatten()
            {
                add(row.material_type_id, &mut out);
            }
        }
        for asset in pilot
            .assets
            .iter()
            .flatten()
            .filter(|a| a.location_id == station)
        {
            if products.contains(&asset.type_id) || watch.contains(&asset.type_id) {
                add(asset.type_id, &mut out);
            }
        }
    }
    for id in watch {
        add(id, &mut out);
    }
    out.truncate(MAX_ITEMS);
    out
}

/// Orders a pilot at the hub competes with, without the pilots' own.
pub fn item_read(
    orders: &[RegionalOrder],
    own: &HashSet<i64>,
    history: &[MarketHistoryEntry],
    today: NaiveDate,
) -> ItemRead {
    let side = |buy: bool| {
        let mut rows: Vec<(f64, i64)> = orders
            .iter()
            .filter(|o| o.is_buy_order == buy && !own.contains(&o.order_id))
            .filter(|o| o.price > 0.0 && o.volume_remain > 0)
            .map(|o| (o.price, o.volume_remain))
            .collect();
        rows.sort_by(|a, b| {
            if buy {
                b.0.total_cmp(&a.0)
            } else {
                a.0.total_cmp(&b.0)
            }
        });
        rows
    };
    let first = today - Duration::days(HISTORY_DAYS);
    let mut days: Vec<(NaiveDate, (f64, f64, f64, i64))> = history
        .iter()
        .filter_map(|row| {
            let date = NaiveDate::parse_from_str(&row.date, "%Y-%m-%d").ok()?;
            (date >= first && date < today && row.volume > 0)
                .then_some((date, (row.average, row.highest, row.lowest, row.volume)))
        })
        .collect();
    days.sort_by_key(|row| row.0);
    ItemRead {
        asks: side(false),
        bids: side(true),
        days: days.into_iter().map(|row| row.1).collect(),
    }
}

fn quote(read: &ItemRead) -> Option<Quote> {
    if read.days.is_empty() {
        return None;
    }
    let side = |rows: &[(f64, i64)]| {
        let best = rows.first().map_or(0.0, |r| r.0);
        Side {
            levels: rows
                .iter()
                .map(|&(price, volume)| BookLevel { price, volume })
                .collect(),
            near: rows
                .iter()
                .filter(|r| (r.0 / best - 1.0).abs() <= 0.01)
                .count() as u32,
        }
    };
    let days: Vec<Day> = read
        .days
        .iter()
        .map(|&(average, highest, lowest, volume)| Day {
            average,
            highest,
            lowest,
            volume: volume as f64,
        })
        .collect();
    Some(Quote::digest(
        side(&read.asks),
        side(&read.bids),
        &days,
        HISTORY_DAYS as usize,
    ))
}

fn quotes(reads: &BTreeMap<i64, ItemRead>) -> HashMap<i64, Quote> {
    reads
        .iter()
        .filter_map(|(id, read)| Some((*id, quote(read)?)))
        .collect()
}

/// Everything the pilots have this morning, and what could not be read.
fn account(
    pilots: &[PilotRead],
    settings: &Settings,
    market: &HashMap<i64, Quote>,
    industry: &IndustryRef,
    now: DateTime<Utc>,
) -> (Account, Vec<String>) {
    let station = settings.hub.destination.station;
    let mut gaps = Vec::new();
    let mut out = Account {
        minutes: settings.minutes,
        hold_m3: settings.hold_m3,
        ..Account::default()
    };
    // What one unit fetches at once: the cost of keeping it when the real
    // cost is unknown.
    let worth = |id: i64, fees: SaleFees| {
        market
            .get(&id)
            .and_then(|q| q.bids.best())
            .map_or(0.0, |bid| {
                bid * (1.0 - sales_tax_rate(fees.accounting_level))
            })
    };
    let products = own_products(pilots, industry);
    for pilot in pilots {
        let Some(skills) = &pilot.skills else {
            gaps.push(format!("{}: skills unread, left out", pilot.name));
            continue;
        };
        let rates = fees(skills);
        match pilot.cash {
            Some(cash) => out.cash += cash.max(0.0),
            None => gaps.push(format!("{}: wallet unread, counted as empty", pilot.name)),
        }
        let mut slots = order_slots(
            level(skills, TRADE),
            level(skills, RETAIL),
            level(skills, WHOLESALE),
            level(skills, TYCOON),
        );
        if let Some(orders) = &pilot.orders {
            for order in orders.iter().filter(|o| o.volume_remain > 0) {
                if order.location_id != station {
                    slots = slots.saturating_sub(1);
                    continue;
                }
                out.orders.push(OpenOrder {
                    id: order.order_id,
                    owner: pilot.id,
                    type_id: order.type_id,
                    buy: order.is_buy_order,
                    price: order.price,
                    units: order.volume_remain,
                    idle_days: age_days(&order.issued, now),
                });
            }
        } else {
            gaps.push(format!("{}: orders unread, no new orders", pilot.name));
            slots = 0;
        }
        let mut job_slots = 1
            + level(skills, MASS_PRODUCTION).clamp(0, 5) as usize
            + level(skills, ADVANCED_MASS_PRODUCTION).clamp(0, 5) as usize;
        let mut held: HashSet<i64> = HashSet::new();
        if let Some(jobs) = &pilot.jobs {
            for job in jobs.iter().filter(|j| running(j)) {
                held.insert(job.blueprint_id);
                if !builds(job) {
                    continue;
                }
                let made = industry
                    .manufacturing_products(job.blueprint_type_id)
                    .and_then(|rows| rows.into_iter().next());
                // A job without a known product still fills its slot.
                match made {
                    Some(row) => out.production.push(InProduction {
                        type_id: row.product_type_id,
                        units: job.runs.max(1) * row.quantity,
                        unit_cost: worth(row.product_type_id, rates),
                        owner: pilot.id,
                    }),
                    None => job_slots = job_slots.saturating_sub(1),
                }
            }
        } else {
            gaps.push(format!("{}: jobs unread, no new jobs", pilot.name));
            job_slots = 0;
        }
        match &pilot.blueprints {
            Some(rows) => out.blueprints.extend(rows.iter().map(|b| OwnedBlueprint {
                item_id: b.item_id,
                type_id: b.type_id,
                owner: pilot.id,
                runs: (b.runs >= 0).then_some(b.runs),
                me: b.material_efficiency,
                te: b.time_efficiency,
                busy: held.contains(&b.item_id),
            })),
            None => gaps.push(format!("{}: blueprints unread, no builds", pilot.name)),
        }
        if let Some(assets) = &pilot.assets {
            let mut bought: HashMap<i64, (f64, i64)> = HashMap::new();
            for row in pilot.bought.iter().flatten() {
                if row.is_buy && age_days(&row.date, now) <= BOUGHT_DAYS as f64 {
                    let sum = bought.entry(row.type_id).or_default();
                    sum.0 += row.total_value();
                    sum.1 += row.quantity;
                }
            }
            let mut stock: BTreeMap<i64, i64> = BTreeMap::new();
            for asset in assets {
                let loose = !asset.is_singleton && asset.location_flag == "Hangar";
                let ours = products.contains(&asset.type_id) || bought.contains_key(&asset.type_id);
                // Materials for a build are not goods to sell.
                if asset.location_id == station
                    && loose
                    && ours
                    && market.contains_key(&asset.type_id)
                {
                    *stock.entry(asset.type_id).or_default() += asset.quantity;
                }
            }
            for (type_id, units) in stock {
                let cost = bought
                    .get(&type_id)
                    .filter(|sum| sum.1 > 0)
                    .map_or_else(|| worth(type_id, rates), |sum| sum.0 / sum.1 as f64);
                out.holdings.push(Holding {
                    type_id,
                    units,
                    unit_cost: cost,
                });
            }
        } else {
            gaps.push(format!("{}: hangar unread, stock not listed", pilot.name));
        }
        out.pilots.push(Pilot {
            id: pilot.id,
            skills: skills
                .skills
                .iter()
                .map(|s| (s.skill_id, i64::from(s.active_skill_level)))
                .collect(),
            fees: rates,
            order_slots: slots,
            job_slots,
            time_factor: job_time_factor(level(skills, INDUSTRY), level(skills, ADVANCED_INDUSTRY)),
        });
    }
    // Materials the pilots bought for their own builds stay in the hangar.
    let materials: HashSet<i64> = out
        .blueprints
        .iter()
        .filter_map(|b| industry.manufacturing_materials(b.type_id))
        .flatten()
        .map(|m| m.material_type_id)
        .collect();
    out.holdings
        .retain(|h| products.contains(&h.type_id) || !materials.contains(&h.type_id));
    (out, gaps)
}

/// The plan for what was read, or a reason there is none.
pub fn compose(
    readings: &Readings,
    settings: &Settings,
    industry: &IndustryRef,
    types: &FittingTypes,
    now: DateTime<Utc>,
) -> Result<Ready, &'static str> {
    let home = quotes(&readings.home);
    if home.is_empty() {
        return Err("Market prices unavailable · try again");
    }
    let (account, gaps) = account(&readings.pilots, settings, &home, industry, now);
    if account.pilots.is_empty() {
        return Err("No pilot could be read · check pilot access");
    }
    let away = settings.trip.map(|(hub, jumps)| {
        let station = hub.destination.station;
        let mut listed: HashMap<i64, i64> = HashMap::new();
        for order in readings
            .pilots
            .iter()
            .flat_map(|p| p.orders.iter().flatten())
        {
            if order.location_id == station && !order.is_buy_order {
                *listed.entry(order.type_id).or_default() += order.volume_remain;
            }
        }
        let open = |id: i64| account.orders.iter().filter(|o| o.owner == id).count();
        Away {
            name: hub.system.to_owned(),
            jumps,
            quotes: quotes(&readings.away),
            listed,
            free_orders: account
                .pilots
                .iter()
                .map(|p| p.order_slots.saturating_sub(open(p.id)))
                .max()
                .unwrap_or(0),
        }
    });
    let volume = |id: i64| types.repackaged_volume(id);
    let market = Market {
        quotes: &home,
        away: away.as_ref(),
        industry,
        job_fees: JobFeeRates::npc_station(settings.job_index),
        volume: &volume,
    };
    let plan = plan(&account, &market, &Policy::default());
    tracing::info!(
        pilots = account.pilots.len(),
        items = home.len(),
        worthwhile = plan.worthwhile,
        steps = plan.lines.len(),
        missing = readings.missing,
        "[MARKET] daily plan made"
    );
    Ok(Ready {
        plan,
        names: readings
            .pilots
            .iter()
            .map(|p| (p.id, p.name.clone()))
            .collect(),
        hub: settings.hub,
        trip: settings.trip.map(|t| t.0),
        at: now.timestamp(),
        gaps,
        missing: readings.missing,
        done: BTreeSet::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_plan::Step;

    fn settings() -> Settings {
        Settings {
            hub: HUBS[0],
            minutes: 60.0,
            hold_m3: 20_000.0,
            trip: None,
            job_index: USUAL_INDEX,
        }
    }

    fn now() -> DateTime<Utc> {
        "2025-03-10T12:15:00Z".parse().unwrap()
    }

    fn make(readings: &Readings, settings: Settings) -> Result<Ready, &'static str> {
        let industry = IndustryRef::load_bundled().unwrap();
        let types = FittingTypes::shared_bundled().unwrap();
        compose(readings, &settings, &industry, &types, now())
    }

    /// The demo sample is real market data, so this is the whole path from
    /// what a pilot reads to steps that respect every limit.
    #[test]
    fn a_plan_keeps_to_the_pilots_limits() {
        let readings = crate::demo::daily_plan::readings();
        for minutes in [10.0, 60.0] {
            let ready = make(
                readings,
                Settings {
                    minutes,
                    ..settings()
                },
            )
            .unwrap();
            let plan = &ready.plan;
            assert!(!plan.lines.is_empty() && plan.profit > 0.0);
            assert!(plan.minutes <= minutes + 1e-6);
            let cash: f64 = readings.pilots.iter().filter_map(|p| p.cash).sum();
            assert!(plan.cash <= cash);
            for pilot in &readings.pilots {
                let new = |f: fn(&Step) -> bool| {
                    plan.lines
                        .iter()
                        .filter(|l| l.pilot == pilot.id && f(&l.step))
                        .count()
                };
                let skills = pilot.skills.as_ref().unwrap();
                let open = pilot.orders.as_ref().unwrap().len();
                let slots = order_slots(level(skills, TRADE), level(skills, RETAIL), 0, 0);
                assert!(open + new(|s| matches!(s, Step::Bid { .. } | Step::List { .. })) <= slots);
                let jobs =
                    1 + level(skills, MASS_PRODUCTION) + level(skills, ADVANCED_MASS_PRODUCTION);
                assert!(new(|s| matches!(s, Step::Build { .. })) as i64 <= jobs);
            }
        }
    }

    #[test]
    fn unread_parts_are_named_and_never_guessed() {
        let mut readings = crate::demo::daily_plan::readings().clone();
        for pilot in &mut readings.pilots {
            pilot.orders = None;
            pilot.jobs = None;
        }
        let ready = make(&readings, settings()).unwrap();
        assert!(
            ready.plan.lines.is_empty(),
            "no slots are known, so nothing new is advised"
        );
        assert_eq!(
            ready
                .gaps
                .iter()
                .filter(|g| g.contains("orders unread"))
                .count(),
            2
        );
        assert_eq!(
            ready
                .gaps
                .iter()
                .filter(|g| g.contains("jobs unread"))
                .count(),
            2
        );
        for pilot in &mut readings.pilots {
            pilot.skills = None;
        }
        assert_eq!(
            make(&readings, settings()).unwrap_err(),
            "No pilot could be read · check pilot access"
        );
        readings.home.clear();
        assert_eq!(
            make(&readings, settings()).unwrap_err(),
            "Market prices unavailable · try again"
        );
    }

    #[test]
    fn a_quote_leaves_out_own_orders_and_unfinished_days() {
        let order = |id, buy, price, units| RegionalOrder {
            order_id: id,
            is_buy_order: buy,
            price,
            volume_remain: units,
            ..RegionalOrder::default()
        };
        let day = |date: &str, volume| MarketHistoryEntry {
            date: date.into(),
            average: 10.0,
            highest: 11.0,
            lowest: 9.0,
            volume,
            ..MarketHistoryEntry::default()
        };
        let read = item_read(
            &[
                order(1, false, 12.0, 5),
                order(2, false, 11.0, 5),
                order(3, true, 8.0, 5),
                order(4, true, 9.0, 5),
            ],
            &HashSet::from([2, 4]),
            &[
                day("2025-03-10", 99),
                day("2025-03-09", 7),
                day("2025-02-23", 50),
                day("2025-02-24", 3),
            ],
            now().date_naive(),
        );
        assert_eq!(read.asks, [(12.0, 5)]);
        assert_eq!(read.bids, [(8.0, 5)]);
        assert_eq!(read.days.iter().map(|d| d.3).collect::<Vec<_>>(), [3, 7]);
    }

    #[test]
    fn lookups_stay_bounded_and_start_with_what_the_pilots_own() {
        let readings = crate::demo::daily_plan::readings();
        let industry = IndustryRef::load_bundled().unwrap();
        let list = wanted(&readings.pilots, &industry, HUBS[0].destination.station);
        assert!(list.len() <= MAX_ITEMS && list.len() > watched().len() / 2);
        let first = readings.pilots[0].orders.as_ref().unwrap()[0].type_id;
        assert_eq!(list[0], first);
        assert_eq!(list.iter().collect::<HashSet<_>>().len(), list.len());
    }
}
