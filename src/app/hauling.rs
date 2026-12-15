//! Haul plan wiring (#695): turns a Pantry move sheet or typed courier
//! terms into a [`Job`], runs the pure solver in
//! `crate::exploration::hauling`, and writes the result out as plain text.
//!
//! Every name is resolved here, once. The view draws [`Sheet`] strings and
//! never sees an identifier. Nothing here reads or writes storage, and
//! nothing is fetched: prices come from market reads already on this
//! machine or from what the pilot types.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::state::AppState;
use crate::exploration::hauling::{
    self, Basis, Block, Cargo, Dock, Doubt, Gap, GateLegs, Goods, Hold, HoldKind, Job, Leg,
    LegEstimate, LegKind, LegRefusal, Legs, Line, Money, Note, Package, Plan, Price, Stop, Timing,
    Verdict, Volume, Winner,
};
use crate::exploration::router::{self, CarryRefusal, RouteMode, RouterEdge};
use crate::industry_dag::make_vs_buy::station_fill;
use crate::names::fitting_types::FittingTypes;
use crate::names::NameResolver;
use crate::pantry::readiness::{part_name, shortfall_block, verified_station};
use crate::starmap::jump_planner::{self, JumpShip, PlanObjective, Timers};
use crate::starmap::picking::StarPicker;
use crate::starmap::UniverseGraph;
use crate::ui::widgets::{format_count, format_isk};

/// Hulls offered as haulers, by catalogue name. A name the catalogue
/// does not carry is simply not offered.
const HAULERS: [&str; 30] = [
    "Badger",
    "Tayra",
    "Crane",
    "Bustard",
    "Nereus",
    "Iteron Mark V",
    "Viator",
    "Occator",
    "Wreathe",
    "Mammoth",
    "Prowler",
    "Mastodon",
    "Sigil",
    "Bestower",
    "Prorator",
    "Impel",
    "Deluge",
    "Torrent",
    "Squall",
    "Orca",
    "Bowhead",
    "Charon",
    "Obelisk",
    "Fenrir",
    "Providence",
    "Avalanche",
    "Rhea",
    "Anshar",
    "Ark",
    "Nomad",
];

const EXAMPLE_HULL: &str = "Badger";
const EXAMPLE_ITEM: &str = "Damage Control II";
/// The two stations the bundled demo names.
const EXAMPLE_FROM: i64 = 60_011_866;
const EXAMPLE_TO: i64 = 60_003_760;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Travel {
    #[default]
    Gates,
    JumpDrive,
}

impl Travel {
    pub const ALL: [Travel; 2] = [Travel::Gates, Travel::JumpDrive];

    pub fn label(self) -> &'static str {
        match self {
            Self::Gates => "Stargates",
            Self::JumpDrive => "Jump drive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Source {
    #[default]
    Goods,
    Courier,
}

/// Units of one item waiting at one station.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GoodsRow {
    pub kind: i64,
    pub units: i64,
    pub station: i64,
}

/// Courier contract terms as the pilot typed them.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CourierTerms {
    pub pickup: i64,
    pub volume_m3: f64,
    pub collateral: f64,
    pub reward: f64,
    /// Hours until the contract expires. Zero means none was given.
    pub hours: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub station: i64,
    pub name: String,
    /// A station anyone may dock at.
    pub open: bool,
    /// The solar system read from the name, when it gives one.
    pub system: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hull {
    pub kind: i64,
    pub name: String,
    pub cargo_m3: f64,
    pub mass_kg: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Example,
    Clear,
    /// Resolve the typed system name and add it to the avoid list.
    Avoid,
    Hull(i64),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LoadSheet {
    pub hold: String,
    pub what: String,
    pub volume: String,
    pub from: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LegSheet {
    pub what: String,
    pub route: String,
    pub jumps: String,
    pub time: String,
    pub aboard: String,
    pub fuel: String,
    pub shortcut: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TripSheet {
    pub title: String,
    /// Share of all hold room this trip uses, 0 to 1.
    pub fill: f32,
    pub loads: Vec<LoadSheet>,
    pub legs: Vec<LegSheet>,
}

/// A titled block of label and value rows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ledger {
    pub headline: String,
    /// Whether the headline is good news for the haul.
    pub good: Option<bool>,
    pub rows: Vec<(String, String)>,
    pub caveats: Vec<String>,
}

/// A plan as text. Names only: no identifier reaches the view.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub destination: String,
    pub verdict: Verdict,
    pub headline: String,
    pub blocks: Vec<String>,
    pub doubts: Vec<String>,
    /// Stops whose docking only the pilot can confirm: the place, its
    /// name, and whether they have.
    pub docking: Vec<(i64, String, bool)>,
    /// What is to be moved, and from where.
    pub cargo: Vec<(String, String)>,
    pub notes: Vec<String>,
    pub tiles: Vec<(String, String)>,
    pub trips: Vec<TripSheet>,
    pub comparison: Option<Ledger>,
    pub courier: Option<Ledger>,
    pub itinerary: String,
    pub multibuy: String,
    /// Lines left out of `multibuy` because their name never resolved.
    pub unlisted: usize,
    pub assumptions: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub plan: Plan,
    pub sheet: Sheet,
    /// Digest of everything the plan was worked out from.
    pub evidence: u64,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HaulState {
    pub open: bool,
    pub source: Source,
    pub goods: Vec<GoodsRow>,
    /// The goods are stock the pilot already owns, so they cost nothing
    /// to pick up.
    pub owned: bool,
    pub courier: CourierTerms,
    pub destination: i64,
    /// The hauler starts at the destination and flies out first.
    pub from_destination: bool,
    pub hull: Option<i64>,
    pub cargo_m3: f64,
    /// In [`HoldKind::SPECIAL`] order.
    pub special_m3: [f64; 5],
    pub mass_kg: i64,
    pub travel: Travel,
    pub mode: RouteMode,
    pub avoid: BTreeSet<i64>,
    pub avoid_entry: String,
    pub jump_secs: i64,
    pub stop_mins: i64,
    pub hour_value: f64,
    pub fuel_price: f64,
    pub local_price: f64,
    pub pickup_price: f64,
    /// Places the pilot says they can dock at.
    pub docking: BTreeSet<i64>,
    pub action: Option<Action>,
    pub notice: Option<String>,
    pub places: Vec<Place>,
    /// Digest of what `places` was listed from.
    pub places_from: u64,
    pub hulls: Vec<Hull>,
    /// Avoided systems by name, for the view.
    pub avoided: Vec<(i64, String)>,
    pub outcome: Option<Arc<Outcome>>,
}

impl Default for HaulState {
    fn default() -> Self {
        Self {
            open: false,
            source: Source::Goods,
            goods: Vec::new(),
            owned: true,
            courier: CourierTerms::default(),
            destination: 0,
            from_destination: false,
            hull: None,
            cargo_m3: 0.0,
            special_m3: [0.0; 5],
            mass_kg: 0,
            travel: Travel::Gates,
            mode: RouteMode::Safest,
            avoid: BTreeSet::new(),
            avoid_entry: String::new(),
            jump_secs: 60,
            stop_mins: 2,
            hour_value: 0.0,
            fuel_price: 0.0,
            local_price: 0.0,
            pickup_price: 0.0,
            docking: BTreeSet::new(),
            action: None,
            notice: None,
            places: Vec::new(),
            places_from: 0,
            hulls: Vec::new(),
            avoided: Vec::new(),
            outcome: None,
        }
    }
}

impl HaulState {
    /// Open on moves ticked in a Pantry station plan. Units of one item
    /// at one station are one row, whoever owns them.
    pub fn open_moves(&mut self, destination: i64, moves: impl IntoIterator<Item = GoodsRow>) {
        let mut merged: BTreeMap<(i64, i64), i64> = BTreeMap::new();
        for row in moves {
            if row.units > 0 && row.kind > 0 && row.station > 0 {
                let units = merged.entry((row.station, row.kind)).or_default();
                *units = units.saturating_add(row.units);
            }
        }
        self.goods = merged
            .into_iter()
            .map(|((station, kind), units)| GoodsRow {
                kind,
                units,
                station,
            })
            .collect();
        self.source = Source::Goods;
        self.owned = true;
        self.destination = destination;
        self.local_price = 0.0;
        self.pickup_price = 0.0;
        self.notice = None;
        self.outcome = None;
        self.open = true;
        tracing::debug!("[PANTRY] haul plan opened lines={}", self.goods.len());
    }

    fn holds(&self) -> Vec<Hold> {
        let mut holds = Vec::new();
        if let Some(capacity) = Volume::of_hold(self.cargo_m3) {
            holds.push(Hold {
                kind: HoldKind::Cargo,
                capacity,
            });
        }
        for (kind, m3) in HoldKind::SPECIAL.into_iter().zip(self.special_m3) {
            if let Some(capacity) = Volume::of_hold(m3) {
                holds.push(Hold { kind, capacity });
            }
        }
        holds
    }
}

/// What a plan is worked out against, lent for one call.
pub struct World<'a> {
    pub graph: &'a UniverseGraph,
    pub names: &'a NameResolver,
    pub types: &'a FittingTypes,
    pub picker: Option<&'a StarPicker>,
}

fn roman(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|c| "IVXLC".contains(c))
}

