//! Odds of losing a ship on a gate trip, and routes that
//! trade time for safety.
//!
//! The table in `assets/risk/trip_risk.psv` was fitted on
//! public loss records and hourly jump counts (see
//! `docs/trip-risk.md`). It gives, for every gate system
//! and part of the day, the chance that one arriving ship
//! is destroyed at a gate there. Public hourly kills and
//! jumps sharpen it when they are available; without them
//! the table stands alone.
//!
//! What is measured and what is assumed:
//! - Losses per jump over all passing ships are measured.
//! - Which hull and cargo gets killed is measured.
//! - Which hulls pass is NOT public. The share of traffic
//!   per hull is an assumption, so a hull's odds carry a
//!   range ([`Odds::low`], [`Odds::high`]). It cancels out
//!   when two routes are compared for the same ship.
//!
//! Pure domain code: no network, no clock, no UI. Every
//! tracing line uses the `[STARMAP]` tag.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{Arc, OnceLock};

const BUNDLED: &str = include_str!("../../assets/risk/trip_risk.psv");
/// Day parts of four hours in the bundled table.
const BLOCKS: usize = 6;
/// Table hours run from `:52` to `:52`, the edges of the
/// window behind the public hourly counts.
const HOUR_OFFSET_SECS: i64 = 52 * 60;
/// Public counts older than this no longer describe the
/// hour being flown.
pub const ACTIVITY_MAX_AGE_SECS: i64 = 2 * 3600;
/// Extra per-jump terms, in table order.
const TERMS: usize = 11;

/// Hull groups the odds distinguish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Hull {
    Small,
    Destroyer,
    Cruiser,
    Battlecruiser,
    Battleship,
    #[default]
    Hauler,
    BlockadeRunner,
    DeepSpaceTransport,
    Freighter,
    Industrial,
    Capital,
}

impl Hull {
    pub const ALL: [Hull; 11] = [
        Hull::Small,
        Hull::Destroyer,
        Hull::Cruiser,
        Hull::Battlecruiser,
        Hull::Battleship,
        Hull::Hauler,
        Hull::BlockadeRunner,
        Hull::DeepSpaceTransport,
        Hull::Freighter,
        Hull::Industrial,
        Hull::Capital,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Hull::Small => "Frigate or shuttle",
            Hull::Destroyer => "Destroyer",
            Hull::Cruiser => "Cruiser",
            Hull::Battlecruiser => "Battlecruiser",
            Hull::Battleship => "Battleship",
            Hull::Hauler => "Hauler",
            Hull::BlockadeRunner => "Blockade runner",
            Hull::DeepSpaceTransport => "Deep space transport",
            Hull::Freighter => "Freighter",
            Hull::Industrial => "Mining ship",
            Hull::Capital => "Capital",
        }
    }

    /// Key used in the bundled table.
    fn key(self) -> &'static str {
        match self {
            Hull::Small => "small",
            Hull::Destroyer => "destroyer",
            Hull::Cruiser => "cruiser",
            Hull::Battlecruiser => "battlecruiser",
            Hull::Battleship => "battleship",
            Hull::Hauler => "hauler",
            Hull::BlockadeRunner => "blockade",
            Hull::DeepSpaceTransport => "dst",
            Hull::Freighter => "freighter",
            Hull::Industrial => "industrial",
            Hull::Capital => "capital",
        }
    }

    /// Column of the per-system victim mix.
    fn group(self) -> usize {
        match self {
            Hull::Small | Hull::Destroyer => 0,
            Hull::Cruiser | Hull::Battlecruiser | Hull::Battleship | Hull::Capital => 1,
            Hull::Hauler | Hull::BlockadeRunner | Hull::DeepSpaceTransport | Hull::Industrial => 2,
            Hull::Freighter => 3,
        }
    }

    /// Estimated minutes for one system: align, warp,
    /// gate. Flown by hand, not on autopilot.
    pub fn minutes_per_jump(self) -> f64 {
        match self {
            Hull::Small => 0.7,
            Hull::Destroyer => 0.8,
            Hull::Cruiser | Hull::BlockadeRunner => 0.9,
            Hull::Battlecruiser | Hull::Hauler => 1.1,
            Hull::DeepSpaceTransport | Hull::Industrial => 1.3,
            Hull::Battleship => 1.4,
            Hull::Capital => 2.0,
            Hull::Freighter => 2.3,
        }
    }
}

