//! Hold packing and haul-versus-buy arithmetic (#695).
//!
//! Pure: no app state, no names, no clock of its own. A [`Job`] says what
//! must move, in which holds, and what the pilot's prices and timing
//! assumptions are. A [`Legs`] implementation answers how long one leg
//! takes. [`plan`] returns a load sheet per trip, the legs flown, and a
//! comparison against buying the same goods at the destination.
//!
//! Rules this module holds to:
//! - A sealed courier package is atomic. It rides in exactly one general
//!   hold on exactly one trip, or the plan is blocked.
//! - Goods divide by whole units only. A unit is never split.
//! - Collateral is at risk and refundable. It is never a cost.
//! - Nothing is called feasible on an unverified input: docking that was
//!   not confirmed, a missing volume, a connection whose closing time,
//!   jump mass limit or total mass is unknown, a hull whose mass is
//!   unknown.
//! - A wormhole's mass is spent by every pass the plan itself makes.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::router::{
    self, CarryRefusal, EdgeKind, Route, RouteMode, RouteVia, RouterEdge, SystemNode,
};

/// Volume in ten-thousandths of a cubic metre, so packing is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Volume(pub i64);

impl Volume {
    const SCALE: f64 = 10_000.0;
    /// Largest volume accepted, in cubic metres. Far above any hold.
    const LIMIT_M3: f64 = 1.0e12;

    fn scaled(m3: f64) -> Option<f64> {
        (m3.is_finite() && m3 > 0.0 && m3 <= Self::LIMIT_M3).then_some(m3 * Self::SCALE)
    }

    /// An item's size, rounded up: a load is never recorded smaller than
    /// it is. Binary noise on an exact value (0.01 m3) is not rounded up.
    pub fn of_item(m3: f64) -> Option<Self> {
        let raw = Self::scaled(m3)?;
        let near = raw.round();
        let exact = if (raw - near).abs() < 1.0e-6 {
            near
        } else {
            raw.ceil()
        };
        Some(Self((exact as i64).max(1)))
    }

    /// A hold's size, rounded down: room is never recorded larger than
    /// it is.
    pub fn of_hold(m3: f64) -> Option<Self> {
        let raw = Self::scaled(m3)?;
        let near = raw.round();
        let exact = if (raw - near).abs() < 1.0e-6 {
            near
        } else {
            raw.floor()
        };
        (exact >= 1.0).then_some(Self(exact as i64))
    }

    pub fn m3(self) -> f64 {
        self.0 as f64 / Self::SCALE
    }
}

/// What kind of goods a line is, for specialized holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Goods {
    General,
    Ore,
    Mineral,
    Planetary,
    Ammo,
}

/// The eight minerals. The bundled catalogue carries no group for them.
const MINERALS: [i64; 8] = [34, 35, 36, 37, 38, 39, 40, 11399];

impl Goods {
    /// From the catalogue's category and group. Anything not recognised
    /// is general cargo, which only general holds accept.
    pub fn classify(type_id: i64, category: i64, group: Option<i64>) -> Self {
        match category {
            25 => Self::Ore,
            8 => Self::Ammo,
            42 | 43 => Self::Planetary,
            4 if group == Some(18) || MINERALS.contains(&type_id) => Self::Mineral,
            _ => Self::General,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HoldKind {
    Cargo,
    FleetHangar,
    Ore,
    Mineral,
    Planetary,
    Ammo,
}

impl HoldKind {
    pub const SPECIAL: [HoldKind; 5] = [
        HoldKind::FleetHangar,
        HoldKind::Ore,
        HoldKind::Mineral,
        HoldKind::Planetary,
        HoldKind::Ammo,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cargo => "Cargo hold",
            Self::FleetHangar => "Fleet hangar",
            Self::Ore => "Ore hold",
            Self::Mineral => "Mineral hold",
            Self::Planetary => "Planetary hold",
            Self::Ammo => "Ammo hold",
        }
    }

    /// A general hold takes anything, a sealed package included.
    pub fn general(self) -> bool {
        matches!(self, Self::Cargo | Self::FleetHangar)
    }

    pub fn accepts(self, goods: Goods) -> bool {
        match self {
            Self::Cargo | Self::FleetHangar => true,
            Self::Ore => goods == Goods::Ore,
            Self::Mineral => goods == Goods::Mineral,
            Self::Planetary => goods == Goods::Planetary,
            Self::Ammo => goods == Goods::Ammo,
        }
    }

    /// Fill a specialized hold first, so general room stays free for
    /// goods that have nowhere else to go.
    fn order(self) -> u8 {
        match self {
            Self::Ore | Self::Mineral | Self::Planetary | Self::Ammo => 0,
            Self::FleetHangar => 1,
            Self::Cargo => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hold {
    pub kind: HoldKind,
    pub capacity: Volume,
}

/// Which catalogue volume a line was sized with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    Packaged,
    /// A hull with no packaged size on record. Assembled is larger, so the
    /// trip count can only be overstated.
    Assembled,
}

/// What is known about docking at a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dock {
    /// A station anyone may dock at.
    Verified,
    /// The pilot stated they can dock. Recorded, not checked.
    Asserted,
    /// A player structure or an unresolved place. Access is not known.
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    pub station: i64,
    /// `None` when the solar system of this place is not known.
    pub system: Option<i64>,
    pub dock: Dock,
}

/// Divisible goods waiting at one pickup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Line {
    pub kind: i64,
    pub units: i64,
    /// Size of one unit. `None` when the catalogue has no volume.
    pub unit: Option<Volume>,
    pub basis: Basis,
    pub goods: Goods,
    pub pickup: Stop,
}

/// One sealed courier package. Never opened, never split.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Package {
    pub volume: Option<Volume>,
    pub pickup: Stop,
    pub collateral: f64,
    pub reward: f64,
}

/// A money figure and how far it can be trusted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Price {
    /// From a fresh, complete market read on this machine, or a known
    /// zero such as stock the pilot already owns.
    Verified(f64),
    /// Typed in by the pilot.
    Entered(f64),
    Unknown,
}

impl Price {
    pub fn isk(self) -> Option<f64> {
        match self {
            Self::Verified(v) | Self::Entered(v) if v.is_finite() && v >= 0.0 => Some(v),
            _ => None,
        }
    }

