//! Forecast when a Planetary Industry colony first stalls, and what
//! one visit should fix (#694).
//!
//! ESI reports a colony as of its last in-game update and never
//! simulates forward. This module steps the colony from that state
//! through extractor and factory cycles and reports three separate
//! things: an extractor program ending, a factory running out of a
//! routed input, and a storage pin with no room for a delivery.
//!
//! Goods move only along routes ESI reported with every link, so an
//! installed schematic alone never counts as wiring and an unrouted
//! storage pin is never drawn from. When two factories draw one
//! commodity from the same source, the order the game serves them
//! in cannot be read from ESI, so every order that can change the
//! result is run and their times come back as an earliest and
//! latest bound instead of one timestamp.
//!
//! Warnings are grouped into visits. Planets, reminders and the
//! session planner all read the same visits from [`Entry::visits`].

mod sim;
#[cfg(test)]
mod tests;

use super::state::{LoadState, PlanetSelection, PlanetaryData};
use crate::corporation::parse_esi_instant;
use crate::esi::models::PlanetColonyDetail;
use crate::names::planet_schematics::PlanetSchematicsRef;
use sim::{Body, Model, Outcome, Plan};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

pub const HORIZON_DAYS: [u16; 3] = [3, 7, 14];
/// How long one visit keeps a colony running: stalls closer
/// together than this are fixed in the same visit.
pub const VISIT_INTERVAL_HOURS: [u16; 4] = [12, 24, 48, 72];
/// A forecast older than this since Vardis last read the colony
/// from ESI no longer drives a reminder: the pilot may have hauled
/// or restarted a program in game since.
pub const TRUSTED_OBSERVATION_SECS: i64 = 72 * 3600;
/// The clock moves stalls from "next" to "since"; recompute at
/// this cadence so the split stays current without per-frame work.
const RECOMPUTE_SECS: i64 = 300;
const SUSTAIN_SEARCH_CAP: i64 = 1 << 40;
/// Most distinct orders of service one forecast runs. Past this the
/// shared buffers are reported as not bounded instead of sampled.
const MAX_ORDERS: usize = 64;
/// A colony update stamped this far past the local clock is clock
/// skew; anything later is not a snapshot the forecast can use.
const FUTURE_TOLERANCE_SECS: i64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StallKind {
    ExtractorExpiry,
    InputStarvation,
    OutputOverflow,
}

/// What the pilot moves, and which way, to clear a stall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Import,
    Export,
    Restart,
}

impl Transfer {
    pub fn label(self) -> &'static str {
        match self {
            Self::Import => "Import",
            Self::Export => "Export",
            Self::Restart => "Restart program",
        }
    }
}

impl StallKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ExtractorExpiry => "Extractor expiry",
            Self::InputStarvation => "Input starvation",
            Self::OutputOverflow => "Storage overflow",
        }
    }

    pub fn transfer(self) -> Transfer {
        match self {
            Self::ExtractorExpiry => Transfer::Restart,
            Self::InputStarvation => Transfer::Import,
            Self::OutputOverflow => Transfer::Export,
        }
    }
}

/// When a stall happens. `Between` is used whenever the order of
/// service between factories changes the answer; a missing latest
/// bound means one order never stalls inside the horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Window {
    Exact(i64),
    Between { earliest: i64, latest: Option<i64> },
}

impl Window {
    pub fn earliest(self) -> i64 {
        match self {
            Self::Exact(at) | Self::Between { earliest: at, .. } => at,
        }
    }

    pub fn latest(self) -> Option<i64> {
        match self {
            Self::Exact(at) => Some(at),
            Self::Between { latest, .. } => latest,
        }
    }

    fn from_times(times: &[Option<i64>]) -> Option<Self> {
        let earliest = times.iter().flatten().copied().min()?;
        let latest = times
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()
            .and_then(|all| all.into_iter().max());
        Some(if latest == Some(earliest) {
            Self::Exact(earliest)
        } else {
            Self::Between { earliest, latest }
        })
    }
}

/// Whether a time rests on observed stock alone or also on the
/// modeled extractor yield after the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Basis {
    Observed,
    Modeled,
}

