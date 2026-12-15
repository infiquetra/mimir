//! Capital jump-drive planner (#645): exact EVE jump math
//! and multi-midpoint A* routing over the universe graph.
//!
//! Range, fuel, and fatigue formulas are the card spec
//! (`#645`), cross-checked against the EVE University
//! "Jump drives" reference (2026-11-28): fatigue is capped
//! at 5 hours and the blue (activation) cooldown at 30
//! minutes since the March 2018 rebalance. Cynosural
//! midpoints and destinations must be cyno-legal: never
//! high security (true security `>= 0.45`, which displays
//! as 0.5 in game), never J-space (`region_id >=
//! 11000000`), never Pochven (`region_id == 10000070`),
//! and never the three Jove regions (no gate or wormhole
//! connection to player space, so nobody can be there to
//! light a cyno; #645 repair, P1-2). The refusal applies
//! to cyno targets — midpoints and the destination. The
//! origin is the pilot's current system, not a cyno
//! target, so jumping *out of* a refused region stays
//! plannable (Pochven works the same way in game).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use super::graph::{SystemNode, UniverseGraph};
use super::picking::StarPicker;

/// One light-year in meters (CCP SDE positions are meters).
pub const LIGHT_YEAR_METERS: f64 = 9_460_730_472_580_800.0;

/// Minimum fatigue baseline after any jump (minutes).
pub const FATIGUE_FLOOR_MIN: f64 = 10.0;
/// Fatigue cap: 5 hours (March 2018 rebalance).
pub const FATIGUE_CAP_MIN: f64 = 300.0;
/// Blue (jump activation) cooldown cap (minutes).
pub const BLUE_CAP_MIN: f64 = 30.0;
/// First J-space region id; this and above are wormhole space.
pub const JSPACE_REGION_FLOOR: i64 = 11_000_000;
/// Pochven (Triglavian space) region id.
pub const POCHVEN_REGION_ID: i64 = 10_000_070;
/// The three Jove regions (UUA-F4, J7HZ-F, A821-A):
/// present in the SDE at null security but with no
/// stargate or wormhole connection into player space,
/// so no cynosural field can ever be lit there.
pub const JOVE_REGION_IDS: [i64; 3] = [10_000_004, 10_000_017, 10_000_019];

/// Whether a system sits in one of the Jove regions.
pub fn is_jove_space(node: &SystemNode) -> bool {
    JOVE_REGION_IDS.contains(&node.region_id)
}
/// High-security cyno cutoff on true security status.
pub const CYNO_MAX_SECURITY: f32 = 0.45;

/// Euclidean 3D distance in light-years between two SDE
/// positions (meters).
pub fn distance_ly(a_m: [f64; 3], b_m: [f64; 3]) -> f64 {
    let dx = a_m[0] - b_m[0];
    let dy = a_m[1] - b_m[1];
    let dz = a_m[2] - b_m[2];
    (dx * dx + dy * dy + dz * dz).sqrt() / LIGHT_YEAR_METERS
}

/// Max jump range: hull base range scaled by Jump Drive
/// Calibration (+20% per level, `0..=5`).
pub fn max_range_ly(base_ly: f64, jdc_level: u8) -> f64 {
    let level = f64::from(jdc_level.min(5));
    base_ly.max(0.0) * (1.0 + 0.20 * level)
}

/// Isotopes for one jump: `ceil(d * base_per_ly *
/// (1 - 0.10 * jfc) * (1 - ship_bonus))`. Non-finite or
/// non-positive inputs cost zero rather than panicking.
pub fn fuel_required(
    distance_ly: f64,
    base_fuel_per_ly: f64,
    jfc_level: u8,
    ship_fuel_bonus: f64,
) -> i64 {
    let level = f64::from(jfc_level.min(5));
    let bonus = ship_fuel_bonus.clamp(0.0, 0.99);
    let raw = distance_ly * base_fuel_per_ly * (1.0 - 0.10 * level) * (1.0 - bonus);
    if !raw.is_finite() || raw <= 0.0 {
        return 0;
    }
    raw.ceil() as i64
}

/// Fatigue (minutes) after a jump: the greater of
/// the 10-minute floor and the remaining fatigue, scaled
/// by `(1 + effective_ly)`, capped at 5 hours. The
/// effective distance already carries any hull fatigue
/// reduction (Black Ops 75%, industrials 90%).
pub fn fatigue_after_min(remaining_min: f64, effective_ly: f64) -> f64 {
    let base = remaining_min.max(FATIGUE_FLOOR_MIN);
    (base * (1.0 + effective_ly.max(0.0))).min(FATIGUE_CAP_MIN)
}

/// Blue (jump activation) cooldown (minutes) stamped
/// during a jump, from the fatigue remaining *before*
/// the jump: the greater of `(1 + effective_ly)` and a
/// tenth of that fatigue, capped at 30 minutes.
pub fn blue_timer_min(fatigue_before_min: f64, effective_ly: f64) -> f64 {
    let floor = 1.0 + effective_ly.max(0.0);
    floor.max(fatigue_before_min / 10.0).min(BLUE_CAP_MIN)
}