/// Security band of a system as gates enforce it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Band {
    High,
    Low,
    Null,
}

/// Chance of loss with the range the hull assumption
/// leaves open. All three are probabilities.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Odds {
    pub low: f64,
    pub mid: f64,
    pub high: f64,
}

impl Odds {
    fn scaled(rate: f64, spread: f64) -> Self {
        Self {
            low: (rate / spread).clamp(0.0, 0.95),
            mid: rate.clamp(0.0, 0.95),
            high: (rate * spread).clamp(0.0, 0.95),
        }
    }

    /// Chance that at least one of two independent
    /// passages ends in a loss.
    fn then(self, next: Odds) -> Self {
        let both = |a: f64, b: f64| 1.0 - (1.0 - a) * (1.0 - b);
        Self {
            low: both(self.low, next.low),
            mid: both(self.mid, next.mid),
            high: both(self.high, next.high),
        }
    }
}

/// How much worse a safe-looking trip can turn out because a
/// new camp opened after the table was fitted. Nothing below
/// 1 in 100, double from 1 in 300: in two test periods such
/// planned trips were lost 1.2 to 3.1 times as often as said
/// (`docs/trip-risk.md`).
fn unseen_camps(chance: f64) -> f64 {
    let safer = (0.01 / chance.max(1e-12)).ln() / 3f64.ln();
    1.0 + safer.clamp(0.0, 1.0)
}

/// "1 in 240", rounded to two significant figures.
pub fn one_in(chance: f64) -> String {
    if !(chance.is_finite() && chance > 0.0) {
        return "no recorded losses".to_string();
    }
    let n = 1.0 / chance;
    if n >= 1_000_000.0 {
        return "less than 1 in 1,000,000".to_string();
    }
    let step = 10f64.powf(n.log10().floor() - 1.0).max(1.0);
    let n = ((n / step).round() * step).max(1.0) as i64;
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("1 in {out}")
}

/// Public hourly counts for every system, as ESI returns
/// them. Each count covers about two hours of play.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    pub observed_unix: i64,
    /// System id to (ships, pods) destroyed.
    pub kills: HashMap<i64, (u32, u32)>,
    /// System id to arriving ships.
    pub jumps: HashMap<i64, u32>,
}

impl Activity {
    pub fn usable(&self, at_unix: i64) -> bool {
        !self.jumps.is_empty() && (at_unix - self.observed_unix).abs() <= ACTIVITY_MAX_AGE_SECS
    }
}

#[derive(Debug, Clone)]
struct Row {
    band: Band,
    /// Low security between two high-security exits, or
    /// null security next to low: where camps gather.
    gateway: bool,
    /// Natural log of losses per arriving ship, by day part.
    log_rate: [f32; BLOCKS],
    /// Usual arrivals an hour, by day part.
    jumps: [f32; BLOCKS],
    usual_ships: f32,
    usual_pods: f32,
    /// Share of victims per hull group.
    victims: [f32; 4],
}

#[derive(Debug, Clone)]
struct HullRow {
    /// Share of the hull within its victim group.
    within: [f64; 3],
    /// Assumed share of all jumps.
    traffic: [f64; 3],
    spread: f64,
}

/// The fitted table and the coefficients that apply it.
#[derive(Debug, Clone)]
pub struct TripRisk {
    pub trained_from: String,
    pub trained_to: String,
    rows: HashMap<i64, Row>,
    live: [[f64; TERMS]; 3],
    offline: [[f64; TERMS]; 3],
    centre: [f64; 3],
    hulls: HashMap<&'static str, HullRow>,
    cargo_edges: Vec<f64>,
    cargo: HashMap<&'static str, Vec<f64>>,
}

/// What is being flown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trip {
    pub hull: Hull,
    /// ISK aboard, outside the fitting.
    pub cargo_isk: f64,
    /// ISK of the hull and its fitting.
    pub ship_isk: f64,
    /// What one hour of the pilot's time is worth, in ISK.
    pub hour_isk: f64,
    pub depart_unix: i64,
}