/// A storage pin and commodity a preview can add to or take from.
/// The pin id is identity only and is never rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Target {
    pub pin_id: i64,
    pub pin_type_id: i64,
    pub commodity: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub kind: StallKind,
    /// Identity only, never rendered.
    pub pin_id: i64,
    pub pin_type_id: i64,
    /// The extractor's product, the first missing input, or the
    /// commodity that no longer fits. Zero when unknown.
    pub commodity: i64,
    /// Bundled English schematic name of a starving factory.
    pub schematic: Option<String>,
    pub window: Window,
    pub basis: Basis,
    /// Complete cycles a factory still runs before it starves, as
    /// a low and high bound over the orders of service tried.
    pub cycles: Option<(u32, u32)>,
    /// A starving factory's need for `commodity`: units per cycle
    /// and the cycle length in seconds.
    pub demand: Option<(i64, i64)>,
    pub target: Option<Target>,
}

/// Warnings that differ only by pin, shown as one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub warning: Warning,
    pub count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IssueKind {
    NoInputRoute,
    NoOutputRoute,
    UnverifiedRoute,
    UnsupportedRoute,
    UnknownSchematic,
    ExtractorProgramUnknown,
    UnknownVolume,
    /// A product or input is split over several routes whose
    /// reported quantities do not add up to the per-cycle amount.
    SplitNotModeled,
    /// Too many distinct orders of service to run them all.
    SharedBufferUnbounded,
    /// The detail returned a different number of pins than the
    /// colony's summary row lists.
    IncompleteDetail,
    /// The colony's update time is ahead of the local clock.
    FutureSnapshot,
}

impl IssueKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::NoInputRoute => "No route in",
            Self::NoOutputRoute => "No route out",
            Self::UnverifiedRoute => "Route without a reported link",
            Self::UnsupportedRoute => "Route this forecast does not follow",
            Self::UnknownSchematic => "Schematic not in bundled data",
            Self::ExtractorProgramUnknown => "Extractor program incomplete",
            Self::UnknownVolume => "Commodity volume unknown",
            Self::SplitNotModeled => "Split route quantities do not add up",
            Self::SharedBufferUnbounded => "Shared buffer has too many orders to bound",
            Self::IncompleteDetail => "Colony detail incomplete",
            Self::FutureSnapshot => "Colony update time is in the future",
        }
    }
}

/// One reason a colony's routes could not be fully verified. Type
/// ids resolve to names at render time; zero means not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Issue {
    pub kind: IssueKind,
    pub pin_type_id: i64,
    pub commodity: i64,
}

impl Issue {
    fn new(kind: IssueKind, pin_type_id: i64, commodity: i64) -> Self {
        Self {
            kind,
            pin_type_id,
            commodity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteStatus {
    /// Every route verified and no shared buffer: single times.
    Verified,
    /// Verified routes, but factories share a buffer: ranges.
    Contended,
    /// Some pin or route could not be verified. Times cover the
    /// verified routes only and never drive a reminder.
    Indeterminate,
    /// The detail is not the whole colony its summary describes, or
    /// is dated in the future. Nothing built from it is trusted.
    Incomplete,
}

impl RouteStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "Routes verified",
            Self::Contended => "Shared buffer \u{00b7} times are ranges",
            Self::Indeterminate => "Routes indeterminate",
            Self::Incomplete => "Colony detail incomplete",
        }
    }

    /// Whether times under this status may date a visit.
    pub fn dated(self) -> bool {
        matches!(self, Self::Verified | Self::Contended)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assumption {
    Snapshot,
    NoPilotAction,
    ModeledYield,
    PriorityBounds,
    VerifiedRoutesOnly,
    Preview,
}

impl Assumption {
    pub fn text(self) -> &'static str {
        match self {
            Self::Snapshot => {
                "Contents are the last in-game colony update ESI reported. Later cycles are simulated."
            }
            Self::NoPilotAction => {
                "No pickup, import or program restart happens before each time shown."
            }
            Self::ModeledYield => {
                "Extractor yield after the snapshot follows the modeled decay curve, not an observation."
            }
            Self::PriorityBounds => {
                "Factories sharing one buffer are served in an order ESI does not report, so their times are a range."
            }
            Self::VerifiedRoutesOnly => {
                "Goods move only along routes ESI reported with every link. Other pins are left out."
            }
            Self::Preview => "Includes the previewed transfer at the current time.",
        }
    }
}

/// A hypothetical transfer at a storage pin: positive units are an
/// import, negative units a pickup. It is clamped to free space or
/// to what the pin holds at that time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Intervention {
    pub at: i64,
    pub pin_id: i64,
    pub commodity: i64,
    pub units: i64,
}