/// Whether a cynosural field may legally be lit (and so
/// jumped to) in this system.
pub fn is_cyno_legal(node: &SystemNode) -> bool {
    node.security < CYNO_MAX_SECURITY
        && node.region_id < JSPACE_REGION_FLOOR
        && node.region_id != POCHVEN_REGION_ID
        && !is_jove_space(node)
}

/// Why a system refuses a cyno, for honest UI copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CynoRefusal {
    HighSecurity,
    WormholeSpace,
    Pochven,
    JoveSpace,
}

impl CynoRefusal {
    pub fn label(&self) -> &'static str {
        match self {
            CynoRefusal::HighSecurity => "high security space forbids cynosural fields",
            CynoRefusal::WormholeSpace => "wormhole space cannot anchor a jump",
            CynoRefusal::Pochven => "Pochven cannot anchor a jump",
            CynoRefusal::JoveSpace => {
                "Jove space is cut off from New Eden and cannot anchor a jump"
            }
        }
    }
}

/// The refusal reason for a system, when it cannot be jumped to.
pub fn cyno_refusal(node: &SystemNode) -> Option<CynoRefusal> {
    if node.region_id == POCHVEN_REGION_ID {
        Some(CynoRefusal::Pochven)
    } else if node.region_id >= JSPACE_REGION_FLOOR {
        Some(CynoRefusal::WormholeSpace)
    } else if is_jove_space(node) {
        Some(CynoRefusal::JoveSpace)
    } else if node.security >= CYNO_MAX_SECURITY {
        Some(CynoRefusal::HighSecurity)
    } else {
        None
    }
}

/// Jump-capable hull preset: base range (before Jump
/// Drive Calibration) and the fatigue effective-distance
/// factor. Ranges per EVE University "Jump drives".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpPreset {
    pub label: &'static str,
    pub base_range_ly: f64,
    pub fatigue_factor: f64,
}

impl JumpPreset {
    pub const ALL: [JumpPreset; 5] = [
        JumpPreset {
            label: "Carrier / Dreadnought / FAX",
            base_range_ly: 3.5,
            fatigue_factor: 1.0,
        },
        JumpPreset {
            label: "Supercarrier / Titan",
            base_range_ly: 3.0,
            fatigue_factor: 1.0,
        },
        JumpPreset {
            label: "Black Ops battleship",
            base_range_ly: 4.0,
            fatigue_factor: 0.25,
        },
        JumpPreset {
            label: "Jump freighter",
            base_range_ly: 5.0,
            fatigue_factor: 0.10,
        },
        JumpPreset {
            label: "Rorqual",
            base_range_ly: 5.0,
            fatigue_factor: 0.10,
        },
    ];
}

/// Pilot + hull inputs for one plan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpShip {
    pub base_range_ly: f64,
    pub base_fuel_per_ly: f64,
    pub ship_fuel_bonus: f64,
    pub fatigue_factor: f64,
    pub jdc_level: u8,
    pub jfc_level: u8,
}

impl JumpShip {
    pub fn max_range_ly(&self) -> f64 {
        max_range_ly(self.base_range_ly, self.jdc_level)
    }

    fn effective_fatigue_ly(&self, distance_ly: f64) -> f64 {
        distance_ly * self.fatigue_factor.clamp(0.0, 1.0)
    }
}

/// One planned jump between node indices.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpLeg {
    pub from: u32,
    pub to: u32,
    pub distance_ly: f64,
    pub fuel: i64,
    pub blue_min: f64,
    pub fatigue_after_min: f64,
}

/// A complete multi-midpoint plan.
#[derive(Debug, Clone, PartialEq)]
pub struct JumpRoute {
    pub legs: Vec<JumpLeg>,
    pub total_fuel: i64,
    pub total_ly: f64,
    /// Sum of blue cooldowns *between* jumps (the wait
    /// before the next jump can fire; the final leg's
    /// cooldown is excluded because the trip is over).
    pub total_wait_min: f64,
    pub final_fatigue_min: f64,
}

/// The two jump timers a pilot carries from one planned route into the
/// next (#695). A haul flies several routes back to back, and each one
/// starts with whatever the last one left.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Timers {
    pub fatigue_min: f64,
    /// Jump activation cooldown still to wait before the next jump.
    pub blue_min: f64,
}

impl Timers {
    /// Both timers run down in real time.
    pub fn after(self, minutes: f64) -> Self {
        let spent = if minutes.is_finite() {
            minutes.max(0.0)
        } else {
            0.0
        };
        Self {
            fatigue_min: (self.fatigue_min - spent).max(0.0),
            blue_min: (self.blue_min - spent).max(0.0),
        }
    }
}

/// Fly `route` starting with `carried` timers. Returns the minutes spent
/// waiting on cooldowns, the wait before the first jump included, and the
/// timers left on arrival. With nothing carried the wait equals the
/// route's own `total_wait_min`.
pub fn chained_wait_min(route: &JumpRoute, ship: &JumpShip, carried: Timers) -> (f64, Timers) {
    let mut timers = Timers {
        fatigue_min: carried.fatigue_min.max(0.0),
        blue_min: carried.blue_min.max(0.0),
    };
    let mut waited = 0.0;
    for leg in &route.legs {
        waited += timers.blue_min;
        let fatigue = (timers.fatigue_min - timers.blue_min).max(0.0);
        let effective = ship.effective_fatigue_ly(leg.distance_ly);
        timers = Timers {
            fatigue_min: fatigue_after_min(fatigue, effective),
            blue_min: blue_timer_min(fatigue, effective),
        };
    }
    (waited, timers)
}

