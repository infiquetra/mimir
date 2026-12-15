//! Order schedule state for the Industry view (#693).
//!
//! Gathers what each linked pilot can contribute to an order
//! (trained slot skills, installed jobs, physical blueprints and,
//! when the pilot opts in, free stock), hands it to the pure
//! scheduler in `industry_dag::slot_scheduler`, and keeps the
//! result with an honest account of how current that evidence is.
//!
//! A pilot's blueprints are only known once that pilot's Industry
//! view has loaded in this run of the app. They are kept in memory,
//! never written to disk, and a pilot whose industry has not been
//! read is left out of the schedule and named, not assumed to be
//! idle. A pilot's job list is only trusted while the coverage
//! record for it is current and is the read the saved rows came
//! from; access that was removed drops the rows.
//!
//! The schedule is rebuilt whenever the clock or anything it reads
//! has changed. Nothing is kept across a change of second, so a
//! quote that expired or a catalogue that was replaced can never
//! be answered from an older result.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};

use super::coverage::{complete, denied};
use super::state::{AppState, IndustryData, LoadState};
use crate::esi::models::{CharacterBlueprint, CharacterSkills, IndustryJob};
use crate::industry_dag::make_vs_buy::{station_fill, swap_cost};
use crate::industry_dag::slot_scheduler::{
    solve, Blueprint, LiveJob, LiveState, Order, Pilot, Problem, Schedule, SlotKind, Stock,
    Verdict, MAX_TIME_BONUS,
};
use crate::names::industry_ref::IndustryRef;
use crate::pantry::indexer::StockKey;
use crate::production_chain::{order_recipes, parse_quantity};
use crate::storage::coverage::Source;

/// How long a pilot's blueprint list is taken as current after it
/// was read. ESI serves blueprints from a cache of the same length.
/// Job lists follow their coverage record instead.
pub const INDUSTRY_FRESH_SECS: i64 = 3_600;
/// How long an asset read may back the free-stock option.
pub const STOCK_FRESH_SECS: i64 = 86_400;
/// Choices for how long anything bought takes to reach the facility.
pub const LEAD_HOURS: [i64; 4] = [0, 6, 24, 72];
pub const MAX_LINES: usize = 12;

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
    /// The pilot's blueprint list was read over an hour ago.
    StaleBlueprints {
        pilot: i64,
    },
    /// The pilot's job list is not current, or the saved rows are
    /// not the read its coverage record vouches for.
    StaleJobs {
        pilot: i64,
    },
    StaleSkills {
        pilot: i64,
    },
    /// The pilot asked to count blueprints or job output that are
    /// somewhere else as if they were at the facility.
    AssumedTransfer {
        items: usize,
    },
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
    /// The second the schedule starts from.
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

/// The largest facility time bonus the game gives, as a percent.
pub const MAX_BONUS_PERCENT: f64 = MAX_TIME_BONUS * 100.0;