pub struct Inputs<'a> {
    pub detail: &'a PlanetColonyDetail,
    pub schematics: &'a PlanetSchematicsRef,
    /// The colony's `last_update`: the time its contents describe.
    pub state_at: i64,
    /// Stalls are reported from here on; an already idle factory is
    /// reported with the time it went idle.
    pub now: i64,
    pub horizon_end: i64,
    /// Pin count on the colony's summary row.
    pub expected_pins: i64,
}

impl Inputs<'_> {
    /// The time the run starts from. A snapshot dated after the
    /// local clock is run from the clock and flagged, never trusted.
    fn start(&self) -> i64 {
        self.state_at.min(self.now)
    }

    fn model(&self) -> Model<'_> {
        Model::build(
            self.detail,
            self.schematics,
            self.start(),
            self.expected_pins,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forecast {
    pub state_at: i64,
    pub watch_from: i64,
    pub horizon_end: i64,
    /// Earliest first, one per pin and kind.
    pub warnings: Vec<Warning>,
    pub issues: Vec<Issue>,
    pub route_status: RouteStatus,
    pub assumptions: Vec<Assumption>,
    /// The colony's first factory starvation or storage overflow.
    /// Extractor expiry is tracked per extractor instead.
    pub first_stall: Option<Window>,
    /// Units each requested intervention actually moved.
    pub moved: Vec<i64>,
    pub wired_factories: usize,
    pub runs: usize,
    /// Pins the detail returned against pins the summary lists.
    pub pins_returned: usize,
    pub pins_expected: i64,
}

/// One coalesced visit: the first stall that needs it and every
/// later stall close enough to fix on the same trip. Its time
/// depends only on the colony snapshot, never on the clock, so an
/// unchanged colony keeps the same visits as time passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visit {
    /// When the first stall this visit fixes happens.
    pub window: Window,
    /// What stalls first.
    pub cause: StallKind,
    /// Stalls before this time belong to this visit.
    pub cutoff: i64,
    /// Warnings this visit fixes.
    pub due: usize,
    pub overdue: bool,
}

impl Visit {
    pub fn at(&self) -> i64 {
        self.window.earliest()
    }

    pub fn covers(&self, at: i64) -> bool {
        (self.at()..self.cutoff).contains(&at)
    }
}

impl Forecast {
    pub fn groups(&self) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        for warning in &self.warnings {
            let same = |g: &&mut Group| {
                let mut twin = g.warning.clone();
                twin.pin_id = warning.pin_id;
                twin == *warning
            };
            match groups.iter_mut().find(same) {
                Some(group) => group.count += 1,
                None => groups.push(Group {
                    warning: warning.clone(),
                    count: 1,
                }),
            }
        }
        groups
    }

    /// Every visit this forecast calls for, earliest first. A new
    /// visit starts at the first warning the previous one does not
    /// reach, so each warning belongs to exactly one visit.
    pub fn visits(&self, now: i64, interval_secs: i64) -> Vec<Visit> {
        let mut visits: Vec<Visit> = Vec::new();
        for warning in &self.warnings {
            let at = warning.window.earliest();
            match visits.last_mut() {
                Some(open) if at < open.cutoff => open.due += 1,
                _ => visits.push(Visit {
                    window: warning.window,
                    cause: warning.kind,
                    cutoff: at.saturating_add(interval_secs.max(1)),
                    due: 1,
                    overdue: at <= now,
                }),
            }
        }
        visits
    }
}

/// The orders of service to run, and which factories are twins.
struct Orders {
    ranks: Vec<Vec<usize>>,
    /// Each contended factory with every factory interchangeable
    /// with it, itself included.
    twins: BTreeMap<usize, Vec<usize>>,
    contended: bool,
    bounded: bool,
}