/// Why a plan cannot be produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    UnknownSystem,
    SameSystem,
    DestinationRefused(CynoRefusal),
    Unreachable,
}

impl PlanError {
    pub fn label(&self) -> String {
        match self {
            PlanError::UnknownSystem => "origin or destination is not on the map".to_string(),
            PlanError::SameSystem => "origin and destination are the same system".to_string(),
            PlanError::DestinationRefused(reason) => {
                format!("destination cannot be jumped to: {}", reason.label())
            }
            PlanError::Unreachable => {
                "no chain of in-range cyno midpoints reaches the destination".to_string()
            }
        }
    }
}

/// What the planner minimizes (#645 repair, P3): the
/// shipped planner minimized total light-years (least
/// fuel), which can add a whole extra jump — and at the
/// fatigue cap each extra jump costs up to a 30-minute
/// blue timer. Pilots pick per plan in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanObjective {
    /// Fewest jumps first, then least light-years.
    #[default]
    FewestJumps,
    /// Least light-years (hence least isotopes) first,
    /// then fewest jumps.
    LeastFuel,
}

impl PlanObjective {
    pub const ALL: [PlanObjective; 2] = [PlanObjective::FewestJumps, PlanObjective::LeastFuel];

    pub fn label(&self) -> &'static str {
        match self {
            PlanObjective::FewestJumps => "Fewest jumps",
            PlanObjective::LeastFuel => "Least fuel",
        }
    }

    /// Lexicographic `(primary, secondary)` cost keys for
    /// a `(jumps, light_years)` path cost.
    fn keys(&self, jumps: u32, cost_ly: f64) -> (f64, f64) {
        match self {
            PlanObjective::FewestJumps => (f64::from(jumps), cost_ly),
            PlanObjective::LeastFuel => (cost_ly, f64::from(jumps)),
        }
    }

    /// Whether path cost `a` strictly beats `b`.
    fn beats(&self, a: (u32, f64), b: (u32, f64)) -> bool {
        let (ap, a_s) = self.keys(a.0, a.1);
        let (bp, b_s) = self.keys(b.0, b.1);
        ap < bp || (ap == bp && a_s < b_s)
    }
}

#[derive(Debug, Clone, Copy)]
struct Frontier {
    jumps: u32,
    cost_ly: f64,
    estimate_primary: f64,
    estimate_secondary: f64,
    node: u32,
}

impl PartialEq for Frontier {
    fn eq(&self, other: &Self) -> bool {
        self.estimate_primary == other.estimate_primary
            && self.estimate_secondary == other.estimate_secondary
            && self.node == other.node
    }
}
impl Eq for Frontier {}
impl PartialOrd for Frontier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Frontier {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by lexicographic A* estimate, node
        // index as the deterministic tie-break.
        other
            .estimate_primary
            .partial_cmp(&self.estimate_primary)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                other
                    .estimate_secondary
                    .partial_cmp(&self.estimate_secondary)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| other.node.cmp(&self.node))
    }
}

/// Plan a jump route from `origin` to `destination`
/// (node indices) minimizing total light-years flown
/// ([`PlanObjective::LeastFuel`], the shipped default
/// for this entry point). See
/// [`plan_route_with_objective`].
pub fn plan_route(
    graph: &UniverseGraph,
    picker: &StarPicker,
    origin: u32,
    destination: u32,
    ship: &JumpShip,
) -> Result<JumpRoute, PlanError> {
    plan_route_with_objective(
        graph,
        picker,
        origin,
        destination,
        ship,
        PlanObjective::LeastFuel,
    )
}