/// The solar system a station or structure is in, read from its name.
/// Stations are named `System Numeral …`, structures `System - Name`.
/// Anything else is unknown.
pub fn station_system(graph: &UniverseGraph, name: &str) -> Option<i64> {
    let head = name.split(" - ").next()?.trim();
    if !name.contains(" - ") || head.is_empty() {
        return None;
    }
    if let Some(system) = graph.resolve_system(head) {
        return Some(system);
    }
    let words: Vec<&str> = head.split(' ').collect();
    (1..words.len())
        .rev()
        .filter(|&cut| roman(words[cut]))
        .find_map(|cut| graph.resolve_system(&words[..cut].join(" ")))
}

fn place_name(world: &World<'_>, station: i64) -> String {
    world.names.location_name(station)
}

fn system_name(world: &World<'_>, system: i64) -> String {
    world
        .graph
        .system_name(system)
        .map_or_else(|| "Unknown system".to_string(), str::to_string)
}

fn item_name(world: &World<'_>, kind: i64) -> String {
    world
        .types
        .lookup_by_id(kind)
        .map(|row| row.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| part_name(world.names, kind))
}

fn stop(app: &AppState, world: &World<'_>, station: i64) -> Stop {
    let dock = if verified_station(world.names, station) {
        Dock::Verified
    } else if app.hauling.docking.contains(&station) {
        Dock::Asserted
    } else {
        Dock::Unverified
    };
    // Reading a system out of a name scans every system, so the place
    // list keeps the answer. It is trusted only while the name it was
    // read from is still the name on record.
    let name = world.names.cached(station);
    let system = match app
        .hauling
        .places
        .iter()
        .find(|place| place.station == station)
    {
        Some(place) if Some(place.name.as_str()) == name => place.system,
        _ => name.and_then(|name| station_system(world.graph, name)),
    };
    Stop {
        station,
        system,
        dock,
    }
}

fn line(app: &AppState, world: &World<'_>, row: &GoodsRow) -> Line {
    let known = world.types.lookup_by_id(row.kind);
    let packed = world.types.repackaged_volume(row.kind);
    // A hull whose hauling size equals its assembled size has no
    // packaged size on record.
    let assembled = known.is_some_and(|t| t.category_id == 6 && t.volume == packed);
    Line {
        kind: row.kind,
        units: row.units,
        unit: packed.and_then(Volume::of_item),
        basis: if assembled {
            Basis::Assembled
        } else {
            Basis::Packaged
        },
        goods: known.map_or(Goods::General, |t| {
            Goods::classify(t.type_id, t.category_id, t.group_id)
        }),
        pickup: stop(app, world, row.station),
    }
}

/// Where the local price came from, for the sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quote {
    Market,
    Typed,
    Uncovered { missing: usize, of: usize },
    NotAsked,
}

/// What the goods cost at the destination, from the market read already
/// on this machine. Every line must be covered by a fresh, complete book
/// with enough depth. Otherwise the pilot's own figure, or nothing.
fn local_price(app: &AppState, now: i64) -> (Price, Quote) {
    let haul = &app.hauling;
    if haul.source != Source::Goods || haul.goods.is_empty() {
        return (Price::Unknown, Quote::NotAsked);
    }
    let mut needed: BTreeMap<i64, i64> = BTreeMap::new();
    for row in &haul.goods {
        let units = needed.entry(row.kind).or_default();
        *units = units.saturating_add(row.units);
    }
    let mut total = 0.0;
    let mut missing = 0;
    for (&kind, &units) in &needed {
        let fill = app
            .basket
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.destination.station == haul.destination)
            .and_then(|snapshot| snapshot.book(snapshot.destination, kind, now).ok())
            .map(|book| station_fill(&book.orders, haul.destination, kind, units, false));
        match fill {
            Some(fill) if fill.complete && fill.total_cost.is_finite() => total += fill.total_cost,
            _ => missing += 1,
        }
    }
    if missing == 0 {
        (Price::Verified(total), Quote::Market)
    } else if haul.local_price > 0.0 && haul.local_price.is_finite() {
        (Price::Entered(haul.local_price), Quote::Typed)
    } else {
        (
            Price::Unknown,
            Quote::Uncovered {
                missing,
                of: needed.len(),
            },
        )
    }
}

fn typed(value: f64) -> Price {
    if value > 0.0 && value.is_finite() {
        Price::Entered(value)
    } else {
        Price::Unknown
    }
}

/// The job the current inputs describe.
pub fn job(app: &AppState, world: &World<'_>, now: i64) -> Job {
    let haul = &app.hauling;
    let destination = stop(app, world, haul.destination);
    let goods = haul.source == Source::Goods;
    let lines: Vec<Line> = if goods {
        haul.goods.iter().map(|row| line(app, world, row)).collect()
    } else {
        Vec::new()
    };
    let package = (!goods).then(|| Package {
        volume: Volume::of_item(haul.courier.volume_m3),
        pickup: stop(app, world, haul.courier.pickup),
        collateral: haul.courier.collateral.max(0.0),
        reward: haul.courier.reward.max(0.0),
    });
    let hours = haul.courier.hours;
    Job {
        start: haul
            .from_destination
            .then_some(destination.system)
            .flatten(),
        destination,
        lines,
        package,
        holds: haul.holds(),
        timing: Timing {
            per_stop_secs: haul.stop_mins.clamp(0, 600) * 60,
        },
        money: Money {
            pickup: if !goods || haul.owned {
                Price::Verified(0.0)
            } else {
                typed(haul.pickup_price)
            },
            local: local_price(app, now).0,
            fuel_unit: typed(haul.fuel_price),
            hour_value: if haul.hour_value.is_finite() {
                haul.hour_value.max(0.0)
            } else {
                0.0
            },
        },
        now,
        deadline: (!goods && hours > 0.0 && hours.is_finite())
            .then(|| now.saturating_add((hours * 3600.0).round() as i64)),
    }
}

/// Wormhole connections that may be considered: public reports, the
/// active pilot's notebook, and shared reports that do not conflict.
pub fn shortcuts(app: &AppState, graph: &UniverseGraph, now: i64) -> Vec<RouterEdge> {
    let mut edges = app.public_edges(now);
    edges.extend_from_slice(app.active_chain_edges());
    if let Some(shared) = app.shared_snapshot(now) {
        let known = edges.len();
        for report in &shared.reports {
            if let Ok(pair) = report.eligible(graph, &edges[..known], now) {
                edges.extend_from_slice(pair);
            }
        }
    }
    edges
}

fn jump_ship(app: &AppState) -> JumpShip {
    let map = &app.starmap;
    let preset = jump_planner::JumpPreset::ALL
        .get(map.preset_index)
        .copied()
        .unwrap_or(jump_planner::JumpPreset::ALL[0]);
    JumpShip {
        base_range_ly: preset.base_range_ly,
        base_fuel_per_ly: map.fuel_per_ly.max(0.0),
        ship_fuel_bonus: (map.fuel_bonus_percent / 100.0).clamp(0.0, 0.99),
        fatigue_factor: preset.fatigue_factor,
        jdc_level: map.jdc_level.min(5),
        jfc_level: map.jfc_level.min(5),
    }
}

/// Legs flown on a jump drive, with the Star Map planner's ship. Fatigue
/// and the activation cooldown carry from each leg into the next.
pub struct JumpLegs<'a> {
    graph: &'a UniverseGraph,
    picker: &'a StarPicker,
    ship: JumpShip,
    objective: PlanObjective,
    avoid: &'a BTreeSet<i64>,
    per_jump_secs: i64,
    /// When the last leg ended, and the timers then.
    carried: Option<(i64, Timers)>,
}

impl JumpLegs<'_> {
    fn route(&self, from: i64, to: i64) -> Result<(jump_planner::JumpRoute, Vec<i64>), LegRefusal> {
        let unknown = || LegRefusal::Refused(jump_planner::PlanError::UnknownSystem.label());
        let origin = self.graph.index_of(from).ok_or_else(unknown)?;
        let target = self.graph.index_of(to).ok_or_else(unknown)?;
        let route = jump_planner::plan_route_with_objective(
            self.graph,
            self.picker,
            origin,
            target,
            &self.ship,
            self.objective,
        )
        .map_err(|refused| LegRefusal::Refused(refused.label()))?;
        let mut path = vec![from];
        for hop in &route.legs {
            path.push(self.graph.node(hop.to).ok_or_else(unknown)?.system_id);
        }
        // The planner knows nothing of the avoid list. A midpoint on it
        // refuses the leg: the list is never quietly ignored.
        if path[1..path.len().saturating_sub(1)]
            .iter()
            .any(|system| self.avoid.contains(system))
            || self.avoid.contains(&from)
            || self.avoid.contains(&to)
        {
            return Err(LegRefusal::Refused(
                "the jump route passes a system on the avoid list".to_string(),
            ));
        }
        Ok((route, path))
    }
}

