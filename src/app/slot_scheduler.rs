//! Order schedule state for the Industry view (#693).
//!
//! Gathers what each linked pilot can contribute to an order
//! (trained slot skills, installed jobs, physical blueprints and,
//! when the pilot opts in, free stock), hands it to the pure
//! scheduler in `industry_dag::slot_scheduler`, and keeps the
//! result with an honest account of how current that evidence is.
//!
//! A pilot's jobs and blueprints are only known once that pilot's
//! Industry view has loaded in this run of the app. They are kept
//! in memory, never written to disk, and a pilot whose industry
//! has not been read is left out of the schedule and named, not
//! assumed to be idle.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};

use serde::Deserialize;

use super::state::{AppState, IndustryData, LoadState};
use crate::esi::models::{CharacterBlueprint, CharacterSkills, IndustryJob};
use crate::industry_dag::make_vs_buy::{station_fill, swap_cost};
use crate::industry_dag::slot_scheduler::{
    solve, Blueprint, LiveJob, LiveState, Order, Pilot, Problem, Schedule, SlotKind, Stock, Verdict,
};
use crate::names::industry_ref::IndustryRef;
use crate::pantry::indexer::StockKey;
use crate::production_chain::{order_recipes, parse_quantity};
use crate::storage::coverage::Source;

/// How long a pilot's jobs and blueprints are taken as current
/// after they were read. ESI serves blueprints from a cache of the
/// same length.
pub const INDUSTRY_FRESH_SECS: i64 = 3_600;
/// How long an asset read may back the free-stock option.
pub const STOCK_FRESH_SECS: i64 = 86_400;
/// Choices for how long anything bought takes to reach the facility.
pub const LEAD_HOURS: [i64; 4] = [0, 6, 24, 72];
pub const MAX_LINES: usize = 12;

#[derive(Deserialize)]
struct SkillRow {
    #[serde(rename = "typeId")]
    type_id: i64,
    #[serde(rename = "activityId")]
    activity_id: i64,
    #[serde(rename = "skillId")]
    skill_id: i64,
    level: i64,
}

#[derive(Deserialize)]
struct ProductRow {
    #[serde(rename = "typeId")]
    type_id: i64,
    #[serde(rename = "activityId")]
    activity_id: i64,
}

#[derive(Deserialize)]
struct SkillFile {
    #[serde(default)]
    skills: Vec<SkillRow>,
    #[serde(default)]
    products: Vec<ProductRow>,
}

/// The skills each blueprint needs for each activity, from the
/// bundled industry file. `lists` tells a blueprint that needs no
/// skill from one the file does not know.
#[derive(Debug, Default)]
pub struct JobSkills {
    rows: HashMap<(i64, i64), Vec<(i64, i64)>>,
    listed: HashSet<(i64, i64)>,
}

impl JobSkills {
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let file: SkillFile = serde_json::from_str(json)?;
        let mut out = Self::default();
        // Only manufacturing and reaction rows are ever asked for.
        for row in file.products {
            if SlotKind::of(row.activity_id).is_some() {
                out.listed.insert((row.type_id, row.activity_id));
            }
        }
        for row in file.skills {
            if SlotKind::of(row.activity_id).is_some()
                && row.skill_id > 0
                && (1..=5).contains(&row.level)
            {
                out.rows
                    .entry((row.type_id, row.activity_id))
                    .or_default()
                    .push((row.skill_id, row.level));
            }
        }
        for skills in out.rows.values_mut() {
            skills.sort_unstable();
        }
        Ok(out)
    }

    /// Parsed once per process, on the first schedule.
    pub fn bundled() -> Option<&'static Self> {
        static SHARED: std::sync::OnceLock<Option<JobSkills>> = std::sync::OnceLock::new();
        SHARED
            .get_or_init(
                || match Self::from_json(include_str!("../../assets/sde/industry.json")) {
                    Ok(skills) => {
                        tracing::debug!(
                            "[INDUSTRY] job skill requirements loaded blueprints={}",
                            skills.rows.len()
                        );
                        Some(skills)
                    }
                    Err(error) => {
                        tracing::warn!("[INDUSTRY] job skill requirements unavailable: {error}");
                        None
                    }
                },
            )
            .as_ref()
    }

    pub fn required(&self, blueprint_type_id: i64, activity_id: i64) -> Vec<(i64, i64)> {
        self.rows
            .get(&(blueprint_type_id, activity_id))
            .cloned()
            .unwrap_or_default()
    }

    pub fn lists(&self, blueprint_type_id: i64, activity_id: i64) -> bool {
        self.listed.contains(&(blueprint_type_id, activity_id))
    }
}