/// Plan a jump route under an explicit objective. A*
/// over cyno-legal systems inside the hull's range
/// sphere (KD-tree neighborhood queries) with a
/// lexicographic `(jumps, light_years)` cost ordered by
/// `objective`; fatigue chains assume each next jump
/// fires the moment its blue cooldown from the previous
/// jump decays.
pub fn plan_route_with_objective(
    graph: &UniverseGraph,
    picker: &StarPicker,
    origin: u32,
    destination: u32,
    ship: &JumpShip,
    objective: PlanObjective,
) -> Result<JumpRoute, PlanError> {
    let (Some(origin_node), Some(dest_node)) = (graph.node(origin), graph.node(destination)) else {
        return Err(PlanError::UnknownSystem);
    };
    if origin == destination {
        return Err(PlanError::SameSystem);
    }
    if let Some(refusal) = cyno_refusal(dest_node) {
        return Err(PlanError::DestinationRefused(refusal));
    }
    let range_ly = ship.max_range_ly();
    let dest_pos = dest_node.position_m;
    tracing::info!(
        "[STARMAP] jump plan origin={} destination={} range_ly={:.2} objective={}",
        origin_node.name,
        dest_node.name,
        range_ly,
        objective.label()
    );

    // Admissible heuristics per objective key: straight-
    // line light-years, and the jump count that distance
    // needs at full range.
    let estimate = |jumps: u32, cost_ly: f64, from_m: [f64; 3]| -> (f64, f64) {
        let remaining_ly = distance_ly(from_m, dest_pos);
        let remaining_jumps = if range_ly > 0.0 {
            (remaining_ly / range_ly).ceil()
        } else {
            0.0
        };
        match objective {
            PlanObjective::FewestJumps => {
                (f64::from(jumps) + remaining_jumps, cost_ly + remaining_ly)
            }
            PlanObjective::LeastFuel => {
                (cost_ly + remaining_ly, f64::from(jumps) + remaining_jumps)
            }
        }
    };

    let mut g_score: HashMap<u32, (u32, f64)> = HashMap::new();
    let mut came_from: HashMap<u32, u32> = HashMap::new();
    let mut heap = BinaryHeap::new();
    g_score.insert(origin, (0, 0.0));
    let (est_primary, est_secondary) = estimate(0, 0.0, origin_node.position_m);
    heap.push(Frontier {
        jumps: 0,
        cost_ly: 0.0,
        estimate_primary: est_primary,
        estimate_secondary: est_secondary,
        node: origin,
    });

    let mut settled: HashMap<u32, (u32, f64)> = HashMap::new();
    while let Some(entry) = heap.pop() {
        let current = entry.node;
        // Stale heap entry: an equal-or-better cost for
        // this node already settled (expanded).
        if let Some(&best) = settled.get(&current) {
            if !objective.beats((entry.jumps, entry.cost_ly), best) {
                continue;
            }
        }
        settled.insert(current, (entry.jumps, entry.cost_ly));
        if current == destination {
            break;
        }
        let Some(current_node) = graph.node(current) else {
            continue;
        };
        let center = current_node.position_ly();
        for candidate in picker.within_ly(center, range_ly as f32) {
            if candidate == current {
                continue;
            }
            let Some(candidate_node) = graph.node(candidate) else {
                continue;
            };
            if !is_cyno_legal(candidate_node) {
                continue;
            }
            let leg_ly = distance_ly(current_node.position_m, candidate_node.position_m);
            if leg_ly > range_ly || leg_ly <= 0.0 {
                continue;
            }
            let tentative = (entry.jumps + 1, entry.cost_ly + leg_ly);
            let known = g_score.get(&candidate).copied();
            if known.is_none_or(|best| objective.beats(tentative, best)) {
                g_score.insert(candidate, tentative);
                came_from.insert(candidate, current);
                let (est_primary, est_secondary) =
                    estimate(tentative.0, tentative.1, candidate_node.position_m);
                heap.push(Frontier {
                    jumps: tentative.0,
                    cost_ly: tentative.1,
                    estimate_primary: est_primary,
                    estimate_secondary: est_secondary,
                    node: candidate,
                });
            }
        }
    }

    if !came_from.contains_key(&destination) && destination != origin {
        // Destination was never reached (it only enters
        // `came_from` when a legal in-range hop finds it).
        if !settled.contains_key(&destination) {
            tracing::info!(
                "[STARMAP] jump plan unreachable destination={}",
                dest_node.name
            );
            return Err(PlanError::Unreachable);
        }
    }

    // Reconstruct origin..destination node chain.
    let mut chain = vec![destination];
    let mut cursor = destination;
    while cursor != origin {
        let Some(&prev) = came_from.get(&cursor) else {
            return Err(PlanError::Unreachable);
        };
        chain.push(prev);
        cursor = prev;
    }
    chain.reverse();

    // Fatigue chain: jump again as soon as blue decays;
    // fatigue decays in real time during that wait.
    let mut legs = Vec::with_capacity(chain.len().saturating_sub(1));
    let mut fatigue_remaining = 0.0f64;
    let mut total_fuel = 0i64;
    let mut total_ly = 0.0f64;
    let mut total_wait = 0.0f64;
    for pair in chain.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let (Some(from_node), Some(to_node)) = (graph.node(from), graph.node(to)) else {
            return Err(PlanError::UnknownSystem);
        };
        let d_ly = distance_ly(from_node.position_m, to_node.position_m);
        let effective = ship.effective_fatigue_ly(d_ly);
        let blue = blue_timer_min(fatigue_remaining, effective);
        let fatigue_after = fatigue_after_min(fatigue_remaining, effective);
        let fuel = fuel_required(
            d_ly,
            ship.base_fuel_per_ly,
            ship.jfc_level,
            ship.ship_fuel_bonus,
        );
        legs.push(JumpLeg {
            from,
            to,
            distance_ly: d_ly,
            fuel,
            blue_min: blue,
            fatigue_after_min: fatigue_after,
        });
        total_fuel += fuel;
        total_ly += d_ly;
        // Wait out this leg's blue timer before the next
        // jump; fatigue decays during the wait.
        fatigue_remaining = (fatigue_after - blue).max(0.0);
        total_wait += blue;
    }
    if let Some(last) = legs.last() {
        total_wait -= last.blue_min;
    }
    let final_fatigue = legs.last().map_or(0.0, |leg| leg.fatigue_after_min);
    tracing::info!(
        "[STARMAP] jump plan ready legs={} total_ly={:.2} fuel={} wait_min={:.1}",
        legs.len(),
        total_ly,
        total_fuel,
        total_wait
    );
    Ok(JumpRoute {
        legs,
        total_fuel,
        total_ly,
        total_wait_min: total_wait.max(0.0),
        final_fatigue_min: final_fatigue,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::starmap::graph::SystemNode;

    fn approx(actual: f64, expected: f64, epsilon: f64, what: &str) {
        assert!(
            (actual - expected).abs() <= epsilon,
            "{what}: expected {expected}, got {actual}"
        );
    }

    #[test]
    fn euclidean_light_year_distances_match_hand_math() {
        // 3-4-12 triangle scaled to light-years: |v| = 13 ly.
        let a = [0.0, 0.0, 0.0];
        let b = [
            3.0 * LIGHT_YEAR_METERS,
            4.0 * LIGHT_YEAR_METERS,
            12.0 * LIGHT_YEAR_METERS,
        ];
        approx(distance_ly(a, b), 13.0, 1e-9, "3-4-12 triangle");
        approx(distance_ly(a, a), 0.0, 0.0, "zero distance");
        approx(distance_ly(b, a), 13.0, 1e-9, "symmetric");
    }

    #[test]
    fn real_universe_distances_jita_amarr_and_perimeter() {
        let graph = UniverseGraph::bundled().expect("bundled");
        let jita = graph
            .node(graph.index_of(30_000_142).expect("Jita"))
            .expect("node");
        let amarr = graph
            .node(graph.index_of(30_002_187).expect("Amarr"))
            .expect("node");
        let perimeter = graph
            .node(graph.index_of(30_000_144).expect("Perimeter"))
            .expect("node");
        assert_eq!(amarr.name, "Amarr");
        // Independently computed from the same SDE
        // coordinates (Python math.dist, 2026-11-28).
        approx(
            distance_ly(jita.position_m, amarr.position_m),
            20.2783548177594,
            1e-6,
            "Jita-Amarr",
        );
        approx(
            distance_ly(jita.position_m, perimeter.position_m),
            2.1025187301841846,
            1e-6,
            "Jita-Perimeter",
        );
    }

    #[test]
    fn jdc_range_scales_twenty_percent_per_level() {
        approx(max_range_ly(3.5, 0), 3.5, 1e-12, "JDC 0");
        approx(max_range_ly(3.5, 1), 4.2, 1e-12, "JDC 1");
        approx(max_range_ly(3.5, 5), 7.0, 1e-12, "JDC 5 doubles");
        approx(max_range_ly(5.0, 5), 10.0, 1e-12, "JF JDC 5");
        // Levels above 5 clamp instead of inflating range.
        approx(max_range_ly(3.5, 9), 7.0, 1e-12, "JDC clamps at 5");
    }

    #[test]
    fn fuel_uses_ceil_jfc_and_ship_bonus() {
        // 5 ly * 3000/ly = 15000 before skills.
        assert_eq!(fuel_required(5.0, 3000.0, 0, 0.0), 15_000);
        // JFC V halves: 7500.
        assert_eq!(fuel_required(5.0, 3000.0, 5, 0.0), 7_500);
        // JFC III: 15000 * 0.7 = 10500.
        assert_eq!(fuel_required(5.0, 3000.0, 3, 0.0), 10_500);
        // Ceil: 1.001 ly * 1000 = 1001.0 -> 1001; 1.0001*1000=1000.1 -> 1001.
        assert_eq!(fuel_required(1.0001, 1000.0, 0, 0.0), 1001);
        // Ship bonus 10%: 15000 * 0.9 = 13500.
        assert_eq!(fuel_required(5.0, 3000.0, 0, 0.10), 13_500);
        // Degenerate inputs never panic and never go negative.
        assert_eq!(fuel_required(0.0, 3000.0, 5, 0.0), 0);
        assert_eq!(fuel_required(f64::NAN, 3000.0, 0, 0.0), 0);
        assert_eq!(fuel_required(5.0, -1.0, 0, 0.0), 0);
    }

    #[test]
    fn fatigue_and_blue_match_the_worked_carrier_example() {
        // EVE University worked example: repeated 5 ly
        // carrier jumps (fatigue factor 1.0).
        // Jump 1 from fresh: blue 6 min, fatigue 60 min.
        approx(blue_timer_min(0.0, 5.0), 6.0, 1e-12, "jump 1 blue");
        approx(fatigue_after_min(0.0, 5.0), 60.0, 1e-12, "jump 1 fatigue");
        // After waiting out the 6-minute blue: fatigue 54.
        // Jump 2: blue max(6, 5.4) = 6; fatigue 54*6=324 -> cap 300.
        approx(blue_timer_min(54.0, 5.0), 6.0, 1e-12, "jump 2 blue");
        approx(
            fatigue_after_min(54.0, 5.0),
            300.0,
            1e-12,
            "jump 2 fatigue caps",
        );
        // Jump 3 at full fatigue: blue max(6, 30) -> cap 30.
        approx(blue_timer_min(300.0, 5.0), 30.0, 1e-12, "jump 3 blue caps");
        // Floor behavior: a hop of 0 ly still stamps the
        // 10-minute fatigue floor and 1-minute blue floor.
        approx(fatigue_after_min(0.0, 0.0), 10.0, 1e-12, "fatigue floor");
        approx(blue_timer_min(0.0, 0.0), 1.0, 1e-12, "blue floor");
        // Black Ops effective distance (25%): 8 ly flown
        // fatigues like 2 ly -> blue 3, fatigue 30.
        approx(blue_timer_min(0.0, 8.0 * 0.25), 3.0, 1e-12, "blops blue");
        approx(
            fatigue_after_min(0.0, 8.0 * 0.25),
            30.0,
            1e-12,
            "blops fatigue",
        );
    }

    fn test_node(id: i64, name: &str, region_id: i64, security: f32, x_ly: f64) -> SystemNode {
        SystemNode {
            system_id: id,
            name: name.to_string(),
            region_id,
            security,
            position_m: [x_ly * LIGHT_YEAR_METERS, 0.0, 0.0],
        }
    }

    #[test]
    fn cyno_legality_rejects_highsec_jspace_and_pochven() {
        let lowsec = test_node(1, "Low", 10_000_001, 0.3, 0.0);
        let nullsec = test_node(2, "Null", 10_000_001, -0.9, 0.0);
        let highsec = test_node(3, "High", 10_000_001, 0.9, 0.0);
        let edge_highsec = test_node(4, "Edge", 10_000_001, 0.45, 0.0);
        let edge_lowsec = test_node(5, "EdgeLow", 10_000_001, 0.449, 0.0);
        let jspace = test_node(6, "J123456", 11_000_001, -1.0, 0.0);
        let pochven = test_node(7, "Poch", POCHVEN_REGION_ID, -0.5, 0.0);
        assert!(is_cyno_legal(&lowsec));
        assert!(is_cyno_legal(&nullsec));
        assert!(is_cyno_legal(&edge_lowsec));
        assert!(!is_cyno_legal(&highsec));
        assert!(!is_cyno_legal(&edge_highsec), "0.45 true-sec is highsec");
        assert!(!is_cyno_legal(&jspace));
        assert!(!is_cyno_legal(&pochven));
        assert_eq!(cyno_refusal(&highsec), Some(CynoRefusal::HighSecurity));
        assert_eq!(cyno_refusal(&jspace), Some(CynoRefusal::WormholeSpace));
        assert_eq!(cyno_refusal(&pochven), Some(CynoRefusal::Pochven));
        assert_eq!(cyno_refusal(&lowsec), None);
    }

    /// Line universe: Origin(0) - MidA(5) - MidB(10) -
    /// Dest(15), all lowsec, plus a highsec system near
    /// Dest that must never be chosen as a midpoint.
    fn line_universe() -> UniverseGraph {
        UniverseGraph::from_parts(
            vec![
                test_node(1, "Origin", 10_000_001, 0.2, 0.0),
                test_node(2, "MidA", 10_000_001, 0.2, 5.0),
                test_node(3, "MidB", 10_000_001, 0.2, 10.0),
                test_node(4, "Dest", 10_000_001, 0.2, 15.0),
                test_node(5, "HighTrap", 10_000_001, 0.9, 12.0),
            ],
            vec![],
        )
    }

    fn carrier() -> JumpShip {
        JumpShip {
            base_range_ly: 3.5,
            base_fuel_per_ly: 3000.0,
            ship_fuel_bonus: 0.0,
            fatigue_factor: 1.0,
            jdc_level: 5, // 7 ly range
            jfc_level: 5,
        }
    }

    #[test]
    fn haul_feasibility_carried_jump_timers_lengthen_the_next_route() {
        let graph = line_universe();
        let picker = StarPicker::from_graph(&graph);
        let ship = carrier();
        let route = plan_route(&graph, &picker, 0, 3, &ship).expect("route exists");
        // Nothing carried: the same wait the planner itself reports.
        let (fresh, left) = chained_wait_min(&route, &ship, Timers::default());
        approx(fresh, route.total_wait_min, 1e-9, "fresh wait");
        let last = route.legs.last().expect("legs");
        approx(
            left.fatigue_min,
            last.fatigue_after_min,
            1e-9,
            "fatigue left",
        );
        approx(left.blue_min, last.blue_min, 1e-9, "cooldown left");
        assert!(left.blue_min > 0.0 && left.fatigue_min > left.blue_min);

        // Flying straight back starts on those timers: the cooldown is
        // waited out first, and fatigue makes every later wait longer.
        let back = plan_route(&graph, &picker, 3, 0, &ship).expect("route back");
        let (carried, _) = chained_wait_min(&back, &ship, left);
        assert!(
            carried > fresh + left.blue_min - 1e-9,
            "{carried} vs {fresh}"
        );

        // Time docked runs both timers down, never below zero.
        let rested = left.after(left.blue_min / 2.0);
        approx(rested.blue_min, left.blue_min / 2.0, 1e-9, "half waited");
        approx(
            rested.fatigue_min,
            left.fatigue_min - left.blue_min / 2.0,
            1e-9,
            "fatigue decays",
        );
        assert_eq!(left.after(1.0e9), Timers::default());
        // A nonsense duration changes nothing.
        for bad in [f64::NAN, f64::INFINITY, -5.0] {
            assert_eq!(left.after(bad), left);
        }
        // Fully rested, the way back costs what the way out did.
        let (again, _) = chained_wait_min(&back, &ship, left.after(1.0e9));
        approx(again, back.total_wait_min, 1e-9, "rested wait");
        // Negative carried timers are treated as none.
        let odd = Timers {
            fatigue_min: -3.0,
            blue_min: -1.0,
        };
        approx(
            chained_wait_min(&route, &ship, odd).0,
            fresh,
            1e-9,
            "clamped",
        );
    }

    #[test]
    fn multi_midpoint_route_chains_fuel_and_fatigue() {
        let graph = line_universe();
        let picker = StarPicker::from_graph(&graph);
        let route = plan_route(&graph, &picker, 0, 3, &carrier()).expect("route exists");
        // 7 ly range over 5-ly spacing: Origin->MidA->MidB->Dest.
        assert_eq!(route.legs.len(), 3);
        assert_eq!(
            route.legs.iter().map(|leg| leg.to).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "midpoints in order, highsec trap never used"
        );
        for leg in &route.legs {
            approx(leg.distance_ly, 5.0, 1e-9, "leg distance");
            assert_eq!(leg.fuel, 7_500, "5 ly * 3000 * 0.5 (JFC V)");
        }
        assert_eq!(route.total_fuel, 22_500);
        approx(route.total_ly, 15.0, 1e-9, "total ly");
        // Fatigue chain (worked example): leg1 blue 6 /
        // fatigue 60; leg2 blue 6 / fatigue capped 300.
        approx(route.legs[0].blue_min, 6.0, 1e-9, "leg1 blue");
        approx(route.legs[0].fatigue_after_min, 60.0, 1e-9, "leg1 fatigue");
        approx(route.legs[1].blue_min, 6.0, 1e-9, "leg2 blue");
        approx(route.legs[1].fatigue_after_min, 300.0, 1e-9, "leg2 fatigue");
        // Wait totals only the gaps between jumps: 6 + 6.
        approx(route.total_wait_min, 12.0, 1e-9, "wait between jumps");
        approx(route.final_fatigue_min, 300.0, 1e-9, "final fatigue");
    }

    #[test]
    fn direct_jump_when_in_range_and_refusals() {
        let graph = line_universe();
        let picker = StarPicker::from_graph(&graph);
        let direct = plan_route(&graph, &picker, 0, 1, &carrier()).expect("direct");
        assert_eq!(direct.legs.len(), 1);
        approx(direct.total_wait_min, 0.0, 1e-12, "no wait after arrival");

        // Highsec destination refused before any search.
        assert_eq!(
            plan_route(&graph, &picker, 0, 4, &carrier()),
            Err(PlanError::DestinationRefused(CynoRefusal::HighSecurity))
        );
        assert_eq!(
            plan_route(&graph, &picker, 0, 0, &carrier()),
            Err(PlanError::SameSystem)
        );
        assert_eq!(
            plan_route(&graph, &picker, 0, 99, &carrier()),
            Err(PlanError::UnknownSystem)
        );

        // JDC 0 carrier (3.5 ly) cannot cross 5-ly spacing.
        let short = JumpShip {
            jdc_level: 0,
            ..carrier()
        };
        assert_eq!(
            plan_route(&graph, &picker, 0, 3, &short),
            Err(PlanError::Unreachable)
        );
    }

    fn test_node_2d(
        id: i64,
        name: &str,
        region_id: i64,
        security: f32,
        x_ly: f64,
        y_ly: f64,
    ) -> SystemNode {
        SystemNode {
            system_id: id,
            name: name.to_string(),
            region_id,
            security,
            position_m: [x_ly * LIGHT_YEAR_METERS, y_ly * LIGHT_YEAR_METERS, 0.0],
        }
    }

    #[test]
    fn jove_regions_refuse_cynos_but_allow_jumping_out() {
        // P1-2: all three Jove regions refuse as cyno
        // targets even at null security.
        for region_id in JOVE_REGION_IDS {
            let jove = test_node(50, "JoveSys", region_id, -0.9, 0.0);
            assert!(is_jove_space(&jove));
            assert!(!is_cyno_legal(&jove), "region {region_id} must refuse");
            assert_eq!(cyno_refusal(&jove), Some(CynoRefusal::JoveSpace));
        }
        assert!(!CynoRefusal::JoveSpace.label().is_empty());

        // A Jove midpoint on the straight line must never
        // be chosen; the route detours through legal
        // midpoints instead. Jumping OUT of Jove space
        // (origin = pilot location, not a cyno target)
        // stays plannable.
        let graph = UniverseGraph::from_parts(
            vec![
                test_node(1, "Origin", 10_000_001, 0.2, 0.0),
                test_node(2, "JoveMid", 10_000_017, -0.5, 5.0),
                test_node(3, "Dest", 10_000_001, 0.2, 10.0),
                test_node_2d(4, "Detour", 10_000_001, 0.2, 5.0, 4.0),
            ],
            vec![],
        );
        let picker = StarPicker::from_graph(&graph);
        let route = plan_route(&graph, &picker, 0, 2, &carrier()).expect("detour route");
        assert!(
            route.legs.iter().all(|leg| leg.to != 1),
            "Jove midpoint used: {:?}",
            route.legs
        );
        assert_eq!(
            plan_route(&graph, &picker, 0, 1, &carrier()),
            Err(PlanError::DestinationRefused(CynoRefusal::JoveSpace))
        );
        let outbound = plan_route(&graph, &picker, 1, 2, &carrier()).expect("jump out of Jove");
        assert!(!outbound.legs.is_empty());
    }

    #[test]
    fn turnur_to_jove_destination_refused_on_real_universe() {
        // P1-2 on bundled data: PZP1-D is a real J7HZ-F
        // (region 10000017) system the shipped planner
        // happily routed into.
        let graph = UniverseGraph::bundled().expect("bundled");
        let picker = StarPicker::from_graph(&graph);
        let turnur = graph.index_of(30_002_086).expect("Turnur");
        let pzp = graph.index_of(30_001_449).expect("PZP1-D");
        assert_eq!(graph.node(pzp).expect("node").name, "PZP1-D");
        assert_eq!(
            plan_route(&graph, &picker, turnur, pzp, &carrier()),
            Err(PlanError::DestinationRefused(CynoRefusal::JoveSpace))
        );
    }

    #[test]
    fn sampled_real_routes_never_use_jove_midpoints() {
        // Bounded deterministic sample over the bundled
        // universe (kept small so debug runs stay fast):
        // no planned leg may land in a Jove region.
        let graph = UniverseGraph::bundled().expect("bundled");
        let picker = StarPicker::from_graph(&graph);
        let legal: Vec<u32> = graph
            .nodes()
            .iter()
            .enumerate()
            .filter(|(_, node)| is_cyno_legal(node))
            .map(|(index, _)| index as u32)
            .collect();
        let jump_freighter = JumpShip {
            base_range_ly: 5.0,
            base_fuel_per_ly: 3000.0,
            ship_fuel_bonus: 0.0,
            fatigue_factor: 0.10,
            jdc_level: 5,
            jfc_level: 5,
        };
        let mut planned = 0usize;
        for i in 0..12usize {
            let origin = legal[(i * 613) % legal.len()];
            let destination = legal[(i * 613 + 977) % legal.len()];
            if origin == destination {
                continue;
            }
            if let Ok(route) = plan_route_with_objective(
                &graph,
                &picker,
                origin,
                destination,
                &jump_freighter,
                PlanObjective::FewestJumps,
            ) {
                planned += 1;
                for leg in &route.legs {
                    let to = graph.node(leg.to).expect("leg target");
                    assert!(
                        !is_jove_space(to),
                        "route landed in Jove system {}",
                        to.name
                    );
                    assert!(is_cyno_legal(to), "route landed illegally in {}", to.name);
                }
            }
        }
        assert!(planned >= 6, "sample planned only {planned} routes");
    }

    #[test]
    fn objectives_diverge_fewest_jumps_vs_least_fuel() {
        // Geometry: A(0,0) -> D(16,0), range 10 ly. The
        // off-axis midpoint B(8,4) gives 2 jumps of ~8.94
        // ly (17.9 total); the on-axis pair gives 3 jumps
        // totaling 16.0 ly. Fewest jumps must take B,
        // least fuel must take the pair.
        let graph = UniverseGraph::from_parts(
            vec![
                test_node_2d(1, "A", 10_000_001, 0.2, 0.0, 0.0),
                test_node_2d(2, "B", 10_000_001, 0.2, 8.0, 4.0),
                test_node_2d(3, "C1", 10_000_001, 0.2, 5.3, 0.0),
                test_node_2d(4, "C2", 10_000_001, 0.2, 10.7, 0.0),
                test_node_2d(5, "D", 10_000_001, 0.2, 16.0, 0.0),
            ],
            vec![],
        );
        let picker = StarPicker::from_graph(&graph);
        let ship = JumpShip {
            base_range_ly: 10.0,
            base_fuel_per_ly: 1000.0,
            ship_fuel_bonus: 0.0,
            fatigue_factor: 1.0,
            jdc_level: 0,
            jfc_level: 0,
        };
        let fewest =
            plan_route_with_objective(&graph, &picker, 0, 4, &ship, PlanObjective::FewestJumps)
                .expect("fewest route");
        assert_eq!(fewest.legs.len(), 2, "fewest jumps takes the B shortcut");
        let least =
            plan_route_with_objective(&graph, &picker, 0, 4, &ship, PlanObjective::LeastFuel)
                .expect("least-fuel route");
        assert_eq!(least.legs.len(), 3, "least fuel takes the on-axis pair");
        assert!(least.total_ly < fewest.total_ly);
        assert!(least.total_fuel < fewest.total_fuel);
    }

    #[test]
    fn turnur_lowsec_is_cyno_legal_in_real_universe() {
        let graph = UniverseGraph::bundled().expect("bundled");
        let turnur = graph
            .node(graph.index_of(30_002_086).expect("Turnur present"))
            .expect("node");
        assert_eq!(turnur.name, "Turnur");
        assert!(turnur.security < CYNO_MAX_SECURITY, "Turnur is lowsec");
        assert!(is_cyno_legal(turnur));
        let jita = graph
            .node(graph.index_of(30_000_142).expect("Jita present"))
            .expect("node");
        assert!(!is_cyno_legal(jita), "Jita is highsec");
    }
}