/// One entered system of a planned route.
#[derive(Debug, Clone, PartialEq)]
pub struct Leg {
    pub system_id: i64,
    pub odds: Odds,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub origin_id: i64,
    pub legs: Vec<Leg>,
    pub minutes: f64,
    pub odds: Odds,
    /// Expected ISK lost plus the ISK value of the time.
    pub cost_isk: f64,
}

impl Plan {
    /// The most dangerous entered system.
    pub fn worst(&self) -> Option<&Leg> {
        self.legs
            .iter()
            .max_by(|a, b| a.odds.mid.total_cmp(&b.odds.mid))
    }
}

/// The three answers a pilot chooses between. They can be
/// the same route.
#[derive(Debug, Clone, PartialEq)]
pub struct Plans {
    pub fastest: Plan,
    pub best: Plan,
    pub safest: Plan,
    /// The hourly public counts were fresh and used.
    pub live: bool,
}

/// A place in the gate network as this module needs it.
#[derive(Debug, Clone, Copy)]
pub struct Place {
    pub system_id: i64,
}

impl TripRisk {
    /// The bundled table, parsed once.
    pub fn shared() -> Option<Arc<Self>> {
        static TABLE: OnceLock<Option<Arc<TripRisk>>> = OnceLock::new();
        TABLE
            .get_or_init(|| match Self::parse(BUNDLED) {
                Ok(table) => {
                    tracing::debug!("[STARMAP] trip risk table ready systems={}", table.len());
                    Some(Arc::new(table))
                }
                Err(error) => {
                    tracing::warn!("[STARMAP] trip risk table unusable: {error}");
                    None
                }
            })
            .clone()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn parse(body: &str) -> Result<Self, String> {
        let mut out = Self {
            trained_from: String::new(),
            trained_to: String::new(),
            rows: HashMap::new(),
            live: [[0.0; TERMS]; 3],
            offline: [[0.0; TERMS]; 3],
            centre: [0.0; 3],
            hulls: HashMap::new(),
            cargo_edges: Vec::new(),
            cargo: HashMap::new(),
        };
        let hull_key = |key: &str| Hull::ALL.iter().map(|h| h.key()).find(|k| *k == key);
        for (number, line) in body.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = |what: &str| format!("line {}: {what}", number + 1);
            let cells: Vec<&str> = line.split('|').collect();
            let numbers = |from: usize| -> Result<Vec<f64>, String> {
                cells
                    .get(from..)
                    .unwrap_or_default()
                    .iter()
                    .map(|c| c.parse::<f64>().map_err(|_| bad("not a number")))
                    .collect()
            };
            match cells[0] {
                "trained" => {
                    out.trained_from = cells.get(1).copied().unwrap_or_default().to_string();
                    out.trained_to = cells.get(2).copied().unwrap_or_default().to_string();
                }
                "centre" => {
                    out.centre = numbers(1)?.try_into().map_err(|_| bad("three bands"))?;
                }
                kind @ ("live" | "offline") => {
                    let band: usize = cells
                        .get(1)
                        .and_then(|c| c.parse().ok())
                        .filter(|b| *b < 3)
                        .ok_or_else(|| bad("band"))?;
                    let terms: [f64; TERMS] =
                        numbers(2)?.try_into().map_err(|_| bad("term count"))?;
                    if kind == "live" {
                        out.live[band] = terms;
                    } else {
                        out.offline[band] = terms;
                    }
                }
                "hull" => {
                    let key = cells
                        .get(1)
                        .and_then(|c| hull_key(c))
                        .ok_or_else(|| bad("hull"))?;
                    let v = numbers(2)?;
                    if v.len() != 7 {
                        return Err(bad("hull columns"));
                    }
                    out.hulls.insert(
                        key,
                        HullRow {
                            within: [v[0], v[1], v[2]],
                            traffic: [v[3], v[4], v[5]],
                            spread: v[6],
                        },
                    );
                }
                "cargo_edges" => out.cargo_edges = numbers(1)?,
                "cargo" => {
                    let key = cells
                        .get(1)
                        .and_then(|c| hull_key(c))
                        .ok_or_else(|| bad("hull"))?;
                    out.cargo.insert(key, numbers(2)?);
                }
                _ => {
                    let id: i64 = cells[0].parse().map_err(|_| bad("system"))?;
                    let v = numbers(2)?;
                    if v.len() != 2 * BLOCKS + 6 {
                        return Err(bad("system columns"));
                    }
                    let gateway = cells[1].ends_with('*');
                    let band = match cells[1].trim_end_matches('*') {
                        "H" => Band::High,
                        "L" => Band::Low,
                        "N" => Band::Null,
                        _ => return Err(bad("security")),
                    };
                    let block = |from: usize, scale: f64| {
                        std::array::from_fn::<f32, BLOCKS, _>(|i| (v[from + i] * scale) as f32)
                    };
                    out.rows.insert(
                        id,
                        Row {
                            band,
                            gateway,
                            log_rate: block(0, 0.01),
                            jumps: block(BLOCKS, 1.0),
                            usual_ships: v[2 * BLOCKS] as f32,
                            usual_pods: v[2 * BLOCKS + 1] as f32,
                            victims: std::array::from_fn(|i| {
                                (v[2 * BLOCKS + 2 + i] * 0.001) as f32
                            }),
                        },
                    );
                }
            }
        }
        let complete = !out.rows.is_empty()
            && Hull::ALL.iter().all(|h| out.hulls.contains_key(h.key()))
            && out
                .cargo
                .values()
                .all(|m| m.len() == out.cargo_edges.len() + 1);
        if complete {
            Ok(out)
        } else {
            Err("table is incomplete".to_string())
        }
    }