/// Every order of the classes in one contention group, written as
/// factories: twins fill their class's places in ascending order.
fn arrangements(classes: &[Vec<usize>]) -> Vec<Vec<usize>> {
    fn walk(
        classes: &[Vec<usize>],
        used: &mut [usize],
        order: &mut Vec<usize>,
        out: &mut Vec<Vec<usize>>,
    ) {
        let mut placed = false;
        for (label, class) in classes.iter().enumerate() {
            if used[label] < class.len() {
                placed = true;
                order.push(class[used[label]]);
                used[label] += 1;
                walk(classes, used, order, out);
                used[label] -= 1;
                order.pop();
            }
        }
        if !placed {
            out.push(order.clone());
        }
    }
    let mut out = Vec::new();
    walk(
        classes,
        &mut vec![0; classes.len()],
        &mut Vec::new(),
        &mut out,
    );
    out
}

/// Distinct orders of a group whose classes have these sizes.
fn arrangement_count(classes: &[Vec<usize>]) -> usize {
    let mut count = 1_u128;
    let mut placed = 0_u128;
    for class in classes {
        for pick in 1..=class.len() as u128 {
            placed += 1;
            count = (count.saturating_mul(placed) / pick).min(u128::from(u32::MAX));
        }
    }
    usize::try_from(count).unwrap_or(usize::MAX)
}

/// Factories in different contention groups never compete, so only
/// the order inside each group matters, and swapping twins inside a
/// group only swaps their results. Every remaining order is run.
fn orders(model: &Model<'_>) -> Orders {
    let groups = model.contention_groups();
    let mut twins = BTreeMap::new();
    let mut choices = Vec::new();
    let mut total = 1_usize;
    for group in &groups {
        let mut classes: BTreeMap<_, Vec<usize>> = BTreeMap::new();
        for &factory in group {
            classes
                .entry(model.class_key(factory))
                .or_default()
                .push(factory);
        }
        let classes: Vec<Vec<usize>> = classes.into_values().collect();
        for class in &classes {
            for &factory in class {
                twins.insert(factory, class.clone());
            }
        }
        total = total.saturating_mul(arrangement_count(&classes));
        choices.push(classes);
    }
    let rest: Vec<usize> = model
        .factories()
        .into_iter()
        .filter(|factory| !twins.contains_key(factory))
        .collect();
    let bounded = total <= MAX_ORDERS;
    let mut ranks = vec![Vec::new()];
    if bounded {
        for classes in &choices {
            let options = arrangements(classes);
            ranks = ranks
                .iter()
                .flat_map(|head| {
                    options
                        .iter()
                        .map(move |tail| head.iter().chain(tail).copied().collect::<Vec<_>>())
                })
                .collect();
        }
        for rank in &mut ranks {
            rank.extend(&rest);
        }
    } else {
        ranks = vec![model.factories()];
    }
    Orders {
        ranks,
        twins,
        contended: !groups.is_empty(),
        bounded,
    }
}

fn starved_last(model: &Model<'_>, factory: usize) -> Vec<usize> {
    let upstream = model.ancestors(factory);
    model
        .factories()
        .into_iter()
        .filter(|at| *at != factory && !upstream.contains(at))
        .chain(upstream.iter().rev().copied())
        .chain(std::iter::once(factory))
        .collect()
}

type Events = BTreeMap<usize, (i64, i64)>;

/// The window and first commodity of one pin's event over every
/// run. `members` are the pin and its twins: any of them can hold
/// any twin's place in the order, so all their results apply.
fn bound(
    outcomes: &[Outcome],
    pick: fn(&Outcome) -> &Events,
    members: &[usize],
) -> Option<(Window, i64)> {
    let events: Vec<Option<(i64, i64)>> = outcomes
        .iter()
        .flat_map(|outcome| members.iter().map(|at| pick(outcome).get(at).copied()))
        .collect();
    let times: Vec<Option<i64>> = events.iter().map(|e| e.map(|(time, _)| time)).collect();
    let commodity = events.iter().flatten().min().map_or(0, |(_, c)| *c);
    Window::from_times(&times).map(|window| (window, commodity))
}

