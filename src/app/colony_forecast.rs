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
//! in cannot be read from ESI, so their times come back as an
//! earliest and latest bound instead of one timestamp.

mod sim;
#[cfg(test)]
mod tests;

use super::state::{LoadState, PlanetSelection, PlanetaryData};
use crate::corporation::parse_esi_instant;
use crate::esi::models::PlanetColonyDetail;
use crate::names::planet_schematics::PlanetSchematicsRef;
use sim::{Body, Model, Outcome, Plan};
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};

pub const HORIZON_DAYS: [u16; 3] = [3, 7, 14];
pub const NEXT_LOGIN_HOURS: [u16; 4] = [12, 24, 48, 72];
/// A forecast older than this since Vardis last read the colony
/// from ESI no longer drives a reminder: the pilot may have hauled
/// or restarted a program in game since.
pub const TRUSTED_OBSERVATION_SECS: i64 = 72 * 3600;
/// The clock moves stalls from "next" to "since"; recompute at
/// this cadence so the split stays current without per-frame work.
const RECOMPUTE_SECS: i64 = 300;
const SUSTAIN_SEARCH_CAP: i64 = 1 << 40;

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
}

impl RouteStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "Routes verified",
            Self::Contended => "Shared buffer \u{00b7} times are ranges",
            Self::Indeterminate => "Routes indeterminate",
        }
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
}

impl Inputs<'_> {
    fn watch_from(&self) -> i64 {
        self.now.max(self.state_at)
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
}

/// One coalesced visit: everything that stalls before the pilot's
/// next planned login, with the time the first of them needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visit {
    pub window: Window,
    pub due: usize,
    pub later: usize,
    pub overdue: bool,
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

    /// The single visit that covers every warning due before
    /// `next_login`, or `None` when nothing stalls before then.
    pub fn visit(&self, now: i64, next_login: i64) -> Option<Visit> {
        let due: Vec<&Warning> = self
            .warnings
            .iter()
            .filter(|w| w.window.earliest() < next_login)
            .collect();
        let first = due.iter().min_by_key(|w| w.window.earliest())?;
        // The colony's first stall is exact even when the factory
        // that stalls first is not: some factory goes hungry then.
        let window = match self.first_stall {
            Some(stall)
                if first.kind != StallKind::ExtractorExpiry
                    && stall.earliest() <= first.window.earliest() =>
            {
                stall
            }
            _ => first.window,
        };
        Some(Visit {
            window,
            due: due.len(),
            later: self.warnings.len() - due.len(),
            overdue: window.earliest() <= now,
        })
    }
}