    /// Chance that one arriving ship of any kind is lost at
    /// a gate of this system. `None` = no gate system.
    pub fn any_ship(&self, system_id: i64, at_unix: i64, seen: Option<&Activity>) -> Option<f64> {
        let row = self.rows.get(&system_id)?;
        let band = row.band as usize;
        let hour = (at_unix - HOUR_OFFSET_SECS).rem_euclid(86_400) / 3600;
        let block = hour as usize / (24 / BLOCKS);
        let base = f64::from(row.log_rate[block]);
        let usual = f64::from(row.jumps[block]);
        let mut x = [0.0; TERMS];
        x[0] = 1.0;
        x[1] = (base - self.centre[band]).clamp(-6.0, 6.0);
        x[2] = (usual + 0.1).ln() - 3.0;
        if row.gateway {
            x[3] = 1.0;
            x[4] = x[1];
        }
        let k = match seen.filter(|s| s.usable(at_unix)) {
            None => &self.offline[band],
            Some(seen) => {
                let (ships, pods) = seen.kills.get(&system_id).copied().unwrap_or_default();
                let (ships, pods) = (f64::from(ships), f64::from(pods));
                let jumps = f64::from(seen.jumps.get(&system_id).copied().unwrap_or_default());
                x[5] = ((ships + 1.0) / (f64::from(row.usual_ships) + 1.0)).ln();
                x[6] = ((pods + 1.0) / (f64::from(row.usual_pods) + 1.0)).ln();
                x[7] = ((jumps + 1.0) / (2.0 * usual + 1.0)).ln().clamp(-3.0, 3.0);
                x[8] = f64::from(u8::from(ships == 0.0 && pods == 0.0));
                x[9] = x[5] * x[1];
                x[10] = (pods / (ships + 1.0)).clamp(0.0, 2.0);
                &self.live[band]
            }
        };
        let adjust: f64 = k.iter().zip(x).map(|(k, x)| k * x).sum();
        Some((adjust.clamp(-6.0, 6.0) + base).exp().min(0.95))
    }