/// Forecast one colony. `interventions` are hypothetical transfers
/// for a preview; pass none for the plain forecast.
pub fn forecast(inputs: &Inputs<'_>, interventions: &[Intervention]) -> Forecast {
    let model = inputs.model();
    let watch_from = inputs.now;
    let horizon_end = inputs.horizon_end.max(watch_from);
    let orders = orders(&model);
    let mut issues = model.issues.clone();
    if !orders.bounded {
        issues.push(Issue::new(IssueKind::SharedBufferUnbounded, 0, 0));
    }
    if inputs.state_at - inputs.now > FUTURE_TOLERANCE_SECS {
        issues.push(Issue::new(IssueKind::FutureSnapshot, 0, 0));
    }
    issues.sort();
    issues.dedup();
    let ranks = &orders.ranks;
    let plan = |rank: &[usize], extraction: bool| -> Outcome {
        sim::run(
            &model,
            &Plan {
                rank,
                extraction,
                watch_from,
                horizon_end,
                interventions,
            },
        )
    };
    let outcomes: Vec<Outcome> = ranks.iter().map(|rank| plan(rank, true)).collect();
    let stock_only = model.has_extraction().then(|| plan(&ranks[0], false));
    let members = |at: usize| orders.twins.get(&at).cloned().unwrap_or_else(|| vec![at]);
    let basis = |pick: fn(&Outcome) -> &Events, members: &[usize]| match &stock_only {
        Some(observed)
            if members
                .iter()
                .any(|at| pick(observed).get(at) != pick(&outcomes[0]).get(at)) =>
        {
            Basis::Modeled
        }
        _ => Basis::Observed,
    };
    let mut warnings = Vec::new();
    for pin in &model.pins {
        if let Body::Extractor {
            product,
            program: Some(program),
        } = &pin.body
        {
            if program.expiry <= horizon_end {
                warnings.push(Warning {
                    kind: StallKind::ExtractorExpiry,
                    pin_id: pin.id,
                    pin_type_id: pin.type_id,
                    commodity: *product,
                    schematic: None,
                    window: Window::Exact(program.expiry),
                    basis: Basis::Observed,
                    cycles: None,
                    demand: None,
                    target: None,
                });
            }
        }
    }
    for at in model.factories() {
        let members = members(at);
        let Some((window, commodity)) = bound(&outcomes, |o| &o.starved, &members) else {
            continue;
        };
        let pin = &model.pins[at];
        let cycles = outcomes
            .iter()
            .flat_map(|o| members.iter().filter_map(|m| o.cycles.get(m).copied()))
            .fold(None, |range: Option<(u32, u32)>, n| {
                Some(range.map_or((n, n), |(low, high)| (low.min(n), high.max(n))))
            });
        warnings.push(Warning {
            kind: StallKind::InputStarvation,
            pin_id: pin.id,
            pin_type_id: pin.type_id,
            commodity,
            schematic: model.wired_factory(at).map(|s| s.name.clone()),
            window,
            basis: basis(|o| &o.starved, &members),
            cycles,
            demand: model.wired_factory(at).and_then(|s| {
                s.inputs
                    .iter()
                    .find(|i| i.type_id == commodity)
                    .map(|i| (i.quantity, s.cycle_time))
            }),
            target: model.store_feeding(at, commodity).map(|store| Target {
                pin_id: model.pins[store].id,
                pin_type_id: model.pins[store].type_id,
                commodity,
            }),
        });
    }
    for (at, pin) in model.pins.iter().enumerate() {
        let Some((window, commodity)) = bound(&outcomes, |o| &o.overflow, &[at]) else {
            continue;
        };
        warnings.push(Warning {
            kind: StallKind::OutputOverflow,
            pin_id: pin.id,
            pin_type_id: pin.type_id,
            commodity,
            schematic: None,
            window,
            basis: basis(|o| &o.overflow, &[at]),
            cycles: None,
            demand: None,
            target: Some(Target {
                pin_id: pin.id,
                pin_type_id: pin.type_id,
                commodity,
            }),
        });
    }
    warnings.sort_by_key(|w| {
        (
            w.window.earliest(),
            w.kind,
            w.pin_type_id,
            w.commodity,
            w.pin_id,
        )
    });
    let first_stall = Window::from_times(
        &outcomes
            .iter()
            .map(|o| {
                o.starved
                    .values()
                    .chain(o.overflow.values())
                    .map(|(time, _)| *time)
                    .min()
            })
            .collect::<Vec<_>>(),
    );
    let ranged = warnings
        .iter()
        .any(|w| matches!(w.window, Window::Between { .. }));
    let route_status = if issues.iter().any(|i| {
        matches!(
            i.kind,
            IssueKind::IncompleteDetail | IssueKind::FutureSnapshot
        )
    }) {
        RouteStatus::Incomplete
    } else if !issues.is_empty() {
        RouteStatus::Indeterminate
    } else if ranged {
        RouteStatus::Contended
    } else {
        RouteStatus::Verified
    };
    let mut assumptions = vec![Assumption::Snapshot, Assumption::NoPilotAction];
    if model.has_extraction() {
        assumptions.push(Assumption::ModeledYield);
    }
    if orders.contended {
        assumptions.push(Assumption::PriorityBounds);
    }
    if !issues.is_empty() {
        assumptions.push(Assumption::VerifiedRoutesOnly);
    }
    if !interventions.is_empty() {
        assumptions.push(Assumption::Preview);
    }
    let runs = outcomes.len() + usize::from(stock_only.is_some());
    tracing::debug!(
        "[PI] colony forecast pins={} listed_pins={} routes={} wired_factories={} orders_bounded={} runs={} warnings={} issues={} status={:?} preview={}",
        model.pins.len(),
        inputs.expected_pins,
        model.edges.len(),
        ranks[0].len(),
        orders.bounded,
        runs,
        warnings.len(),
        issues.len(),
        route_status,
        !interventions.is_empty()
    );
    Forecast {
        state_at: inputs.start(),
        watch_from,
        horizon_end,
        warnings,
        issues,
        route_status,
        assumptions,
        first_stall,
        moved: outcomes[0].moved.clone(),
        wired_factories: ranks[0].len(),
        runs,
        pins_returned: model.pins.len(),
        pins_expected: inputs.expected_pins,
    }
}