impl Legs for JumpLegs<'_> {
    fn leg(&mut self, from: i64, to: i64, depart: i64) -> Result<LegEstimate, LegRefusal> {
        if from == to {
            return Ok(LegEstimate {
                jumps: 0,
                seconds: 0,
                fuel_units: 0,
                path: vec![from],
                shortcut: false,
            });
        }
        let (route, path) = self.route(from, to)?;
        let timers = self.carried.map_or_else(Timers::default, |(at, timers)| {
            timers.after(depart.saturating_sub(at) as f64 / 60.0)
        });
        let (waited, timers) = jump_planner::chained_wait_min(&route, &self.ship, timers);
        let jumps = route.legs.len() as u32;
        let seconds = (waited * 60.0).ceil() as i64 + i64::from(jumps) * self.per_jump_secs;
        self.carried = Some((depart.saturating_add(seconds), timers));
        Ok(LegEstimate {
            jumps,
            seconds,
            fuel_units: route.total_fuel,
            path,
            shortcut: false,
        })
    }

    fn probe(&mut self, from: i64, to: i64, _at: i64) -> Result<u32, LegRefusal> {
        if from == to {
            return Ok(0);
        }
        self.route(from, to)
            .map(|(route, _)| route.legs.len() as u32)
    }
}

/// A digest of everything a plan depends on. A result is current only
/// while this still matches. Wormhole reports and market reads age, so
/// their usability at `now` is part of it.
pub fn evidence(
    app: &AppState,
    world: &World<'_>,
    job: &Job,
    shortcuts: &[RouterEdge],
    now: i64,
) -> u64 {
    let haul = &app.hauling;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // The job's own clock is hashed apart, below.
    let mut timeless = job.clone();
    timeless.now = 0;
    timeless.deadline = job.deadline.map(|at| at - now);
    format!("{timeless:?}").hash(&mut hasher);
    (haul.travel, haul.mass_kg, haul.jump_secs).hash(&mut hasher);
    format!("{:?}", haul.mode).hash(&mut hasher);
    haul.avoid.hash(&mut hasher);
    format!("{:?}", local_price(app, now).1).hash(&mut hasher);
    (world.graph.nodes().len(), world.graph.gates().len()).hash(&mut hasher);
    world.graph.release().hash(&mut hasher);
    world.names.len().hash(&mut hasher);
    app.intel.avoid_threatened.hash(&mut hasher);
    if app.intel.avoid_threatened {
        app.intel.generation.hash(&mut hasher);
    }
    match haul.travel {
        Travel::Gates => {
            for edge in shortcuts {
                (
                    edge.from_id,
                    edge.to_id,
                    edge.max_jump_mass_kg,
                    edge.expires_at,
                    edge.verified,
                    edge.is_expired(now),
                )
                    .hash(&mut hasher);
                format!("{:?}{:?}", edge.shared_limit, edge.paired_forward_code).hash(&mut hasher);
            }
        }
        Travel::JumpDrive => {
            format!("{:?}{:?}", jump_ship(app), app.starmap.objective).hash(&mut hasher);
            world.picker.is_some().hash(&mut hasher);
        }
    }
    // A plan that leans on a closing time, a deadline or fading intel
    // is tied to the minute it was worked out in.
    if job.deadline.is_some()
        || app.intel.avoid_threatened
        || (haul.travel == Travel::Gates && !shortcuts.is_empty())
    {
        now.div_euclid(60).hash(&mut hasher);
    }
    hasher.finish()
}

/// Work the current inputs out. `None` while a jump plan waits for the
/// map's range index.
pub fn compute(app: &AppState, world: &World<'_>, now: i64) -> Option<Outcome> {
    let haul = &app.hauling;
    let job = job(app, world, now);
    let shortcuts = shortcuts(app, world.graph, now);
    let evidence = evidence(app, world, &job, &shortcuts, now);
    let plan = match haul.travel {
        Travel::Gates => {
            let reference = app.exploration.as_ready().map(|d| Arc::clone(&d.reference));
            let nodes = router::system_nodes(world.graph, reference.as_deref());
            let threats = app.intel.threat_map(now);
            let mut legs = GateLegs::new(
                &nodes,
                router::stargate_edges(world.graph),
                shortcuts,
                &haul.avoid,
                haul.mode,
                haul.mass_kg.max(0),
                haul.jump_secs.clamp(1, 3_600),
                now,
                &threats,
                app.intel.avoid_threatened,
            );
            hauling::plan(&job, &mut legs)
        }
        Travel::JumpDrive => {
            let mut legs = JumpLegs {
                graph: world.graph,
                picker: world.picker?,
                ship: jump_ship(app),
                objective: app.starmap.objective,
                avoid: &haul.avoid,
                per_jump_secs: haul.jump_secs.clamp(1, 3_600),
                carried: None,
            };
            hauling::plan(&job, &mut legs)
        }
    };
    tracing::debug!(
        "[STARMAP] haul plan computed trips={} verdict={:?}",
        plan.trips.len(),
        plan.verdict
    );
    let sheet = sheet(app, world, &job, &plan);
    Some(Outcome {
        plan,
        sheet,
        evidence,
        at: now,
    })
}

/// Cubic metres with at most two decimals and no trailing zeros.
pub fn format_m3(volume: Volume) -> String {
    // Hundredths, rounded up: a load never reads smaller than it is.
    let hundredths = (volume.0 + 99).div_euclid(100);
    let whole = format_count(hundredths.div_euclid(100));
    match hundredths.rem_euclid(100) {
        0 => format!("{whole} m³"),
        part if part % 10 == 0 => format!("{whole}.{} m³", part / 10),
        part => format!("{whole}.{part:02} m³"),
    }
}

/// A duration to the minute, rounded up, so a plan never reads shorter
/// than it is.
pub fn format_span(seconds: i64) -> String {
    let minutes = (seconds.max(0) + 59) / 60;
    let (days, hours, mins) = (minutes / 1_440, (minutes % 1_440) / 60, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h {mins:02}m")
    } else if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else {
        format!("{mins}m")
    }
}

fn jumps_text(jumps: u32) -> String {
    match jumps {
        0 => "Same system".to_string(),
        1 => "1 jump".to_string(),
        many => format!("{} jumps", format_count(i64::from(many))),
    }
}

fn block_text(world: &World<'_>, block: &Block) -> String {
    match block {
        Block::NothingToMove => "Nothing to move yet.".to_string(),
        Block::NoHold => "Enter a hold size for the hauler.".to_string(),
        Block::PackageTooLarge { volume, largest } => match largest {
            Some(room) => format!(
                "The sealed package is {} and the largest hold that can take it is {}. A package cannot be split.",
                format_m3(*volume),
                format_m3(*room)
            ),
            None => format!(
                "The sealed package is {} and no cargo hold or fleet hangar is set. A package cannot ride in a specialized hold.",
                format_m3(*volume)
            ),
        },
        Block::PackageSizeUnknown => "Enter the package volume.".to_string(),
        Block::UnitTooLarge { kind, unit } => format!(
            "One {} is {} and fits no hold that accepts it.",
            item_name(world, *kind),
            format_m3(*unit)
        ),
        Block::SizeUnknown { kind } => {
            format!("No volume is on record for {}.", item_name(world, *kind))
        }
        Block::BadQuantity { kind } => {
            format!("{} has no quantity to move.", item_name(world, *kind))
        }
        Block::SystemUnknown { station } => format!(
            "The solar system of {} is not known, so no route can be planned to it.",
            place_name(world, *station)
        ),
        Block::NoRoute { from, to } => format!(
            "No route from {} to {} with these filters.",
            system_name(world, *from),
            system_name(world, *to)
        ),
        Block::LegRefused { from, to, why } => format!(
            "{} to {}: {why}.",
            system_name(world, *from),
            system_name(world, *to)
        ),
        Block::DeadlineMissed { late_secs } => format!(
            "Delivery would be {} after the deadline.",
            format_span(*late_secs)
        ),
        Block::TooManyTrips => format!(
            "More than {} trips. Check the hold size.",
            hauling::MAX_TRIPS
        ),
    }
}

fn note_text(world: &World<'_>, note: &Note) -> String {
    match note {
        Note::ShortcutLeftOut { from, to, reason } => {
            let why = match reason {
                CarryRefusal::MassUnknown => "its jump mass limit is not known",
                CarryRefusal::TooHeavy => "this hull is too heavy for it",
                CarryRefusal::LifetimeUnknown => "its closing time is not known",
                CarryRefusal::ClosesFirst => "it closes before the estimated arrival",
                CarryRefusal::Unverified => "it is not verified",
                CarryRefusal::Expired => "its report has expired",
            };
            format!(
                "A shorter path through the wormhole from {} to {} was left out: {why}.",
                system_name(world, *from),
                system_name(world, *to)
            )
        }
        Note::AssembledSize { kind } => format!(
            "{} is sized assembled: no packaged volume is on record.",
            item_name(world, *kind)
        ),
    }
}