    /// The same chance for one hull and cargo value.
    pub fn for_trip(&self, system_id: i64, trip: &Trip, seen: Option<&Activity>) -> Option<Odds> {
        let row = self.rows.get(&system_id)?;
        let any = self.any_ship(system_id, trip.depart_unix, seen)?;
        let hull = self.hulls.get(trip.hull.key())?;
        let band = row.band as usize;
        let victims = f64::from(row.victims[trip.hull.group()]) * hull.within[band];
        let mut rate = any * victims / hull.traffic[band].max(1e-6);
        // Only high-security attackers choose by cargo: they
        // lose their own ships doing it.
        if row.band == Band::High {
            if let Some(by_value) = self.cargo.get(trip.hull.key()) {
                rate *= self.cargo_factor(by_value, trip.cargo_isk);
            }
        }
        Some(Odds::scaled(rate, hull.spread))
    }

    /// Interpolates between the middles of the value bands,
    /// so one more ISK never makes a step.
    fn cargo_factor(&self, by_value: &[f64], isk: f64) -> f64 {
        let x = isk.max(1e5).ln();
        let last = self.cargo_edges.len();
        let middle = |i: usize| -> f64 {
            let low = if i == 0 {
                self.cargo_edges[0] / 10.0
            } else {
                self.cargo_edges[i - 1]
            };
            let high = if i == last {
                self.cargo_edges[last - 1] * 4.0
            } else {
                self.cargo_edges[i]
            };
            (low.ln() + high.ln()) / 2.0
        };
        if x <= middle(0) {
            return by_value[0];
        }
        for i in 1..=last {
            let (a, b) = (middle(i - 1), middle(i));
            if x <= b {
                let t = (x - a) / (b - a);
                return by_value[i - 1] + t * (by_value[i] - by_value[i - 1]);
            }
        }
        by_value[last]
    }

    /// Fastest, best-value and safest routes. `places` and
    /// `gates` come from the universe graph (gates are
    /// undirected index pairs); `blocked` systems are never
    /// entered.
    pub fn plan(
        &self,
        places: &[Place],
        gates: &[(u32, u32)],
        (from, to): (i64, i64),
        trip: &Trip,
        seen: Option<&Activity>,
        blocked: &dyn Fn(i64) -> bool,
    ) -> Option<Plans> {
        let find = |id: i64| places.iter().position(|p| p.system_id == id);
        let (start, goal) = (find(from)?, find(to)?);
        let odds: Vec<Option<Odds>> = places
            .iter()
            .map(|p| {
                let closed = blocked(p.system_id)
                    || (trip.hull == Hull::Capital
                        && self
                            .rows
                            .get(&p.system_id)
                            .is_some_and(|r| r.band == Band::High));
                (!closed)
                    .then(|| self.for_trip(p.system_id, trip, seen))
                    .flatten()
            })
            .collect();
        let mut next = vec![Vec::new(); places.len()];
        for &(a, b) in gates {
            if (a as usize) < places.len() && (b as usize) < places.len() {
                next[a as usize].push(b as usize);
                next[b as usize].push(a as usize);
            }
        }
        for list in &mut next {
            list.sort_unstable();
            list.dedup();
        }
        let minutes = trip.hull.minutes_per_jump();
        let value = (trip.ship_isk + trip.cargo_isk).max(0.0);
        let minute_isk = (trip.hour_isk / 60.0).max(1.0);
        let route = |per_minute: f64, per_loss: f64| {
            let path = shortest(&next, start, goal, |i| {
                odds[i].map(|o| minutes * per_minute - (1.0 - o.mid).ln() * per_loss)
            })?;
            let mut total = Odds::default();
            let legs: Vec<Leg> = path
                .iter()
                .skip(1)
                .filter_map(|&i| {
                    let odds = odds[i]?;
                    total = total.then(odds);
                    Some(Leg {
                        system_id: places[i].system_id,
                        odds,
                    })
                })
                .collect();
            total.high = (total.high * unseen_camps(total.mid)).min(0.95);
            let spent = legs.len() as f64 * minutes;
            Some(Plan {
                origin_id: from,
                minutes: spent,
                odds: total,
                cost_isk: total.mid * value + spent * minute_isk,
                legs,
            })
        };
        // The small second weight only breaks ties.
        let fastest = route(1.0, 1e-3)?;
        let safest = route(1e-6, 1.0)?;
        let best = route(minute_isk, value.max(1.0))?;
        tracing::debug!(
            "[STARMAP] trip planned jumps fastest={} best={} safest={}",
            fastest.legs.len(),
            best.legs.len(),
            safest.legs.len()
        );
        Some(Plans {
            fastest,
            best,
            safest,
            live: seen.is_some_and(|s| s.usable(trip.depart_unix)),
        })
    }
}