/// Fewest extra units of `commodity`, imported now into the storage
/// pin routed to this factory, that let it finish `cycles` complete
/// cycles before it first starves. The factory is served last, so
/// the answer holds for any order of service. `None` when the
/// factory is not fully wired, no storage pin feeds it, the units
/// do not fit, or the horizon ends first.
pub fn units_to_sustain(
    inputs: &Inputs<'_>,
    factory_pin_id: i64,
    commodity: i64,
    cycles: u32,
) -> Option<i64> {
    let model = inputs.model();
    let factory = model.index(factory_pin_id)?;
    model.wired_factory(factory)?;
    let store = model.pins[model.store_feeding(factory, commodity)?].id;
    let rank = starved_last(&model, factory);
    let watch_from = inputs.now;
    let reach = |units: i64| {
        let change = [Intervention {
            at: watch_from,
            pin_id: store,
            commodity,
            units,
        }];
        let outcome = sim::run(
            &model,
            &Plan {
                rank: &rank,
                extraction: true,
                watch_from,
                horizon_end: inputs.horizon_end,
                interventions: &change,
            },
        );
        (
            outcome.cycles.get(&factory).copied().unwrap_or(0) >= cycles,
            outcome.moved[0] == units,
        )
    };
    if reach(0).0 {
        return Some(0);
    }
    let mut high = 1_i64;
    loop {
        let (enough, fits) = reach(high);
        if enough {
            break;
        }
        if !fits || high >= SUSTAIN_SEARCH_CAP {
            return None;
        }
        high *= 2;
    }
    let mut low = high / 2;
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if reach(mid).0 {
            high = mid;
        } else {
            low = mid;
        }
    }
    tracing::debug!("[PI] colony refill search target_cycles={cycles} units={high}");
    Some(high)
}

/// Why a colony's visits cannot be dated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undated {
    /// Vardis last read the colony too long ago, or the read is
    /// stamped in the future.
    Stale,
    Incomplete,
    Indeterminate,
}