fn leg_sheet(world: &World<'_>, leg: &Leg) -> LegSheet {
    let place = place_name(world, leg.station);
    LegSheet {
        what: match leg.kind {
            // No stated start: the hauler is taken to be at the first
            // pickup already.
            LegKind::Approach if leg.from == leg.to => format!("Start at {place}"),
            LegKind::Approach => format!("Fly empty to {place}"),
            LegKind::Collect => format!("Carry on to {place}"),
            LegKind::Deliver => format!("Deliver to {place}"),
        },
        route: if leg.from == leg.to {
            system_name(world, leg.to)
        } else {
            format!(
                "{} → {}",
                system_name(world, leg.from),
                system_name(world, leg.to)
            )
        },
        jumps: jumps_text(leg.jumps),
        time: format_span(leg.seconds),
        aboard: if leg.aboard.0 == 0 {
            "Empty".to_string()
        } else {
            format!("{} aboard", format_m3(leg.aboard))
        },
        fuel: match (leg.fuel_units, leg.fuel_cost) {
            (0, _) => "No fuel".to_string(),
            (units, Some(cost)) => format!("{} fuel · {}", format_count(units), format_isk(cost)),
            (units, None) => format!("{} fuel · no price", format_count(units)),
        },
        shortcut: leg.shortcut,
    }
}

