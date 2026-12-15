//! Wall-clock scheduling of a multi-line order across pilots'
//! manufacturing and reaction slots and their physical blueprint
//! copies (#693).
//!
//! Slot hours say how much work an order is. They do not say when
//! it finishes: two jobs that need the same blueprint copy cannot
//! run side by side however many slots are free, and a job cannot
//! start before the batch it consumes is done. This module places
//! every job on one pilot's slot and one physical copy, with no
//! two jobs overlapping on either, and reports when each order
//! line is ready and what held it up.
//!
//! It is a deterministic heuristic, not an optimiser: the same
//! inputs always give the same schedule, and that schedule is one
//! that can be run, not a proof that no faster one exists.
//!
//! Quantities come first, from the ordered products down: demand
//! for a product is summed over everything that consumes it, so
//! two order lines share one batch of a common intermediate. The
//! runs are spread across the usable copies to finish soonest,
//! and each job's materials are computed for its own runs and its
//! own copy's material efficiency. Times come second, from the
//! deepest product up, so every producer is placed before its
//! consumers.
//!
//! A stage that cannot be run (no copy, too few licensed runs, a
//! missing skill, no bundled job time) is reported as blocked with
//! its reason, and nothing that depends on it gets a time.
//!
//! Pure computation: no egui, no `AppState`, no network, no
//! database. It logs nothing; the caller logs once per solve.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::make_vs_buy::{adjusted_job_materials, job_seconds, EfficiencyProfile};
use crate::names::industry_ref::{IndustryRef, MANUFACTURING_ACTIVITY_ID, REACTION_ACTIVITY_ID};
use crate::production_chain::{order_recipes, Recipe};

/// The longest a single job may run. A lane with more work than
/// this is cut into consecutive jobs on the same copy.
pub const MAX_JOB_SECS: i64 = 30 * 86_400;
/// How many buy-instead alternatives one schedule compares.
pub const MAX_ALTERNATIVES: usize = 3;

const MASS_PRODUCTION: i64 = 3387;
const ADVANCED_MASS_PRODUCTION: i64 = 24625;
const MASS_REACTIONS: i64 = 45748;
const ADVANCED_MASS_REACTIONS: i64 = 45749;

/// The two job-slot pools this scheduler fills. Research,
/// copying and invention use a third pool it never touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotKind {
    Manufacturing,
    Reaction,
}

impl SlotKind {
    pub fn of(activity_id: i64) -> Option<Self> {
        match activity_id {
            MANUFACTURING_ACTIVITY_ID => Some(Self::Manufacturing),
            REACTION_ACTIVITY_ID => Some(Self::Reaction),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Manufacturing => "Manufacturing",
            Self::Reaction => "Reaction",
        }
    }
}

/// One pilot the order may use, with the trained levels that set
/// the slot caps and gate each job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pilot {
    pub id: i64,
    pub skills: BTreeMap<i64, i64>,
}

impl Pilot {
    fn level(&self, skill: i64) -> i64 {
        self.skills.get(&skill).copied().unwrap_or(0).clamp(0, 5)
    }

    /// One slot, plus one per level of the two mass skills.
    pub fn slots(&self, kind: SlotKind) -> usize {
        let (basic, advanced) = match kind {
            SlotKind::Manufacturing => (MASS_PRODUCTION, ADVANCED_MASS_PRODUCTION),
            SlotKind::Reaction => (MASS_REACTIONS, ADVANCED_MASS_REACTIONS),
        };
        (1 + self.level(basic) + self.level(advanced)) as usize
    }
}

/// One physical blueprint. `runs` is `None` for an original and
/// the licensed runs left for a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blueprint {
    pub item_id: i64,
    pub type_id: i64,
    pub owner: i64,
    pub runs: Option<i64>,
    pub me: i64,
    pub te: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    Active,
    Paused,
    Ready,
}

/// One job a pilot already has installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveJob {
    pub owner: i64,
    pub activity_id: i64,
    pub blueprint_item_id: i64,
    pub blueprint_type_id: i64,
    pub product_type_id: Option<i64>,
    pub runs: i64,
    pub end: Option<i64>,
    pub state: LiveState,
}

impl LiveJob {
    /// When the job stops holding its slot and its blueprint.
    /// `None` is a paused job, whose end nobody knows.
    fn until(&self) -> Option<i64> {
        match self.state {
            LiveState::Paused => None,
            LiveState::Ready => Some(i64::MIN),
            LiveState::Active => self.end,
        }
    }
}

/// Free stock the pilot chose to use, and when each source was
/// read. The times decide whether a finished job's output could
/// already be inside the stock figures.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stock {
    pub units: BTreeMap<i64, i64>,
    pub seen: i64,
    pub jobs_seen: BTreeMap<i64, i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Order {
    pub product: i64,
    pub quantity: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub now: i64,
    pub orders: Vec<Order>,
    /// Products to buy instead of build.
    pub buy: BTreeSet<i64>,
    pub pilots: Vec<Pilot>,
    pub blueprints: Vec<Blueprint>,
    pub live: Vec<LiveJob>,
    /// `None` schedules from nothing: no stock and no output of
    /// running jobs is counted.
    pub stock: Option<Stock>,
    /// Seconds until anything bought is at the facility.
    pub purchase_lead: i64,
    /// Facility time bonus as a fraction, applied to every job.
    pub time_bonus: f64,
}