fn ranks(model: &Model<'_>) -> Vec<Vec<usize>> {
    let base = model.factories();
    let mut ranks = vec![base.clone()];
    for factory in model.contended() {
        let upstream = model.ancestors(factory);
        let rest: Vec<usize> = base
            .iter()
            .copied()
            .filter(|at| *at != factory && !upstream.contains(at))
            .collect();
        ranks.push(
            std::iter::once(factory)
                .chain(upstream.iter().copied())
                .chain(rest.iter().copied())
                .collect(),
        );
        ranks.push(
            rest.iter()
                .copied()
                .chain(upstream.iter().rev().copied())
                .chain(std::iter::once(factory))
                .collect(),
        );
    }
    ranks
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

/// Forecast one colony. `interventions` are hypothetical transfers
/// for a preview; pass none for the plain forecast.
pub fn forecast(inputs: &Inputs<'_>, interventions: &[Intervention]) -> Forecast {
    let model = Model::build(inputs.detail, inputs.schematics, inputs.state_at);
    let watch_from = inputs.watch_from();
    let ranks = ranks(&model);
    let plan = |rank: &[usize], extraction: bool| -> Outcome {
        sim::run(
            &model,
            &Plan {
                rank,
                extraction,
                watch_from,
                horizon_end: inputs.horizon_end,
                interventions,
            },
        )
    };
    let outcomes: Vec<Outcome> = ranks.iter().map(|rank| plan(rank, true)).collect();
    let stock_only = model.has_extraction().then(|| plan(&ranks[0], false));
    let basis = |pick: fn(&Outcome) -> &std::collections::BTreeMap<usize, (i64, i64)>,
                 at: usize| {
        match &stock_only {
            Some(observed) if pick(observed).get(&at) != pick(&outcomes[0]).get(&at) => {
                Basis::Modeled
            }
            _ => Basis::Observed,
        }
    };
    let mut warnings = Vec::new();
    for pin in &model.pins {
        if let Body::Extractor {
            product,
            program: Some(program),
        } = &pin.body
        {
            if program.expiry <= inputs.horizon_end {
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
    let pins_of = |pick: fn(&Outcome) -> &std::collections::BTreeMap<usize, (i64, i64)>| {
        outcomes
            .iter()
            .flat_map(|o| pick(o).keys().copied())
            .collect::<BTreeSet<usize>>()
    };
    let event = |pick: fn(&Outcome) -> &std::collections::BTreeMap<usize, (i64, i64)>,
                 at: usize| {
        let times: Vec<Option<i64>> = outcomes
            .iter()
            .map(|o| pick(o).get(&at).map(|(time, _)| *time))
            .collect();
        let commodity = outcomes
            .iter()
            .filter_map(|o| pick(o).get(&at).copied())
            .min()
            .map_or(0, |(_, commodity)| commodity);
        Window::from_times(&times).map(|window| (window, commodity))
    };
    for at in pins_of(|o| &o.starved) {
        let Some((window, commodity)) = event(|o| &o.starved, at) else {
            continue;
        };
        let pin = &model.pins[at];
        let cycles = outcomes
            .iter()
            .filter_map(|o| o.cycles.get(&at).copied())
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
            basis: basis(|o| &o.starved, at),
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
    for at in pins_of(|o| &o.overflow) {
        let Some((window, commodity)) = event(|o| &o.overflow, at) else {
            continue;
        };
        let pin = &model.pins[at];
        warnings.push(Warning {
            kind: StallKind::OutputOverflow,
            pin_id: pin.id,
            pin_type_id: pin.type_id,
            commodity,
            schematic: None,
            window,
            basis: basis(|o| &o.overflow, at),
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
    let route_status = if !model.issues.is_empty() {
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
    if ranks.len() > 1 {
        assumptions.push(Assumption::PriorityBounds);
    }
    if !model.issues.is_empty() {
        assumptions.push(Assumption::VerifiedRoutesOnly);
    }
    if !interventions.is_empty() {
        assumptions.push(Assumption::Preview);
    }
    tracing::debug!(
        "[PI] colony forecast pins={} routes={} wired_factories={} runs={} warnings={} issues={} status={:?} preview={}",
        model.pins.len(),
        model.edges.len(),
        ranks[0].len(),
        outcomes.len() + usize::from(stock_only.is_some()),
        warnings.len(),
        model.issues.len(),
        route_status,
        !interventions.is_empty()
    );
    Forecast {
        state_at: inputs.state_at,
        watch_from,
        horizon_end: inputs.horizon_end,
        warnings,
        issues: model.issues.clone(),
        route_status,
        assumptions,
        first_stall,
        moved: outcomes[0].moved.clone(),
        wired_factories: ranks[0].len(),
        runs: outcomes.len() + usize::from(stock_only.is_some()),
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
    let model = Model::build(inputs.detail, inputs.schematics, inputs.state_at);
    let factory = model.index(factory_pin_id)?;
    model.wired_factory(factory)?;
    let store = model.pins[model.store_feeding(factory, commodity)?].id;
    let rank = starved_last(&model, factory);
    let watch_from = inputs.watch_from();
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

/// The typed summary reminders and the session planner read: one
/// colony's next visit, with the time Vardis last read the colony.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisitSummary {
    pub planet_id: i64,
    pub window: Window,
    pub observed_at: i64,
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

impl Entry {
    pub fn trusted(&self, now: i64) -> bool {
        (0..=TRUSTED_OBSERVATION_SECS).contains(&now.saturating_sub(self.observed_at))
    }
}

/// View choices plus the forecast of the selected colony. The
/// forecast is keyed by pilot, planet and colony contents and is
/// only handed out for a matching pilot and planet, so a switch
/// can never show another pilot's colony.
#[derive(Debug)]
pub struct ColonyForecasts {
    pub horizon_days: u16,
    pub next_login_hours: u16,
    pub preview: Option<Preview>,
    seen: Option<(PlanetSelection, i64)>,
    entry: Option<Entry>,
}

impl Default for ColonyForecasts {
    fn default() -> Self {
        Self {
            horizon_days: 14,
            next_login_hours: 24,
            preview: None,
            seen: None,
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
        self.seen = ok.then_some((selection, now));
    }

    /// The forecast for this pilot and planet, if it is current.
    pub fn current(&self, character_id: Option<i64>, planet_id: Option<i64>) -> Option<&Entry> {
        self.entry.as_ref().filter(|entry| {
            Some(entry.selection.character_id) == character_id
                && Some(entry.selection.planet_id) == planet_id
        })
    }

    /// The next visit for one pilot's colony, only while the
    /// observation is still trusted and every route was verified.
    pub fn visit_summary(
        &self,
        character_id: i64,
        planet_id: i64,
        now: i64,
    ) -> Option<VisitSummary> {
        let entry = self.current(Some(character_id), Some(planet_id))?;
        if !entry.trusted(now) || entry.forecast.route_status == RouteStatus::Indeterminate {
            return None;
        }
        Some(VisitSummary {
            planet_id,
            window: entry.forecast.first_stall?,
            observed_at: entry.observed_at,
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
            let state_at = bundle
                .colonies
                .as_ref()
                .ok()?
                .iter()
                .find(|c| c.planet_id == detail.selection.planet_id)
                .and_then(|c| parse_esi_instant(&c.last_update))?;
            Some((detail.selection, colony, state_at, schematics?))
        });
        let Some((selection, colony, state_at, schematics)) = found else {
            if self.entry.take().is_some() {
                tracing::debug!("[PI] colony forecast cleared: no matching colony detail");
            }
            self.preview = None;
            return false;
        };
        let observed_at = match self.seen {
            Some((seen, at)) if seen == selection => at,
            _ => {
                self.seen = Some((selection, now));
                now
            }
        };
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
        };
        let plain = forecast(&inputs, &[]);
        let preview = self.preview.map(|request| {
            let result = forecast(
                &inputs,
                &[Intervention {
                    at: inputs.watch_from(),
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
            state_at,
            observed_at,
            computed_at: now,
            forecast: plain,
            preview,
            key,
        });
        true
    }
}