/// One pilot's jobs and blueprints as last read in this run.
#[derive(Debug, Clone, Default)]
struct Seen {
    jobs: Option<Vec<IndustryJob>>,
    jobs_at: i64,
    blueprints: Option<Vec<CharacterBlueprint>>,
    blueprints_at: i64,
    partial: bool,
    /// Fingerprint of what was noted, to skip an identical note.
    stamp: (u64, i64, i64),
}

/// Why a pilot is left out of the schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    Industry,
    Jobs,
    Blueprints,
    Partial,
    Skills,
}

impl Gap {
    pub fn label(self) -> &'static str {
        match self {
            Self::Industry => "Industry unread · open this pilot's Industry view",
            Self::Jobs => "Jobs unread · check industry access",
            Self::Blueprints => "Blueprints unread · check blueprint access",
            Self::Partial => "Industry list incomplete · not scheduled",
            Self::Skills => "Skills unread · check pilot access",
        }
    }
}

/// Why a schedule that has a finish time is still not a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Doubt {
    Offline,
    StaleIndustry { pilot: i64 },
    StaleSkills { pilot: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockUse {
    Off,
    Used,
    /// The pilot asked for stock but it could not be trusted, so
    /// none was counted.
    Unverified(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PilotRow {
    pub id: i64,
    pub included: bool,
    pub gap: Option<Gap>,
    /// Free and total slots now, manufacturing then reaction.
    pub slots: [(usize, usize); 2],
    pub read_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Blocked,
    Unverified,
    Late { by: i64 },
    OnTime { spare: i64 },
    Finishes,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// The minute the schedule starts from.
    pub now: i64,
    pub orders: Vec<Order>,
    /// The order is the production chain's current selection, not
    /// lines the pilot added.
    pub implicit: bool,
    pub deadline: Option<i64>,
    pub schedule: Schedule,
    pub doubts: Vec<Doubt>,
    pub pilots: Vec<PilotRow>,
    /// Extra ISK of each alternative, in the schedule's order.
    /// `None` until the basket quote covers every type involved.
    pub extra_isk: Vec<Option<f64>>,
    pub stock: StockUse,
    /// Jobs whose blueprint the bundled skill list does not know.
    pub unlisted_skills: usize,
    /// Names of the skills a blocked stage is short of.
    pub skill_names: BTreeMap<i64, String>,
}

impl Report {
    pub fn status(&self) -> Status {
        match self.schedule.verdict(self.deadline) {
            Verdict::Blocked => Status::Blocked,
            _ if !self.doubts.is_empty() => Status::Unverified,
            Verdict::Late { by } => Status::Late { by },
            Verdict::OnTime { spare } => Status::OnTime { spare },
            Verdict::NoDeadline => Status::Finishes,
        }
    }
}

/// The deadline text is not a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadDeadline;

/// Parse a delivery deadline typed as UTC `YYYY-MM-DD HH:MM`.
/// Empty text is no deadline; anything else unparsed is an error.
pub fn parse_deadline(text: &str) -> Result<Option<i64>, BadDeadline> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(text, format).ok())
        .map(|time| Some(time.and_utc().timestamp()))
        .ok_or(BadDeadline)
}

/// Parse a facility time bonus percent: at least 0, below 100.
pub fn parse_bonus(text: &str) -> Option<f64> {
    let percent: f64 = text.trim().parse().ok()?;
    (percent.is_finite() && (0.0..100.0).contains(&percent)).then_some(percent / 100.0)
}

#[derive(Debug, Clone)]
pub struct SlotScheduler {
    pub open: bool,
    /// Set when the panel was just opened, so the view scrolls to it once.
    pub reveal: bool,
    /// Order lines the pilot added. Empty means the production
    /// chain's current product and quantity is the order.
    pub lines: Vec<Order>,
    pub deadline: String,
    pub lead_hours: i64,
    pub time_bonus_percent: String,
    pub use_stock: bool,
    /// Products the pilot chose to buy instead of build.
    pub buy: BTreeSet<i64>,
    pub left_out: BTreeSet<i64>,
    seen: BTreeMap<i64, Seen>,
    skills: BTreeMap<i64, BTreeMap<i64, i64>>,
    key: Option<u64>,
    /// The second and the outside inputs last looked at, so a
    /// frame that changed nothing gathers nothing.
    glance: Option<(i64, u64)>,
    pub report: Option<std::sync::Arc<Report>>,
}

impl Default for SlotScheduler {
    fn default() -> Self {
        Self {
            open: false,
            reveal: false,
            lines: Vec::new(),
            deadline: String::new(),
            lead_hours: LEAD_HOURS[0],
            time_bonus_percent: "0".into(),
            use_stock: false,
            buy: BTreeSet::new(),
            left_out: BTreeSet::new(),
            seen: BTreeMap::new(),
            skills: BTreeMap::new(),
            key: None,
            glance: None,
            report: None,
        }
    }
}

impl SlotScheduler {
    /// Remember one pilot's jobs and blueprints. `jobs_at` and
    /// `blueprints_at` are when each list was read from its source.
    pub fn note_industry(
        &mut self,
        pilot: i64,
        industry: &IndustryData,
        jobs_at: i64,
        blueprints_at: i64,
    ) -> bool {
        let jobs = industry.jobs.as_ref().ok();
        let blueprints = industry.blueprints.as_ref().ok();
        let partial =
            jobs.is_some_and(|data| data.truncated) || blueprints.is_some_and(|d| d.truncated);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (jobs.is_some(), blueprints.is_some(), partial).hash(&mut hasher);
        for job in jobs.iter().flat_map(|data| &data.jobs) {
            (job.job_id, &job.status, &job.end_date, job.runs).hash(&mut hasher);
        }
        for blueprint in blueprints.iter().flat_map(|data| &data.blueprints) {
            (
                blueprint.item_id,
                blueprint.type_id,
                blueprint.runs,
                blueprint.material_efficiency,
                blueprint.time_efficiency,
            )
                .hash(&mut hasher);
        }
        let stamp = (hasher.finish(), jobs_at, blueprints_at);
        if self
            .seen
            .get(&pilot)
            .is_some_and(|seen| seen.stamp == stamp)
        {
            return false;
        }
        self.glance = None;
        self.seen.insert(
            pilot,
            Seen {
                jobs: jobs.map(|data| data.jobs.clone()),
                jobs_at,
                blueprints: blueprints.map(|data| data.blueprints.clone()),
                blueprints_at,
                partial,
                stamp,
            },
        );
        true
    }

    /// Remember a pilot's trained skills when no shared store
    /// holds them (the demo bundle). The first note is kept: the
    /// bundle never changes while the app runs.
    pub fn note_skills(&mut self, pilot: i64, skills: &CharacterSkills) {
        if let std::collections::btree_map::Entry::Vacant(slot) = self.skills.entry(pilot) {
            slot.insert(levels(skills));
            self.glance = None;
        }
    }

    /// Call after changing any option, so the next pass recomputes.
    pub fn touch(&mut self) {
        self.glance = None;
    }

    pub fn knows(&self, pilot: i64) -> bool {
        self.seen.contains_key(&pilot)
    }

    pub fn forget(&mut self, pilot: i64) {
        self.seen.remove(&pilot);
        self.skills.remove(&pilot);
        self.left_out.remove(&pilot);
        self.key = None;
        self.glance = None;
        self.report = None;
    }

    /// Add an order line, merging with a line for the same product.
    pub fn add_line(&mut self, product: i64, quantity: i64) -> bool {
        if product <= 0 || quantity < 1 {
            return false;
        }
        self.glance = None;
        if let Some(line) = self.lines.iter_mut().find(|line| line.product == product) {
            line.quantity = line.quantity.saturating_add(quantity);
            return true;
        }
        if self.lines.len() >= MAX_LINES {
            return false;
        }
        self.lines.push(Order { product, quantity });
        true
    }
}

fn live_jobs(owner: i64, jobs: &[IndustryJob]) -> Vec<LiveJob> {
    jobs.iter()
        .filter_map(|job| {
            let state = match job.status.as_str() {
                "active" => LiveState::Active,
                "paused" => LiveState::Paused,
                "ready" => LiveState::Ready,
                _ => return None,
            };
            let end = chrono::DateTime::parse_from_rfc3339(&job.end_date)
                .ok()
                .map(|time| time.timestamp());
            // An active job with no readable end is held like a
            // paused one: nobody knows when it frees its slot.
            let state = if state == LiveState::Active && end.is_none() {
                LiveState::Paused
            } else {
                state
            };
            Some(LiveJob {
                owner,
                activity_id: job.activity_id,
                blueprint_item_id: job.blueprint_id,
                blueprint_type_id: job.blueprint_type_id,
                product_type_id: job.product_type_id,
                runs: job.runs,
                end,
                state,
            })
        })
        .collect()
}

fn levels(skills: &CharacterSkills) -> BTreeMap<i64, i64> {
    skills
        .skills
        .iter()
        .map(|skill| (skill.skill_id, i64::from(skill.active_skill_level)))
        .collect()
}

impl AppState {
    fn schedule_skills(&self, scheduler: &SlotScheduler, pilot: i64) -> Option<BTreeMap<i64, i64>> {
        if self.active_character_id == Some(pilot) {
            if let LoadState::Ready(data) = &self.skills {
                return Some(levels(&data.skills));
            }
        }
        if self.demo {
            return scheduler.skills.get(&pilot).cloned();
        }
        self.coverage.skills.get(&pilot).map(levels)
    }

    /// Free units the scheduled pilots hold at the basket's station:
    /// what is there, less each pilot's protected floor and every
    /// reservation. Any doubt about one pilot's stock withholds all
    /// of it, so a stale hangar can never shorten a schedule.
    fn schedule_stock(
        &self,
        scheduler: &SlotScheduler,
        owners: &[i64],
        kinds: &BTreeSet<i64>,
        now: i64,
    ) -> Result<Stock, &'static str> {
        let pantry = self.pantry.as_ready().ok_or("Stock unread · open Pantry")?;
        let ledger = self
            .station_ledger
            .as_ref()
            .ok_or("Reservations unread · open Pantry")?;
        let station = self.basket.hub.destination.station;
        let mut units: BTreeMap<i64, i64> = BTreeMap::new();
        let mut seen = i64::MAX;
        let mut jobs_seen = BTreeMap::new();
        for &owner in owners {
            let at = *pantry
                .observed
                .get(&owner)
                .ok_or("Stock unread for a scheduled pilot")?;
            if pantry.step_up_character_ids.contains(&owner)
                || !(0..STOCK_FRESH_SECS).contains(&now.saturating_sub(at))
            {
                return Err("Stock older than 24 h · refresh assets");
            }
            seen = seen.min(at);
            if let Some(known) = scheduler.seen.get(&owner) {
                jobs_seen.insert(owner, known.jobs_at);
            }
            for &kind in kinds {
                if pantry.station_stock.uncertain.contains(&(owner, kind)) {
                    return Err("Stock inside an unread container · check Pantry");
                }
                let key = StockKey {
                    kind,
                    owner,
                    station,
                };
                let held = pantry.station_stock.units.get(&key).copied().unwrap_or(0);
                let mut reserved = 0i64;
                let mut floor = 0;
                for row in ledger {
                    reserved = reserved
                        .checked_add(row.claims.get(&key).copied().unwrap_or(0))
                        .ok_or("Reservations out of range")?;
                    if row.plan.pilot == owner && row.plan.destination == station {
                        floor = floor.max(*row.plan.protected.get(&kind).unwrap_or(&0));
                    }
                }
                let free = (held - floor).max(0) - reserved;
                if free < 0 {
                    return Err("Reservations exceed stock · reconcile in Pantry");
                }
                if free > 0 {
                    *units.entry(kind).or_insert(0) += free;
                }
            }
        }
        if owners.is_empty() {
            return Err("No pilot scheduled");
        }
        Ok(Stock {
            units,
            seen,
            jobs_seen,
        })
    }

    /// Recompute the order schedule when anything it reads has
    /// changed. Returns whether it did.
    pub fn sync_slot_scheduler(
        &mut self,
        industry: Option<&IndustryRef>,
        job_skills: Option<&JobSkills>,
        skill_name: &dyn Fn(i64) -> String,
        clock: i64,
    ) -> bool {
        let mut scheduler = std::mem::take(&mut self.slot_scheduler);
        let changed = self.schedule(&mut scheduler, industry, job_skills, skill_name, clock);
        self.slot_scheduler = scheduler;
        changed
    }

    fn schedule(
        &self,
        scheduler: &mut SlotScheduler,
        industry: Option<&IndustryRef>,
        job_skills: Option<&JobSkills>,
        skill_name: &dyn Fn(i64) -> String,
        clock: i64,
    ) -> bool {
        let roster: BTreeSet<i64> = self.characters.iter().map(|c| c.character_id).collect();
        scheduler.seen.retain(|pilot, _| roster.contains(pilot));
        scheduler.skills.retain(|pilot, _| roster.contains(pilot));
        scheduler.left_out.retain(|pilot| roster.contains(pilot));
        let (Some(industry), true) = (industry, scheduler.open) else {
            let had = scheduler.report.take().is_some();
            scheduler.key = None;
            scheduler.glance = None;
            return had;
        };
        // Everything outside this struct that a schedule reads and
        // that can change without the clock moving.
        let mut outside = std::collections::hash_map::DefaultHasher::new();
        (
            self.industry_chain_selected_type_id,
            &self.industry_chain_quantity,
            self.active_character_id,
            self.characters.len(),
            self.offline,
            self.skills.as_ready().map(|data| data.skills.skills.len()),
            self.coverage.skills.len(),
        )
            .hash(&mut outside);
        (
            self.basket
                .snapshot
                .as_ref()
                .map(|snapshot| std::sync::Arc::as_ptr(snapshot) as usize),
            self.basket.hub.destination.station,
            self.pantry
                .as_ready()
                .map(|pantry| (&pantry.revisions, &pantry.observed)),
        )
            .hash(&mut outside);
        if scheduler.use_stock {
            for row in self.station_ledger.iter().flatten() {
                (row.plan.key(), &row.plan.protected).hash(&mut outside);
                for (key, units) in &row.claims {
                    (key.kind, key.owner, key.station, units).hash(&mut outside);
                }
            }
            self.station_ledger.is_some().hash(&mut outside);
        }
        let glance = (clock, outside.finish());
        if scheduler.glance == Some(glance) && scheduler.key.is_some() {
            return false;
        }
        scheduler.glance = Some(glance);
        let now = clock - clock.rem_euclid(60);
        let implicit = scheduler.lines.is_empty();
        let orders: Vec<Order> = if implicit {
            self.industry_chain_selected_type_id
                .zip(parse_quantity(&self.industry_chain_quantity))
                .map(|(product, quantity)| Order { product, quantity })
                .into_iter()
                .collect()
        } else {
            scheduler.lines.clone()
        };
        if orders.is_empty() {
            let had = scheduler.report.take().is_some();
            scheduler.key = None;
            return had;
        }

        let mut problem = Problem {
            now,
            orders: orders.clone(),
            buy: scheduler.buy.clone(),
            pilots: Vec::new(),
            blueprints: Vec::new(),
            live: Vec::new(),
            stock: None,
            purchase_lead: scheduler.lead_hours.max(0) * 3_600,
            time_bonus: parse_bonus(&scheduler.time_bonus_percent).unwrap_or(0.0),
        };
        let mut rows = Vec::new();
        let mut doubts = Vec::new();
        if self.offline {
            doubts.push(Doubt::Offline);
        }
        for character in &self.characters {
            let id = character.character_id;
            let included = !scheduler.left_out.contains(&id);
            let seen = scheduler.seen.get(&id);
            let skills = self.schedule_skills(scheduler, id);
            let gap = match (seen, &skills) {
                (None, _) => Some(Gap::Industry),
                (Some(seen), _) if seen.jobs.is_none() => Some(Gap::Jobs),
                (Some(seen), _) if seen.blueprints.is_none() => Some(Gap::Blueprints),
                (Some(seen), _) if seen.partial => Some(Gap::Partial),
                (Some(_), None) => Some(Gap::Skills),
                (Some(_), Some(_)) => None,
            };
            let mut row = PilotRow {
                id,
                included,
                gap,
                slots: [(0, 0); 2],
                read_at: seen.map(|seen| seen.jobs_at.min(seen.blueprints_at)),
            };
            if let (None, Some(seen), Some(skills)) = (gap, seen, skills) {
                let pilot = Pilot { id, skills };
                let live = live_jobs(id, seen.jobs.as_deref().unwrap_or_default());
                for (at, kind) in [SlotKind::Manufacturing, SlotKind::Reaction]
                    .into_iter()
                    .enumerate()
                {
                    let cap = pilot.slots(kind);
                    let busy = live
                        .iter()
                        .filter(|job| {
                            SlotKind::of(job.activity_id) == Some(kind)
                                && match job.state {
                                    LiveState::Paused => true,
                                    LiveState::Ready => false,
                                    LiveState::Active => job.end.is_some_and(|end| end > now),
                                }
                        })
                        .count();
                    row.slots[at] = (cap.saturating_sub(busy), cap);
                }
                if included {
                    if !self.demo {
                        if now.saturating_sub(seen.jobs_at.min(seen.blueprints_at))
                            > INDUSTRY_FRESH_SECS
                        {
                            doubts.push(Doubt::StaleIndustry { pilot: id });
                        }
                        if !self.source_current(id, Source::Skills) {
                            doubts.push(Doubt::StaleSkills { pilot: id });
                        }
                    }
                    for blueprint in seen.blueprints.as_deref().unwrap_or_default() {
                        problem.blueprints.push(Blueprint {
                            item_id: blueprint.item_id,
                            type_id: blueprint.type_id,
                            owner: id,
                            runs: (blueprint.runs != -1).then_some(blueprint.runs.max(0)),
                            me: blueprint.material_efficiency,
                            te: blueprint.time_efficiency,
                        });
                    }
                    problem.live.extend(live);
                    problem.pilots.push(pilot);
                }
            }
            rows.push(row);
        }

        let mut stock = StockUse::Off;
        if scheduler.use_stock {
            let products: Vec<i64> = orders.iter().map(|order| order.product).collect();
            let buy: HashSet<i64> = scheduler.buy.iter().copied().collect();
            let mut kinds: BTreeSet<i64> = products.iter().copied().collect();
            for recipe in order_recipes(industry, &products, &buy).unwrap_or_default() {
                kinds.insert(recipe.product_type_id);
                kinds.extend(recipe.materials.iter().map(|&(type_id, _)| type_id));
            }
            let owners: Vec<i64> = problem.pilots.iter().map(|pilot| pilot.id).collect();
            match self.schedule_stock(scheduler, &owners, &kinds, now) {
                Ok(found) => {
                    problem.stock = Some(found);
                    stock = StockUse::Used;
                }
                Err(why) => stock = StockUse::Unverified(why),
            }
        }

        let deadline = parse_deadline(&scheduler.deadline).ok().flatten();
        let quotes = self
            .basket
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| std::sync::Arc::as_ptr(snapshot) as usize);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        format!("{problem:?}").hash(&mut hasher);
        format!("{rows:?}{doubts:?}{stock:?}").hash(&mut hasher);
        (deadline, quotes, implicit, job_skills.is_some()).hash(&mut hasher);
        (
            self.basket.hub.destination.region,
            self.basket.hub.destination.station,
        )
            .hash(&mut hasher);
        let key = hasher.finish();
        if scheduler.key == Some(key) && scheduler.report.is_some() {
            return false;
        }

        let required = |blueprint: i64, activity: i64| {
            job_skills.map_or_else(Vec::new, |skills| skills.required(blueprint, activity))
        };
        let schedule = solve(industry, &problem, &required);
        let unlisted_skills = schedule
            .jobs
            .iter()
            .map(|job| (job.blueprint_type_id, job.activity_id))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|&(blueprint, activity)| {
                job_skills.is_none_or(|skills| !skills.lists(blueprint, activity))
            })
            .count();
        let destination = self.basket.hub.destination;
        let ask = |type_id: i64, units: i64| -> Option<f64> {
            let book = self
                .basket
                .snapshot
                .as_ref()?
                .book(destination, type_id, clock)
                .ok()?;
            let fill = station_fill(&book.orders, destination.station, type_id, units, false);
            (fill.complete && fill.total_cost.is_finite()).then_some(fill.total_cost)
        };
        let extra_isk = schedule
            .alternatives
            .iter()
            .map(|alternative| swap_cost(&ask, &alternative.added, &alternative.removed))
            .collect();
        tracing::debug!(
            "[INDUSTRY] order schedule solved lines={} pilots={} blueprints={} live_jobs={} jobs={} blocked={} alternatives={} finish_known={} doubts={} stock={:?} demo={}",
            orders.len(),
            problem.pilots.len(),
            problem.blueprints.len(),
            problem.live.len(),
            schedule.jobs.len(),
            schedule.blocked.len(),
            schedule.alternatives.len(),
            schedule.finish.is_some(),
            doubts.len(),
            stock,
            self.demo
        );
        let skill_names = schedule
            .blocked
            .iter()
            .filter_map(|stage| match stage.reason {
                crate::industry_dag::slot_scheduler::Block::SkillShort { skill, .. } => {
                    Some((skill, skill_name(skill)))
                }
                _ => None,
            })
            .collect();
        scheduler.report = Some(std::sync::Arc::new(Report {
            now,
            orders,
            implicit,
            deadline,
            schedule,
            doubts,
            pilots: rows,
            extra_isk,
            stock,
            unlisted_skills,
            skill_names,
        }));
        scheduler.key = Some(key);
        true
    }
}

#[cfg(test)]
mod tests;