/// Where a job's input, or an order line's product, comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supply {
    Stock,
    Running,
    Purchase,
    Job(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occupant {
    Running,
    Job(usize),
}

/// The one thing that set a job's start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    None,
    Material {
        type_id: i64,
        source: Supply,
        at: i64,
    },
    Blueprint {
        by: Occupant,
        until: i64,
    },
    Slot {
        by: Occupant,
        until: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub product: i64,
    pub blueprint_type_id: i64,
    pub blueprint_item_id: i64,
    pub original: bool,
    pub activity_id: i64,
    pub kind: SlotKind,
    pub pilot: i64,
    pub slot: usize,
    pub runs: i64,
    pub output: i64,
    pub start: i64,
    pub finish: i64,
    pub materials: Vec<(i64, i64)>,
    pub wait: Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// The product has no usable recipe in the industry data.
    NoRecipe,
    NoBlueprint,
    /// Every copy is a limited-run copy and together they hold
    /// fewer runs than the stage needs.
    RunsShort {
        have: i64,
        need: i64,
    },
    SkillShort {
        pilot: i64,
        skill: i64,
        need: i64,
        have: i64,
    },
    /// Every copy is inside a paused job.
    BlueprintHeld,
    /// Paused jobs hold every slot of the only pilot with a copy.
    SlotsHeld {
        pilot: i64,
    },
    NoJobTime,
    /// An input of this stage is itself blocked.
    Upstream {
        product: i64,
    },
    /// A quantity left the range the arithmetic can hold exactly.
    Quantity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocked {
    pub product: i64,
    pub runs: i64,
    pub reason: Block,
}

/// One order line: when its whole quantity is on hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line {
    pub product: i64,
    pub quantity: i64,
    pub ready: Option<i64>,
    pub source: Option<Supply>,
}

/// What the last job on the critical path was ultimately waiting
/// for, once every wait on another planned job is followed back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Nothing waited: the chain's own job time is the limit.
    Work,
    SlotBusy {
        pilot: i64,
        kind: SlotKind,
        until: i64,
    },
    BlueprintBusy {
        item_id: i64,
        type_id: i64,
        until: i64,
    },
    Purchase {
        type_id: i64,
        at: i64,
    },
    Arrival {
        type_id: i64,
        at: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Critical {
    /// Jobs from the last to finish back to the first on the path.
    pub jobs: Vec<usize>,
    pub control: Control,
    /// Seconds on the path in which no path job was running.
    pub idle: i64,
}

/// The same order with one built product bought instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternative {
    pub buy: i64,
    pub quantity: i64,
    pub finish: Option<i64>,
    /// Seconds earlier than the schedule it is compared with.
    /// `None` when either has no finish time.
    pub saved: Option<i64>,
    pub added: Vec<(i64, i64)>,
    pub removed: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schedule {
    pub jobs: Vec<Job>,
    pub lines: Vec<Line>,
    pub blocked: Vec<Blocked>,
    pub purchases: Vec<(i64, i64)>,
    /// When everything bought is at the facility.
    pub purchase_at: i64,
    /// When the last order line is ready. `None` while any line
    /// is blocked.
    pub finish: Option<i64>,
    pub critical: Option<Critical>,
    pub alternatives: Vec<Alternative>,
    /// Finished jobs each pilot must deliver before the slot they
    /// still hold is free. The schedule assumes that happens now.
    pub deliver_first: BTreeMap<i64, usize>,
    /// Limited-run copies left out because a running job holds
    /// them and their remaining runs are unknown until delivery.
    pub copies_in_use: usize,
    /// Stock units and running-job output the order consumes.
    pub from_stock: BTreeMap<i64, i64>,
    pub from_running: BTreeMap<i64, i64>,
    /// Finished jobs whose output may already be inside the stock
    /// figures and was therefore not counted a second time.
    pub output_withheld: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Blocked,
    NoDeadline,
    OnTime { spare: i64 },
    Late { by: i64 },
}

impl Schedule {
    pub fn verdict(&self, deadline: Option<i64>) -> Verdict {
        match (self.finish, deadline) {
            (None, _) => Verdict::Blocked,
            (Some(_), None) => Verdict::NoDeadline,
            (Some(finish), Some(deadline)) if finish <= deadline => Verdict::OnTime {
                spare: deadline - finish,
            },
            (Some(finish), Some(deadline)) => Verdict::Late {
                by: finish - deadline,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Interval {
    start: i64,
    end: i64,
    by: Occupant,
}

/// Earliest time at or after `from` with `duration` clear of every
/// interval. `None` when an interval that never ends is in the way.
fn fit(intervals: &[Interval], from: i64, duration: i64) -> Option<i64> {
    let mut at = from;
    for interval in intervals {
        if interval.end <= at {
            continue;
        }
        if interval.start >= at.checked_add(duration)? {
            break;
        }
        if interval.end == i64::MAX {
            return None;
        }
        at = interval.end;
    }
    Some(at)
}

fn insert(intervals: &mut Vec<Interval>, interval: Interval) {
    let at = intervals.partition_point(|other| other.start <= interval.start);
    intervals.insert(at, interval);
}

#[derive(Debug, Clone, Copy)]
struct Event {
    at: i64,
    left: i64,
    source: Supply,
}

/// What one withdrawal from a type's supply used.
#[derive(Debug, Clone, Copy)]
struct Taken {
    /// When the last unit taken is on hand, and where it came from.
    at: i64,
    source: Supply,
    stock: i64,
    running: i64,
}

/// Take `quantity` from a type's supply, earliest first. `None`
/// when the supply cannot cover it, with nothing taken.
fn take(pool: &mut [Event], quantity: i64) -> Option<Taken> {
    if quantity < 1
        || pool
            .iter()
            .map(|event| i128::from(event.left))
            .sum::<i128>()
            < i128::from(quantity)
    {
        return None;
    }
    pool.sort_by_key(|event| event.at);
    let mut left = quantity;
    let mut taken: Option<Taken> = None;
    for event in pool.iter_mut() {
        if left == 0 {
            break;
        }
        let used = left.min(event.left);
        if used == 0 {
            continue;
        }
        event.left -= used;
        left -= used;
        let mut next = taken.unwrap_or(Taken {
            at: event.at,
            source: event.source,
            stock: 0,
            running: 0,
        });
        next.at = event.at;
        next.source = event.source;
        match event.source {
            Supply::Stock => next.stock += used,
            Supply::Running => next.running += used,
            Supply::Purchase | Supply::Job(_) => {}
        }
        taken = Some(next);
    }
    taken
}

fn note(used: &mut BTreeMap<i64, i64>, type_id: i64, units: i64) {
    if units > 0 {
        let sum = used.entry(type_id).or_insert(0);
        *sum = sum.saturating_add(units);
    }
}

/// Output of running jobs that is not yet in the stock figures.
///
/// A job that ends after the stock was read cannot be in it. A job
/// that ended before the stock was read is counted only when the
/// job list was read at or after the stock and still showed it
/// undelivered; otherwise it may have been delivered into that
/// stock already, so it is withheld instead of counted twice.
fn running_output(
    industry: &IndustryRef,
    live: &[LiveJob],
    stock: &Stock,
    now: i64,
) -> (Vec<(i64, i64, i64)>, usize) {
    let mut out = Vec::new();
    let mut withheld = 0;
    for job in live {
        let (Some(product), Some(end)) = (job.product_type_id, job.end) else {
            continue;
        };
        if SlotKind::of(job.activity_id).is_none() || job.state == LiveState::Paused {
            continue;
        }
        let Some(units) = industry
            .product_row_for(job.blueprint_type_id, product)
            .and_then(|row| row.quantity.checked_mul(job.runs))
            .filter(|&units| units > 0)
        else {
            continue;
        };
        let jobs_seen = stock.jobs_seen.get(&job.owner).copied().unwrap_or(i64::MIN);
        if end > stock.seen || jobs_seen >= stock.seen {
            out.push((product, units, end.max(now)));
        } else {
            withheld += 1;
        }
    }
    (out, withheld)
}

struct Lane {
    copy: usize,
    release: i64,
    per_run: f64,
    cap: i64,
    runs: i64,
}

impl Lane {
    fn capacity(&self, until: i64) -> i64 {
        if until <= self.release {
            return 0;
        }
        let whole = ((until - self.release) as f64 / self.per_run).floor();
        if whole >= self.cap as f64 {
            self.cap
        } else {
            whole as i64
        }
    }

    fn finish(&self) -> f64 {
        self.release as f64 + self.runs as f64 * self.per_run
    }
}

/// Spread `runs` over the lanes so the last lane finishes as
/// early as the lanes' own release times allow. Returns `false`
/// when the lanes together cannot hold the runs.
fn spread(lanes: &mut [Lane], runs: i64) -> bool {
    let total: i128 = lanes.iter().map(|lane| i128::from(lane.cap)).sum();
    if total < i128::from(runs) || lanes.is_empty() {
        return false;
    }
    let capacity = |lanes: &[Lane], until: i64| -> i128 {
        lanes
            .iter()
            .map(|lane| i128::from(lane.capacity(until)))
            .sum()
    };
    let mut low = lanes.iter().map(|lane| lane.release).min().unwrap_or(0);
    let mut high = low.saturating_add(1);
    while capacity(lanes, high) < i128::from(runs) {
        if high == i64::MAX {
            return false;
        }
        let step = (high - low).max(1);
        low = high;
        high = high.saturating_add(step.saturating_mul(2));
    }
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if capacity(lanes, middle) >= i128::from(runs) {
            high = middle;
        } else {
            low = middle;
        }
    }
    let mut placed: i64 = 0;
    for lane in lanes.iter_mut() {
        lane.runs = lane.capacity(high);
        placed = placed.saturating_add(lane.runs);
    }
    while placed > runs {
        let Some(last) = lanes
            .iter_mut()
            .filter(|lane| lane.runs > 0)
            .max_by(|a, b| a.finish().total_cmp(&b.finish()).then(a.copy.cmp(&b.copy)))
        else {
            return false;
        };
        last.runs -= 1;
        placed -= 1;
    }
    placed == runs
}

struct Planned {
    product: i64,
    copy: usize,
    runs: i64,
    output: i64,
    duration: i64,
    materials: Vec<(i64, i64)>,
}

struct Resources {
    /// Busy intervals per (pilot, kind), one list per slot.
    slots: BTreeMap<(i64, SlotKind), Vec<Vec<Interval>>>,
    /// Busy intervals per physical blueprint.
    copies: BTreeMap<i64, Vec<Interval>>,
    /// Copies a paused job holds for an unknown time.
    held: BTreeSet<i64>,
    /// Limited-run copies inside a running job.
    in_use: BTreeSet<i64>,
    deliver_first: BTreeMap<i64, usize>,
}

fn resources(problem: &Problem) -> Resources {
    let now = problem.now;
    let mut out = Resources {
        slots: BTreeMap::new(),
        copies: BTreeMap::new(),
        held: BTreeSet::new(),
        in_use: BTreeSet::new(),
        deliver_first: BTreeMap::new(),
    };
    let limited: BTreeSet<i64> = problem
        .blueprints
        .iter()
        .filter(|copy| copy.runs.is_some())
        .map(|copy| copy.item_id)
        .collect();
    for job in &problem.live {
        let until = job.until();
        if job.blueprint_item_id > 0 {
            match until {
                None => {
                    out.held.insert(job.blueprint_item_id);
                }
                Some(end) if end > now => {
                    if limited.contains(&job.blueprint_item_id) {
                        out.in_use.insert(job.blueprint_item_id);
                    }
                    insert(
                        out.copies.entry(job.blueprint_item_id).or_default(),
                        Interval {
                            start: now,
                            end,
                            by: Occupant::Running,
                        },
                    );
                }
                Some(_) => {}
            }
        }
    }
    for pilot in &problem.pilots {
        for kind in [SlotKind::Manufacturing, SlotKind::Reaction] {
            let cap = pilot.slots(kind);
            // A paused job holds its slot for an unknown time, so
            // it sorts last and never frees.
            let mut ends: Vec<i64> = Vec::new();
            for job in &problem.live {
                if job.owner != pilot.id || SlotKind::of(job.activity_id) != Some(kind) {
                    continue;
                }
                match job.until() {
                    None => ends.push(i64::MAX),
                    Some(end) if end > now => ends.push(end),
                    Some(_) => *out.deliver_first.entry(pilot.id).or_insert(0) += 1,
                }
            }
            ends.sort_unstable();
            // More running jobs than slots can only come from skill
            // data older than the jobs. The slots then free as the
            // last `cap` jobs end.
            let skip = ends.len().saturating_sub(cap);
            let mut slots = vec![Vec::new(); cap];
            for (slot, &end) in slots.iter_mut().zip(&ends[skip..]) {
                slot.push(Interval {
                    start: now,
                    end,
                    by: Occupant::Running,
                });
            }
            out.slots.insert((pilot.id, kind), slots);
        }
    }
    out
}

/// Split one stage's runs into jobs on the usable copies.
#[allow(clippy::too_many_arguments)]
fn stage(
    industry: &IndustryRef,
    problem: &Problem,
    resources: &Resources,
    required: &dyn Fn(i64, i64) -> Vec<(i64, i64)>,
    recipe: &Recipe,
    runs: i64,
    copies_in_use: &mut usize,
) -> Result<Vec<Planned>, Block> {
    let kind = SlotKind::of(recipe.production_activity_id).ok_or(Block::NoRecipe)?;
    let base = industry
        .activity_time_secs(recipe.blueprint_type_id, recipe.production_activity_id)
        .filter(|&secs| secs > 0)
        .ok_or(Block::NoJobTime)?;
    let needs = required(recipe.blueprint_type_id, recipe.production_activity_id);
    let mut owned: Vec<usize> = (0..problem.blueprints.len())
        .filter(|&at| problem.blueprints[at].type_id == recipe.blueprint_type_id)
        .collect();
    if owned.is_empty() {
        return Err(Block::NoBlueprint);
    }
    // Originals first, then the copies with the most runs left;
    // better time efficiency, then better material efficiency,
    // break ties. The item id makes the order total.
    owned.sort_by_key(|&at| {
        let copy = &problem.blueprints[at];
        (
            copy.owner,
            copy.runs.is_some(),
            std::cmp::Reverse(copy.runs.unwrap_or(i64::MAX)),
            std::cmp::Reverse(copy.te),
            std::cmp::Reverse(copy.me),
            copy.item_id,
        )
    });
    let mut refusal: Option<Block> = None;
    let mut usable: Vec<(usize, i64)> = Vec::new();
    let mut all_held = true;
    for &at in &owned {
        let copy = &problem.blueprints[at];
        if resources.in_use.contains(&copy.item_id) {
            *copies_in_use += 1;
            all_held = false;
            continue;
        }
        if resources.held.contains(&copy.item_id) {
            continue;
        }
        all_held = false;
        let Some(pilot) = problem.pilots.iter().find(|pilot| pilot.id == copy.owner) else {
            continue;
        };
        if let Some(&(skill, need)) = needs
            .iter()
            .find(|&&(skill, need)| pilot.level(skill) < need)
        {
            refusal.get_or_insert(Block::SkillShort {
                pilot: pilot.id,
                skill,
                need,
                have: pilot.level(skill),
            });
            continue;
        }
        let free = resources
            .slots
            .get(&(pilot.id, kind))
            .into_iter()
            .flatten()
            .filter_map(|slot| fit(slot, problem.now, 1))
            .min();
        let Some(free) = free else {
            refusal.get_or_insert(Block::SlotsHeld { pilot: pilot.id });
            continue;
        };
        let lock = resources
            .copies
            .get(&copy.item_id)
            .and_then(|busy| fit(busy, problem.now, 1))
            .unwrap_or(problem.now);
        usable.push((at, free.max(lock)));
    }
    if usable.is_empty() {
        return Err(match refusal {
            Some(reason) => reason,
            None if all_held => Block::BlueprintHeld,
            None => Block::NoBlueprint,
        });
    }
    // One lane per slot the owner has, so a pilot with one slot
    // gets one job instead of several queued behind each other.
    // Further copies join only while the lanes cannot hold the runs.
    let mut lanes: Vec<Lane> = Vec::new();
    let mut spare: Vec<(usize, i64)> = Vec::new();
    let mut per_owner: BTreeMap<i64, usize> = BTreeMap::new();
    let lane = |at: usize, release: i64| -> Option<Lane> {
        let copy = &problem.blueprints[at];
        let per_run = job_seconds(base as f64, 1, profile(copy, problem.time_bonus))?;
        Some(Lane {
            copy: at,
            release,
            per_run,
            cap: copy.runs.map_or(i64::MAX, |left| left.max(0)),
            runs: 0,
        })
    };
    for &(at, release) in &usable {
        let owner = problem.blueprints[at].owner;
        let cap = problem
            .pilots
            .iter()
            .find(|pilot| pilot.id == owner)
            .map_or(0, |pilot| pilot.slots(kind));
        let used = per_owner.entry(owner).or_insert(0);
        if *used < cap {
            *used += 1;
            lanes.push(lane(at, release).ok_or(Block::NoJobTime)?);
        } else {
            spare.push((at, release));
        }
    }
    let held = |lanes: &[Lane]| -> i128 { lanes.iter().map(|lane| i128::from(lane.cap)).sum() };
    for (at, release) in spare {
        if held(&lanes) >= i128::from(runs) {
            break;
        }
        lanes.push(lane(at, release).ok_or(Block::NoJobTime)?);
    }
    if held(&lanes) < i128::from(runs) {
        return Err(Block::RunsShort {
            have: held(&lanes).min(i128::from(i64::MAX)) as i64,
            need: runs,
        });
    }
    if !spread(&mut lanes, runs) {
        return Err(Block::Quantity);
    }
    let mut jobs = Vec::new();
    for lane in lanes.iter().filter(|lane| lane.runs > 0) {
        let copy = &problem.blueprints[lane.copy];
        let longest = ((MAX_JOB_SECS as f64 / lane.per_run).floor() as i64).max(1);
        let mut left = lane.runs;
        while left > 0 {
            let chunk = left.min(longest);
            left -= chunk;
            let efficiency = profile(copy, problem.time_bonus);
            let seconds = job_seconds(base as f64, chunk, efficiency).ok_or(Block::Quantity)?;
            if seconds >= i64::MAX as f64 / 4.0 {
                return Err(Block::Quantity);
            }
            jobs.push(Planned {
                product: recipe.product_type_id,
                copy: lane.copy,
                runs: chunk,
                output: chunk.checked_mul(recipe.batch).ok_or(Block::Quantity)?,
                duration: (seconds.ceil() as i64).max(1),
                materials: adjusted_job_materials(
                    recipe.production_activity_id,
                    &recipe.materials,
                    chunk,
                    efficiency,
                )
                .ok_or(Block::Quantity)?,
            });
        }
    }
    Ok(jobs)
}

fn profile(copy: &Blueprint, time_bonus: f64) -> EfficiencyProfile {
    EfficiencyProfile {
        me_percent: copy.me.clamp(0, 10),
        te_percent: copy.te.clamp(0, 20),
        rig_material_bonus: 0.0,
        rig_time_bonus: if time_bonus.is_finite() && (0.0..1.0).contains(&time_bonus) {
            time_bonus
        } else {
            0.0
        },
    }
}

fn plan(
    industry: &IndustryRef,
    problem: &Problem,
    required: &dyn Fn(i64, i64) -> Vec<(i64, i64)>,
) -> Schedule {
    let now = problem.now;
    let lead = problem.purchase_lead.max(0);
    let mut out = Schedule {
        purchase_at: now.saturating_add(lead),
        ..Default::default()
    };
    let block_all = |out: &mut Schedule, reason: Block| {
        for order in &problem.orders {
            out.blocked.push(Blocked {
                product: order.product,
                runs: 0,
                reason,
            });
            out.lines.push(Line {
                product: order.product,
                quantity: order.quantity,
                ready: None,
                source: None,
            });
        }
    };
    if problem.orders.is_empty() {
        return out;
    }
    if problem
        .orders
        .iter()
        .any(|order| order.product <= 0 || order.quantity < 1)
    {
        block_all(&mut out, Block::Quantity);
        return out;
    }
    let products: Vec<i64> = problem.orders.iter().map(|order| order.product).collect();
    let buy: HashSet<i64> = problem.buy.iter().copied().collect();
    let Some(recipes) = order_recipes(industry, &products, &buy) else {
        block_all(&mut out, Block::NoRecipe);
        return out;
    };
    let mut resources = resources(problem);
    out.deliver_first = resources.deliver_first.clone();

    // Supply already on hand or on its way.
    let mut pools: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
    let mut on_hand: BTreeMap<i64, i64> = BTreeMap::new();
    if let Some(stock) = &problem.stock {
        for (&type_id, &units) in &stock.units {
            if units > 0 {
                pools.entry(type_id).or_default().push(Event {
                    at: now,
                    left: units,
                    source: Supply::Stock,
                });
                *on_hand.entry(type_id).or_insert(0) += units;
            }
        }
        let (arrivals, withheld) = running_output(industry, &problem.live, stock, now);
        out.output_withheld = withheld;
        for (type_id, units, at) in arrivals {
            pools.entry(type_id).or_default().push(Event {
                at,
                left: units,
                source: Supply::Running,
            });
            let held = on_hand.entry(type_id).or_insert(0);
            *held = held.saturating_add(units);
        }
    }

    // Quantities, from the ordered products down.
    let mut demand: BTreeMap<i64, i64> = BTreeMap::new();
    for order in &problem.orders {
        let wanted = demand.entry(order.product).or_insert(0);
        *wanted = wanted.saturating_add(order.quantity);
    }
    let mut planned: Vec<Planned> = Vec::new();
    let mut blocked: BTreeMap<i64, Blocked> = BTreeMap::new();
    // A product that is an input of its own chain is built once,
    // for the demand above it. What the chain feeds back into
    // itself is bought, as the production chain's cycle leaf is.
    let mut sized: BTreeSet<i64> = BTreeSet::new();
    let mut fed_back: BTreeMap<i64, i64> = BTreeMap::new();
    for recipe in &recipes {
        sized.insert(recipe.product_type_id);
        let wanted = demand.get(&recipe.product_type_id).copied().unwrap_or(0);
        let covered = wanted.min(on_hand.get(&recipe.product_type_id).copied().unwrap_or(0));
        if covered > 0 {
            *on_hand.entry(recipe.product_type_id).or_insert(0) -= covered;
        }
        let build = wanted - covered;
        if build < 1 {
            continue;
        }
        let runs = (build - 1) / recipe.batch + 1;
        let jobs = stage(
            industry,
            problem,
            &resources,
            required,
            recipe,
            runs,
            &mut out.copies_in_use,
        );
        let materials: Vec<(i64, i64)> = match jobs {
            Ok(jobs) => {
                let mut total: BTreeMap<i64, i64> = BTreeMap::new();
                for job in &jobs {
                    for &(type_id, units) in &job.materials {
                        let sum = total.entry(type_id).or_insert(0);
                        *sum = sum.saturating_add(units);
                    }
                }
                planned.extend(jobs);
                total.into_iter().collect()
            }
            Err(reason) => {
                blocked.insert(
                    recipe.product_type_id,
                    Blocked {
                        product: recipe.product_type_id,
                        runs,
                        reason,
                    },
                );
                // Keep walking with unresearched quantities so every
                // blocked stage below this one is reported too.
                adjusted_job_materials(
                    recipe.production_activity_id,
                    &recipe.materials,
                    runs,
                    EfficiencyProfile::default(),
                )
                .unwrap_or_default()
            }
        };
        for (type_id, units) in materials {
            let wanted = if sized.contains(&type_id) {
                fed_back.entry(type_id).or_insert(0)
            } else {
                demand.entry(type_id).or_insert(0)
            };
            *wanted = wanted.saturating_add(units);
        }
    }
    let built: BTreeSet<i64> = recipes.iter().map(|r| r.product_type_id).collect();
    let bought = demand
        .iter()
        .filter(|(type_id, _)| !built.contains(type_id))
        .chain(fed_back.iter());
    for (&type_id, &wanted) in bought {
        let held = on_hand.get(&type_id).copied().unwrap_or(0);
        let short = wanted - wanted.min(held);
        if short > 0 {
            out.purchases.push((type_id, short));
            pools.entry(type_id).or_default().push(Event {
                at: out.purchase_at,
                left: short,
                source: Supply::Purchase,
            });
        }
    }

    // A stage with a blocked input gets no time either.
    for recipe in recipes.iter().rev() {
        if blocked.contains_key(&recipe.product_type_id) {
            continue;
        }
        let builds = planned
            .iter()
            .any(|job| job.product == recipe.product_type_id);
        let upstream = recipe
            .materials
            .iter()
            .map(|&(type_id, _)| type_id)
            .find(|type_id| blocked.contains_key(type_id));
        if let (true, Some(product)) = (builds, upstream) {
            let runs = planned
                .iter()
                .filter(|job| job.product == recipe.product_type_id)
                .map(|job| job.runs)
                .sum();
            blocked.insert(
                recipe.product_type_id,
                Blocked {
                    product: recipe.product_type_id,
                    runs,
                    reason: Block::Upstream { product },
                },
            );
        }
    }

    // Times, from the deepest product up.
    let mut order: Vec<usize> = (0..planned.len()).collect();
    let level: BTreeMap<i64, usize> = recipes
        .iter()
        .map(|recipe| (recipe.product_type_id, recipe.level))
        .collect();
    order.sort_by_key(|&at| {
        (
            std::cmp::Reverse(level.get(&planned[at].product).copied().unwrap_or(0)),
            planned[at].product,
            at,
        )
    });
    for at in order {
        let job = &planned[at];
        if blocked.contains_key(&job.product) {
            continue;
        }
        let copy = &problem.blueprints[job.copy];
        let Some(recipe) = recipes.iter().find(|r| r.product_type_id == job.product) else {
            continue;
        };
        let Some(kind) = SlotKind::of(recipe.production_activity_id) else {
            continue;
        };
        let mut ready = now;
        let mut wait = Wait::None;
        let mut short = false;
        for &(type_id, units) in &job.materials {
            let Some(taken) = pools.get_mut(&type_id).and_then(|pool| take(pool, units)) else {
                short = true;
                break;
            };
            note(&mut out.from_stock, type_id, taken.stock);
            note(&mut out.from_running, type_id, taken.running);
            if taken.at > ready {
                ready = taken.at;
                wait = Wait::Material {
                    type_id,
                    source: taken.source,
                    at: taken.at,
                };
            }
        }
        if short {
            blocked.insert(
                job.product,
                Blocked {
                    product: job.product,
                    runs: job.runs,
                    reason: Block::Quantity,
                },
            );
            continue;
        }
        let Some(slots) = resources.slots.get_mut(&(copy.owner, kind)) else {
            continue;
        };
        let busy = resources.copies.entry(copy.item_id).or_default();
        // The earliest moment the copy and one of the owner's
        // slots are both clear for the whole job.
        let mut at_time = ready;
        let placed = loop {
            let Some(copy_free) = fit(busy, at_time, job.duration) else {
                break None;
            };
            let Some((slot_free, slot)) = slots
                .iter()
                .enumerate()
                .filter_map(|(slot, taken)| Some((fit(taken, copy_free, job.duration)?, slot)))
                .min()
            else {
                break None;
            };
            if slot_free == copy_free {
                break Some((slot_free, slot));
            }
            at_time = slot_free;
        };
        let Some((start, slot)) = placed else {
            blocked.insert(
                job.product,
                Blocked {
                    product: job.product,
                    runs: job.runs,
                    reason: Block::SlotsHeld { pilot: copy.owner },
                },
            );
            continue;
        };
        if start > ready {
            let ends_at = |taken: &[Interval]| {
                taken
                    .iter()
                    .find(|interval| interval.end == start)
                    .map(|interval| interval.by)
            };
            wait = match (ends_at(busy), ends_at(&slots[slot])) {
                (Some(by), _) => Wait::Blueprint { by, until: start },
                (None, Some(by)) => Wait::Slot { by, until: start },
                (None, None) => wait,
            };
        }
        let finish = start.saturating_add(job.duration);
        let index = out.jobs.len();
        let interval = Interval {
            start,
            end: finish,
            by: Occupant::Job(index),
        };
        insert(busy, interval);
        insert(&mut slots[slot], interval);
        pools.entry(job.product).or_default().push(Event {
            at: finish,
            left: job.output,
            source: Supply::Job(index),
        });
        out.jobs.push(Job {
            product: job.product,
            blueprint_type_id: copy.type_id,
            blueprint_item_id: copy.item_id,
            original: copy.runs.is_none(),
            activity_id: recipe.production_activity_id,
            kind,
            pilot: copy.owner,
            slot,
            runs: job.runs,
            output: job.output,
            start,
            finish,
            materials: job.materials.clone(),
            wait,
        });
    }

    // Order lines take their product last, after every job that
    // also consumes it.
    for order in &problem.orders {
        let taken = if blocked.contains_key(&order.product) {
            None
        } else {
            pools
                .get_mut(&order.product)
                .and_then(|pool| take(pool, order.quantity))
        };
        if let Some(taken) = taken {
            note(&mut out.from_stock, order.product, taken.stock);
            note(&mut out.from_running, order.product, taken.running);
        }
        out.lines.push(Line {
            product: order.product,
            quantity: order.quantity,
            ready: taken.map(|taken| taken.at.max(now)),
            source: taken.map(|taken| taken.source),
        });
    }
    out.blocked = blocked.into_values().collect();
    out.blocked.sort_by_key(|stage| {
        (
            level.get(&stage.product).copied().unwrap_or(0),
            stage.product,
        )
    });
    if out.lines.iter().all(|line| line.ready.is_some()) && out.blocked.is_empty() {
        out.finish = out.lines.iter().filter_map(|line| line.ready).max();
    }
    out.critical = critical(problem, &out);
    out
}

/// Follow the waits back from the order line that is ready last.
fn critical(problem: &Problem, schedule: &Schedule) -> Option<Critical> {
    let finish = schedule.finish?;
    let line = schedule
        .lines
        .iter()
        .find(|line| line.ready == Some(finish))?;
    let mut jobs = Vec::new();
    let mut next = match line.source? {
        Supply::Job(at) => Some(at),
        Supply::Stock => None,
        Supply::Running => {
            return Some(Critical {
                jobs,
                control: Control::Arrival {
                    type_id: line.product,
                    at: finish,
                },
                idle: finish - problem.now,
            })
        }
        Supply::Purchase => {
            return Some(Critical {
                jobs,
                control: Control::Purchase {
                    type_id: line.product,
                    at: finish,
                },
                idle: finish - problem.now,
            })
        }
    };
    let mut control = Control::Work;
    while let Some(at) = next.take() {
        if jobs.contains(&at) || jobs.len() > schedule.jobs.len() {
            break;
        }
        jobs.push(at);
        let job = &schedule.jobs[at];
        match job.wait {
            Wait::None => {}
            Wait::Material {
                type_id,
                source,
                at: on_hand,
            } => match source {
                Supply::Job(producer) => next = Some(producer),
                Supply::Purchase => {
                    control = Control::Purchase {
                        type_id,
                        at: on_hand,
                    }
                }
                Supply::Running => {
                    control = Control::Arrival {
                        type_id,
                        at: on_hand,
                    }
                }
                Supply::Stock => {}
            },
            Wait::Blueprint { by, until } => match by {
                Occupant::Job(earlier) => next = Some(earlier),
                Occupant::Running => {
                    control = Control::BlueprintBusy {
                        item_id: job.blueprint_item_id,
                        type_id: job.blueprint_type_id,
                        until,
                    }
                }
            },
            Wait::Slot { by, until } => match by {
                Occupant::Job(earlier) => next = Some(earlier),
                Occupant::Running => {
                    control = Control::SlotBusy {
                        pilot: job.pilot,
                        kind: job.kind,
                        until,
                    }
                }
            },
        }
    }
    let worked: i64 = jobs
        .iter()
        .map(|&at| schedule.jobs[at].finish - schedule.jobs[at].start)
        .sum();
    Some(Critical {
        jobs,
        control,
        idle: (finish - problem.now - worked).max(0),
    })
}

fn difference(new: &[(i64, i64)], old: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let old: BTreeMap<i64, i64> = old.iter().copied().collect();
    new.iter()
        .filter_map(|&(type_id, units)| {
            let extra = units - old.get(&type_id).copied().unwrap_or(0);
            (extra > 0).then_some((type_id, extra))
        })
        .collect()
}

/// Schedule the order. `required` gives the skills one blueprint
/// type needs for one activity as `(skill, level)` pairs.
///
/// When the order has a finish time, the built products on its
/// critical path are each tried as a purchase instead; when it is
/// blocked, the blocked products are. Each alternative is the
/// whole order rescheduled, never an estimate.
pub fn solve(
    industry: &IndustryRef,
    problem: &Problem,
    required: &dyn Fn(i64, i64) -> Vec<(i64, i64)>,
) -> Schedule {
    let mut schedule = plan(industry, problem, required);
    let ordered: BTreeSet<i64> = problem.orders.iter().map(|order| order.product).collect();
    let mut candidates: Vec<i64> = Vec::new();
    match &schedule.critical {
        Some(path) => {
            for &at in &path.jobs {
                candidates.push(schedule.jobs[at].product);
            }
        }
        None => {
            for stage in &schedule.blocked {
                if !matches!(stage.reason, Block::Upstream { .. }) {
                    candidates.push(stage.product);
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    candidates.retain(|product| !ordered.contains(product) && seen.insert(*product));
    for product in candidates.into_iter().take(MAX_ALTERNATIVES) {
        let mut what_if = problem.clone();
        what_if.buy.insert(product);
        let other = plan(industry, &what_if, required);
        let quantity = other
            .purchases
            .iter()
            .find(|&&(type_id, _)| type_id == product)
            .map_or(0, |&(_, units)| units);
        schedule.alternatives.push(Alternative {
            buy: product,
            quantity,
            finish: other.finish,
            saved: schedule
                .finish
                .zip(other.finish)
                .map(|(wait, buy)| wait - buy),
            added: difference(&other.purchases, &schedule.purchases),
            removed: difference(&schedule.purchases, &other.purchases),
        });
    }
    schedule
}

#[cfg(test)]
mod tests;
