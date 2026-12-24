//! Trip risk panel state: what is flown, when, and the
//! cached answer. The maths lives in
//! `crate::starmap::trip_risk`; this file only gathers
//! inputs, keeps the public hourly counts, and turns a
//! chosen plan into an ordinary gate route.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::config::EveConfig;
use crate::exploration::router::{Route, RouteCost, RouteStep, RouteVia};
use crate::starmap::intel_fusion::{
    parse_system_kills, system_kills_url, KillsTransport, SystemKills,
};
use crate::starmap::trip_risk::{Activity, Hull, Place, Plan, Plans, Trip, TripRisk};
use crate::starmap::UniverseGraph;

const MILLION: f64 = 1e6;

/// Which of the three answers is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Choice {
    Fastest,
    #[default]
    Best,
    Safest,
}

impl Choice {
    pub const ALL: [Choice; 3] = [Choice::Fastest, Choice::Best, Choice::Safest];

    pub fn label(self) -> &'static str {
        match self {
            Choice::Fastest => "Fastest",
            Choice::Best => "Best trade",
            Choice::Safest => "Safest",
        }
    }

    pub fn of(self, plans: &Plans) -> &Plan {
        match self {
            Choice::Fastest => &plans.fastest,
            Choice::Best => &plans.best,
            Choice::Safest => &plans.safest,
        }
    }
}

/// Session-only inputs and results. Nothing here is saved,
/// and the public lookups carry no route or pilot.
#[derive(Debug)]
pub struct TripRiskState {
    pub hull: Hull,
    /// Values as typed, in millions of ISK.
    pub cargo_m: f64,
    pub ship_m: f64,
    pub hour_m: f64,
    /// EVE hour to leave at; `None` leaves now.
    pub depart_hour: Option<u32>,
    pub choice: Choice,
    /// The panel is open, so fresh public counts are worth a request.
    pub wanted: bool,
    pub in_flight: bool,
    pub lookup_failed: bool,
    activity: Option<Arc<Activity>>,
    answer: Option<(u64, Option<Arc<Plans>>)>,
}

impl Default for TripRiskState {
    fn default() -> Self {
        Self {
            hull: Hull::default(),
            cargo_m: 100.0,
            ship_m: usual_ship_m(Hull::default()),
            hour_m: 100.0,
            depart_hour: None,
            choice: Choice::default(),
            wanted: false,
            in_flight: false,
            lookup_failed: false,
            activity: None,
            answer: None,
        }
    }
}

/// Starting value of a fitted hull in millions of ISK: the
/// median of gate losses from May to September 2026, rounded.
pub fn usual_ship_m(hull: Hull) -> f64 {
    match hull {
        Hull::Small => 20.0,
        Hull::Destroyer => 40.0,
        Hull::Cruiser => 70.0,
        Hull::Battlecruiser => 110.0,
        Hull::Battleship => 270.0,
        Hull::Hauler => 8.0,
        Hull::BlockadeRunner => 140.0,
        Hull::DeepSpaceTransport => 210.0,
        Hull::Freighter => 1_700.0,
        Hull::Industrial => 80.0,
        Hull::Capital => 3_700.0,
    }
}

impl TripRiskState {
    /// Switching hull brings that hull's usual value along.
    pub fn set_hull(&mut self, hull: Hull) {
        if self.hull != hull {
            self.hull = hull;
            self.ship_m = usual_ship_m(hull);
        }
    }

    pub fn depart_unix(&self, now: i64) -> i64 {
        match self.depart_hour {
            None => now,
            Some(hour) => {
                let at = now - now.rem_euclid(86_400) + i64::from(hour) * 3600 + 1800;
                if at < now {
                    at + 86_400
                } else {
                    at
                }
            }
        }
    }

    pub fn land(&mut self, result: Result<Activity, String>) {
        self.in_flight = false;
        match result {
            Ok(activity) => {
                self.lookup_failed = false;
                self.activity = Some(Arc::new(activity));
            }
            Err(message) => {
                tracing::warn!("[STARMAP] trip risk counts unavailable: {message}");
                self.lookup_failed = true;
            }
        }
    }

    /// Whether the public counts apply to the chosen departure.
    pub fn counts_apply(&self, now: i64) -> bool {
        let at = self.depart_unix(now);
        self.activity.as_ref().is_some_and(|a| a.usable(at))
    }