impl Undated {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stale => "No visit time \u{00b7} observation older than 72 h",
            Self::Incomplete => "No visit time \u{00b7} colony detail incomplete",
            Self::Indeterminate => "No visit time \u{00b7} routes indeterminate",
        }
    }
}

/// The typed summary reminders and the session planner read: one
/// colony's visits, with the time Vardis last read the colony.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisitSummary {
    pub planet_id: i64,
    pub visits: Vec<Visit>,
    pub observed_at: i64,
    /// Extractor programs ending after this are not in `visits`.
    pub horizon_end: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Preview {
    /// The warning being previewed: its kind and pin (identity only).
    pub subject: (StallKind, i64),
    pub target: Target,
    /// Positive imports, negative picks up.
    pub units: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewResult {
    pub request: Preview,
    pub moved: i64,
    pub forecast: Forecast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Key {
    selection: PlanetSelection,
    digest: u64,
    observed_at: i64,
    state_at: i64,
    expected_pins: i64,
    horizon_days: u16,
    preview: Option<Preview>,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub selection: PlanetSelection,
    pub state_at: i64,
    /// When Vardis last read this colony from ESI.
    pub observed_at: i64,
    pub computed_at: i64,
    pub forecast: Forecast,
    pub preview: Option<PreviewResult>,
    key: Key,
}

/// Whether a colony read at `observed_at` may still date a reminder.
/// A read stamped after `now` is not trusted either.
pub fn trusted_observation(observed_at: i64, now: i64) -> bool {
    (0..=TRUSTED_OBSERVATION_SECS).contains(&now.saturating_sub(observed_at))
}

impl Entry {
    pub fn trusted(&self, now: i64) -> bool {
        trusted_observation(self.observed_at, now)
    }

    /// The one list of visits Planets, reminders and the session
    /// planner all use, or why this colony's visits have no date.
    pub fn visits(&self, now: i64, interval_hours: u16) -> Result<Vec<Visit>, Undated> {
        if !self.trusted(now) {
            return Err(Undated::Stale);
        }
        match self.forecast.route_status {
            RouteStatus::Incomplete => Err(Undated::Incomplete),
            RouteStatus::Indeterminate => Err(Undated::Indeterminate),
            RouteStatus::Verified | RouteStatus::Contended => {
                Ok(self.forecast.visits(now, i64::from(interval_hours) * 3600))
            }
        }
    }
}

/// View choices plus the forecast of the selected colony. The
/// forecast is keyed by pilot, planet and colony contents and is
/// only handed out for a matching pilot and planet, so a switch
/// can never show another pilot's colony.
#[derive(Debug)]
pub struct ColonyForecasts {
    pub horizon_days: u16,
    pub visit_interval_hours: u16,
    pub preview: Option<Preview>,
    /// The colony detail held now and when it was first seen. A
    /// reader that finds no record starts one, so reminders and the
    /// forecast always date the same read the same way.
    seen: Cell<Option<(PlanetSelection, i64)>>,
    entry: Option<Entry>,
}

impl Default for ColonyForecasts {
    fn default() -> Self {
        Self {
            horizon_days: 14,
            visit_interval_hours: 24,
            preview: None,
            seen: Cell::new(None),
            entry: None,
        }
    }
}

fn digest(detail: &PlanetColonyDetail) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for pin in &detail.pins {
        (pin.pin_id, pin.type_id, pin.schematic_id).hash(&mut hasher);
        (&pin.install_time, &pin.expiry_time, &pin.last_cycle_start).hash(&mut hasher);
        if let Some(details) = &pin.extractor_details {
            (
                details.product_type_id,
                details.qty_per_cycle,
                details.cycle_time,
            )
                .hash(&mut hasher);
        }
        for entry in &pin.contents {
            (entry.type_id, entry.amount).hash(&mut hasher);
        }
    }
    for link in &detail.links {
        (link.source_pin_id, link.destination_pin_id).hash(&mut hasher);
    }
    for route in &detail.routes {
        (
            route.source_pin_id,
            route.destination_pin_id,
            route.content_type_id,
            route.quantity.to_bits(),
            &route.waypoints,
        )
            .hash(&mut hasher);
    }
    hasher.finish()
}

impl ColonyForecasts {
    /// Record that a colony detail just arrived from its source.
    /// A failed read forgets the sighting.
    pub fn observed(&mut self, selection: PlanetSelection, ok: bool, now: i64) {
        self.seen.set(ok.then_some((selection, now)));
    }

    /// When the colony detail held for `selection` was read. With
    /// no record yet, this sighting becomes the record.
    pub fn first_seen(&self, selection: PlanetSelection, now: i64) -> i64 {
        match self.seen.get() {
            Some((seen, at)) if seen == selection => at,
            _ => {
                self.seen.set(Some((selection, now)));
                now
            }
        }
    }

    /// The forecast for this pilot and planet, if it is current.
    pub fn current(&self, character_id: Option<i64>, planet_id: Option<i64>) -> Option<&Entry> {
        self.entry.as_ref().filter(|entry| {
            Some(entry.selection.character_id) == character_id
                && Some(entry.selection.planet_id) == planet_id
        })
    }

    /// One pilot's colony visits, only while the observation is
    /// still trusted and the forecast can date them.
    pub fn visit_summary(
        &self,
        character_id: i64,
        planet_id: i64,
        now: i64,
    ) -> Option<VisitSummary> {
        let entry = self.current(Some(character_id), Some(planet_id))?;
        Some(VisitSummary {
            planet_id,
            visits: entry.visits(now, self.visit_interval_hours).ok()?,
            observed_at: entry.observed_at,
            horizon_end: entry.forecast.horizon_end,
        })
    }

    /// Bring the forecast in line with the selected colony. Returns
    /// true when it was recomputed.
    pub fn sync(
        &mut self,
        planetary: &LoadState<PlanetaryData>,
        character_id: Option<i64>,
        planet_id: Option<i64>,
        schematics: Option<&PlanetSchematicsRef>,
        now: i64,
    ) -> bool {
        let found = planetary.as_ready().and_then(|bundle| {
            let detail = bundle.detail.as_ref()?;
            if Some(detail.selection.character_id) != character_id
                || Some(detail.selection.planet_id) != planet_id
            {
                return None;
            }
            let colony = detail.result.as_ref().ok()?;
            let summary = bundle
                .colonies
                .as_ref()
                .ok()?
                .iter()
                .find(|c| c.planet_id == detail.selection.planet_id)?;
            let state_at = parse_esi_instant(&summary.last_update)?;
            Some((
                detail.selection,
                colony,
                state_at,
                summary.num_pins,
                schematics?,
            ))
        });
        let Some((selection, colony, state_at, expected_pins, schematics)) = found else {
            if self.entry.take().is_some() {
                tracing::debug!("[PI] colony forecast cleared: no matching colony detail");
            }
            self.preview = None;
            return false;
        };
        let observed_at = self.first_seen(selection, now);
        if self
            .entry
            .as_ref()
            .is_some_and(|entry| entry.selection != selection)
        {
            self.preview = None;
        }
        let key = Key {
            selection,
            digest: digest(colony),
            observed_at,
            state_at,
            expected_pins,
            horizon_days: self.horizon_days,
            preview: self.preview,
        };
        if self.entry.as_ref().is_some_and(|entry| {
            entry.key == key && (0..RECOMPUTE_SECS).contains(&(now - entry.computed_at))
        }) {
            return false;
        }
        let inputs = Inputs {
            detail: colony,
            schematics,
            state_at,
            now,
            horizon_end: now.saturating_add(i64::from(self.horizon_days) * 86_400),
            expected_pins,
        };
        let plain = forecast(&inputs, &[]);
        let preview = self.preview.map(|request| {
            let result = forecast(
                &inputs,
                &[Intervention {
                    at: now,
                    pin_id: request.target.pin_id,
                    commodity: request.target.commodity,
                    units: request.units,
                }],
            );
            PreviewResult {
                request,
                moved: result.moved.first().copied().unwrap_or(0),
                forecast: result,
            }
        });
        self.entry = Some(Entry {
            selection,
            state_at: plain.state_at,
            observed_at,
            computed_at: now,
            forecast: plain,
            preview,
            key,
        });
        true
    }
}
