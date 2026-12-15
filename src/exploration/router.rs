//! Tuple-cost Dijkstra router (#646).
//! Cost is lexicographic `(security_penalty, threat_penalty,
//! jump_count, wormhole_uncertainty_penalty,
//! path_system_ids)`; per-mode edge penalties below. Spec
//! R24 uses (jumps, riskSum, seq); brief tuple reorders
//! security first — Safest/LessSecure differ only by
//! security mapping, Shortest zeroes it. `threat_penalty`
//! (#647) is zero unless the caller opts into Avoid
//! Threatened Systems with a live intel threat map, so
//! default routing is byte-identical to #646.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use petgraph::graph::{DiGraph, NodeIndex};

/// Ship classes for mass filtering (representative hull mass kg).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShipClass {
    Frigate,
    Battleship,
    Capital,
}

impl ShipClass {
    pub fn mass_kg(&self) -> i64 {
        match self {
            Self::Frigate => 1_600_000,
            Self::Battleship => 103_000_000,
            Self::Capital => 1_250_000_000,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Frigate => "Frigate",
            Self::Battleship => "Battleship",
            Self::Capital => "Capital",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteMode {
    #[default]
    Shortest,
    Safest,
    LessSecure,
}

impl RouteMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Shortest => "Shortest",
            Self::Safest => "Safest",
            Self::LessSecure => "Less secure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    Stargate,
    Wormhole,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SystemNode {
    pub system_id: i64,
    pub name: String,
    /// Raw security status; `None` = unknown.
    pub security: Option<f64>,
    /// Wormhole class 1..=6, 12 Thera, 25 Pochven; None = k-space.
    pub wormhole_class: Option<i64>,
}

impl SystemNode {
    pub fn is_wormhole(&self) -> bool {
        self.wormhole_class.is_some()
    }
    pub fn is_highsec(&self) -> bool {
        !self.is_wormhole() && self.security.is_some_and(|s| s >= 0.45)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterEdge {
    pub observed_at: Option<i64>,
    pub signature: Option<String>,
    /// Present only on Wanderer reports. Provider hull bands constrain
    /// routing independently of the catalogue mass used by rolling math.
    pub shared_limit: Option<ShipClass>,
    /// Present only for an EVE-Scout edge. Parallel notebook links
    /// between the same systems must never inherit public attribution.
    pub public_key: Option<String>,
    /// Public report cutoff, separate from physical wormhole expiry.
    pub eligible_until: Option<i64>,
    pub from_id: i64,
    pub to_id: i64,
    pub kind: EdgeKind,
    /// Per-jump mass limit kg; None = Unknown (never guessed).
    pub max_jump_mass_kg: Option<i64>,
    pub wormhole_code: Option<String>,
    /// Forward code paired with a K162; None = unpaired.
    pub paired_forward_code: Option<String>,
    /// Unix seconds; edge pruned when `now >= expires_at`.
    pub expires_at: Option<i64>,
    pub verified: bool,
}

impl RouterEdge {
    pub fn stargate(from_id: i64, to_id: i64) -> Self {
        Self {
            observed_at: None,
            signature: None,
            shared_limit: None,
            public_key: None,
            eligible_until: None,
            from_id,
            to_id,
            kind: EdgeKind::Stargate,
            max_jump_mass_kg: None,
            wormhole_code: None,
            paired_forward_code: None,
            expires_at: None,
            verified: true,
        }
    }
    pub fn wormhole(
        from_id: i64,
        to_id: i64,
        code: &str,
        max_jump_mass_kg: Option<i64>,
        expires_at: Option<i64>,
    ) -> Self {
        Self {
            observed_at: None,
            signature: None,
            shared_limit: None,
            public_key: None,
            eligible_until: None,
            from_id,
            to_id,
            kind: EdgeKind::Wormhole,
            max_jump_mass_kg,
            wormhole_code: Some(code.to_string()),
            paired_forward_code: None,
            expires_at,
            verified: true,
        }
    }
    /// K162 with no paired forward code: mass stays Unknown.
    pub fn k162_unpaired(from_id: i64, to_id: i64, expires_at: Option<i64>) -> Self {
        let mut e = Self::wormhole(from_id, to_id, "K162", None, expires_at);
        e.paired_forward_code = None;
        e
    }
    /// Effective mass limit. Unpaired K162 is always Unknown,
    /// even if a caller stored a value — never guessed.
    pub fn effective_max_jump_mass_kg(&self) -> Option<i64> {
        if self.kind == EdgeKind::Stargate {
            return None; // gates have no mass limit; None = unlimited here
        }
        if self.wormhole_code.as_deref() == Some("K162") && self.paired_forward_code.is_none() {
            return None;
        }
        self.max_jump_mass_kg
    }
    pub fn is_expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|exp| now >= exp)
            || self.eligible_until.is_some_and(|end| now >= end)
    }
}

/// Security penalty for *entering* `dest` under `mode`.
/// Shortest: 0 everywhere (pure jumps). Safest: highsec-first.
/// LessSecure: prefers low/null (inverse of Safest).
/// Pochven (wormhole class 25) is its own high-risk category
/// per R23/R25: Safest penalty 20, at/above nullsec, never the
/// generic wormhole 12. Weights otherwise follow the brief's
/// tuple order and deviate from R24's entry-count model; see
/// DECISIONS.md (exploration router weights).
pub fn security_penalty(mode: RouteMode, dest: &SystemNode) -> u32 {
    let is_pochven = dest.wormhole_class == Some(25);
    match mode {
        RouteMode::Shortest => 0,
        RouteMode::Safest => {
            if is_pochven {
                20
            } else if dest.is_wormhole() {
                12
            } else if dest.is_highsec() {
                0
            } else {
                match dest.security {
                    Some(s) if s > 0.0 => 10, // lowsec
                    Some(_) => 20,            // nullsec
                    None => 15,               // unknown
                }
            }
        }
        RouteMode::LessSecure => {
            if is_pochven {
                0
            } else if dest.is_wormhole() {
                5
            } else if dest.is_highsec() {
                20
            } else {
                match dest.security {
                    Some(s) if s > 0.0 => 0, // lowsec preferred
                    Some(_) => 0,            // nullsec preferred
                    None => 5,
                }
            }
        }
    }
}

pub fn wormhole_uncertainty(edge: &RouterEdge) -> u32 {
    match edge.kind {
        EdgeKind::Wormhole => 1,
        EdgeKind::Stargate => 0,
    }
}

/// Whether `edge` may be traversed. Expired and unverified
/// edges are always pruned; mass checks apply to wormholes.
pub fn edge_traversable(edge: &RouterEdge, ship: Option<ShipClass>, now: i64) -> bool {
    if !edge.verified || edge.is_expired(now) {
        return false;
    }
    if edge.kind == EdgeKind::Wormhole {
        if let Some(ship) = ship {
            if edge
                .shared_limit
                .is_some_and(|max| ship.mass_kg() > max.mass_kg())
            {
                return false;
            }
            match edge.effective_max_jump_mass_kg() {
                // Unknown mass never guessed traversable for
                // mass-limited (ship-specified) queries.
                None => return false,
                Some(limit) => {
                    if ship.mass_kg() > limit {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Why a hauler cannot plan on an edge (#695).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CarryRefusal {
    Unverified,
    Expired,
    /// No per-jump mass limit is on record. It is never guessed.
    MassUnknown,
    TooHeavy,
    /// No closing time is on record, so arrival cannot be checked.
    LifetimeUnknown,
    /// The connection closes at or before the estimated pass.
    ClosesFirst,
    /// The hauler's own mass is not known, so no limit can be checked.
    HullMassUnknown,
    /// The report stops being usable at or before the estimated pass.
    ReportLapsesFirst,
    /// No total mass is on record for the connection, so repeated
    /// passes cannot be counted against it.
    TotalMassUnknown,
    /// Earlier passes of the same plan use up the mass the connection
    /// can be relied on to carry.
    MassSpent,
}

/// Whether a ship of `mass_kg` may plan to pass `edge` at `pass_at` (#695).
/// Stricter than [`edge_traversable`], which answers for this instant: a
/// haul is flown later, and often more than once. A wormhole therefore
/// needs a known per-jump mass limit and a known closing time after the
/// pass. The report itself must still be usable at `now` and at the
/// pass: a public report with thirty seconds left cannot carry a leg
/// that arrives in three minutes. A hull whose mass is not known (zero
/// or less) fits no limit. The total-mass refusals are decided by the
/// caller, which knows how many passes it has already planned.
pub fn edge_carries(
    edge: &RouterEdge,
    mass_kg: i64,
    now: i64,
    pass_at: i64,
) -> Result<(), CarryRefusal> {
    if !edge.verified {
        return Err(CarryRefusal::Unverified);
    }
    if edge.is_expired(now) {
        return Err(CarryRefusal::Expired);
    }
    if edge.kind == EdgeKind::Stargate {
        return Ok(());
    }
    if mass_kg <= 0 {
        return Err(CarryRefusal::HullMassUnknown);
    }
    if edge
        .shared_limit
        .is_some_and(|band| mass_kg > band.mass_kg())
    {
        return Err(CarryRefusal::TooHeavy);
    }
    match edge.effective_max_jump_mass_kg() {
        None => return Err(CarryRefusal::MassUnknown),
        Some(limit) if mass_kg > limit => return Err(CarryRefusal::TooHeavy),
        Some(_) => {}
    }
    match edge.expires_at {
        None => return Err(CarryRefusal::LifetimeUnknown),
        Some(closes) if pass_at >= closes => return Err(CarryRefusal::ClosesFirst),
        Some(_) => {}
    }
    if edge.eligible_until.is_some_and(|until| pass_at >= until) {
        return Err(CarryRefusal::ReportLapsesFirst);
    }
    Ok(())
}

/// Jump-equivalent penalty for *entering* a threatened system under
/// Avoid Threatened Systems (#647 repair): scores below the Intel
/// Watch floor are ignored, and each band costs a bounded number of
/// extra jumps instead of outweighing every possible detour.
pub fn threat_penalty(score: f32) -> u32 {
    threat_jump_equivalent(score)
}

fn threat_jump_equivalent(score: f32) -> u32 {
    let score = score.clamp(0.0, 1.0);
    if score < 0.25 {
        0
    } else if score < 0.45 {
        2
    } else if score < 0.75 {
        5
    } else {
        10
    }
}

/// Route cost. The ordering is security first, then actual jumps plus
/// bounded threat jump-equivalents, then the component tiebreaks; `path`
/// keeps equally costly routes deterministic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCost {
    pub security_penalty: u32,
    pub threat_penalty: u32,
    pub jumps: u32,
    pub wormhole_uncertainty: u32,
    pub path: Vec<i64>,
}

impl Ord for RouteCost {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ord_key().cmp(&other.ord_key())
    }
}

impl PartialOrd for RouteCost {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl RouteCost {
    fn ord_key(&self) -> (u32, u32, u32, u32, u32, &Vec<i64>) {
        (
            self.security_penalty,
            self.jumps.saturating_add(self.threat_penalty),
            self.jumps,
            self.threat_penalty,
            self.wormhole_uncertainty,
            &self.path,
        )
    }
}

/// How one route step was entered (R25 step detail).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteVia {
    Gate,
    Wormhole { code: Option<String> },
    PublicWormhole,
    SharedWormhole,
}

/// One ordered route step: the entered system plus how it
/// was reached (`None` only for the origin step).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteStep {
    pub system_id: i64,
    pub via: Option<RouteVia>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// Same filters, local and public reports with Wanderer disabled.
    pub without_shared: Option<Vec<i64>>,
    pub public_keys: Vec<String>,
    pub gate_jumps: Option<u32>,
    pub system_ids: Vec<i64>,
    /// Per-step detail parallel to `system_ids` (additive;
    /// `system_ids` remains the compatibility view).
    pub steps: Vec<RouteStep>,
    pub cost: RouteCost,
}

impl Route {
    /// Do not emit a partial route if any name is no longer resolved.
    pub fn ordered_names<'a>(
        &self,
        map: &'a crate::starmap::UniverseGraph,
    ) -> Option<Vec<&'a str>> {
        self.system_ids
            .iter()
            .map(|&id| map.system_name(id))
            .collect()
    }

    pub fn jumps(&self) -> u32 {
        self.cost.jumps
    }
}

/// Dijkstra over a petgraph DiGraph. Returns None if no
/// eligible route; origin == destination is a zero-jump route.
pub fn find_route(
    nodes: &[SystemNode],
    edges: &[RouterEdge],
    origin: i64,
    destination: i64,
    mode: RouteMode,
    ship: Option<ShipClass>,
    now: i64,
) -> Option<Route> {
    find_route_with_threats(
        nodes,
        edges,
        origin,
        destination,
        mode,
        ship,
        now,
        &HashMap::new(),
        false,
    )
}

/// [`find_route`] with live intel avoidance (#647):
/// `threats` maps system id to decayed score and only
/// contributes cost when `avoid_threatened` is true
/// (opt-in, default off at every call site).
#[allow(clippy::too_many_arguments)]
pub fn find_route_with_threats(
    nodes: &[SystemNode],
    edges: &[RouterEdge],
    origin: i64,
    destination: i64,
    mode: RouteMode,
    ship: Option<ShipClass>,
    now: i64,
    threats: &HashMap<i64, f32>,
    avoid_threatened: bool,
) -> Option<Route> {
    tracing::debug!(
        "[EXPLORE] find_route mode={mode:?} ship={ship:?} nodes={} edges={} avoid_threatened={}",
        nodes.len(),
        edges.len(),
        avoid_threatened
    );
    if origin == destination && nodes.iter().any(|n| n.system_id == origin) {
        return Some(Route {
            without_shared: None,
            public_keys: Vec::new(),
            gate_jumps: None,
            system_ids: vec![origin],
            steps: vec![RouteStep {
                system_id: origin,
                via: None,
            }],
            cost: RouteCost {
                security_penalty: 0,
                threat_penalty: 0,
                jumps: 0,
                wormhole_uncertainty: 0,
                path: vec![origin],
            },
        });
    }
    // The petgraph DiGraph is the single source of truth:
    // edge weights are the traversable RouterEdges (parallel
    // edges preserved) and Dijkstra walks `graph.edges(ix)`.
    let mut graph: DiGraph<i64, RouterEdge> = DiGraph::new();
    let mut index: HashMap<i64, NodeIndex> = HashMap::new();
    let mut by_id: HashMap<i64, &SystemNode> = HashMap::new();
    for node in nodes {
        by_id.insert(node.system_id, node);
        index.insert(node.system_id, graph.add_node(node.system_id));
    }
    let (Some(&origin_ix), Some(&dest_ix)) = (index.get(&origin), index.get(&destination)) else {
        return None;
    };
    for edge in edges {
        if !edge_traversable(edge, ship, now) {
            continue;
        }
        let (Some(&from), Some(&to)) = (index.get(&edge.from_id), index.get(&edge.to_id)) else {
            continue;
        };
        graph.add_edge(from, to, edge.clone());
    }

    let start = RouteCost {
        security_penalty: 0,
        threat_penalty: 0,
        jumps: 0,
        wormhole_uncertainty: 0,
        path: vec![origin],
    };
    let mut best: HashMap<NodeIndex, RouteCost> = HashMap::new();
    let mut parent: HashMap<NodeIndex, (NodeIndex, RouterEdge)> = HashMap::new();
    best.insert(origin_ix, start.clone());
    let mut heap: BinaryHeap<Reverse<(RouteCost, NodeIndex)>> = BinaryHeap::new();
    heap.push(Reverse((start, origin_ix)));
    while let Some(Reverse((cost, ix))) = heap.pop() {
        if best.get(&ix).is_some_and(|b| *b != cost) {
            continue; // stale queue entry
        }
        if ix == dest_ix {
            // Rebuild per-step detail from the parent chain.
            let mut steps = vec![RouteStep {
                system_id: origin,
                via: None,
            }];
            let mut chain: Vec<(i64, RouterEdge)> = Vec::new();
            let mut cursor = dest_ix;
            while cursor != origin_ix {
                let Some((prev, edge)) = parent.get(&cursor) else {
                    break;
                };
                chain.push((edge.to_id, edge.clone()));
                cursor = *prev;
            }
            chain.reverse();
            let mut public_keys = Vec::new();
            for (system_id, edge) in chain {
                let via = match edge.kind {
                    EdgeKind::Stargate => RouteVia::Gate,
                    EdgeKind::Wormhole if edge.shared_limit.is_some() => RouteVia::SharedWormhole,
                    EdgeKind::Wormhole if edge.public_key.is_some() => {
                        public_keys.extend(edge.public_key);
                        RouteVia::PublicWormhole
                    }
                    EdgeKind::Wormhole => RouteVia::Wormhole {
                        code: edge.wormhole_code.clone(),
                    },
                };
                steps.push(RouteStep {
                    system_id,
                    via: Some(via),
                });
            }
            return Some(Route {
                without_shared: None,
                public_keys,
                gate_jumps: None,
                system_ids: cost.path.clone(),
                steps,
                cost,
            });
        }
        // Deterministic expansion: sort graph edges by target.
        let mut outgoing: Vec<RouterEdge> = graph
            .edges(ix)
            .map(|edge_ref| edge_ref.weight().clone())
            .collect();
        outgoing.sort_by(|a, b| {
            a.to_id
                .cmp(&b.to_id)
                .then_with(|| a.public_key.cmp(&b.public_key))
                .then_with(|| format!("{:?}", a.kind).cmp(&format!("{:?}", b.kind)))
                .then_with(|| a.wormhole_code.cmp(&b.wormhole_code))
        });
        for edge in &outgoing {
            let Some(dest_node) = by_id.get(&edge.to_id) else {
                continue;
            };
            let mut path = cost.path.clone();
            path.push(edge.to_id);
            let next = RouteCost {
                security_penalty: cost.security_penalty + security_penalty(mode, dest_node),
                threat_penalty: cost.threat_penalty
                    + if avoid_threatened {
                        threats
                            .get(&edge.to_id)
                            .map(|score| threat_penalty(*score))
                            .unwrap_or(0)
                    } else {
                        0
                    },
                jumps: cost.jumps + 1,
                wormhole_uncertainty: cost.wormhole_uncertainty + wormhole_uncertainty(edge),
                path,
            };
            let to_ix = index[&edge.to_id];
            let better = match best.get(&to_ix) {
                None => true,
                Some(current) => next < *current,
            };
            if better {
                best.insert(to_ix, next.clone());
                parent.insert(to_ix, (ix, edge.clone()));
                heap.push(Reverse((next, to_ix)));
            }
        }
    }
    None
}

/// The map stores each public gate once, by node index. The directed
/// routing graph needs both directions, using the very same snapshot.
pub fn stargate_edges(graph: &crate::starmap::UniverseGraph) -> Vec<RouterEdge> {
    let mut edges = Vec::with_capacity(graph.gates().len() * 2);
    for &(a, b) in graph.gates() {
        let from = graph.nodes()[a as usize].system_id;
        let to = graph.nodes()[b as usize].system_id;
        edges.push(RouterEdge::stargate(from, to));
        edges.push(RouterEdge::stargate(to, from));
    }
    edges
}

pub fn system_nodes(
    graph: &crate::starmap::UniverseGraph,
    reference: Option<&crate::names::exploration_ref::ExplorationRef>,
) -> Vec<SystemNode> {
    graph
        .nodes()
        .iter()
        .map(|s| SystemNode {
            system_id: s.system_id,
            name: s.name.clone(),
            security: Some(f64::from(s.security)),
            wormhole_class: reference
                .and_then(|r| r.system_by_id(s.system_id))
                .and_then(|r| r.inherited_class.or(r.raw_class)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, security: Option<f64>) -> SystemNode {
        SystemNode {
            system_id: id,
            name: format!("Sys{id}"),
            security,
            wormhole_class: None,
        }
    }
    fn wh_node(id: i64) -> SystemNode {
        SystemNode {
            system_id: id,
            name: format!("J{id}"),
            security: None,
            wormhole_class: Some(3),
        }
    }
    // Diamond: 1 -high(2)-> 4 direct low(3): 1->3->4 (2 jumps via low),
    // 1->2->4 (2 jumps via high). Plus 1->4 direct (1 jump, null dest is 4? dest sec fixed)
    #[test]
    fn haul_feasibility_edge_carries_only_on_a_known_limit_and_closing_time() {
        const NOW: i64 = 1_800_000_000;
        let hole = |mass, closes| RouterEdge::wormhole(1, 2, "B274", mass, closes);
        let open = hole(Some(300_000_000), Some(NOW + 3_600));
        // A gate has no mass limit and never closes.
        assert_eq!(
            edge_carries(&RouterEdge::stargate(1, 2), i64::MAX, NOW, NOW + 86_400),
            Ok(())
        );
        assert_eq!(edge_carries(&open, 300_000_000, NOW, NOW + 3_599), Ok(()));
        // One kilogram over, or one second late, is a refusal.
        assert_eq!(
            edge_carries(&open, 300_000_001, NOW, NOW),
            Err(CarryRefusal::TooHeavy)
        );
        assert_eq!(
            edge_carries(&open, 1, NOW, NOW + 3_600),
            Err(CarryRefusal::ClosesFirst)
        );
        // Unknown is never read as unlimited or as open for ever.
        assert_eq!(
            edge_carries(&hole(None, Some(NOW + 3_600)), 1, NOW, NOW),
            Err(CarryRefusal::MassUnknown)
        );
        assert_eq!(
            edge_carries(&hole(Some(300_000_000), None), 1, NOW, NOW),
            Err(CarryRefusal::LifetimeUnknown)
        );
        let mut unverified = open.clone();
        unverified.verified = false;
        assert_eq!(
            edge_carries(&unverified, 1, NOW, NOW),
            Err(CarryRefusal::Unverified)
        );
        // Already closed, or a public report past its use-by time.
        assert_eq!(
            edge_carries(&hole(Some(300_000_000), Some(NOW)), 1, NOW, NOW),
            Err(CarryRefusal::Expired)
        );
        let mut stale = open.clone();
        stale.eligible_until = Some(NOW);
        assert_eq!(
            edge_carries(&stale, 1, NOW, NOW),
            Err(CarryRefusal::Expired)
        );
        // A report with thirty seconds left is usable now and cannot
        // carry a pass three minutes away. The cutoff is checked at the
        // pass, to the second.
        let mut lapsing = open.clone();
        lapsing.eligible_until = Some(NOW + 30);
        assert_eq!(edge_carries(&lapsing, 1, NOW, NOW + 29), Ok(()));
        assert_eq!(
            edge_carries(&lapsing, 1, NOW, NOW + 30),
            Err(CarryRefusal::ReportLapsesFirst)
        );
        assert_eq!(
            edge_carries(&lapsing, 1, NOW, NOW + 180),
            Err(CarryRefusal::ReportLapsesFirst)
        );
        // A hull whose mass is not set fits no limit. Zero kilograms is
        // not a ship that passes everything.
        for unknown in [0, -1] {
            assert_eq!(
                edge_carries(&open, unknown, NOW, NOW),
                Err(CarryRefusal::HullMassUnknown)
            );
        }
        assert_eq!(
            edge_carries(&RouterEdge::stargate(1, 2), 0, NOW, NOW),
            Ok(())
        );
        // A shared report's size band is a limit of its own.
        let mut banded = open.clone();
        banded.shared_limit = Some(ShipClass::Frigate);
        assert_eq!(
            edge_carries(&banded, ShipClass::Frigate.mass_kg(), NOW, NOW),
            Ok(())
        );
        assert_eq!(
            edge_carries(&banded, ShipClass::Frigate.mass_kg() + 1, NOW, NOW),
            Err(CarryRefusal::TooHeavy)
        );
    }

    #[test]
    fn tuple_ordering_safest_prefers_highsec_shortest_prefers_fewer_jumps() {
        // 1 origin(null origin irrelevant), 2 high, 3 low, 4 high dest
        let nodes = vec![
            node(1, Some(0.9)),
            node(2, Some(0.9)),
            node(3, Some(0.2)),
            node(4, Some(0.9)),
        ];
        let edges = vec![
            RouterEdge::stargate(1, 3),
            RouterEdge::stargate(3, 4),
            RouterEdge::stargate(1, 2),
            RouterEdge::stargate(2, 4),
            RouterEdge::stargate(1, 4),
        ];
        let shortest = find_route(&nodes, &edges, 1, 4, RouteMode::Shortest, None, 100).unwrap();
        assert_eq!(shortest.system_ids, vec![1, 4], "shortest is direct");
        // Without direct edge, Safest picks highsec path, Shortest ties -> deterministic id path [1,2,4] < [1,3,4]
        let edges2 = &edges[..4];
        let safest = find_route(&nodes, edges2, 1, 4, RouteMode::Safest, None, 100).unwrap();
        assert_eq!(safest.system_ids, vec![1, 2, 4]);
        assert_eq!(safest.cost.security_penalty, 0);
        let short2 = find_route(&nodes, edges2, 1, 4, RouteMode::Shortest, None, 100).unwrap();
        assert_eq!(short2.system_ids, vec![1, 2, 4], "tiebreak smallest ids");
        let less = find_route(&nodes, edges2, 1, 4, RouteMode::LessSecure, None, 100).unwrap();
        assert_eq!(less.system_ids, vec![1, 3, 4], "less-secure prefers lowsec");
    }

    #[test]
    fn mass_filter_frigate_vs_battleship_vs_capital() {
        let nodes = vec![node(1, Some(0.9)), wh_node(2), node(3, Some(0.9))];
        // B274-like 375M limit: frigate+battleship pass, capital fails
        let edges = vec![
            RouterEdge::wormhole(1, 2, "B274", Some(375_000_000), None),
            RouterEdge::wormhole(2, 1, "K162", Some(375_000_000), None),
            RouterEdge::wormhole(2, 3, "B274", Some(375_000_000), None),
            RouterEdge::wormhole(3, 2, "K162", Some(375_000_000), None),
        ];
        // Note 2->1 K162 paired code present as wormhole() sets code K162 but paired None => blocked for ship queries.
        // Use forward edges only direction 1->2->3 for assertion.
        assert!(find_route(
            &nodes,
            &edges,
            1,
            3,
            RouteMode::Shortest,
            Some(ShipClass::Frigate),
            0
        )
        .is_some());
        assert!(find_route(
            &nodes,
            &edges,
            1,
            3,
            RouteMode::Shortest,
            Some(ShipClass::Battleship),
            0
        )
        .is_some());
        assert!(find_route(
            &nodes,
            &edges,
            1,
            3,
            RouteMode::Shortest,
            Some(ShipClass::Capital),
            0
        )
        .is_none());
        // Small hole 20M: only frigate
        let small = vec![RouterEdge::wormhole(1, 3, "R943", Some(20_000_000), None)];
        let nodes2 = vec![node(1, Some(0.9)), node(3, Some(0.9))];
        assert!(find_route(
            &nodes2,
            &small,
            1,
            3,
            RouteMode::Shortest,
            Some(ShipClass::Frigate),
            0
        )
        .is_some());
        assert!(find_route(
            &nodes2,
            &small,
            1,
            3,
            RouteMode::Shortest,
            Some(ShipClass::Battleship),
            0
        )
        .is_none());
    }

    #[test]
    fn k162_unknown_never_traversable_for_mass_limited_query() {
        let nodes = vec![node(1, Some(0.9)), node(2, Some(0.9))];
        let edges = vec![RouterEdge::k162_unpaired(1, 2, None)];
        assert_eq!(edges[0].effective_max_jump_mass_kg(), None);
        assert!(find_route(
            &nodes,
            &edges,
            1,
            2,
            RouteMode::Shortest,
            Some(ShipClass::Frigate),
            0
        )
        .is_none());
        // No ship filter: unknown mass allowed (uncertainty penalised, not blocked)
        assert!(find_route(&nodes, &edges, 1, 2, RouteMode::Shortest, None, 0).is_some());
        // Paired K162 resolves mass
        let mut paired = RouterEdge::k162_unpaired(1, 2, None);
        paired.paired_forward_code = Some("B274".to_string());
        paired.max_jump_mass_kg = Some(375_000_000);
        assert_eq!(paired.effective_max_jump_mass_kg(), Some(375_000_000));
        assert!(find_route(
            &nodes,
            &[paired],
            1,
            2,
            RouteMode::Shortest,
            Some(ShipClass::Frigate),
            0
        )
        .is_some());
    }

    #[test]
    fn expired_edges_pruned_at_boundary() {
        let nodes = vec![node(1, Some(0.9)), node(2, Some(0.9))];
        let edges = vec![RouterEdge::wormhole(
            1,
            2,
            "B274",
            Some(375_000_000),
            Some(1_000),
        )];
        assert!(find_route(&nodes, &edges, 1, 2, RouteMode::Shortest, None, 999).is_some());
        assert!(
            find_route(&nodes, &edges, 1, 2, RouteMode::Shortest, None, 1_000).is_none(),
            "now>=expires_at prunes"
        );
        assert!(find_route(&nodes, &edges, 1, 2, RouteMode::Shortest, None, 1_001).is_none());
    }

    #[test]
    fn deterministic_tiebreak_and_zero_route() {
        let nodes = vec![
            node(1, Some(0.5)),
            node(2, Some(0.5)),
            node(3, Some(0.5)),
            node(4, Some(0.5)),
        ];
        // Two equal 2-jump paths: [1,3,4] inserted first, [1,2,4] must win
        let edges = vec![
            RouterEdge::stargate(1, 3),
            RouterEdge::stargate(3, 4),
            RouterEdge::stargate(1, 2),
            RouterEdge::stargate(2, 4),
        ];
        let r = find_route(&nodes, &edges, 1, 4, RouteMode::Shortest, None, 0).unwrap();
        assert_eq!(r.system_ids, vec![1, 2, 4]);
        let zero = find_route(&nodes, &edges, 1, 1, RouteMode::Safest, None, 0).unwrap();
        assert_eq!(zero.jumps(), 0);
        assert!(find_route(&nodes, &edges, 4, 1, RouteMode::Shortest, None, 0).is_none());
    }

    #[test]
    fn unverified_edges_never_route() {
        let nodes = vec![node(1, Some(0.9)), node(2, Some(0.9))];
        let mut e = RouterEdge::wormhole(1, 2, "B274", Some(375_000_000), None);
        e.verified = false;
        assert!(find_route(&nodes, &[e], 1, 2, RouteMode::Shortest, None, 0).is_none());
    }

    #[test]
    fn pochven_is_high_risk_and_route_steps_carry_via() {
        let pochven = SystemNode {
            system_id: 9,
            name: "Ala".to_string(),
            security: Some(-1.0),
            wormhole_class: Some(25),
        };
        assert_eq!(security_penalty(RouteMode::Safest, &pochven), 20);
        let nodes = vec![node(1, Some(0.9)), wh_node(2), node(3, Some(0.9))];
        let edges = vec![
            RouterEdge::wormhole(1, 2, "N944", Some(375_000_000), None),
            RouterEdge::wormhole(2, 3, "B274", Some(375_000_000), None),
        ];
        let route = find_route(&nodes, &edges, 1, 3, RouteMode::Shortest, None, 0).unwrap();
        assert_eq!(route.system_ids, vec![1, 2, 3]);
        assert_eq!(route.steps.len(), 3);
        assert_eq!(route.steps[0].via, None);
        assert_eq!(
            route.steps[1].via,
            Some(RouteVia::Wormhole {
                code: Some("N944".to_string())
            })
        );
        assert_eq!(
            route.steps[2].via,
            Some(RouteVia::Wormhole {
                code: Some("B274".to_string())
            })
        );
    }

    #[test]
    fn offline_gate_route_all_bundled_edges_match_map_in_both_directions() {
        let map = crate::starmap::UniverseGraph::shared_bundled().unwrap();
        let edges = stargate_edges(&map);
        assert_eq!(edges.len(), map.gates().len() * 2);
        for pair in edges.as_chunks::<2>().0 {
            assert_eq!(pair[0].to_id, pair[1].from_id);
            assert_eq!(pair[0].from_id, pair[1].to_id);
            for e in pair {
                let from = map.index_of(e.from_id).unwrap();
                assert!(map
                    .gate_neighbors(from)
                    .contains(&map.index_of(e.to_id).unwrap()));
            }
        }
    }
}