    /// The plans for these endpoints, worked out only when an
    /// input changes or ten minutes pass.
    pub fn plans(
        &mut self,
        graph: &UniverseGraph,
        from: i64,
        to: i64,
        now: i64,
    ) -> Option<Arc<Plans>> {
        let table = TripRisk::shared()?;
        let trip = Trip {
            hull: self.hull,
            cargo_isk: self.cargo_m.max(0.0) * MILLION,
            ship_isk: self.ship_m.max(0.0) * MILLION,
            hour_isk: self.hour_m.max(0.0) * MILLION,
            depart_unix: self.depart_unix(now),
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (from, to, self.hull).hash(&mut hasher);
        for value in [trip.cargo_isk, trip.ship_isk, trip.hour_isk] {
            value.to_bits().hash(&mut hasher);
        }
        trip.depart_unix.div_euclid(600).hash(&mut hasher);
        self.activity
            .as_ref()
            .map(|a| a.observed_unix)
            .hash(&mut hasher);
        (std::ptr::from_ref(graph) as usize, graph.nodes().len()).hash(&mut hasher);
        let key = hasher.finish();
        if let Some((_, answer)) = self.answer.as_ref().filter(|(k, _)| *k == key) {
            return answer.clone();
        }
        let places: Vec<Place> = graph
            .nodes()
            .iter()
            .map(|n| Place {
                system_id: n.system_id,
            })
            .collect();
        let answer = table
            .plan(
                &places,
                graph.gates(),
                (from, to),
                &trip,
                self.activity.as_deref(),
                &|_| false,
            )
            .map(Arc::new);
        self.answer = Some((key, answer.clone()));
        answer
    }
}

/// A chosen plan as an ordinary gate route, so the itinerary,
/// copy and waypoint tools work on it unchanged.
pub fn as_route(plan: &Plan) -> Route {
    let system_ids: Vec<i64> = std::iter::once(plan.origin_id)
        .chain(plan.legs.iter().map(|leg| leg.system_id))
        .collect();
    let steps = system_ids
        .iter()
        .enumerate()
        .map(|(i, &system_id)| RouteStep {
            system_id,
            via: (i > 0).then_some(RouteVia::Gate),
        })
        .collect();
    let jumps = plan.legs.len() as u32;
    Route {
        without_shared: None,
        public_keys: Vec::new(),
        gate_jumps: Some(jumps),
        steps,
        cost: RouteCost {
            security_penalty: 0,
            threat_penalty: 0,
            jumps,
            wormhole_uncertainty: 0,
            path: system_ids.clone(),
        },
        system_ids,
    }
}

#[derive(serde::Deserialize)]
struct SystemJumps {
    system_id: i64,
    #[serde(default)]
    ship_jumps: u32,
}

fn system_jumps_url() -> String {
    format!(
        "{}/universe/system_jumps/?datasource={}",
        EveConfig::ESI_BASE_URL,
        EveConfig::DATASOURCE
    )
}

fn assemble(kills: &[SystemKills], jumps: &str, now: i64) -> Result<Activity, String> {
    let jumps: Vec<SystemJumps> =
        serde_json::from_str(jumps).map_err(|error| format!("jumps parse failed: {error}"))?;
    let count = |n: i64| u32::try_from(n).unwrap_or(0);
    let out = Activity {
        observed_unix: now,
        kills: kills
            .iter()
            .map(|k| (k.system_id, (count(k.ship_kills), count(k.pod_kills))))
            .collect(),
        jumps: jumps.iter().map(|j| (j.system_id, j.ship_jumps)).collect(),
    };
    tracing::debug!(
        "[STARMAP] trip risk counts ready systems={}",
        out.jumps.len()
    );
    Ok(out)
}

/// Both public hourly lists. Each request returns every
/// system, so neither says where the pilot is going.
pub async fn fetch_activity<T: KillsTransport>(
    transport: &T,
    now: i64,
) -> Result<(Activity, Option<i64>), String> {
    let kills = transport
        .get(&system_kills_url(), EveConfig::USER_AGENT)
        .await?;
    let jumps = transport
        .get(&system_jumps_url(), EveConfig::USER_AGENT)
        .await?;
    let expires = kills
        .expires_unix
        .into_iter()
        .chain(jumps.expires_unix)
        .max();
    Ok((
        assemble(&parse_system_kills(&kills.body)?, &jumps.body, now)?,
        expires,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_790_000_000;

    #[test]
    fn leaving_later_never_lands_in_the_past() {
        let mut state = TripRiskState::default();
        assert_eq!(state.depart_unix(NOW), NOW);
        for hour in 0..24 {
            state.depart_hour = Some(hour);
            let at = state.depart_unix(NOW);
            assert!((NOW..NOW + 86_400).contains(&at));
            assert_eq!(at.rem_euclid(86_400) / 3600, i64::from(hour));
        }
    }

    #[test]
    fn public_counts_join_kills_and_jumps() {
        let kills = parse_system_kills(
            r#"[{"npc_kills":5,"pod_kills":2,"ship_kills":4,"system_id":30002187}]"#,
        )
        .unwrap();
        let seen = assemble(&kills, r#"[{"ship_jumps":178,"system_id":30002187}]"#, NOW).unwrap();
        assert_eq!(seen.kills[&30_002_187], (4, 2));
        assert_eq!(seen.jumps[&30_002_187], 178);
        assert!(assemble(&kills, "nonsense", NOW).is_err());
    }

    #[test]
    fn plans_are_cached_and_become_plain_routes() {
        let graph = UniverseGraph::bundled().unwrap();
        let (jita, amarr) = (30_000_142, 30_002_187);
        let mut state = TripRiskState::default();
        let first = state.plans(&graph, jita, amarr, NOW).unwrap();
        let again = state.plans(&graph, jita, amarr, NOW + 1).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert!(first.safest.odds.mid <= first.fastest.odds.mid);
        assert!(first.fastest.legs.len() <= first.safest.legs.len());
        assert!(!first.live);
        let route = as_route(&first.safest);
        assert_eq!(route.system_ids.first(), Some(&jita));
        assert_eq!(route.system_ids.last(), Some(&amarr));
        assert_eq!(route.jumps() as usize, first.safest.legs.len());
        state.set_hull(Hull::Freighter);
        let freight = state.plans(&graph, jita, amarr, NOW).unwrap();
        assert!(!Arc::ptr_eq(&first, &freight));
    }
}