    pub fn entered(self) -> bool {
        matches!(self, Self::Entered(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Money {
    /// What the goods cost at the pickups. Zero for owned stock.
    pub pickup: Price,
    /// What the same goods cost at the destination.
    pub local: Price,
    /// Price of one unit of jump fuel.
    pub fuel_unit: Price,
    /// What an hour of the pilot's time is worth to them.
    pub hour_value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Docking, loading and undocking at one stop.
    pub per_stop_secs: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// Where the hauler is now. `None` starts at the first pickup.
    pub start: Option<i64>,
    pub destination: Stop,
    pub lines: Vec<Line>,
    pub package: Option<Package>,
    pub holds: Vec<Hold>,
    pub timing: Timing,
    pub money: Money,
    pub now: i64,
    /// With a package, the time it must be delivered by. Without one, the
    /// time the whole job must be delivered by.
    pub deadline: Option<i64>,
}

/// One leg as a route source estimates it.
#[derive(Debug, Clone, PartialEq)]
pub struct LegEstimate {
    pub jumps: u32,
    pub seconds: i64,
    /// `None` when the fuel this leg burns cannot be worked out.
    pub fuel_units: Option<i64>,
    /// Systems passed, origin first.
    pub path: Vec<i64>,
    /// Whether the path uses a wormhole.
    pub shortcut: bool,
    /// Light years of each jump-drive jump, in order. Empty by stargate.
    pub jump_ly: Vec<f64>,
    /// How many more seconds the departure could slip before this
    /// estimate stops holding. `None` when nothing on the path runs out.
    pub slack_secs: Option<i64>,
}

impl LegEstimate {
    /// A leg that starts and ends in the same system.
    pub fn stay(system: i64) -> Self {
        Self {
            jumps: 0,
            seconds: 0,
            fuel_units: Some(0),
            path: vec![system],
            shortcut: false,
            jump_ly: Vec::new(),
            slack_secs: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegRefusal {
    NoPath,
    /// The leg starts or ends in a system the pilot said to avoid.
    Avoided(i64),
    /// A jump planner's own sentence, already free of identifiers.
    Refused(String),
}

/// Something worth telling the pilot that does not change the verdict.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Note {
    /// A shorter path existed through a wormhole that could not be
    /// planned on.
    ShortcutLeftOut {
        from: i64,
        to: i64,
        reason: CarryRefusal,
    },
}

/// Answers how long a leg takes when it is flown at `depart`.
pub trait Legs {
    fn leg(&mut self, from: i64, to: i64, depart: i64) -> Result<LegEstimate, LegRefusal>;

    /// Jumps between two systems, asked only to put pickups in order. A
    /// source that carries state from leg to leg must not record this.
    fn probe(&mut self, from: i64, to: i64, at: i64) -> Result<u32, LegRefusal> {
        self.leg(from, to, at).map(|estimate| estimate.jumps)
    }

    fn notes(&mut self) -> Vec<Note> {
        Vec::new()
    }
}

/// Why nothing can be claimed about a job.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Block {
    NothingToMove,
    NoHold,
    /// The sealed package is larger than every single general hold.
    PackageTooLarge {
        volume: Volume,
        largest: Option<Volume>,
    },
    PackageSizeUnknown,
    /// One unit of this item is larger than every hold that accepts it.
    UnitTooLarge {
        kind: i64,
        unit: Volume,
    },
    /// The catalogue has no volume for this item.
    SizeUnknown {
        kind: i64,
    },
    BadQuantity {
        kind: i64,
    },
    /// The solar system of this place is not known, so no leg can be
    /// routed to it.
    SystemUnknown {
        station: i64,
    },
    NoRoute {
        from: i64,
        to: i64,
    },
    LegRefused {
        from: i64,
        to: i64,
        why: String,
    },
    /// A stop is in a system the pilot said to avoid.
    Avoided {
        system: i64,
    },
    DeadlineMissed {
        late_secs: i64,
    },
    /// The plan needs more trips than this module will lay out.
    TooManyTrips,
}

/// An input that was not verified. The plan is shown, never called
/// feasible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Doubt {
    Docking { station: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Feasible,
    Unverified,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cargo {
    Item(i64),
    Package,
}

/// One entry on a trip's load sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Load {
    pub station: i64,
    pub hold: HoldKind,
    pub cargo: Cargo,
    pub units: i64,
    pub volume: Volume,
    /// Which size these units were packed at.
    pub basis: Basis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegKind {
    /// Flown empty to a pickup.
    Approach,
    /// Flown loaded from one pickup to the next.
    Collect,
    /// Flown loaded to the destination.
    Deliver,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Leg {
    pub kind: LegKind,
    pub from: i64,
    pub to: i64,
    /// The place docked at on arrival.
    pub station: i64,
    pub jumps: u32,
    /// Flight only. Time at the stop is counted separately.
    pub seconds: i64,
    pub depart_at: i64,
    pub arrive_at: i64,
    /// `None` when the fuel burned cannot be worked out.
    pub fuel_units: Option<i64>,
    /// `None` when fuel is burned and its amount or price is not known.
    pub fuel_cost: Option<f64>,
    /// Volume in the holds while this leg is flown.
    pub aboard: Volume,
    pub shortcut: bool,
    pub path: Vec<i64>,
    /// Light years of each jump-drive jump, in order. Empty by stargate.
    pub jump_ly: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Trip {
    pub number: usize,
    pub loads: Vec<Load>,
    pub legs: Vec<Leg>,
    /// When the last of this trip's cargo is unloaded.
    pub delivered_at: i64,
}

impl Trip {
    pub fn volume(&self) -> Volume {
        Volume(
            self.loads
                .iter()
                .fold(0_i64, |sum, load| sum.saturating_add(load.volume.0)),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Totals {
    pub jumps: u32,
    /// Flight and stops, first departure to last unload.
    pub seconds: i64,
    /// `None` when a leg's fuel use cannot be worked out.
    pub fuel_units: Option<i64>,
    /// Fuel actually paid for. `None` when an amount or a price is
    /// missing.
    pub fuel_cost: Option<f64>,
    /// `seconds` at the pilot's hourly figure. Not money spent.
    pub time_cost: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Winner {
    Haul,
    BuyLocally,
    Even,
}

/// Why haul and local buy could not be compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    LocalPrice,
    PickupPrice,
    /// How much fuel the trip burns is not known.
    FuelUse,
    FuelPrice,
}

/// Hauling the goods against buying the same goods at the destination.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Comparison {
    /// Pickup cost, fuel and the time figure.
    pub haul: Option<f64>,
    pub local: Option<f64>,
    /// Local cost less haul cost. Positive means hauling is cheaper.
    pub saving: Option<f64>,
    pub winner: Option<Winner>,
    pub gap: Option<Gap>,
    /// A figure the pilot typed in decided the result.
    pub entered: bool,
}

/// A courier contract's terms against what flying it costs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Courier {
    pub reward: f64,
    /// Refundable on delivery. Shown apart and never subtracted.
    pub collateral_at_risk: f64,
    /// Reward less fuel and the time figure. `None` when fuel is burned
    /// and no fuel price is known.
    pub net: Option<f64>,
    pub delivered_at: Option<i64>,
    /// Spare seconds before the deadline. `None` without a deadline.
    pub margin_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub verdict: Verdict,
    pub blocks: Vec<Block>,
    pub doubts: Vec<Doubt>,
    pub notes: Vec<Note>,
    /// Stops whose docking the pilot asserted.
    pub asserted: Vec<i64>,
    pub trips: Vec<Trip>,
    pub totals: Totals,
    pub comparison: Option<Comparison>,
    pub courier: Option<Courier>,
    pub finished_at: Option<i64>,
    /// How many seconds the start could slip before this plan stops
    /// being what a fresh one would say: a wormhole on a leg closes, or
    /// the deadline is passed. `None` when nothing in it runs out.
    pub holds_secs: Option<i64>,
}

/// More trips than this is a sign the hold is wrong, not a plan.
pub const MAX_TRIPS: usize = 200;

fn blocked(
    mut blocks: Vec<Block>,
    doubts: Vec<Doubt>,
    notes: Vec<Note>,
    asserted: Vec<i64>,
) -> Plan {
    blocks.sort();
    blocks.dedup();
    Plan {
        verdict: Verdict::Blocked,
        blocks,
        doubts,
        notes,
        asserted,
        trips: Vec::new(),
        totals: Totals::default(),
        comparison: None,
        courier: None,
        finished_at: None,
        holds_secs: None,
    }
}

/// Lay the cargo out over trips. Routing is not involved: the result is
/// the same wherever the stops are. `order` lists pickup stations in the
/// order a trip visits them.
fn pack(job: &Job, order: &[i64]) -> Result<Vec<Vec<Load>>, Block> {
    let mut holds: Vec<Hold> = job.holds.clone();
    holds.sort_by_key(|hold| (hold.kind.order(), hold.kind));
    let rank = |station: i64| {
        order
            .iter()
            .position(|&s| s == station)
            .unwrap_or(usize::MAX)
    };
    let mut lines: Vec<(Line, Volume, i64)> = job
        .lines
        .iter()
        .filter_map(|line| Some((*line, line.unit?, line.units)))
        .collect();
    // Largest units first within a stop: big pieces are placed while the
    // holds are emptiest.
    lines.sort_by(|a, b| {
        rank(a.0.pickup.station)
            .cmp(&rank(b.0.pickup.station))
            .then(b.1.cmp(&a.1))
            .then(a.0.kind.cmp(&b.0.kind))
    });
    let mut package = job.package.and_then(|p| Some((p, p.volume?)));
    let mut trips = Vec::new();
    while package.is_some() || lines.iter().any(|(_, _, left)| *left > 0) {
        if trips.len() >= MAX_TRIPS {
            return Err(Block::TooManyTrips);
        }
        let mut free: Vec<i64> = holds.iter().map(|hold| hold.capacity.0).collect();
        let mut loads = Vec::new();
        if let Some((sealed, volume)) = package.take() {
            // Best fit: the smallest general hold that takes it whole.
            let slot = holds
                .iter()
                .enumerate()
                .filter(|(i, hold)| hold.kind.general() && free[*i] >= volume.0)
                .min_by_key(|(i, _)| free[*i])
                .map(|(i, _)| i);
            let Some(slot) = slot else {
                return Err(Block::PackageTooLarge {
                    volume,
                    largest: largest_general(&job.holds),
                });
            };
            free[slot] -= volume.0;
            loads.push(Load {
                station: sealed.pickup.station,
                hold: holds[slot].kind,
                cargo: Cargo::Package,
                units: 1,
                volume,
                basis: Basis::Packaged,
            });
        }
        for (line, unit, left) in &mut lines {
            for (slot, hold) in holds.iter().enumerate() {
                if *left == 0 {
                    break;
                }
                if !hold.kind.accepts(line.goods) {
                    continue;
                }
                let take = (*left).min(free[slot] / unit.0);
                if take <= 0 {
                    continue;
                }
                let volume = take * unit.0;
                free[slot] -= volume;
                *left -= take;
                loads.push(Load {
                    station: line.pickup.station,
                    hold: hold.kind,
                    cargo: Cargo::Item(line.kind),
                    units: take,
                    volume: Volume(volume),
                    basis: line.basis,
                });
            }
        }
        if loads.is_empty() {
            // Unreachable after the checks in `plan`. Refuse to loop.
            return Err(Block::NoHold);
        }
        trips.push(loads);
    }
    Ok(trips)
}

fn largest_general(holds: &[Hold]) -> Option<Volume> {
    holds
        .iter()
        .filter(|hold| hold.kind.general())
        .map(|hold| hold.capacity)
        .max()
}

/// Everything that can be refused before a route is asked for.
fn refuse(job: &Job) -> Vec<Block> {
    let mut blocks = Vec::new();
    if job.lines.is_empty() && job.package.is_none() {
        blocks.push(Block::NothingToMove);
    }
    if job.holds.iter().all(|hold| hold.capacity.0 <= 0) {
        blocks.push(Block::NoHold);
    }
    if let Some(package) = &job.package {
        match package.volume {
            None => blocks.push(Block::PackageSizeUnknown),
            Some(volume) => {
                let largest = largest_general(&job.holds);
                if largest.is_none_or(|room| room < volume) {
                    blocks.push(Block::PackageTooLarge { volume, largest });
                }
            }
        }
    }
    for line in &job.lines {
        if line.units <= 0 {
            blocks.push(Block::BadQuantity { kind: line.kind });
            continue;
        }
        let Some(unit) = line.unit else {
            blocks.push(Block::SizeUnknown { kind: line.kind });
            continue;
        };
        let fits = job
            .holds
            .iter()
            .any(|hold| hold.kind.accepts(line.goods) && hold.capacity >= unit);
        if !fits {
            blocks.push(Block::UnitTooLarge {
                kind: line.kind,
                unit,
            });
        }
    }
    let stops = job
        .lines
        .iter()
        .map(|line| line.pickup)
        .chain(job.package.iter().map(|package| package.pickup))
        .chain([job.destination]);
    for stop in stops {
        if stop.system.is_none() {
            blocks.push(Block::SystemUnknown {
                station: stop.station,
            });
        }
    }
    blocks
}

fn refusal(from: i64, to: i64, refused: LegRefusal) -> Block {
    match refused {
        LegRefusal::NoPath => Block::NoRoute { from, to },
        LegRefusal::Avoided(system) => Block::Avoided { system },
        LegRefusal::Refused(why) => Block::LegRefused { from, to, why },
    }
}

/// Plan a job. See the module rules.
pub fn plan(job: &Job, legs: &mut dyn Legs) -> Plan {
    let mut stops: BTreeMap<i64, Stop> = BTreeMap::new();
    for line in &job.lines {
        stops.entry(line.pickup.station).or_insert(line.pickup);
    }
    if let Some(package) = &job.package {
        stops
            .entry(package.pickup.station)
            .or_insert(package.pickup);
    }
    let mut doubts = BTreeSet::new();
    let mut asserted = BTreeSet::new();
    for stop in stops.values().chain([&job.destination]) {
        match stop.dock {
            Dock::Verified => {}
            Dock::Asserted => {
                asserted.insert(stop.station);
            }
            Dock::Unverified => {
                doubts.insert(Doubt::Docking {
                    station: stop.station,
                });
            }
        }
    }
    let doubts: Vec<Doubt> = doubts.into_iter().collect();
    let asserted: Vec<i64> = asserted.into_iter().collect();
    let mut notes: BTreeSet<Note> = BTreeSet::new();
    let blocks = refuse(job);
    if !blocks.is_empty() {
        return blocked(blocks, doubts, notes.into_iter().collect(), asserted);
    }
    let Some(home) = job.destination.system else {
        return blocked(Vec::new(), doubts, Vec::new(), asserted);
    };

    // Visit the farthest pickup first, so cargo is carried the least far.
    let mut order: Vec<(u32, i64)> = Vec::new();
    for stop in stops.values() {
        let Some(system) = stop.system else { continue };
        match legs.probe(system, home, job.now) {
            Ok(jumps) => order.push((jumps, stop.station)),
            Err(refused) => {
                notes.extend(legs.notes());
                return blocked(
                    vec![refusal(system, home, refused)],
                    doubts,
                    notes.into_iter().collect(),
                    asserted,
                );
            }
        }
    }
    order.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let order: Vec<i64> = order.into_iter().map(|(_, station)| station).collect();

    let sheets = match pack(job, &order) {
        Ok(sheets) => sheets,
        Err(block) => return blocked(vec![block], doubts, notes.into_iter().collect(), asserted),
    };

    let stop_secs = job.timing.per_stop_secs.max(0);
    let fuel_unit = job.money.fuel_unit.isk();
    let mut clock = job.now;
    let mut at = job.start;
    let mut trips = Vec::new();
    let mut totals = Totals {
        fuel_units: Some(0),
        fuel_cost: Some(0.0),
        ..Totals::default()
    };
    let mut holds: Option<i64> = None;
    let mut package_at = None;
    for (index, loads) in sheets.into_iter().enumerate() {
        let visits: Vec<i64> = order
            .iter()
            .copied()
            .filter(|station| loads.iter().any(|load| load.station == *station))
            .collect();
        let mut flown = Vec::new();
        let mut aboard = 0_i64;
        let targets = visits
            .iter()
            .map(|station| (*station, stops[station].system, false))
            .chain([(job.destination.station, job.destination.system, true)]);
        for (station, system, last) in targets {
            let Some(to) = system else { continue };
            // With no stated start the hauler is already at the first
            // pickup, and no approach is flown.
            let from = at.unwrap_or(to);
            let estimate = match legs.leg(from, to, clock) {
                Ok(estimate) => estimate,
                Err(refused) => {
                    notes.extend(legs.notes());
                    return blocked(
                        vec![refusal(from, to, refused)],
                        doubts,
                        notes.into_iter().collect(),
                        asserted,
                    );
                }
            };
            let seconds = estimate.seconds.max(0);
            let arrive = clock.saturating_add(seconds);
            let fuel_units = estimate.fuel_units.map(|units| units.max(0));
            let fuel_cost = match fuel_units {
                Some(0) => Some(0.0),
                Some(units) => fuel_unit.map(|price| price * units as f64),
                None => None,
            };
            if let Some(slack) = estimate.slack_secs {
                holds = Some(holds.map_or(slack, |held| held.min(slack)).max(0));
            }
            let kind = if last {
                LegKind::Deliver
            } else if aboard == 0 {
                LegKind::Approach
            } else {
                LegKind::Collect
            };
            flown.push(Leg {
                kind,
                from,
                to,
                station,
                jumps: estimate.jumps,
                seconds,
                depart_at: clock,
                arrive_at: arrive,
                fuel_units,
                fuel_cost,
                aboard: Volume(aboard),
                shortcut: estimate.shortcut,
                path: estimate.path,
                jump_ly: estimate.jump_ly,
            });
            totals.jumps = totals.jumps.saturating_add(estimate.jumps);
            totals.fuel_units = totals
                .fuel_units
                .zip(fuel_units)
                .map(|(sum, units)| sum.saturating_add(units));
            totals.fuel_cost = totals
                .fuel_cost
                .zip(fuel_cost)
                .map(|(sum, cost)| sum + cost);
            clock = arrive.saturating_add(stop_secs);
            at = Some(to);
            if !last {
                aboard = loads
                    .iter()
                    .filter(|load| load.station == station)
                    .fold(aboard, |sum, load| sum.saturating_add(load.volume.0));
            }
        }
        if loads.iter().any(|load| load.cargo == Cargo::Package) {
            package_at = Some(clock);
        }
        trips.push(Trip {
            number: index + 1,
            loads,
            legs: flown,
            delivered_at: clock,
        });
    }
    notes.extend(legs.notes());
    totals.seconds = clock.saturating_sub(job.now);
    let hours = totals.seconds as f64 / 3600.0;
    totals.time_cost = (job.money.hour_value.max(0.0) * hours).max(0.0);

    let mut blocks = Vec::new();
    let due = if job.package.is_some() {
        package_at
    } else {
        Some(clock)
    };
    let margin = job
        .deadline
        .zip(due)
        .map(|(deadline, done)| deadline.saturating_sub(done));
    match margin {
        Some(late) if late < 0 => blocks.push(Block::DeadlineMissed {
            late_secs: late.saturating_neg(),
        }),
        // Leaving any later than this misses the deadline.
        Some(spare) => holds = Some(holds.map_or(spare, |held| held.min(spare))),
        None => {}
    }

    let courier = job.package.map(|package| Courier {
        reward: package.reward,
        collateral_at_risk: package.collateral,
        net: totals
            .fuel_cost
            .map(|fuel| package.reward - fuel - totals.time_cost),
        delivered_at: package_at,
        margin_secs: margin,
    });
    let comparison = (!job.lines.is_empty()).then(|| compare(&job.money, &totals));
    let verdict = if !blocks.is_empty() {
        Verdict::Blocked
    } else if !doubts.is_empty() {
        Verdict::Unverified
    } else {
        Verdict::Feasible
    };
    tracing::debug!(
        "[EXPLORE] haul plan trips={} jumps={} verdict={verdict:?}",
        trips.len(),
        totals.jumps
    );
    Plan {
        verdict,
        blocks,
        doubts,
        notes: notes.into_iter().collect(),
        asserted,
        trips,
        totals,
        comparison,
        courier,
        finished_at: Some(clock),
        holds_secs: holds,
    }
}

fn compare(money: &Money, totals: &Totals) -> Comparison {
    let local = money.local.isk();
    let pickup = money.pickup.isk();
    let gap = if local.is_none() {
        Some(Gap::LocalPrice)
    } else if pickup.is_none() {
        Some(Gap::PickupPrice)
    } else if totals.fuel_units.is_none() {
        Some(Gap::FuelUse)
    } else if totals.fuel_cost.is_none() {
        Some(Gap::FuelPrice)
    } else {
        None
    };
    let haul = pickup
        .zip(totals.fuel_cost)
        .map(|(goods, fuel)| goods + fuel + totals.time_cost);
    let saving = local.zip(haul).map(|(local, haul)| local - haul);
    let winner = saving.map(|saving| {
        // Compare in whole hundredths of an ISK, the smallest unit shown.
        match (saving * 100.0).round() as i64 {
            0 => Winner::Even,
            cents if cents > 0 => Winner::Haul,
            _ => Winner::BuyLocally,
        }
    });
    Comparison {
        haul,
        local,
        saving,
        winner,
        gap,
        entered: money.local.entered()
            || money.pickup.entered()
            || (totals.fuel_units.is_some_and(|units| units > 0) && money.fuel_unit.entered()),
    }
}

/// A wormhole a haul may consider, with what is known of its mass.
#[derive(Debug, Clone, PartialEq)]
pub struct Shortcut {
    pub edge: RouterEdge,
    /// The least total mass in kilograms the connection can be relied
    /// on to pass before it collapses. `None` when no total is on
    /// record. Both directions of one connection share it.
    pub total_kg: Option<i64>,
}

/// Legs flown through stargates and whatever wormholes can be planned on.
///
/// A wormhole is used on a leg only when [`router::edge_carries`] accepts
/// it for the leg's estimated arrival and its remaining mass covers one
/// more pass of this hull. A later trip is checked again at its own
/// time, so a connection that closes mid-haul, or that the haul itself
/// uses up, drops out of the trips after it.
pub struct GateLegs<'a> {
    nodes: &'a [SystemNode],
    gates: Vec<RouterEdge>,
    shortcuts: Vec<RouterEdge>,
    /// Mass still to spend per connection, by its two systems in order.
    budget: HashMap<(i64, i64), Option<i64>>,
    avoid: BTreeSet<i64>,
    mode: RouteMode,
    mass_kg: i64,
    per_jump_secs: i64,
    now: i64,
    threats: &'a HashMap<i64, f32>,
    avoid_threatened: bool,
    cache: HashMap<(i64, i64, Vec<usize>), Option<Route>>,
    notes: BTreeSet<Note>,
}

fn pair(edge: &RouterEdge) -> (i64, i64) {
    (edge.from_id.min(edge.to_id), edge.from_id.max(edge.to_id))
}

impl<'a> GateLegs<'a> {
    /// `avoid` systems are never entered or left, as a stop or in
    /// passing.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        nodes: &'a [SystemNode],
        gates: Vec<RouterEdge>,
        shortcuts: Vec<Shortcut>,
        avoid: &BTreeSet<i64>,
        mode: RouteMode,
        mass_kg: i64,
        per_jump_secs: i64,
        now: i64,
        threats: &'a HashMap<i64, f32>,
        avoid_threatened: bool,
    ) -> Self {
        let open =
            |edge: &RouterEdge| !avoid.contains(&edge.from_id) && !avoid.contains(&edge.to_id);
        let mut budget: HashMap<(i64, i64), Option<i64>> = HashMap::new();
        let mut edges = Vec::new();
        for shortcut in shortcuts {
            if shortcut.edge.kind != EdgeKind::Wormhole || !open(&shortcut.edge) {
                continue;
            }
            // One side of a connection may carry the type and the other
            // not. The smallest total on record is the one relied on.
            let known = shortcut.total_kg.map(|kg| kg.max(0));
            let held = budget.entry(pair(&shortcut.edge)).or_insert(known);
            *held = match (*held, known) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            edges.push(shortcut.edge);
        }
        Self {
            nodes,
            gates: gates.into_iter().filter(|e| open(e)).collect(),
            shortcuts: edges,
            budget,
            avoid: avoid.clone(),
            mode,
            mass_kg,
            per_jump_secs: per_jump_secs.max(0),
            now,
            threats,
            avoid_threatened,
            cache: HashMap::new(),
            notes: BTreeSet::new(),
        }
    }

    fn route(&mut self, from: i64, to: i64, active: &[usize]) -> Option<Route> {
        let key = (from, to, active.to_vec());
        if let Some(found) = self.cache.get(&key) {
            return found.clone();
        }
        let mut edges = self.gates.clone();
        edges.extend(active.iter().map(|&i| self.shortcuts[i].clone()));
        // The edges are already checked for this hauler, so the router's
        // own mass filter is left off.
        let found = router::find_route_with_threats(
            self.nodes,
            &edges,
            from,
            to,
            self.mode,
            None,
            self.now,
            self.threats,
            self.avoid_threatened,
        );
        self.cache.insert(key, found.clone());
        found
    }

    /// The shortcut edges a route passes, by index.
    fn used(&self, route: &Route, among: &[usize]) -> Vec<usize> {
        let mut used = Vec::new();
        for pair in route.steps.windows(2) {
            if matches!(pair[1].via, None | Some(RouteVia::Gate)) {
                continue;
            }
            used.extend(among.iter().copied().filter(|&i| {
                self.shortcuts[i].from_id == pair[0].system_id
                    && self.shortcuts[i].to_id == pair[1].system_id
            }));
        }
        used
    }

    /// Whether `edge` can be planned on for a pass at `pass_at`: the
    /// router's own check, then the mass this plan has left on it.
    fn carries(&self, edge: &RouterEdge, pass_at: i64) -> Result<(), CarryRefusal> {
        router::edge_carries(edge, self.mass_kg, self.now, pass_at)?;
        match self.budget.get(&pair(edge)).copied().flatten() {
            None => Err(CarryRefusal::TotalMassUnknown),
            Some(left) if left < self.mass_kg => Err(CarryRefusal::MassSpent),
            Some(_) => Ok(()),
        }
    }

    /// One leg. With `fly` the wormhole passes are counted against each
    /// connection's mass, so the next leg sees what is left.
    fn estimate(
        &mut self,
        from: i64,
        to: i64,
        depart: i64,
        fly: bool,
    ) -> Result<LegEstimate, LegRefusal> {
        // A stop inside an avoided system is refused even when the leg
        // to it is no jump at all.
        if let Some(system) = [from, to].into_iter().find(|s| self.avoid.contains(s)) {
            return Err(LegRefusal::Avoided(system));
        }
        if from == to {
            return Ok(LegEstimate::stay(from));
        }
        let mut refused: BTreeMap<usize, CarryRefusal> = BTreeMap::new();
        let mut active = Vec::new();
        for (index, edge) in self.shortcuts.iter().enumerate() {
            match self.carries(edge, depart) {
                Ok(()) => active.push(index),
                Err(reason) => {
                    refused.insert(index, reason);
                }
            }
        }
        let route = loop {
            let Some(route) = self.route(from, to, &active) else {
                break None;
            };
            let arrive = depart.saturating_add(i64::from(route.jumps()) * self.per_jump_secs);
            // Judge every wormhole on the path by the leg's arrival. That
            // is later than the true pass, so it errs toward leaving a
            // closing connection out.
            let late: Vec<(usize, CarryRefusal)> = self
                .used(&route, &active)
                .into_iter()
                .filter_map(|i| Some((i, self.carries(&self.shortcuts[i], arrive).err()?)))
                .collect();
            if late.is_empty() {
                break Some(route);
            }
            for (index, reason) in late {
                refused.insert(index, reason);
                active.retain(|&i| i != index);
            }
        };
        // Say so when a refused connection would have shortened the leg.
        // A report that is unverified or already gone is not worth a line.
        let tempting: Vec<usize> = refused
            .iter()
            .filter(|(_, reason)| {
                !matches!(reason, CarryRefusal::Unverified | CarryRefusal::Expired)
            })
            .map(|(&index, _)| index)
            .collect();
        if !tempting.is_empty() {
            let mut all = active.clone();
            all.extend(&tempting);
            all.sort_unstable();
            if let Some(shorter) = self.route(from, to, &all) {
                if route.as_ref().is_none_or(|r| shorter.jumps() < r.jumps()) {
                    for index in self.used(&shorter, &tempting) {
                        let edge = &self.shortcuts[index];
                        self.notes.insert(Note::ShortcutLeftOut {
                            from: edge.from_id,
                            to: edge.to_id,
                            reason: refused[&index],
                        });
                    }
                }
            }
        }
        let route = route.ok_or(LegRefusal::NoPath)?;
        let jumps = route.jumps();
        let seconds = i64::from(jumps) * self.per_jump_secs;
        let arrive = depart.saturating_add(seconds);
        let passed = self.used(&route, &active);
        // The leg holds until the first wormhole on it closes or its
        // report lapses: one second before that at the latest.
        let slack_secs = passed
            .iter()
            .flat_map(|&i| {
                [
                    self.shortcuts[i].expires_at,
                    self.shortcuts[i].eligible_until,
                ]
            })
            .flatten()
            .map(|cutoff| cutoff.saturating_sub(arrive).saturating_sub(1).max(0))
            .min();
        if fly {
            for &index in &passed {
                if let Some(Some(left)) = self.budget.get_mut(&pair(&self.shortcuts[index])) {
                    *left = left.saturating_sub(self.mass_kg);
                }
            }
        }
        Ok(LegEstimate {
            jumps,
            seconds,
            fuel_units: Some(0),
            shortcut: !passed.is_empty(),
            path: route.system_ids,
            jump_ly: Vec::new(),
            slack_secs,
        })
    }
}

impl Legs for GateLegs<'_> {
    fn leg(&mut self, from: i64, to: i64, depart: i64) -> Result<LegEstimate, LegRefusal> {
        self.estimate(from, to, depart, true)
    }

    /// Asked only to put pickups in order, so no mass is spent.
    fn probe(&mut self, from: i64, to: i64, at: i64) -> Result<u32, LegRefusal> {
        self.estimate(from, to, at, false)
            .map(|estimate| estimate.jumps)
    }

    fn notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    const NOW: i64 = 1_800_000_000;
    const JITA: i64 = 60_003_760;
    const AMARR: i64 = 60_008_494;
    const DODIXIE: i64 = 60_011_866;
    const KEEP: i64 = 1_030_000_000_001;

    fn m3(value: f64) -> Volume {
        Volume::of_item(value).unwrap()
    }

    fn cargo(value: f64) -> Hold {
        Hold {
            kind: HoldKind::Cargo,
            capacity: Volume::of_hold(value).unwrap(),
        }
    }

    fn stop(station: i64, system: i64) -> Stop {
        Stop {
            station,
            system: Some(system),
            dock: Dock::Verified,
        }
    }

    fn line(kind: i64, units: i64, unit: f64, pickup: Stop) -> Line {
        Line {
            kind,
            units,
            unit: Some(m3(unit)),
            basis: Basis::Packaged,
            goods: Goods::General,
            pickup,
        }
    }

    fn job(lines: Vec<Line>, holds: Vec<Hold>) -> Job {
        Job {
            start: None,
            destination: stop(JITA, 1),
            lines,
            package: None,
            holds,
            timing: Timing { per_stop_secs: 120 },
            money: Money {
                pickup: Price::Verified(0.0),
                local: Price::Unknown,
                fuel_unit: Price::Unknown,
                hour_value: 0.0,
            },
            now: NOW,
            deadline: None,
        }
    }

    fn sealed(volume: f64, pickup: Stop) -> Package {
        Package {
            volume: Some(m3(volume)),
            pickup,
            collateral: 500_000_000.0,
            reward: 12_000_000.0,
        }
    }

    /// Systems on a line, one jump apart, one minute a jump. Fuel is
    /// charged per jump when set.
    struct Line1 {
        fuel_per_jump: i64,
        asked: Vec<(i64, i64, i64)>,
    }

    impl Legs for Line1 {
        fn leg(&mut self, from: i64, to: i64, depart: i64) -> Result<LegEstimate, LegRefusal> {
            self.asked.push((from, to, depart));
            let jumps = (from - to).unsigned_abs() as u32;
            Ok(LegEstimate {
                jumps,
                seconds: i64::from(jumps) * 60,
                fuel_units: Some(i64::from(jumps) * self.fuel_per_jump),
                path: vec![from, to],
                shortcut: false,
                jump_ly: Vec::new(),
                slack_secs: None,
            })
        }
    }

    fn flat() -> Line1 {
        Line1 {
            fuel_per_jump: 0,
            asked: Vec::new(),
        }
    }

    /// Every invariant a load sheet must hold, whatever the inputs.
    fn assert_sound(job: &Job, plan: &Plan) {
        let mut moved: BTreeMap<(i64, i64), i64> = BTreeMap::new();
        let mut packages = 0;
        for trip in &plan.trips {
            let mut used: BTreeMap<HoldKind, i64> = BTreeMap::new();
            assert!(!trip.loads.is_empty(), "no empty trip");
            for load in &trip.loads {
                assert!(load.units > 0 && load.volume.0 > 0);
                *used.entry(load.hold).or_default() += load.volume.0;
                match load.cargo {
                    Cargo::Package => {
                        packages += 1;
                        assert!(load.hold.general(), "a package rides in a general hold");
                        assert_eq!(Some(load.volume), job.package.unwrap().volume);
                    }
                    Cargo::Item(kind) => {
                        let line = job
                            .lines
                            .iter()
                            .find(|l| l.kind == kind && l.pickup.station == load.station)
                            .unwrap();
                        assert!(load.hold.accepts(line.goods));
                        assert_eq!(load.volume.0, load.units * line.unit.unwrap().0);
                        *moved.entry((kind, load.station)).or_default() += load.units;
                    }
                }
            }
            for (kind, volume) in used {
                let room: i64 = job
                    .holds
                    .iter()
                    .filter(|h| h.kind == kind)
                    .map(|h| h.capacity.0)
                    .sum();
                assert!(volume <= room, "{kind:?} over capacity");
            }
            // Every pickup comes before the one delivery that ends a trip.
            let last = trip.legs.last().unwrap();
            assert_eq!(last.kind, LegKind::Deliver);
            assert_eq!(last.station, job.destination.station);
            assert_eq!(last.aboard, trip.volume());
            assert!(trip.legs[..trip.legs.len() - 1]
                .iter()
                .all(|leg| leg.kind != LegKind::Deliver));
            let visited: BTreeSet<i64> = trip.legs.iter().map(|leg| leg.station).collect();
            assert!(trip
                .loads
                .iter()
                .all(|load| visited.contains(&load.station)));
            assert!(trip
                .legs
                .windows(2)
                .all(|w| w[0].arrive_at <= w[1].depart_at));
        }
        assert_eq!(packages, usize::from(job.package.is_some()));
        for line in &job.lines {
            assert_eq!(
                moved.get(&(line.kind, line.pickup.station)).copied(),
                Some(line.units),
                "every unit moves exactly once"
            );
        }
    }

    #[test]
    fn haul_feasibility_divisible_goods_take_two_trips_and_a_sealed_package_is_refused() {
        let amarr = stop(AMARR, 9);
        // 120 m3 of goods in whole 1 m3 units, 70 m3 hold: two trips.
        let goods = job(vec![line(34, 120, 1.0, amarr)], vec![cargo(70.0)]);
        let result = plan(&goods, &mut flat());
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&goods, &result);
        let sheet: Vec<(i64, f64)> = result
            .trips
            .iter()
            .map(|trip| (trip.loads[0].units, trip.volume().m3()))
            .collect();
        assert_eq!(sheet, [(70, 70.0), (50, 50.0)]);
        // Trip one starts at the pickup. Trip two flies back for the rest.
        let kinds: Vec<Vec<LegKind>> = result
            .trips
            .iter()
            .map(|trip| trip.legs.iter().map(|leg| leg.kind).collect())
            .collect();
        assert_eq!(
            kinds,
            [
                vec![LegKind::Approach, LegKind::Deliver],
                vec![LegKind::Approach, LegKind::Deliver]
            ]
        );
        assert_eq!(result.trips[0].legs[0].jumps, 0);
        assert_eq!(result.trips[1].legs[0].jumps, 8);
        assert_eq!(result.totals.jumps, 24);

        // The same 120 m3 as one sealed package in the same hold: refused
        // outright, with no trip laid out.
        let mut wrapped = job(Vec::new(), vec![cargo(70.0)]);
        wrapped.package = Some(sealed(120.0, amarr));
        let mut legs = flat();
        let result = plan(&wrapped, &mut legs);
        assert_eq!(result.verdict, Verdict::Blocked);
        assert_eq!(
            result.blocks,
            [Block::PackageTooLarge {
                volume: m3(120.0),
                largest: Some(m3(70.0)),
            }]
        );
        assert!(result.trips.is_empty() && result.courier.is_none());
        assert!(
            legs.asked.is_empty(),
            "refused before any route is asked for"
        );
    }

    #[test]
    fn haul_feasibility_sealed_package_is_never_split_across_holds_or_special_holds() {
        let amarr = stop(AMARR, 9);
        // 120 m3 of room in total, but no single general hold takes 100.
        let holds = vec![
            cargo(70.0),
            Hold {
                kind: HoldKind::FleetHangar,
                capacity: m3(50.0),
            },
        ];
        let mut wrapped = job(Vec::new(), holds);
        wrapped.package = Some(sealed(100.0, amarr));
        let result = plan(&wrapped, &mut flat());
        assert_eq!(
            result.blocks,
            [Block::PackageTooLarge {
                volume: m3(100.0),
                largest: Some(m3(70.0)),
            }]
        );
        // A huge ore hold does not help: it is not a general hold.
        wrapped.holds.push(Hold {
            kind: HoldKind::Ore,
            capacity: m3(50_000.0),
        });
        assert_eq!(plan(&wrapped, &mut flat()).verdict, Verdict::Blocked);
        // It fits the fleet hangar whole once that is large enough, and
        // takes the smallest hold that fits.
        wrapped.holds[1].capacity = m3(100.0);
        wrapped.holds[0].capacity = m3(400.0);
        let result = plan(&wrapped, &mut flat());
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&wrapped, &result);
        assert_eq!(result.trips.len(), 1);
        assert_eq!(result.trips[0].loads[0].hold, HoldKind::FleetHangar);
    }

    #[test]
    fn haul_feasibility_multi_pickup_consolidates_into_one_trip_pickups_before_dropoff() {
        let amarr = stop(AMARR, 9);
        let dodixie = stop(DODIXIE, 5);
        let mut both = job(
            vec![line(34, 30, 1.0, dodixie), line(35, 40, 1.0, amarr)],
            vec![cargo(70.0)],
        );
        both.start = Some(1);
        let mut legs = flat();
        let result = plan(&both, &mut legs);
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&both, &result);
        // One trip, not one per pickup. Farthest pickup first.
        assert_eq!(result.trips.len(), 1);
        let trip = &result.trips[0];
        let route: Vec<(LegKind, i64, f64)> = trip
            .legs
            .iter()
            .map(|leg| (leg.kind, leg.station, leg.aboard.m3()))
            .collect();
        assert_eq!(
            route,
            [
                (LegKind::Approach, AMARR, 0.0),
                (LegKind::Collect, DODIXIE, 40.0),
                (LegKind::Deliver, JITA, 70.0),
            ]
        );
        // 8 jumps out, 4 between pickups, 4 home, two minutes a stop.
        assert_eq!(result.totals.jumps, 16);
        assert_eq!(result.totals.seconds, 16 * 60 + 3 * 120);
        assert_eq!(result.finished_at, Some(NOW + 16 * 60 + 3 * 120));
    }

    #[test]
    fn haul_feasibility_special_holds_take_only_their_goods_and_fill_first() {
        let amarr = stop(AMARR, 9);
        let mut ore = line(1230, 100, 1.0, amarr);
        ore.goods = Goods::Ore;
        let parts = line(2048, 10, 5.0, amarr);
        let holds = vec![
            cargo(60.0),
            Hold {
                kind: HoldKind::Ore,
                capacity: m3(80.0),
            },
        ];
        let mixed = job(vec![ore, parts], holds);
        let result = plan(&mixed, &mut flat());
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&mixed, &result);
        let first: Vec<(HoldKind, Cargo, i64)> = result.trips[0]
            .loads
            .iter()
            .map(|load| (load.hold, load.cargo, load.units))
            .collect();
        // Parts are placed first (largest units) and can only use cargo.
        // Ore fills its own hold, then what cargo room is left.
        assert_eq!(
            first,
            [
                (HoldKind::Cargo, Cargo::Item(2048), 10),
                (HoldKind::Ore, Cargo::Item(1230), 80),
                (HoldKind::Cargo, Cargo::Item(1230), 10),
            ]
        );
        assert_eq!(result.trips.len(), 2);

        // A module never rides in an ore hold, however large.
        let only_ore = job(
            vec![parts],
            vec![Hold {
                kind: HoldKind::Ore,
                capacity: m3(50_000.0),
            }],
        );
        assert_eq!(
            plan(&only_ore, &mut flat()).blocks,
            [Block::UnitTooLarge {
                kind: 2048,
                unit: m3(5.0),
            }]
        );
        assert_eq!(Goods::classify(1230, 25, None), Goods::Ore);
        assert_eq!(Goods::classify(34, 4, None), Goods::Mineral);
        assert_eq!(Goods::classify(16273, 4, None), Goods::General);
        assert_eq!(Goods::classify(3645, 43, None), Goods::Planetary);
        assert_eq!(Goods::classify(222, 8, None), Goods::Ammo);
        assert_eq!(Goods::classify(2048, 7, Some(60)), Goods::General);
    }

    #[test]
    fn haul_feasibility_missing_volume_or_oversized_unit_or_unknown_system_blocks() {
        let amarr = stop(AMARR, 9);
        let mut unknown = line(2048, 4, 5.0, amarr);
        unknown.unit = None;
        let mut nowhere = line(34, 4, 1.0, amarr);
        nowhere.pickup.system = None;
        nowhere.pickup.station = KEEP;
        let cases = [
            (vec![unknown], Block::SizeUnknown { kind: 2048 }),
            (
                vec![line(587, 1, 2_500.0, amarr)],
                Block::UnitTooLarge {
                    kind: 587,
                    unit: m3(2_500.0),
                },
            ),
            (vec![nowhere], Block::SystemUnknown { station: KEEP }),
            (
                vec![line(34, 0, 1.0, amarr)],
                Block::BadQuantity { kind: 34 },
            ),
            (Vec::new(), Block::NothingToMove),
        ];
        for (lines, expected) in cases {
            let mut legs = flat();
            let result = plan(&job(lines, vec![cargo(70.0)]), &mut legs);
            assert_eq!(result.verdict, Verdict::Blocked);
            assert_eq!(result.blocks, [expected]);
            assert!(result.trips.is_empty() && result.comparison.is_none());
            assert!(legs.asked.is_empty());
        }
        let mut wrapped = job(Vec::new(), vec![cargo(70.0)]);
        wrapped.package = Some(Package {
            volume: None,
            ..sealed(1.0, amarr)
        });
        assert_eq!(
            plan(&wrapped, &mut flat()).blocks,
            [Block::PackageSizeUnknown]
        );
        // An assembled hull is packed at the size its line gives, and
        // the load says which size that was.
        let mut hull = line(587, 1, 27_289.0, amarr);
        hull.basis = Basis::Assembled;
        let result = plan(&job(vec![hull], vec![cargo(30_000.0)]), &mut flat());
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_eq!(result.trips[0].loads[0].basis, Basis::Assembled);
        assert_eq!(result.trips[0].loads[0].volume, m3(27_289.0));
    }

    #[test]
    fn haul_feasibility_unverified_upwell_destination_is_never_called_feasible() {
        let amarr = stop(AMARR, 9);
        let mut to_keep = job(vec![line(34, 50, 1.0, amarr)], vec![cargo(70.0)]);
        to_keep.destination = Stop {
            station: KEEP,
            system: Some(1),
            dock: Dock::Unverified,
        };
        let result = plan(&to_keep, &mut flat());
        // The sheet is still laid out, and the doubt is recorded.
        assert_eq!(result.verdict, Verdict::Unverified);
        assert_eq!(result.doubts, [Doubt::Docking { station: KEEP }]);
        assert_eq!(result.trips.len(), 1);
        assert_sound(&to_keep, &result);
        // An unverified pickup is the same doubt.
        let mut from_keep = job(vec![line(34, 50, 1.0, amarr)], vec![cargo(70.0)]);
        from_keep.lines[0].pickup = Stop {
            station: KEEP,
            system: Some(9),
            dock: Dock::Unverified,
        };
        assert_eq!(plan(&from_keep, &mut flat()).verdict, Verdict::Unverified);
        // The pilot's own word is recorded as theirs.
        to_keep.destination.dock = Dock::Asserted;
        let result = plan(&to_keep, &mut flat());
        assert_eq!(result.verdict, Verdict::Feasible);
        assert!(result.doubts.is_empty());
        assert_eq!(result.asserted, [KEEP]);
        // A structure whose system is not known cannot even be routed.
        to_keep.destination.system = None;
        assert_eq!(
            plan(&to_keep, &mut flat()).blocks,
            [Block::SystemUnknown { station: KEEP }]
        );
    }

    #[test]
    fn haul_feasibility_deadline_breach_blocks_and_collateral_is_never_a_cost() {
        let amarr = stop(AMARR, 9);
        let mut wrapped = job(Vec::new(), vec![cargo(70.0)]);
        wrapped.package = Some(sealed(60.0, amarr));
        wrapped.start = Some(1);
        wrapped.money.hour_value = 60_000_000.0;
        wrapped.money.fuel_unit = Price::Entered(1_000.0);
        // 8 jumps out, 8 back, two stops: 16 min flying, 4 min docked.
        let takes = 16 * 60 + 2 * 120;
        wrapped.deadline = Some(NOW + takes);
        let mut legs = Line1 {
            fuel_per_jump: 100,
            asked: Vec::new(),
        };
        let result = plan(&wrapped, &mut legs);
        assert_eq!(result.verdict, Verdict::Feasible);
        let courier = result.courier.unwrap();
        assert_eq!(courier.margin_secs, Some(0));
        assert_eq!(courier.delivered_at, Some(NOW + takes));
        assert_eq!(courier.collateral_at_risk, 500_000_000.0);
        // 1,600 fuel at 1,000 ISK, and 20 minutes at 60M an hour.
        assert_eq!(result.totals.fuel_units, Some(1_600));
        assert_eq!(result.totals.fuel_cost, Some(1_600_000.0));
        assert_eq!(result.totals.time_cost, 20_000_000.0);
        // Reward less fuel and time. Collateral appears nowhere in it.
        assert_eq!(courier.net, Some(12_000_000.0 - 1_600_000.0 - 20_000_000.0));
        assert!(result.comparison.is_none());

        // One second less on the contract: blocked, by exactly that.
        wrapped.deadline = Some(NOW + takes - 1);
        let result = plan(&wrapped, &mut flat());
        assert_eq!(result.verdict, Verdict::Blocked);
        assert_eq!(result.blocks, [Block::DeadlineMissed { late_secs: 1 }]);
        assert_eq!(result.courier.unwrap().margin_secs, Some(-1));

        // Without a package the deadline covers the whole job.
        let mut goods = job(vec![line(34, 120, 1.0, amarr)], vec![cargo(70.0)]);
        goods.deadline = Some(NOW + 60);
        let result = plan(&goods, &mut flat());
        assert!(matches!(
            result.blocks[..],
            [Block::DeadlineMissed { late_secs }] if late_secs > 0
        ));
        // Fuel is burned with no price: the courier figure is withheld.
        wrapped.deadline = None;
        wrapped.money.fuel_unit = Price::Unknown;
        let mut legs = Line1 {
            fuel_per_jump: 100,
            asked: Vec::new(),
        };
        let result = plan(&wrapped, &mut legs);
        assert_eq!(result.totals.fuel_cost, None);
        assert_eq!(result.courier.unwrap().net, None);
    }

    #[test]
    fn haul_feasibility_local_buy_wins_after_fuel_and_extra_trip_time() {
        let amarr = stop(AMARR, 9);
        // Two trips of jump-fuelled hauling for goods that cost 100M at
        // the pickup and 103M at the destination.
        let mut shop = job(vec![line(34, 120, 1.0, amarr)], vec![cargo(70.0)]);
        shop.money = Money {
            pickup: Price::Verified(100_000_000.0),
            local: Price::Verified(103_000_000.0),
            fuel_unit: Price::Verified(1_000.0),
            hour_value: 60_000_000.0,
        };
        let mut legs = Line1 {
            fuel_per_jump: 50,
            asked: Vec::new(),
        };
        let result = plan(&shop, &mut legs);
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_eq!(result.trips.len(), 2);
        // 24 jumps: 1.2M of fuel. 24 min flying and 8 min docked at 60M
        // an hour: 32M of time.
        assert_eq!(result.totals.fuel_cost, Some(1_200_000.0));
        assert_eq!(result.totals.time_cost, 32_000_000.0);
        let outcome = result.comparison.unwrap();
        assert_eq!(outcome.haul, Some(133_200_000.0));
        assert_eq!(outcome.local, Some(103_000_000.0));
        assert_eq!(outcome.saving, Some(-30_200_000.0));
        assert_eq!(outcome.winner, Some(Winner::BuyLocally));
        assert!(outcome.gap.is_none() && !outcome.entered);

        // With a hold that takes it in one trip and no value on time,
        // the cheaper pickup wins again: 8 jumps, 0.4M of fuel.
        shop.holds = vec![cargo(120.0)];
        shop.money.hour_value = 0.0;
        let mut legs = Line1 {
            fuel_per_jump: 50,
            asked: Vec::new(),
        };
        let outcome = plan(&shop, &mut legs).comparison.unwrap();
        assert_eq!(outcome.saving, Some(2_600_000.0));
        assert_eq!(outcome.winner, Some(Winner::Haul));
    }

    #[test]
    fn haul_feasibility_stale_or_missing_quotes_make_no_comparison_claim() {
        let amarr = stop(AMARR, 9);
        let mut shop = job(vec![line(34, 50, 1.0, amarr)], vec![cargo(70.0)]);
        shop.money.pickup = Price::Verified(10.0);
        let outcome = plan(&shop, &mut flat()).comparison.unwrap();
        assert_eq!(outcome.gap, Some(Gap::LocalPrice));
        assert_eq!((outcome.saving, outcome.winner), (None, None));
        // The haul itself is still feasible: prices do not move cargo.
        assert_eq!(plan(&shop, &mut flat()).verdict, Verdict::Feasible);

        shop.money.local = Price::Verified(20.0);
        shop.money.pickup = Price::Unknown;
        assert_eq!(
            plan(&shop, &mut flat()).comparison.unwrap().gap,
            Some(Gap::PickupPrice)
        );
        shop.money.pickup = Price::Verified(10.0);
        let mut burning = Line1 {
            fuel_per_jump: 5,
            asked: Vec::new(),
        };
        let outcome = plan(&shop, &mut burning).comparison.unwrap();
        assert_eq!(outcome.gap, Some(Gap::FuelPrice));
        assert_eq!(outcome.winner, None);
        // A typed figure gives a result that says it rests on one.
        shop.money.local = Price::Entered(20.0);
        let outcome = plan(&shop, &mut flat()).comparison.unwrap();
        assert_eq!(outcome.winner, Some(Winner::Haul));
        assert!(outcome.entered);
        // Nonsense figures are not prices.
        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            assert_eq!(Price::Entered(bad).isk(), None);
            assert_eq!(Price::Verified(bad).isk(), None);
        }
        shop.money.local = Price::Verified(10.0);
        assert_eq!(
            plan(&shop, &mut flat()).comparison.unwrap().winner,
            Some(Winner::Even)
        );
    }

    fn node(id: i64) -> SystemNode {
        SystemNode {
            system_id: id,
            name: format!("S{id}"),
            security: Some(0.9),
            wormhole_class: None,
        }
    }

    /// Systems 1..=13 on a gate line. A wormhole joins 1 and 13, with
    /// far more total mass than any of these hauls spends.
    fn chain(hole: RouterEdge) -> (Vec<SystemNode>, Vec<RouterEdge>, Vec<Shortcut>) {
        chain_with(hole, Some(1_800_000_000))
    }

    fn chain_with(
        hole: RouterEdge,
        total_kg: Option<i64>,
    ) -> (Vec<SystemNode>, Vec<RouterEdge>, Vec<Shortcut>) {
        let nodes: Vec<SystemNode> = (1..=13).map(node).collect();
        let mut gates = Vec::new();
        for id in 1..13 {
            gates.push(RouterEdge::stargate(id, id + 1));
            gates.push(RouterEdge::stargate(id + 1, id));
        }
        let mut back = hole.clone();
        (back.from_id, back.to_id) = (hole.to_id, hole.from_id);
        let shortcuts = [hole, back]
            .into_iter()
            .map(|edge| Shortcut { edge, total_kg })
            .collect();
        (nodes, gates, shortcuts)
    }

    const HAULER_KG: i64 = 13_000_000;

    #[test]
    fn haul_feasibility_wormhole_that_closes_mid_haul_is_dropped_from_later_trips() {
        let far = stop(AMARR, 13);
        let threats = HashMap::new();
        // Open for ten more minutes, large enough for the hauler.
        let hole = RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 600));
        let (nodes, gates, shortcuts) = chain(hole);
        let goods = job(vec![line(34, 120, 1.0, far)], vec![cargo(70.0)]);
        let mut legs = GateLegs::new(
            &nodes,
            gates.clone(),
            shortcuts.clone(),
            &BTreeSet::new(),
            RouteMode::Shortest,
            HAULER_KG,
            60,
            NOW,
            &threats,
            false,
        );
        let result = plan(&goods, &mut legs);
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&goods, &result);
        // Trip one delivers through the wormhole: one jump, one minute.
        let first = &result.trips[0].legs[1];
        assert_eq!((first.jumps, first.shortcut), (1, true));
        assert_eq!(first.path, [13, 1]);
        // The return leg leaves at +3 min and still makes it through.
        let back = &result.trips[1].legs[0];
        assert_eq!((back.jumps, back.shortcut), (1, true));
        // The second delivery would arrive after it closes at +10 min
        // only if the gates were slower; here it leaves at +6 and passes.
        let second = &result.trips[1].legs[1];
        assert_eq!((second.jumps, second.shortcut), (1, true));
        assert!(result.notes.is_empty());

        // Now it closes four minutes in. Trip one still uses it. The
        // return at +3 min would arrive at +4: too late, so gates.
        let hole = RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 240));
        let (nodes, gates, shortcuts) = chain(hole);
        let mut legs = GateLegs::new(
            &nodes,
            gates,
            shortcuts,
            &BTreeSet::new(),
            RouteMode::Shortest,
            HAULER_KG,
            60,
            NOW,
            &threats,
            false,
        );
        let result = plan(&goods, &mut legs);
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&goods, &result);
        let used: Vec<(u32, bool)> = result
            .trips
            .iter()
            .flat_map(|trip| &trip.legs)
            .map(|leg| (leg.jumps, leg.shortcut))
            .collect();
        assert_eq!(used, [(0, false), (1, true), (12, false), (12, false)]);
        assert_eq!(
            result.notes,
            [
                Note::ShortcutLeftOut {
                    from: 1,
                    to: 13,
                    reason: CarryRefusal::ClosesFirst,
                },
                Note::ShortcutLeftOut {
                    from: 13,
                    to: 1,
                    reason: CarryRefusal::ClosesFirst,
                },
            ]
        );
        // The time is the real, longer one: 25 jumps and four stops.
        assert_eq!(result.totals.seconds, 25 * 60 + 4 * 120);

        // A deadline that only the closed wormhole could have met is a
        // breach, never a pass.
        let mut dated = goods.clone();
        dated.deadline = Some(NOW + 15 * 60);
        let result = plan(&dated, &mut legs);
        assert_eq!(result.verdict, Verdict::Blocked);
        assert!(matches!(result.blocks[..], [Block::DeadlineMissed { .. }]));
    }

    #[test]
    fn haul_feasibility_wormhole_without_mass_or_lifetime_or_too_small_is_never_planned_on() {
        let far = stop(AMARR, 13);
        let threats = HashMap::new();
        let goods = job(vec![line(34, 10, 1.0, far)], vec![cargo(70.0)]);
        let mut unverified =
            RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 9_000));
        unverified.verified = false;
        let mut stale = RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 9_000));
        stale.eligible_until = Some(NOW);
        // Usable now, and gone thirty seconds on: before the leg leaves.
        let mut lapsing = RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 9_000));
        lapsing.eligible_until = Some(NOW + 30);
        let sound = RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 9_000));
        // No total mass on record, and a hull whose own mass is not set.
        for (total, mass, reason) in [
            (None, HAULER_KG, CarryRefusal::TotalMassUnknown),
            (Some(1_800_000_000), 0, CarryRefusal::HullMassUnknown),
            (Some(HAULER_KG - 1), HAULER_KG, CarryRefusal::MassSpent),
        ] {
            let (nodes, gates, shortcuts) = chain_with(sound.clone(), total);
            let mut legs = GateLegs::new(
                &nodes,
                gates,
                shortcuts,
                &BTreeSet::new(),
                RouteMode::Shortest,
                mass,
                60,
                NOW,
                &threats,
                false,
            );
            let result = plan(&goods, &mut legs);
            assert_eq!(result.verdict, Verdict::Feasible);
            let deliver = &result.trips[0].legs[1];
            assert_eq!((deliver.jumps, deliver.shortcut), (12, false));
            assert_eq!(
                result.notes,
                [Note::ShortcutLeftOut {
                    from: 13,
                    to: 1,
                    reason,
                }]
            );
        }
        let cases = [
            (lapsing, Some(CarryRefusal::ReportLapsesFirst)),
            (
                RouterEdge::wormhole(13, 1, "B274", None, Some(NOW + 9_000)),
                Some(CarryRefusal::MassUnknown),
            ),
            (
                RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), None),
                Some(CarryRefusal::LifetimeUnknown),
            ),
            (
                RouterEdge::wormhole(13, 1, "Q003", Some(5_000_000), Some(NOW + 9_000)),
                Some(CarryRefusal::TooHeavy),
            ),
            (
                RouterEdge::k162_unpaired(13, 1, Some(NOW + 9_000)),
                Some(CarryRefusal::MassUnknown),
            ),
            // Not worth a line: the report itself is unusable.
            (unverified, None),
            (stale, None),
        ];
        for (hole, reason) in cases {
            let (nodes, gates, shortcuts) = chain(hole);
            let mut legs = GateLegs::new(
                &nodes,
                gates,
                shortcuts,
                &BTreeSet::new(),
                RouteMode::Shortest,
                HAULER_KG,
                60,
                NOW,
                &threats,
                false,
            );
            let result = plan(&goods, &mut legs);
            assert_eq!(result.verdict, Verdict::Feasible);
            let deliver = &result.trips[0].legs[1];
            assert_eq!((deliver.jumps, deliver.shortcut), (12, false));
            let expected: Vec<Note> = reason
                .map(|reason| Note::ShortcutLeftOut {
                    from: 13,
                    to: 1,
                    reason,
                })
                .into_iter()
                .collect();
            assert_eq!(result.notes, expected);
        }
    }

    #[test]
    fn haul_feasibility_avoided_systems_are_never_entered() {
        let threats = HashMap::new();
        // A ring: 1-2-3-4-5-6-1. From 4 to 1 is three jumps either way.
        let nodes: Vec<SystemNode> = (1..=6).map(node).collect();
        let mut gates = Vec::new();
        for (a, b) in [(1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (6, 1)] {
            gates.push(RouterEdge::stargate(a, b));
            gates.push(RouterEdge::stargate(b, a));
        }
        let goods = job(vec![line(34, 10, 1.0, stop(AMARR, 4))], vec![cargo(70.0)]);
        let run = |avoid: &[i64]| {
            let avoid: BTreeSet<i64> = avoid.iter().copied().collect();
            let mut legs = GateLegs::new(
                &nodes,
                gates.clone(),
                Vec::new(),
                &avoid,
                RouteMode::Shortest,
                HAULER_KG,
                60,
                NOW,
                &threats,
                false,
            );
            plan(&goods, &mut legs)
        };
        assert_eq!(run(&[]).trips[0].legs[1].path, [4, 3, 2, 1]);
        assert_eq!(run(&[3]).trips[0].legs[1].path, [4, 5, 6, 1]);
        // Both ways shut: no route, and nothing is claimed.
        let shut = run(&[3, 5]);
        assert_eq!(shut.verdict, Verdict::Blocked);
        assert_eq!(shut.blocks, [Block::NoRoute { from: 4, to: 1 }]);
        // Avoiding a stop itself is refused by name, at the first leg
        // that touches it.
        let stop_shut = run(&[4]);
        assert_eq!(stop_shut.verdict, Verdict::Blocked);
        assert_eq!(stop_shut.blocks, [Block::Avoided { system: 4 }]);
        assert_eq!(run(&[1]).blocks, [Block::Avoided { system: 1 }]);
    }

    #[test]
    fn haul_feasibility_plan_says_how_long_it_holds_and_fails_right_after() {
        let far = stop(AMARR, 13);
        let threats = HashMap::new();
        // Open for 200 more seconds. The package leaves the pickup after
        // a two-minute stop and arrives one jump later, at +180.
        let hole = RouterEdge::wormhole(13, 1, "B274", Some(300_000_000), Some(NOW + 200));
        let (nodes, gates, shortcuts) = chain(hole);
        let run = |at: i64| {
            let mut wrapped = job(Vec::new(), vec![cargo(70.0)]);
            wrapped.package = Some(sealed(50.0, far));
            wrapped.now = at;
            wrapped.deadline = Some(NOW + 360);
            let mut legs = GateLegs::new(
                &nodes,
                gates.clone(),
                shortcuts.clone(),
                &BTreeSet::new(),
                RouteMode::Shortest,
                HAULER_KG,
                60,
                at,
                &threats,
                false,
            );
            plan(&wrapped, &mut legs)
        };
        let first = run(NOW);
        assert_eq!(first.verdict, Verdict::Feasible);
        assert_eq!(first.courier.unwrap().margin_secs, Some(60));
        // The wormhole runs out before the deadline does: 19 seconds.
        assert_eq!(first.holds_secs, Some(19));
        // Still the same plan at the last second it claims to hold for.
        let last = run(NOW + 19);
        assert_eq!(last.verdict, Verdict::Feasible);
        assert!(last.trips[0].legs[1].shortcut);
        assert_eq!(last.holds_secs, Some(0));
        // One second on the wormhole is missed, the gates take twelve
        // jumps, and the delivery is late. A plan kept for 51 seconds
        // would still have promised a minute to spare.
        for late in [20, 51] {
            let missed = run(NOW + late);
            assert_eq!(missed.verdict, Verdict::Blocked);
            assert_eq!(
                missed.blocks,
                [Block::DeadlineMissed {
                    late_secs: 600 + late
                }]
            );
            assert!(!missed.trips[0].legs[1].shortcut);
        }
        // With no wormhole the deadline margin alone bounds it.
        let mut wrapped = job(Vec::new(), vec![cargo(70.0)]);
        wrapped.package = Some(sealed(50.0, far));
        wrapped.deadline = Some(NOW + 1_000);
        let by_gate = plan(&wrapped, &mut flat());
        assert_eq!(by_gate.holds_secs, by_gate.courier.unwrap().margin_secs);
        // And with nothing that runs out, nothing bounds it.
        wrapped.deadline = None;
        assert_eq!(plan(&wrapped, &mut flat()).holds_secs, None);
    }

    #[test]
    fn haul_feasibility_repeated_passes_spend_the_wormholes_total_mass() {
        let far = stop(AMARR, 13);
        let threats = HashMap::new();
        // A B274 takes 375M kg a jump and 2.0B kg in all. A tenth less,
        // 1.8B kg, is what can be counted on. A 300M kg hull fits six
        // times and not a seventh.
        const HEAVY_KG: i64 = 300_000_000;
        let hole = RouterEdge::wormhole(13, 1, "B274", Some(375_000_000), Some(NOW + 900_000));
        let (nodes, gates, shortcuts) = chain_with(hole.clone(), Some(1_800_000_000));
        // Five trips: nine legs between the two systems.
        let goods = job(vec![line(34, 350, 1.0, far)], vec![cargo(70.0)]);
        let mut legs = GateLegs::new(
            &nodes,
            gates.clone(),
            shortcuts.clone(),
            &BTreeSet::new(),
            RouteMode::Shortest,
            HEAVY_KG,
            60,
            NOW,
            &threats,
            false,
        );
        // Asking how far a leg is spends nothing.
        for _ in 0..20 {
            assert_eq!(legs.probe(13, 1, NOW), Ok(1));
        }
        let result = plan(&goods, &mut legs);
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_sound(&goods, &result);
        assert_eq!(result.trips.len(), 5);
        let flown: Vec<(u32, bool)> = result
            .trips
            .iter()
            .flat_map(|trip| &trip.legs)
            .filter(|leg| leg.from != leg.to)
            .map(|leg| (leg.jumps, leg.shortcut))
            .collect();
        // Six passes in both directions together, then the gates.
        let mut expected = vec![(1, true); 6];
        expected.extend([(12, false); 3]);
        assert_eq!(flown, expected);
        assert!(flown.iter().filter(|leg| leg.1).count() as i64 * HEAVY_KG <= 1_800_000_000);
        assert_eq!(
            result.notes,
            [
                Note::ShortcutLeftOut {
                    from: 1,
                    to: 13,
                    reason: CarryRefusal::MassSpent,
                },
                Note::ShortcutLeftOut {
                    from: 13,
                    to: 1,
                    reason: CarryRefusal::MassSpent,
                },
            ]
        );
        // The time is the real one: six short legs and three long ones.
        assert_eq!(result.totals.seconds, (6 + 36) * 60 + 10 * 120);

        // When only one side of the connection carries a total, that
        // total still binds both directions.
        let (_, _, mut lopsided) = chain_with(hole, Some(700_000_000));
        lopsided[1].total_kg = None;
        let mut legs = GateLegs::new(
            &nodes,
            gates,
            lopsided,
            &BTreeSet::new(),
            RouteMode::Shortest,
            HEAVY_KG,
            60,
            NOW,
            &threats,
            false,
        );
        let result = plan(&goods, &mut legs);
        let passes = result
            .trips
            .iter()
            .flat_map(|trip| &trip.legs)
            .filter(|leg| leg.shortcut)
            .count();
        assert_eq!(passes, 2);
    }

    #[test]
    fn haul_feasibility_stops_inside_an_avoided_system_are_refused_even_with_no_jump() {
        let threats = HashMap::new();
        let nodes: Vec<SystemNode> = (1..=3).map(node).collect();
        let gates = vec![RouterEdge::stargate(1, 2), RouterEdge::stargate(2, 1)];
        // Two stations in system 1, which is also the destination's.
        let goods = job(vec![line(34, 10, 1.0, stop(AMARR, 1))], vec![cargo(70.0)]);
        let run = |avoid: &[i64]| {
            let avoid: BTreeSet<i64> = avoid.iter().copied().collect();
            let mut legs = GateLegs::new(
                &nodes,
                gates.clone(),
                Vec::new(),
                &avoid,
                RouteMode::Shortest,
                HAULER_KG,
                60,
                NOW,
                &threats,
                false,
            );
            plan(&goods, &mut legs)
        };
        let open = run(&[]);
        assert_eq!(open.verdict, Verdict::Feasible);
        assert_eq!(open.totals.jumps, 0);
        let shut = run(&[1]);
        assert_eq!(shut.verdict, Verdict::Blocked);
        assert_eq!(shut.blocks, [Block::Avoided { system: 1 }]);
        assert!(shut.trips.is_empty());
        // Avoiding somewhere else changes nothing.
        assert_eq!(run(&[2]).verdict, Verdict::Feasible);
    }

    /// A jump drive whose fuel use was never set.
    struct Thirsty {
        fuel: Option<i64>,
    }

    impl Legs for Thirsty {
        fn leg(&mut self, from: i64, to: i64, _: i64) -> Result<LegEstimate, LegRefusal> {
            if from == to {
                return Ok(LegEstimate::stay(from));
            }
            Ok(LegEstimate {
                jumps: 2,
                seconds: 600,
                fuel_units: self.fuel,
                path: vec![from, 7, to],
                shortcut: false,
                jump_ly: vec![1.295, 4.5],
                slack_secs: None,
            })
        }
    }

    #[test]
    fn haul_feasibility_unknown_fuel_use_is_never_counted_as_free() {
        let amarr = stop(AMARR, 9);
        let mut goods = job(vec![line(34, 10, 1.0, amarr)], vec![cargo(70.0)]);
        goods.money.local = Price::Verified(50_000_000.0);
        goods.money.fuel_unit = Price::Entered(1_000.0);
        let result = plan(&goods, &mut Thirsty { fuel: None });
        assert_eq!(result.verdict, Verdict::Feasible);
        assert_eq!(result.totals.fuel_units, None);
        assert_eq!(result.totals.fuel_cost, None);
        let outcome = result.comparison.unwrap();
        assert_eq!(outcome.gap, Some(Gap::FuelUse));
        assert_eq!(
            (outcome.winner, outcome.saving, outcome.haul),
            (None, None, None)
        );
        // The same trip with a known burn does produce a winner.
        let known = plan(&goods, &mut Thirsty { fuel: Some(4_000) });
        assert_eq!(known.totals.fuel_units, Some(4_000));
        assert_eq!(known.comparison.unwrap().winner, Some(Winner::Haul));
        // A courier reward is not called clear of fuel either.
        let mut wrapped = job(Vec::new(), vec![cargo(70.0)]);
        wrapped.package = Some(sealed(50.0, amarr));
        wrapped.money.fuel_unit = Price::Entered(1_000.0);
        let courier = plan(&wrapped, &mut Thirsty { fuel: None });
        assert_eq!(courier.courier.unwrap().net, None);
    }

    #[test]
    fn haul_feasibility_jump_distances_reach_each_leg() {
        let amarr = stop(AMARR, 9);
        let goods = job(vec![line(34, 10, 1.0, amarr)], vec![cargo(70.0)]);
        let result = plan(&goods, &mut Thirsty { fuel: Some(10) });
        let [approach, deliver] = &result.trips[0].legs[..] else {
            panic!("two legs");
        };
        assert!(approach.jump_ly.is_empty());
        assert_eq!(deliver.jump_ly, [1.295, 4.5]);
        assert_eq!(deliver.jumps, 2);
    }

    #[test]
    fn haul_feasibility_any_cargo_packs_soundly() {
        let mut rng = StdRng::seed_from_u64(695);
        let stations = [stop(AMARR, 9), stop(DODIXIE, 5), stop(KEEP, 12)];
        for round in 0..400 {
            let mut holds = vec![cargo(rng.gen_range(20..400) as f64)];
            for kind in HoldKind::SPECIAL {
                if rng.gen_bool(0.3) {
                    holds.push(Hold {
                        kind,
                        capacity: m3(rng.gen_range(10..600) as f64),
                    });
                }
            }
            let general = largest_general(&holds).unwrap();
            let mut lines = Vec::new();
            for index in 0..rng.gen_range(0..6) {
                let goods = [
                    Goods::General,
                    Goods::Ore,
                    Goods::Mineral,
                    Goods::Planetary,
                    Goods::Ammo,
                ][rng.gen_range(0..5)];
                // Never larger than the general hold, so it always fits.
                let unit = Volume(rng.gen_range(1..=general.0));
                lines.push(Line {
                    kind: 1_000 + index,
                    units: rng.gen_range(1..40),
                    unit: Some(unit),
                    basis: Basis::Packaged,
                    goods,
                    pickup: stations[rng.gen_range(0..3)],
                });
            }
            let mut any = job(lines, holds);
            if rng.gen_bool(0.4) || any.lines.is_empty() {
                any.package = Some(Package {
                    volume: Some(Volume(rng.gen_range(1..=general.0))),
                    ..sealed(1.0, stations[rng.gen_range(0..3)])
                });
            }
            any.start = rng.gen_bool(0.5).then_some(3);
            let result = plan(&any, &mut flat());
            assert_eq!(result.verdict, Verdict::Feasible, "round {round}");
            assert_sound(&any, &result);
            // Never fewer trips than the volume alone demands.
            let total: i64 = result.trips.iter().map(|trip| trip.volume().0).sum();
            let room: i64 = any.holds.iter().map(|hold| hold.capacity.0).sum();
            assert!(result.trips.len() as i64 >= (total + room - 1) / room);
            // Laying the same job out again gives the same sheet.
            assert_eq!(plan(&any, &mut flat()), result);
        }
    }

    #[test]
    fn haul_feasibility_volumes_round_against_the_pilot() {
        assert_eq!(Volume::of_item(0.01), Some(Volume(100)));
        assert_eq!(Volume::of_item(0.0025), Some(Volume(25)));
        assert_eq!(Volume::of_item(0.00001), Some(Volume(1)));
        assert_eq!(Volume::of_item(1.00005), Some(Volume(10_001)));
        assert_eq!(Volume::of_hold(1.00009), Some(Volume(10_000)));
        assert_eq!(Volume::of_hold(0.00001), None);
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1.0e13] {
            assert_eq!(Volume::of_item(bad), None);
            assert_eq!(Volume::of_hold(bad), None);
        }
        assert_eq!(Volume(1_234_500).m3(), 123.45);
        // More trips than anyone should fly is refused, not listed.
        let tiny = job(
            vec![line(34, 100_000, 1.0, stop(AMARR, 9))],
            vec![cargo(1.0)],
        );
        assert_eq!(plan(&tiny, &mut flat()).blocks, [Block::TooManyTrips]);
    }
}