#[derive(PartialEq)]
struct Step(f64, usize);
impl Eq for Step {}
impl PartialOrd for Step {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Step {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: `BinaryHeap` pops the cheapest first.
        other.0.total_cmp(&self.0).then(other.1.cmp(&self.1))
    }
}

/// Cheapest path where cost is paid on entering a node.
/// `enter` returns `None` for places that stay closed.
fn shortest(
    next: &[Vec<usize>],
    start: usize,
    goal: usize,
    enter: impl Fn(usize) -> Option<f64>,
) -> Option<Vec<usize>> {
    let mut best = vec![f64::INFINITY; next.len()];
    let mut from = vec![usize::MAX; next.len()];
    let mut queue = BinaryHeap::from([Step(0.0, start)]);
    best[start] = 0.0;
    while let Some(Step(cost, here)) = queue.pop() {
        if here == goal {
            let mut path = vec![goal];
            while let Some(&last) = path.last().filter(|&&p| p != start) {
                path.push(from[last]);
            }
            path.reverse();
            return Some(path);
        }
        if cost > best[here] {
            continue;
        }
        for &there in &next[here] {
            let Some(step) = enter(there) else { continue };
            let total = cost + step.max(0.0);
            if total < best[there] {
                best[there] = total;
                from[there] = here;
                queue.push(Step(total, there));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const JITA: i64 = 30_000_142;
    const UEDAMA: i64 = 30_002_768;
    const TAMA: i64 = 30_002_813;
    /// A September evening, inside the table's own period.
    const EVENING: i64 = 1_789_934_400;

    fn trip(hull: Hull, cargo_isk: f64) -> Trip {
        Trip {
            hull,
            cargo_isk,
            ship_isk: 100e6,
            hour_isk: 100e6,
            depart_unix: EVENING,
        }
    }

    fn table() -> Arc<TripRisk> {
        TripRisk::shared().expect("bundled table")
    }

    #[test]
    fn bundled_table_covers_the_gate_network_and_orders_known_places() {
        let table = table();
        let graph = crate::starmap::UniverseGraph::bundled().unwrap();
        for &(a, b) in graph.gates() {
            for end in [a, b] {
                let system = graph.nodes()[end as usize].system_id;
                assert!(table.any_ship(system, EVENING, None).is_some(), "{system}");
            }
        }
        let odds = |id| table.any_ship(id, EVENING, None).unwrap();
        assert!(odds(JITA) < odds(UEDAMA));
        assert!(odds(UEDAMA) < odds(TAMA));
        assert!(odds(TAMA) < 0.2);
    }

    #[test]
    fn cargo_matters_where_attackers_lose_their_ships_and_not_elsewhere() {
        let table = table();
        let at = |id, cargo| {
            table
                .for_trip(id, &trip(Hull::Hauler, cargo), None)
                .unwrap()
                .mid
        };
        let mut last = 0.0;
        for cargo in [0.0, 1e6, 3e7, 3e8, 2e9, 1e10] {
            let now = at(UEDAMA, cargo);
            assert!(now >= last, "cargo {cargo}");
            last = now;
        }
        assert!(last > 5.0 * at(UEDAMA, 0.0));
        assert_eq!(at(TAMA, 0.0), at(TAMA, 1e10));
    }

    #[test]
    fn fresh_counts_move_the_odds_and_old_ones_do_not() {
        let table = table();
        let counts = |age: i64, ships: u32| Activity {
            observed_unix: EVENING - age,
            kills: HashMap::from([(TAMA, (ships, ships / 2))]),
            jumps: HashMap::from([(TAMA, 200)]),
        };
        let base = table.any_ship(TAMA, EVENING, None).unwrap();
        let busy = table
            .any_ship(TAMA, EVENING, Some(&counts(60, 40)))
            .unwrap();
        let calm = table.any_ship(TAMA, EVENING, Some(&counts(60, 0))).unwrap();
        assert!(calm < base && base < busy);
        let old = counts(ACTIVITY_MAX_AGE_SECS + 1, 40);
        assert_eq!(table.any_ship(TAMA, EVENING, Some(&old)).unwrap(), base);
    }

    #[test]
    fn plans_trade_time_for_safety_in_order() {
        let table = table();
        let graph = crate::starmap::UniverseGraph::bundled().unwrap();
        let places: Vec<Place> = graph
            .nodes()
            .iter()
            .map(|n| Place {
                system_id: n.system_id,
            })
            .collect();
        let amarr = graph.resolve_system("Amarr").unwrap();
        for hull in Hull::ALL.into_iter().filter(|h| *h != Hull::Capital) {
            let plans = table
                .plan(
                    &places,
                    graph.gates(),
                    (JITA, amarr),
                    &trip(hull, 1e9),
                    None,
                    &|_| false,
                )
                .unwrap();
            let (fast, best, safe) = (&plans.fastest, &plans.best, &plans.safest);
            assert!(fast.minutes <= best.minutes && best.minutes <= safe.minutes);
            assert!(safe.odds.mid <= best.odds.mid && best.odds.mid <= fast.odds.mid);
            let slack = 1.0 + 1e-6;
            assert!(
                best.cost_isk <= fast.cost_isk * slack && best.cost_isk <= safe.cost_isk * slack
            );
            assert!(best.odds.low < best.odds.mid && best.odds.mid < best.odds.high);
            assert!(!plans.live);
        }
        // Gates do not let capital ships into high security.
        let capital = trip(Hull::Capital, 0.0);
        assert!(table
            .plan(
                &places,
                graph.gates(),
                (JITA, amarr),
                &capital,
                None,
                &|_| false
            )
            .is_none());
    }

    /// `scripts/trip_risk/reference.py` writes the same odds
    /// from the code that fitted and scored the table.
    #[test]
    fn odds_match_the_code_that_was_scored() {
        let reference: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/trip_risk_reference.json"
        ))
        .unwrap();
        let number = |v: &serde_json::Value, key: &str| v[key].as_i64().unwrap();
        let rows = reference["rows"].as_array().unwrap();
        let mut seen = Activity {
            observed_unix: number(&reference, "seen"),
            ..Activity::default()
        };
        for row in rows {
            let id = number(row, "id");
            let kills = (number(row, "ships") as u32, number(row, "pods") as u32);
            seen.kills.insert(id, kills);
            seen.jumps.insert(id, number(row, "jumps") as u32);
        }
        let (table, at) = (table(), number(&reference, "unix"));
        assert!(rows.len() > 40);
        for row in rows {
            for (key, seen) in [("live", Some(&seen)), ("offline", None)] {
                let got = table.any_ship(number(row, "id"), at, seen).unwrap();
                let want = row[key].as_f64().unwrap();
                assert!((got / want).ln().abs() < 0.03, "{got} against {want}");
            }
        }
    }

    #[test]
    fn odds_read_in_two_figures() {
        for (chance, text) in [
            (0.01, "1 in 100"),
            (1.0 / 237.0, "1 in 240"),
            (1.0 / 22_471.0, "1 in 22,000"),
            (0.4, "1 in 3"),
            (0.0, "no recorded losses"),
            (1e-9, "less than 1 in 1,000,000"),
        ] {
            assert_eq!(one_in(chance), text);
        }
    }

    #[test]
    fn only_safe_looking_trips_carry_the_camp_allowance() {
        assert_eq!(unseen_camps(0.05), 1.0);
        assert_eq!(unseen_camps(0.01), 1.0);
        assert!((unseen_camps(1.0 / 300.0) - 2.0).abs() < 1e-9);
        assert_eq!(unseen_camps(0.0), 2.0);
        assert!(unseen_camps(1.0 / 200.0) > 1.5);
    }

    #[test]
    fn a_damaged_table_is_refused() {
        assert!(TripRisk::parse("").is_err());
        assert!(TripRisk::parse("30000142|H|1|2").is_err());
        let cut = BUNDLED.replace("hull|freighter|", "# ");
        assert!(TripRisk::parse(&cut).is_err());
    }
}