fn trip_sheet(world: &World<'_>, trip: &hauling::Trip, of: usize, room: i64) -> TripSheet {
    TripSheet {
        fill: if room > 0 {
            (trip.volume().0 as f64 / room as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        },
        title: format!(
            "Trip {} of {of} · {}",
            trip.number,
            format_m3(trip.volume())
        ),
        loads: trip
            .loads
            .iter()
            .map(|load| LoadSheet {
                hold: load.hold.label().to_string(),
                what: match load.cargo {
                    Cargo::Package => "Sealed courier package".to_string(),
                    Cargo::Item(kind) => {
                        format!("{} × {}", format_count(load.units), item_name(world, kind))
                    }
                },
                volume: format_m3(load.volume),
                from: place_name(world, load.station),
            })
            .collect(),
        legs: trip.legs.iter().map(|leg| leg_sheet(world, leg)).collect(),
    }
}

fn comparison(app: &AppState, plan: &Plan, now: i64) -> Option<Ledger> {
    let outcome = plan.comparison?;
    let haul = &app.hauling;
    let quote = local_price(app, now).1;
    let mut ledger = Ledger::default();
    let money = |value: Option<f64>| value.map_or_else(|| "Not known".to_string(), format_isk);
    ledger.rows.push((
        "Goods at the pickup".to_string(),
        if haul.owned {
            "Already owned".to_string()
        } else {
            money(typed(haul.pickup_price).isk())
        },
    ));
    ledger
        .rows
        .push(("Fuel".to_string(), money(plan.totals.fuel_cost)));
    ledger
        .rows
        .push(("Your time".to_string(), format_isk(plan.totals.time_cost)));
    ledger
        .rows
        .push(("Haul in total".to_string(), money(outcome.haul)));
    ledger
        .rows
        .push(("Buy at the destination".to_string(), money(outcome.local)));
    let conditional = plan.verdict != Verdict::Feasible;
    match (outcome.winner, outcome.saving) {
        (Some(winner), Some(saving)) if plan.verdict != Verdict::Blocked => {
            ledger.good = Some(winner != Winner::BuyLocally);
            let lead = if conditional {
                "If docking works, "
            } else {
                ""
            };
            ledger.headline = match winner {
                Winner::Haul => format!("{lead}hauling saves {}", format_isk(saving)),
                Winner::BuyLocally => {
                    format!("{lead}buying locally saves {}", format_isk(-saving))
                }
                Winner::Even => format!("{lead}hauling and buying locally cost the same"),
            };
            if let Some(first) = ledger.headline.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
        }
        _ if plan.verdict == Verdict::Blocked => {
            ledger.headline = "No comparison for a blocked haul".to_string();
        }
        _ => {
            ledger.headline = match outcome.gap {
                Some(Gap::PickupPrice) => "No comparison · enter what the goods cost at the pickup",
                Some(Gap::FuelPrice) => "No comparison · enter a fuel price",
                _ => "No comparison · no local price",
            }
            .to_string();
        }
    }
    match quote {
        Quote::Market => ledger
            .caveats
            .push("Local price is from the market read already on this machine.".to_string()),
        Quote::Typed => ledger
            .caveats
            .push("Local price is your own figure, not a market read.".to_string()),
        Quote::Uncovered { missing, of } => ledger.caveats.push(format!(
            "No fresh market read covers {missing} of {of} items at the destination. Enter a local price to compare."
        )),
        Quote::NotAsked => {}
    }
    if !haul.owned && outcome.haul.is_some() {
        ledger
            .caveats
            .push("Pickup cost is your own figure.".to_string());
    }
    if plan.totals.fuel_units > 0 && plan.totals.fuel_cost.is_some() {
        ledger
            .caveats
            .push("Fuel price is your own figure.".to_string());
    }
    if haul.owned {
        ledger
            .caveats
            .push("Buying locally leaves the stock you own where it is.".to_string());
    }
    Some(ledger)
}

fn courier(plan: &Plan) -> Option<Ledger> {
    let terms = plan.courier?;
    let mut ledger = Ledger::default();
    ledger
        .rows
        .push(("Reward".to_string(), format_isk(terms.reward)));
    ledger.rows.push((
        "Fuel".to_string(),
        plan.totals
            .fuel_cost
            .map_or_else(|| "Not known".to_string(), format_isk),
    ));
    ledger
        .rows
        .push(("Your time".to_string(), format_isk(plan.totals.time_cost)));
    ledger.rows.push((
        "Collateral at risk".to_string(),
        format_isk(terms.collateral_at_risk),
    ));
    if let Some(margin) = terms.margin_secs {
        ledger.rows.push((
            "Deadline".to_string(),
            if margin >= 0 {
                format!("{} to spare", format_span(margin))
            } else {
                format!("{} late", format_span(-margin))
            },
        ));
    }
    match terms.net {
        _ if plan.verdict == Verdict::Blocked => {
            ledger.headline = "No result for a blocked contract".to_string();
        }
        Some(net) => {
            ledger.good = Some(net >= 0.0);
            let lead = if plan.verdict == Verdict::Feasible {
                ""
            } else {
                "If docking works: "
            };
            ledger.headline = if net >= 0.0 {
                format!("{lead}Reward clears fuel and time by {}", format_isk(net))
            } else {
                format!(
                    "{lead}Reward falls short of fuel and time by {}",
                    format_isk(-net)
                )
            };
        }
        None => ledger.headline = "No result · enter a fuel price".to_string(),
    }
    ledger.caveats.push(
        "Collateral is returned on delivery. It is at risk, not a cost, and is not subtracted."
            .to_string(),
    );
    if terms.margin_secs.is_none() {
        ledger
            .caveats
            .push("No deadline was entered, so none was checked.".to_string());
    }
    Some(ledger)
}

fn itinerary(sheet_trips: &[TripSheet], destination: &str, plan: &Plan) -> String {
    if plan.trips.is_empty() {
        return String::new();
    }
    let mut out = vec![format!(
        "Haul to {destination} · {} · {} · {}",
        match plan.trips.len() {
            1 => "1 trip".to_string(),
            many => format!("{many} trips"),
        },
        jumps_text(plan.totals.jumps),
        format_span(plan.totals.seconds)
    )];
    for trip in sheet_trips {
        out.push(trip.title.clone());
        for load in &trip.loads {
            out.push(format!(
                "  Load {} · {} · {} · at {}",
                load.what, load.volume, load.hold, load.from
            ));
        }
        for (step, leg) in trip.legs.iter().enumerate() {
            let via = if leg.shortcut { " · via wormhole" } else { "" };
            out.push(format!(
                "  {}. {} · {} · {} · {} · {}{via}",
                step + 1,
                leg.what,
                leg.route,
                leg.jumps,
                leg.time,
                leg.aboard
            ));
        }
    }
    out.join("\n")
}

fn sheet(app: &AppState, world: &World<'_>, job: &Job, plan: &Plan) -> Sheet {
    let haul = &app.hauling;
    let destination = place_name(world, haul.destination);
    let room = job
        .holds
        .iter()
        .fold(0_i64, |sum, hold| sum.saturating_add(hold.capacity.0));
    let trips: Vec<TripSheet> = plan
        .trips
        .iter()
        .map(|trip| trip_sheet(world, trip, plan.trips.len(), room))
        .collect();
    let mut docking: Vec<(i64, String, bool)> = plan
        .doubts
        .iter()
        .map(|Doubt::Docking { station }| (*station, false))
        .chain(plan.asserted.iter().map(|station| (*station, true)))
        .map(|(station, said)| (station, place_name(world, station), said))
        .collect();
    docking.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut cargo: Vec<(String, String)> = job
        .lines
        .iter()
        .map(|line| {
            (
                format!(
                    "{} × {}",
                    format_count(line.units),
                    item_name(world, line.kind)
                ),
                place_name(world, line.pickup.station),
            )
        })
        .collect();
    if let Some(package) = &job.package {
        cargo.push((
            match package.volume {
                Some(volume) => format!("Sealed courier package · {}", format_m3(volume)),
                None => "Sealed courier package".to_string(),
            },
            place_name(world, package.pickup.station),
        ));
    }
    let count = match plan.trips.len() {
        1 => "1 trip".to_string(),
        many => format!("{many} trips"),
    };
    let headline = match plan.verdict {
        Verdict::Blocked => "Blocked".to_string(),
        Verdict::Unverified => format!("Not confirmed · {count} if docking works"),
        Verdict::Feasible if plan.asserted.is_empty() => format!("Feasible · {count}"),
        Verdict::Feasible => format!("Feasible · {count} · docking confirmed by you"),
    };
    let doubts = plan
        .doubts
        .iter()
        .map(|Doubt::Docking { station }| {
            format!(
                "Docking access at {} is not verified. Vardis cannot read a structure's access list.",
                place_name(world, *station)
            )
        })
        .collect();
    let mut tiles = Vec::new();
    if !plan.trips.is_empty() {
        tiles.push(("Trips".to_string(), plan.trips.len().to_string()));
        tiles.push((
            "Jumps".to_string(),
            format_count(i64::from(plan.totals.jumps)),
        ));
        tiles.push(("Time".to_string(), format_span(plan.totals.seconds)));
        tiles.push((
            "Fuel paid".to_string(),
            plan.totals
                .fuel_cost
                .map_or_else(|| "Not known".to_string(), format_isk),
        ));
    }
    let needed: BTreeMap<i64, i64> = job.lines.iter().fold(BTreeMap::new(), |mut all, line| {
        let units = all.entry(line.kind).or_default();
        *units = units.saturating_add(line.units);
        all
    });
    // Names for the fallback list come from the catalogue first, so a
    // list is usable before the name cache has seen an item.
    let mut names = NameResolver::default();
    for &kind in needed.keys() {
        if let Some(row) = world.types.lookup_by_id(kind) {
            names.insert_with_category(kind, row.name.clone(), "inventory_type".into());
        } else if let Some(name) = world.names.cached(kind) {
            if matches!(world.names.category(kind), None | Some("inventory_type")) {
                names.insert_with_category(kind, name.to_string(), "inventory_type".into());
            }
        }
    }
    let (multibuy, unlisted) = shortfall_block(&names, &needed);
    let travel = match haul.travel {
        Travel::Gates => format!(
            "Stargates, {} route, {} seconds a jump.",
            haul.mode.label().to_lowercase(),
            haul.jump_secs.clamp(1, 3_600)
        ),
        Travel::JumpDrive => format!(
            "Jump drive with the Star Map planner's ship, {} seconds a jump plus cooldowns carried from leg to leg.",
            haul.jump_secs.clamp(1, 3_600)
        ),
    };
    let assumptions = format!(
        "{travel} {} minutes at each stop. Pickups are visited farthest first. Holds are filled largest items first, which gives a valid load sheet and not always the fewest trips. Hold sizes are what you entered: skills, rigs and expanders are not applied. Times assume leaving now. A wormhole is used only when its jump mass limit and closing time are on record and it stays open past the leg's arrival. No route is called safe.",
        haul.stop_mins.clamp(0, 600)
    );
    Sheet {
        itinerary: itinerary(&trips, &destination, plan),
        destination,
        verdict: plan.verdict,
        headline,
        blocks: plan.blocks.iter().map(|b| block_text(world, b)).collect(),
        doubts,
        docking,
        cargo,
        notes: plan.notes.iter().map(|n| note_text(world, n)).collect(),
        tiles,
        trips,
        comparison: comparison(app, plan, job.now),
        courier: courier(plan),
        multibuy,
        unlisted,
        assumptions,
    }
}

fn hulls(types: &FittingTypes) -> Vec<Hull> {
    let mut found: Vec<Hull> = HAULERS
        .iter()
        .filter_map(|name| match types.lookup(name) {
            crate::names::fitting_types::NameLookup::Found(row) => Some(Hull {
                kind: row.type_id,
                name: row.name.clone(),
                cargo_m3: row.cargo_capacity.filter(|v| v.is_finite() && *v > 0.0)?,
                mass_kg: row.mass.filter(|v| v.is_finite() && *v > 0.0)?.round() as i64,
            }),
            _ => None,
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn places(app: &AppState, world: &World<'_>) -> Vec<Place> {
    let haul = &app.hauling;
    let mut ids: BTreeSet<i64> = world.names.cached_stations().collect();
    if let Some(stock) = app.pantry.as_ready() {
        ids.extend(stock.station_stock.stations.iter().copied());
        // A structure the pilot holds assets in is a place they may
        // haul to or from. Whether they can still dock is not known.
        ids.extend(
            stock
                .items
                .iter()
                .map(|item| item.location_id)
                .filter(|&id| crate::names::resolver::is_structure_id(id)),
        );
    }
    ids.extend(haul.goods.iter().map(|row| row.station));
    ids.extend([haul.destination, haul.courier.pickup]);
    let mut found: Vec<Place> = ids
        .into_iter()
        .filter(|&id| id > 0)
        .filter_map(|station| {
            let name = world.names.cached(station)?.to_string();
            let open = verified_station(world.names, station);
            // Only a station or a structure is a place to haul to.
            let place = open
                || matches!(world.names.category(station), Some("structure"))
                || crate::names::resolver::is_structure_id(station);
            place.then(|| Place {
                station,
                system: station_system(world.graph, &name),
                name,
                open,
            })
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name).then(a.station.cmp(&b.station)));
    found
}

fn apply(app: &mut AppState, world: &World<'_>, action: Action) {
    match action {
        Action::Clear => {
            let open = app.hauling.open;
            app.hauling = HaulState {
                open,
                ..HaulState::default()
            };
            tracing::debug!("[STARMAP] haul plan cleared");
        }
        Action::Hull(kind) => {
            let Some(hull) = hulls(world.types).into_iter().find(|h| h.kind == kind) else {
                return;
            };
            let haul = &mut app.hauling;
            haul.hull = Some(hull.kind);
            haul.cargo_m3 = hull.cargo_m3;
            haul.mass_kg = hull.mass_kg;
            tracing::debug!("[STARMAP] haul plan hull chosen");
        }
        Action::Avoid => {
            let haul = &mut app.hauling;
            let entry = haul.avoid_entry.trim().to_string();
            if entry.is_empty() {
                return;
            }
            match world.graph.resolve_system(&entry) {
                Some(system) => {
                    haul.avoid.insert(system);
                    haul.avoid_entry.clear();
                    haul.notice = None;
                    tracing::debug!("[STARMAP] haul plan avoid list grew");
                }
                None => haul.notice = Some("No system by that name.".to_string()),
            }
        }
        Action::Example => {
            if !app.demo {
                return;
            }
            let item = match world.types.lookup(EXAMPLE_ITEM) {
                crate::names::fitting_types::NameLookup::Found(row) => row.type_id,
                _ => return,
            };
            let hull = hulls(world.types)
                .into_iter()
                .find(|h| h.name == EXAMPLE_HULL);
            let haul = &mut app.hauling;
            haul.open_moves(
                EXAMPLE_TO,
                [GoodsRow {
                    kind: item,
                    units: 1_200,
                    station: EXAMPLE_FROM,
                }],
            );
            if let Some(hull) = hull {
                haul.hull = Some(hull.kind);
                haul.cargo_m3 = hull.cargo_m3;
                haul.mass_kg = hull.mass_kg;
            }
            haul.hour_value = 60_000_000.0;
            tracing::debug!("[DEMO] example haul loaded");
        }
    }
}

/// Apply a pending action, keep the pick lists current, and work the
/// plan out again whenever what it rests on has changed.
pub fn refresh(app: &mut AppState, world: &World<'_>) {
    if let Some(action) = app.hauling.action.take() {
        apply(app, world, action);
    }
    if !app.hauling.open {
        return;
    }
    let now = app.now_utc().timestamp();
    if app.hauling.hulls.is_empty() {
        app.hauling.hulls = hulls(world.types);
    }
    // Listing places walks every asset row, so it is redone only when
    // what it reads has changed.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    world.names.len().hash(&mut hasher);
    for station in [app.hauling.destination, app.hauling.courier.pickup]
        .into_iter()
        .chain(app.hauling.goods.iter().map(|row| row.station))
    {
        world.names.cached(station).hash(&mut hasher);
    }
    app.pantry
        .as_ready()
        .map(|s| s.fingerprint)
        .hash(&mut hasher);
    app.hauling.goods.hash(&mut hasher);
    (app.hauling.destination, app.hauling.courier.pickup).hash(&mut hasher);
    let listed = hasher.finish() | 1;
    if app.hauling.places_from != listed {
        app.hauling.places = places(app, world);
        app.hauling.places_from = listed;
    }
    let avoided: Vec<(i64, String)> = app
        .hauling
        .avoid
        .iter()
        .map(|&system| (system, system_name(world, system)))
        .collect();
    if app.hauling.avoided != avoided {
        app.hauling.avoided = avoided;
    }
    let current = job(app, world, now);
    let edges = shortcuts(app, world.graph, now);
    let digest = evidence(app, world, &current, &edges, now);
    if app
        .hauling
        .outcome
        .as_ref()
        .is_some_and(|outcome| outcome.evidence == digest)
    {
        return;
    }
    app.hauling.outcome = compute(app, world, now).map(Arc::new);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::LoadState;
    use crate::esi::endpoints::basket::Book;
    use crate::esi::models::RegionalOrder;
    use crate::industry_dag::make_vs_buy::basket::{Destination, Snapshot};

    const JITA: i64 = 60_003_760;
    const AMARR: i64 = 60_008_494;
    const KEEP: i64 = 1_030_000_000_777;
    const PARTS: i64 = 2048;

    struct Bench {
        app: AppState,
        names: NameResolver,
        types: Arc<FittingTypes>,
        graph: Arc<UniverseGraph>,
        picker: Arc<StarPicker>,
    }

    impl Bench {
        fn new() -> Self {
            let mut names = NameResolver::default();
            for (id, name, category) in [
                (
                    JITA,
                    "Jita IV - Moon 4 - Caldari Navy Assembly Plant",
                    "station",
                ),
                (
                    AMARR,
                    "Amarr VIII (Oris) - Emperor Family Academy",
                    "station",
                ),
                (KEEP, "Perimeter - Tranquility Trading Tower", "structure"),
            ] {
                names.insert_with_category(id, name.into(), category.into());
            }
            let mut app = AppState {
                demo: true,
                ..AppState::default()
            };
            app.hauling.cargo_m3 = 70.0;
            app.hauling.mass_kg = 13_000_000;
            app.hauling.mode = RouteMode::Shortest;
            Self {
                app,
                names,
                types: FittingTypes::shared_bundled().unwrap(),
                graph: UniverseGraph::shared_bundled().unwrap(),
                picker: StarPicker::shared_bundled().unwrap(),
            }
        }

        fn world(&self) -> World<'_> {
            World {
                graph: &self.graph,
                names: &self.names,
                types: &self.types,
                picker: Some(&self.picker),
            }
        }

        fn run(&mut self) -> Arc<Outcome> {
            self.app.hauling.open = true;
            let world = World {
                graph: &self.graph,
                names: &self.names,
                types: &self.types,
                picker: Some(&self.picker),
            };
            refresh(&mut self.app, &world);
            self.app.hauling.outcome.clone().unwrap()
        }

        fn moves(&mut self, units: i64) {
            self.app.hauling.open_moves(
                JITA,
                [GoodsRow {
                    kind: PARTS,
                    units,
                    station: AMARR,
                }],
            );
        }
    }

    /// Every string the view can draw. The docking list's place keys
    /// are state, not text, and are left out.
    fn all_text(sheet: &Sheet) -> String {
        let mut drawn = sheet.clone();
        for place in &mut drawn.docking {
            place.0 = 0;
        }
        format!("{drawn:?}")
    }

    /// No identifier of a place, item or system appears in any text.
    fn assert_no_ids(sheet: &Sheet) {
        let text = all_text(sheet);
        for id in ["60003760", "60008494", "1030000000777", "30000142", "2048"] {
            assert!(!text.contains(id), "{id} leaked: {text}");
        }
    }

    #[test]
    fn haul_feasibility_station_names_give_their_system_or_nothing() {
        let bench = Bench::new();
        let graph = &bench.graph;
        let jita = graph.resolve_system("Jita").unwrap();
        for name in [
            "Jita IV - Moon 4 - Caldari Navy Assembly Plant",
            "Jita - Any Structure Name",
            "jita IV - Moon 4 - Lower Case System",
        ] {
            assert_eq!(station_system(graph, name), Some(jita), "{name}");
        }
        assert_eq!(
            station_system(graph, "Amarr VIII (Oris) - Emperor Family Academy"),
            graph.resolve_system("Amarr")
        );
        assert_eq!(
            station_system(graph, "New Caldari Prime - Moon 1 - Something"),
            None
        );
        assert_eq!(
            station_system(graph, "New Caldari I - Moon 1 - Something"),
            graph.resolve_system("New Caldari")
        );
        for name in [
            "",
            "Jita",
            "Jita IV",
            "Demo Astrahus - Voss Logistics Hub",
            "Nowhere IV - Moon 1 - Station",
            " - Jita",
            "IV - Jita",
        ] {
            assert_eq!(station_system(graph, name), None, "{name}");
        }
    }

    #[test]
    fn haul_feasibility_move_sheet_becomes_a_two_trip_plan_with_names_only() {
        let mut bench = Bench::new();
        // 24 parts of 5 m3: 120 m3 into a 70 m3 hold.
        bench.app.hauling.open_moves(
            JITA,
            [
                GoodsRow {
                    kind: PARTS,
                    units: 10,
                    station: AMARR,
                },
                // A second owner's stack at the same station merges.
                GoodsRow {
                    kind: PARTS,
                    units: 14,
                    station: AMARR,
                },
                GoodsRow {
                    kind: PARTS,
                    units: 0,
                    station: AMARR,
                },
            ],
        );
        assert_eq!(bench.app.hauling.goods.len(), 1);
        let outcome = bench.run();
        let sheet = &outcome.sheet;
        assert_eq!(outcome.plan.verdict, Verdict::Feasible);
        assert_eq!(sheet.headline, "Feasible · 2 trips");
        assert_eq!(
            sheet.destination,
            "Jita IV - Moon 4 - Caldari Navy Assembly Plant"
        );
        let titles: Vec<&str> = sheet.trips.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Trip 1 of 2 · 70 m³", "Trip 2 of 2 · 50 m³"]);
        assert_eq!(
            sheet.trips[0].loads,
            [LoadSheet {
                hold: "Cargo hold".into(),
                what: "14 × Damage Control II".into(),
                volume: "70 m³".into(),
                from: "Amarr VIII (Oris) - Emperor Family Academy".into(),
            }]
        );
        let deliver = &sheet.trips[0].legs[1];
        assert_eq!(
            deliver.what,
            "Deliver to Jita IV - Moon 4 - Caldari Navy Assembly Plant"
        );
        assert_eq!(deliver.route, "Amarr → Jita");
        assert_eq!(deliver.aboard, "70 m³ aboard");
        assert_eq!(deliver.fuel, "No fuel");
        assert!(deliver.jumps.ends_with(" jumps"));
        assert_eq!(
            sheet.trips[0].legs[0].what,
            "Start at Amarr VIII (Oris) - Emperor Family Academy"
        );
        // Trip two flies back empty first.
        assert_eq!(
            sheet.trips[1].legs[0].what,
            "Fly empty to Amarr VIII (Oris) - Emperor Family Academy"
        );
        assert_eq!(sheet.trips[1].legs[0].aboard, "Empty");
        assert_eq!(sheet.tiles[0], ("Trips".to_string(), "2".to_string()));
        assert_eq!(
            sheet.cargo,
            [(
                "24 × Damage Control II".to_string(),
                "Amarr VIII (Oris) - Emperor Family Academy".to_string()
            )]
        );
        assert_eq!(sheet.trips[0].fill, 1.0);
        assert!((sheet.trips[1].fill - 50.0 / 70.0).abs() < 1e-6);
        assert!(sheet.docking.is_empty());
        // The fallback list is the whole move, to buy instead.
        assert_eq!(sheet.multibuy, "Damage Control II x24");
        assert_eq!(sheet.unlisted, 0);
        assert!(sheet
            .itinerary
            .starts_with("Haul to Jita IV - Moon 4 - Caldari Navy Assembly Plant · 2 trips · "));
        assert!(sheet
            .itinerary
            .contains("  Load 14 × Damage Control II · 70 m³ · Cargo hold · at Amarr VIII (Oris)"));
        assert!(sheet.itinerary.contains("  2. Deliver to Jita IV"));
        assert_no_ids(sheet);
        // Owned stock: nothing to compare without a local price, and
        // the sheet says which price is missing.
        let ledger = sheet.comparison.as_ref().unwrap();
        assert_eq!(ledger.headline, "No comparison · no local price");
        assert_eq!(
            ledger.rows[0],
            ("Goods at the pickup".into(), "Already owned".into())
        );
        assert!(ledger.caveats[0].starts_with("No fresh market read covers 1 of 1 items"));
        assert!(sheet.courier.is_none());
    }

    #[test]
    fn haul_feasibility_sealed_package_too_large_is_blocked_in_plain_words() {
        let mut bench = Bench::new();
        let haul = &mut bench.app.hauling;
        haul.source = Source::Courier;
        haul.destination = JITA;
        haul.courier = CourierTerms {
            pickup: AMARR,
            volume_m3: 120.0,
            collateral: 500_000_000.0,
            reward: 12_000_000.0,
            hours: 72.0,
        };
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Blocked);
        assert_eq!(outcome.sheet.headline, "Blocked");
        assert_eq!(
            outcome.sheet.blocks,
            ["The sealed package is 120 m³ and the largest hold that can take it is 70 m³. A package cannot be split."]
        );
        assert!(outcome.sheet.trips.is_empty() && outcome.sheet.tiles.is_empty());
        assert!(outcome.sheet.itinerary.is_empty());
        // A specialized hold never rescues it.
        bench.app.hauling.special_m3[1] = 5_000.0;
        assert_eq!(bench.run().plan.verdict, Verdict::Blocked);
        // A hold that takes it whole: one trip, with the contract terms
        // set out and collateral kept apart.
        bench.app.hauling.cargo_m3 = 150.0;
        bench.app.hauling.hour_value = 30_000_000.0;
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Feasible);
        assert_eq!(
            outcome.sheet.trips[0].loads[0].what,
            "Sealed courier package"
        );
        let ledger = outcome.sheet.courier.as_ref().unwrap();
        let row = |label: &str| {
            ledger
                .rows
                .iter()
                .find(|(l, _)| l == label)
                .map(|(_, v)| v.as_str())
                .unwrap()
        };
        assert_eq!(row("Reward"), "12,000,000.00 ISK");
        assert_eq!(row("Collateral at risk"), "500,000,000.00 ISK");
        assert!(row("Deadline").ends_with("to spare"));
        assert!(ledger.caveats[0].contains("not a cost"));
        let net = outcome.plan.courier.unwrap().net.unwrap();
        assert_eq!(net, 12_000_000.0 - outcome.plan.totals.time_cost);
        assert!(outcome.sheet.comparison.is_none());
        assert_no_ids(&outcome.sheet);
        // A deadline shorter than the flight is a breach, in words.
        bench.app.hauling.courier.hours = 0.01;
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Blocked);
        assert!(outcome.sheet.blocks[0].starts_with("Delivery would be "));
        assert!(outcome.sheet.blocks[0].ends_with(" after the deadline."));
        assert_eq!(
            outcome.sheet.courier.as_ref().unwrap().headline,
            "No result for a blocked contract"
        );
    }

    #[test]
    fn haul_feasibility_upwell_destination_is_not_confirmed_until_the_pilot_says_so() {
        let mut bench = Bench::new();
        bench.moves(10);
        bench.app.hauling.destination = KEEP;
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Unverified);
        assert_eq!(
            outcome.sheet.headline,
            "Not confirmed · 1 trip if docking works"
        );
        assert_eq!(
            outcome.sheet.doubts,
            ["Docking access at Perimeter - Tranquility Trading Tower is not verified. Vardis cannot read a structure's access list."]
        );
        let name = "Perimeter - Tranquility Trading Tower".to_string();
        assert_eq!(outcome.sheet.docking, [(KEEP, name.clone(), false)]);
        // The pilot's word is recorded as theirs, and the plan changes.
        bench.app.hauling.docking.insert(KEEP);
        assert_eq!(bench.run().sheet.docking, [(KEEP, name, true)]);
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Feasible);
        assert_eq!(
            outcome.sheet.headline,
            "Feasible · 1 trip · docking confirmed by you"
        );
        assert!(outcome.sheet.doubts.is_empty());
        // A structure whose name gives no system cannot be routed to.
        bench.names.insert_with_category(
            KEEP,
            "Demo Astrahus - Voss Logistics Hub".into(),
            "structure".into(),
        );
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Blocked);
        assert_eq!(
            outcome.sheet.blocks,
            ["The solar system of Demo Astrahus - Voss Logistics Hub is not known, so no route can be planned to it."]
        );
        // A place with no name at all never shows a number.
        bench.app.hauling.destination = 1_030_000_000_999;
        let outcome = bench.run();
        assert_eq!(
            outcome.sheet.blocks,
            ["The solar system of Unknown Location is not known, so no route can be planned to it."]
        );
        assert!(!all_text(&outcome.sheet).contains("1030000000999"));
    }

    fn order(price: f64, units: i64) -> RegionalOrder {
        RegionalOrder {
            type_id: PARTS,
            location_id: JITA,
            price,
            volume_remain: units,
            volume_total: units,
            is_buy_order: false,
            ..Default::default()
        }
    }

    fn quotes(now: i64, orders: Vec<RegionalOrder>) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            destination: Destination {
                region: 10_000_002,
                station: JITA,
            },
            books: BTreeMap::from([(
                PARTS,
                Book {
                    orders,
                    observed_at: now - 60,
                    expires_at: now + 240,
                    pages: 1,
                    expected: 1,
                    issue: None,
                },
            )]),
        })
    }

    #[test]
    fn haul_feasibility_local_quote_is_used_only_while_fresh_and_deep_enough() {
        let mut bench = Bench::new();
        let now = bench.app.now_utc().timestamp();
        bench.moves(24);
        bench.app.hauling.owned = false;
        bench.app.hauling.pickup_price = 2_400_000.0;
        bench.app.hauling.hour_value = 60_000_000.0;
        bench.app.basket.snapshot = Some(quotes(now, vec![order(101_000.0, 30)]));
        let outcome = bench.run();
        let ledger = outcome.sheet.comparison.as_ref().unwrap();
        // 24 at 101,000 locally against 2.4M at the pickup plus the
        // time of two long trips: buying locally wins.
        assert_eq!(outcome.plan.comparison.unwrap().local, Some(2_424_000.0));
        assert_eq!(
            outcome.plan.comparison.unwrap().winner,
            Some(Winner::BuyLocally)
        );
        assert!(ledger.headline.starts_with("Buying locally saves "));
        assert_eq!(ledger.good, Some(false));
        assert!(ledger
            .caveats
            .contains(&"Local price is from the market read already on this machine.".to_string()));
        assert!(ledger
            .caveats
            .contains(&"Pickup cost is your own figure.".to_string()));

        // Not enough depth for 24 units: no claim, and the sheet is
        // worked out again because the quote changed.
        let before = outcome.evidence;
        bench.app.basket.snapshot = Some(quotes(now, vec![order(101_000.0, 23)]));
        let outcome = bench.run();
        assert_ne!(outcome.evidence, before);
        assert_eq!(outcome.plan.comparison.unwrap().winner, None);
        assert_eq!(
            outcome.sheet.comparison.as_ref().unwrap().headline,
            "No comparison · no local price"
        );
        // An expired read is the same as none.
        let mut stale = (*quotes(now, vec![order(101_000.0, 30)])).clone();
        stale.books.get_mut(&PARTS).unwrap().expires_at = now;
        bench.app.basket.snapshot = Some(Arc::new(stale));
        assert_eq!(bench.run().plan.comparison.unwrap().winner, None);
        // A read for another station is not this destination's price.
        let mut elsewhere = (*quotes(now, vec![order(101_000.0, 30)])).clone();
        elsewhere.destination.station = AMARR;
        bench.app.basket.snapshot = Some(Arc::new(elsewhere));
        assert_eq!(bench.run().plan.comparison.unwrap().winner, None);
        // The pilot's own figure gives a result that says whose it is.
        bench.app.hauling.local_price = 900_000_000.0;
        let outcome = bench.run();
        let ledger = outcome.sheet.comparison.as_ref().unwrap();
        assert!(ledger.headline.starts_with("Hauling saves "));
        assert!(outcome.plan.comparison.unwrap().entered);
        assert!(ledger
            .caveats
            .contains(&"Local price is your own figure, not a market read.".to_string()));
    }

    #[test]
    fn haul_feasibility_plan_is_reworked_when_a_shortcut_appears_or_closes() {
        let mut bench = Bench::new();
        let now = bench.app.now_utc().timestamp();
        bench.moves(10);
        let gates = bench.run();
        let jumps = gates.plan.totals.jumps;
        assert!(jumps > 3, "Amarr to Jita is a real trip");
        // The same result is kept while nothing changes.
        assert!(Arc::ptr_eq(&gates, &bench.run()));

        // The pilot's notebook gains a wormhole from Amarr to Jita that
        // this hull fits and that stays open for two hours.
        let amarr = bench.graph.resolve_system("Amarr").unwrap();
        let jita = bench.graph.resolve_system("Jita").unwrap();
        let hole = |closes| {
            vec![
                RouterEdge::wormhole(amarr, jita, "B274", Some(300_000_000), Some(closes)),
                RouterEdge::wormhole(jita, amarr, "B274", Some(300_000_000), Some(closes)),
            ]
        };
        bench.app.exploration_chain_edges = hole(now + 7_200);
        let short = bench.run();
        assert!(!Arc::ptr_eq(&gates, &short));
        assert_eq!(short.plan.totals.jumps, 1);
        assert!(short.sheet.trips[0].legs[1].shortcut);
        assert!(short.sheet.itinerary.contains("· via wormhole"));
        assert!(short.sheet.notes.is_empty());

        // It closes before the leg would arrive: back to gates, and the
        // sheet says why the shorter path was left out.
        bench.app.exploration_chain_edges = hole(now + 30);
        let closed = bench.run();
        assert_eq!(closed.plan.totals.jumps, jumps);
        assert!(!closed.sheet.trips[0].legs[1].shortcut);
        assert_eq!(
            closed.sheet.notes,
            ["A shorter path through the wormhole from Amarr to Jita was left out: it closes before the estimated arrival."]
        );
        // A hull too heavy for it is told the same way.
        bench.app.exploration_chain_edges = hole(now + 7_200);
        bench.app.hauling.mass_kg = 960_000_000;
        assert_eq!(
            bench.run().sheet.notes,
            ["A shorter path through the wormhole from Amarr to Jita was left out: this hull is too heavy for it."]
        );
        // An avoided system on the only gate path leaves no route at
        // all, which is said and never papered over.
        bench.app.exploration_chain_edges.clear();
        bench.app.hauling.avoid_entry = " jita ".into();
        bench.app.hauling.action = Some(Action::Avoid);
        let outcome = bench.run();
        assert_eq!(bench.app.hauling.avoided, [(jita, "Jita".to_string())]);
        assert_eq!(
            outcome.sheet.blocks,
            ["No route from Amarr to Jita with these filters."]
        );
        bench.app.hauling.avoid_entry = "Not A System".into();
        bench.app.hauling.action = Some(Action::Avoid);
        bench.run();
        assert_eq!(
            bench.app.hauling.notice.as_deref(),
            Some("No system by that name.")
        );
    }

    #[test]
    fn haul_feasibility_jump_drive_legs_burn_fuel_and_refuse_high_security() {
        let mut bench = Bench::new();
        bench.moves(10);
        bench.app.hauling.travel = Travel::JumpDrive;
        // Jita is high security: no cyno can be lit there.
        let outcome = bench.run();
        assert_eq!(outcome.plan.verdict, Verdict::Blocked);
        assert_eq!(outcome.sheet.blocks.len(), 1);
        assert!(
            outcome.sheet.blocks[0].contains("destination cannot be jumped to"),
            "{:?}",
            outcome.sheet.blocks
        );
        assert_no_ids(&outcome.sheet);
        // Without the map's range index the plan waits. It is not
        // worked out some other way.
        let world = World {
            picker: None,
            ..bench.world()
        };
        let now = bench.app.now_utc().timestamp();
        assert!(compute(&bench.app, &world, now).is_none());
    }

    #[test]
    fn haul_feasibility_jump_legs_carry_cooldowns_between_legs() {
        let bench = Bench::new();
        let graph = &bench.graph;
        // Two low-security systems in jump range of each other.
        let ship = JumpShip {
            base_range_ly: 5.0,
            base_fuel_per_ly: 1_000.0,
            ship_fuel_bonus: 0.0,
            fatigue_factor: 0.10,
            jdc_level: 5,
            jfc_level: 4,
        };
        let legal: Vec<u32> = (0..graph.nodes().len() as u32)
            .filter(|&i| jump_planner::is_cyno_legal(&graph.nodes()[i as usize]))
            .collect();
        let (a, b) = legal
            .iter()
            .find_map(|&a| {
                let from = graph.node(a)?;
                legal.iter().copied().find_map(|b| {
                    let to = graph.node(b)?;
                    let ly = jump_planner::distance_ly(from.position_m, to.position_m);
                    (a != b && ly > 2.0 && ly < 8.0).then_some((from.system_id, to.system_id))
                })
            })
            .unwrap();
        let avoid = BTreeSet::new();
        let mut legs = JumpLegs {
            graph,
            picker: &bench.picker,
            ship,
            objective: PlanObjective::FewestJumps,
            avoid: &avoid,
            per_jump_secs: 60,
            carried: None,
        };
        // A probe leaves no timers behind.
        assert_eq!(legs.probe(a, b, 0), Ok(1));
        assert!(legs.carried.is_none());
        let out = legs.leg(a, b, 0).unwrap();
        assert_eq!((out.jumps, out.seconds), (1, 60));
        assert!(out.fuel_units > 0);
        assert_eq!(out.path, [a, b]);
        // Straight back: the cooldown from the first jump has to run
        // out first, so the same jump now takes longer.
        let back = legs.leg(b, a, 60).unwrap();
        assert!(back.seconds > 60, "{}", back.seconds);
        // Long after, the timers have run down and it is quick again.
        let later = legs.leg(a, b, 1_000_000).unwrap();
        assert_eq!(later.seconds, 60);
        // An avoided end refuses the leg.
        let avoid = BTreeSet::from([b]);
        legs.avoid = &avoid;
        assert_eq!(
            legs.leg(a, b, 2_000_000),
            Err(LegRefusal::Refused(
                "the jump route passes a system on the avoid list".to_string()
            ))
        );
    }

    #[test]
    fn haul_feasibility_demo_example_loads_a_feasible_plan_and_live_ignores_it() {
        let mut bench = Bench::new();
        bench.names.insert_with_category(
            EXAMPLE_FROM,
            "Amarr VIII (Oris) - Emperor Family Academy".into(),
            "station".into(),
        );
        bench.app.hauling.action = Some(Action::Example);
        let outcome = bench.run();
        let haul = &bench.app.hauling;
        assert_eq!(haul.cargo_m3, 3_900.0);
        assert!(haul.hulls.iter().any(|h| h.name == "Badger"));
        assert!(haul.hulls.windows(2).all(|w| w[0].name < w[1].name));
        // 1,200 parts of 5 m3 in a 3,900 m3 hold: two trips.
        assert_eq!(outcome.sheet.headline, "Feasible · 2 trips");
        assert_eq!(
            outcome.sheet.trips[0].loads[0].what,
            "780 × Damage Control II"
        );
        assert_eq!(outcome.sheet.multibuy, "Damage Control II x1200");
        assert!(haul.places.iter().any(|p| p.open && p.station == JITA));
        // A structure appears once the pilot holds assets in it, and
        // is never listed as open to all.
        assert!(haul.places.iter().all(|p| p.open));
        // Choosing a hull sets its hold and mass.
        let rhea = haul
            .hulls
            .iter()
            .find(|h| h.name == "Rhea")
            .unwrap()
            .clone();
        bench.app.hauling.action = Some(Action::Hull(rhea.kind));
        let outcome = bench.run();
        assert_eq!(bench.app.hauling.mass_kg, rhea.mass_kg);
        assert_eq!(outcome.sheet.headline, "Feasible · 1 trip");
        // Clearing keeps the panel open and empties it.
        bench.app.hauling.action = Some(Action::Clear);
        let outcome = bench.run();
        assert!(bench.app.hauling.open && bench.app.hauling.goods.is_empty());
        assert_eq!(outcome.sheet.blocks[0], "Nothing to move yet.");
        // Outside demo the example is not loaded.
        bench.app.demo = false;
        bench.app.hauling.action = Some(Action::Example);
        bench.run();
        assert!(bench.app.hauling.goods.is_empty());
        let held = crate::pantry::indexer::PantryItem {
            character_id: 1,
            item_id: 9_001,
            type_id: PARTS,
            location_id: KEEP,
            location_flag: "Hangar".into(),
            location_type: "item".into(),
            quantity: 1,
            ..Default::default()
        };
        bench.app.pantry =
            LoadState::Ready(crate::pantry::PantrySnapshot::new(vec![held], Vec::new()));
        bench.run();
        assert!(bench
            .app
            .hauling
            .places
            .iter()
            .any(|p| !p.open && p.name == "Perimeter - Tranquility Trading Tower"));
    }

    #[test]
    fn haul_feasibility_figures_round_against_the_pilot() {
        assert_eq!(format_m3(Volume(700_000)), "70 m³");
        assert_eq!(format_m3(Volume(1_234_500)), "123.45 m³");
        assert_eq!(format_m3(Volume(1_234_501)), "123.46 m³");
        assert_eq!(format_m3(Volume(25)), "0.01 m³");
        assert_eq!(format_m3(Volume(39_000_000_000)), "3,900,000 m³");
        assert_eq!(format_m3(Volume(5_000)), "0.5 m³");
        assert_eq!(format_span(0), "0m");
        assert_eq!(format_span(1), "1m");
        assert_eq!(format_span(60), "1m");
        assert_eq!(format_span(61), "2m");
        assert_eq!(format_span(3_600), "1h 00m");
        assert_eq!(format_span(90_061), "1d 1h 02m");
        assert_eq!(jumps_text(0), "Same system");
        assert_eq!(jumps_text(1), "1 jump");
        assert_eq!(jumps_text(1_200), "1,200 jumps");
    }
}