/// Parse a facility time bonus percent: 0 to 65.28. Blank text is
/// not zero: it is no answer, and nothing is scheduled without one.
pub fn parse_bonus(text: &str) -> Option<f64> {
    let percent: f64 = text.trim().parse().ok()?;
    (percent.is_finite() && (0.0..=MAX_BONUS_PERCENT + 1e-9).contains(&percent))
        .then_some((percent / 100.0).min(MAX_TIME_BONUS))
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
    /// Blank until the pilot states the facility's bonus.
    pub time_bonus_percent: String,
    pub use_stock: bool,
    /// What-if: count blueprints and job output that are somewhere
    /// else as if they were already at the facility.
    pub assume_transfer: bool,
    /// Products the pilot chose to buy instead of build.
    pub buy: BTreeSet<i64>,
    pub left_out: BTreeSet<i64>,
    seen: BTreeMap<i64, Seen>,
    skills: BTreeMap<i64, BTreeMap<i64, i64>>,
    /// The job read last asked for from the saved coverage store,
    /// per pilot, so a read that cannot be loaded is tried once.
    asked: BTreeMap<i64, i64>,
    /// The second and the outside inputs last looked at, so a
    /// frame that changed nothing gathers nothing.
    glance: Option<(i64, u64)>,
    /// The outcome last logged, so a schedule that is rebuilt each
    /// second logs only when its answer changes.
    logged: Option<u64>,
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
            time_bonus_percent: String::new(),
            use_stock: false,
            assume_transfer: false,
            buy: BTreeSet::new(),
            left_out: BTreeSet::new(),
            seen: BTreeMap::new(),
            skills: BTreeMap::new(),
            asked: BTreeMap::new(),
            glance: None,
            logged: None,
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
            (job.facility_id, job.location_id, job.output_location_id).hash(&mut hasher);
        }
        for blueprint in blueprints.iter().flat_map(|data| &data.blueprints) {
            (
                blueprint.item_id,
                blueprint.type_id,
                blueprint.runs,
                blueprint.material_efficiency,
                blueprint.time_efficiency,
                blueprint.location_id,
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

    /// Whether to load a known pilot's job rows from the saved
    /// coverage store: the coverage record holds a read (`at`) that
    /// is not the one the saved rows came from. Each read is asked
    /// for once, so a payload that cannot be loaded is not retried
    /// every frame; the pilot then stays unverified.
    pub fn wants_jobs(&mut self, pilot: i64, at: i64) -> bool {
        let stale = self
            .seen
            .get(&pilot)
            .is_some_and(|seen| seen.jobs.is_none() || seen.jobs_at != at);
        stale && self.asked.insert(pilot, at) != Some(at)
    }

    /// Replace a known pilot's job rows with the read made at `at`.
    pub fn note_jobs(&mut self, pilot: i64, jobs: Vec<IndustryJob>, at: i64) -> bool {
        let Some(seen) = self.seen.get_mut(&pilot) else {
            return false;
        };
        seen.jobs = Some(jobs);
        seen.jobs_at = at;
        self.glance = None;
        true
    }

    pub fn forget(&mut self, pilot: i64) {
        self.seen.remove(&pilot);
        self.skills.remove(&pilot);
        self.left_out.remove(&pilot);
        self.asked.remove(&pilot);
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

/// `station` is the facility the order is built in. A job delivers
/// there when it runs there: its output lands in the facility it
/// ran in, in a hangar or a container.
fn live_jobs(owner: i64, jobs: &[IndustryJob], station: i64) -> Vec<LiveJob> {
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
                output_here: station > 0
                    && [job.facility_id, job.location_id, job.output_location_id]
                        .contains(&station),
            })
        })
        .collect()
}

/// Whether something at `location` is in `station`: directly, or
/// inside containers the owner's asset read places there. Without
/// that read a container cannot be placed, and the answer is no.
fn in_station(location: i64, station: i64, owner: i64, boxes: &HashMap<(i64, i64), i64>) -> bool {
    let mut at = location;
    // A container in a ship in a hangar is three steps.
    for _ in 0..4 {
        if station > 0 && at == station {
            return true;
        }
        match boxes.get(&(owner, at)) {
            Some(&outer) => at = outer,
            None => return false,
        }
    }
    false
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
        // Each pilot's own read times: one pilot's finished job is
        // judged against that pilot's stock, never another's.
        let mut seen = BTreeMap::new();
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
            seen.insert(owner, at);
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

    /// Bring the other pilots' saved job rows up to the read their
    /// coverage record vouches for. Those lists are refreshed in the
    /// background and kept in the coverage store, so the rows held
    /// here fall behind the record without this. `load` reads one
    /// pilot's saved rows; it is called at most once per new read,
    /// and never in the demo or while the panel is closed. Returns
    /// how many pilots' rows were replaced.
    pub fn refresh_scheduled_jobs(
        &mut self,
        load: &dyn Fn(i64) -> Option<Vec<IndustryJob>>,
    ) -> usize {
        if self.demo || !self.slot_scheduler.open {
            return 0;
        }
        let mut replaced = 0;
        let others: Vec<i64> = self
            .characters
            .iter()
            .map(|character| character.character_id)
            .filter(|&id| self.active_character_id != Some(id))
            .collect();
        for id in others {
            let Some(at) = self
                .coverage
                .records
                .get(&(id, Source::Jobs))
                .filter(|record| complete(record.status))
                .and_then(|record| record.observed_at)
            else {
                continue;
            };
            if !self.slot_scheduler.wants_jobs(id, at) {
                continue;
            }
            match load(id) {
                Some(rows) => {
                    tracing::debug!(
                        "[INDUSTRY] order schedule took a saved job list rows={}",
                        rows.len()
                    );
                    replaced += usize::from(self.slot_scheduler.note_jobs(id, rows, at));
                }
                None => {
                    tracing::debug!("[INDUSTRY] order schedule could not load a saved job list");
                }
            }
        }
        replaced
    }

    /// Recompute the order schedule when anything it reads has
    /// changed. Returns whether it did.
    pub fn sync_slot_scheduler(
        &mut self,
        industry: Option<&IndustryRef>,
        skill_name: &dyn Fn(i64) -> String,
        clock: i64,
    ) -> bool {
        let mut scheduler = std::mem::take(&mut self.slot_scheduler);
        let changed = self.schedule(&mut scheduler, industry, skill_name, clock);
        self.slot_scheduler = scheduler;
        changed
    }

    fn schedule(
        &self,
        scheduler: &mut SlotScheduler,
        industry: Option<&IndustryRef>,
        skill_name: &dyn Fn(i64) -> String,
        clock: i64,
    ) -> bool {
        let roster: BTreeSet<i64> = self.characters.iter().map(|c| c.character_id).collect();
        scheduler.seen.retain(|pilot, _| roster.contains(pilot));
        scheduler.skills.retain(|pilot, _| roster.contains(pilot));
        scheduler.left_out.retain(|pilot| roster.contains(pilot));
        scheduler.asked.retain(|pilot, _| roster.contains(pilot));
        let (Some(industry), true) = (industry, scheduler.open) else {
            let had = scheduler.report.take().is_some();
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
            // A replaced catalogue is a different catalogue even
            // when the release name did not change.
            industry.fingerprint(),
            &self.sde_release,
        )
            .hash(&mut outside);
        for character in &self.characters {
            for source in [Source::Jobs, Source::Skills] {
                let id = character.character_id;
                let record = self.coverage.records.get(&(id, source));
                (
                    id,
                    record.map(|r| (r.status, r.observed_at, r.expires_at, r.retry_at)),
                    self.coverage.pending(id, source),
                )
                    .hash(&mut outside);
            }
        }
        if let Some(snapshot) = &self.basket.snapshot {
            (
                std::sync::Arc::as_ptr(snapshot) as usize,
                snapshot.destination.region,
                snapshot.destination.station,
            )
                .hash(&mut outside);
            for (kind, book) in &snapshot.books {
                (
                    kind,
                    book.observed_at,
                    book.expires_at,
                    book.pages,
                    book.orders.len(),
                )
                    .hash(&mut outside);
            }
        }
        (
            self.basket.hub.destination.region,
            self.basket.hub.destination.station,
            self.pantry
                .as_ready()
                .map(|pantry| (&pantry.revisions, &pantry.observed, pantry.fingerprint)),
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
        if scheduler.glance == Some(glance) && scheduler.report.is_some() {
            return false;
        }
        scheduler.glance = Some(glance);
        // The exact second. Rounding it down would start jobs in
        // the past and could turn a missed deadline into a met one.
        let now = clock;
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
            return scheduler.report.take().is_some();
        }

        let station = self.basket.hub.destination.station;
        let mut problem = Problem {
            now,
            orders: orders.clone(),
            buy: scheduler.buy.clone(),
            pilots: Vec::new(),
            blueprints: Vec::new(),
            live: Vec::new(),
            stock: None,
            purchase_lead: scheduler.lead_hours.max(0) * 3_600,
            time_bonus: parse_bonus(&scheduler.time_bonus_percent),
            assume_transfer: scheduler.assume_transfer,
        };
        let mut rows = Vec::new();
        let mut doubts = Vec::new();
        if self.offline {
            doubts.push(Doubt::Offline);
        }
        // One physical blueprint belongs to the pilot whose list is
        // the later read, whether or not that pilot is scheduled:
        // an item that changed hands is not the earlier pilot's to
        // use. The lower pilot id breaks a tie.
        let mut holder: HashMap<i64, (i64, std::cmp::Reverse<i64>)> = HashMap::new();
        for (&pilot, seen) in &scheduler.seen {
            let claim = (seen.blueprints_at, std::cmp::Reverse(pilot));
            for blueprint in seen.blueprints.iter().flatten() {
                holder
                    .entry(blueprint.item_id)
                    .and_modify(|held| *held = (*held).max(claim))
                    .or_insert(claim);
            }
        }
        let mut passed_on = 0;
        // Containers the asset read can place, built only when a
        // blueprint is not directly in the facility's hangar.
        let mut boxes: Option<HashMap<(i64, i64), i64>> = None;
        for character in &self.characters {
            let id = character.character_id;
            let included = !scheduler.left_out.contains(&id);
            let jobs_read = self.coverage_status(id, Source::Jobs);
            if !self.demo && denied(jobs_read) {
                // Access was removed: rows read under it are not
                // evidence of what the pilot is running now.
                if let Some(seen) = scheduler.seen.get_mut(&id) {
                    if seen.jobs.take().is_some() {
                        tracing::debug!(
                            "[INDUSTRY] order schedule dropped job rows after access was removed"
                        );
                    }
                }
            }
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
                let live = live_jobs(id, seen.jobs.as_deref().unwrap_or_default(), station);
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
                        if now.saturating_sub(seen.blueprints_at) > INDUSTRY_FRESH_SECS {
                            doubts.push(Doubt::StaleBlueprints { pilot: id });
                        }
                        // The saved rows count only while the record
                        // for them is current and is the very read
                        // they came from.
                        let vouched = self
                            .coverage
                            .records
                            .get(&(id, Source::Jobs))
                            .and_then(|record| record.observed_at);
                        if !complete(jobs_read)
                            || !self.source_current(id, Source::Jobs)
                            || vouched != Some(seen.jobs_at)
                        {
                            doubts.push(Doubt::StaleJobs { pilot: id });
                        }
                        if !self.source_current(id, Source::Skills) {
                            doubts.push(Doubt::StaleSkills { pilot: id });
                        }
                    }
                    for blueprint in seen.blueprints.as_deref().unwrap_or_default() {
                        let claim = (seen.blueprints_at, std::cmp::Reverse(id));
                        if holder.get(&blueprint.item_id) != Some(&claim) {
                            passed_on += 1;
                            continue;
                        }
                        let here = blueprint.location_id == station && station > 0
                            || in_station(
                                blueprint.location_id,
                                station,
                                id,
                                boxes.get_or_insert_with(|| {
                                    self.pantry
                                        .as_ready()
                                        .into_iter()
                                        .flat_map(|pantry| &pantry.items)
                                        .filter(|item| item.is_singleton)
                                        .map(|item| {
                                            ((item.character_id, item.item_id), item.location_id)
                                        })
                                        .collect()
                                }),
                            );
                        problem.blueprints.push(Blueprint {
                            item_id: blueprint.item_id,
                            type_id: blueprint.type_id,
                            owner: id,
                            runs: (blueprint.runs != -1).then_some(blueprint.runs.max(0)),
                            me: blueprint.material_efficiency,
                            te: blueprint.time_efficiency,
                            seen: seen.blueprints_at,
                            here,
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
            let recipes = order_recipes(industry, &products, &buy).unwrap_or_default();
            for recipe in recipes.built {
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
        let mut schedule = solve(industry, &problem);
        schedule.relisted += passed_on;
        if schedule.assumed_here > 0 {
            doubts.push(Doubt::AssumedTransfer {
                items: schedule.assumed_here,
            });
        }
        let destination = self.basket.hub.destination;
        // One whole line across the visible asks at the station. A
        // book that is missing, expired at this second, or too thin
        // to fill the line gives no price.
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
        let extra_isk: Vec<Option<f64>> = schedule
            .alternatives
            .iter()
            .map(|alternative| swap_cost(&ask, &alternative.bought, &alternative.waited))
            .collect();
        let mut outcome = std::collections::hash_map::DefaultHasher::new();
        (
            orders.len(),
            problem.pilots.len(),
            problem.blueprints.len(),
            problem.live.len(),
            schedule.jobs.len(),
            schedule.blocked.len(),
            schedule.alternatives.len(),
            schedule.finish.is_some(),
            schedule.verdict(deadline) == Verdict::Blocked,
            deadline.zip(schedule.finish).map(|(by, at)| at > by),
            doubts.len(),
        )
            .hash(&mut outcome);
        format!("{stock:?}").hash(&mut outcome);
        let outcome = outcome.finish();
        if scheduler.logged != Some(outcome) {
            scheduler.logged = Some(outcome);
            tracing::debug!(
                "[INDUSTRY] order schedule solved lines={} pilots={} blueprints={} live_jobs={} jobs={} blocked={} alternatives={} finish_known={} doubts={} elsewhere={} relisted={} stock={:?} demo={}",
                orders.len(),
                problem.pilots.len(),
                problem.blueprints.len(),
                problem.live.len(),
                schedule.jobs.len(),
                schedule.blocked.len(),
                schedule.alternatives.len(),
                schedule.finish.is_some(),
                doubts.len(),
                schedule.elsewhere,
                schedule.relisted,
                stock,
                self.demo
            );
        }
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
            skill_names,
        }));
        true
    }
}

#[cfg(test)]
mod tests;
