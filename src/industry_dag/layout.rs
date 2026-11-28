//! Cached Sugiyama layered layout for the Sankey-DAG (#643).
//!
//! Phases, all deterministic (every tie breaks on tier, then EVE
//! type id, then stable node index — never on hash order):
//!
//! 1. **Feedback-arc marking.** Edges already flagged
//!    `feedback_credit` (byproduct loops from production-chain
//!    cycle leaves) stay flagged. Any remaining cycle is broken
//!    by repeatedly taking the smallest remaining node in Kahn's
//!    algorithm and flagging its still-cyclic incoming edges.
//!    Flagged edges keep their full quantity in every total and
//!    on the canvas; they are only excluded from rank assignment
//!    and barycenter keys, which is what stops the loop from
//!    dragging its own product left of itself.
//! 2. **Rank assignment.** Longest-path layering seeded by tier:
//!    `rank(v) = max(tier base rank, max(rank(pred) + 1))` over
//!    unflagged edges, then unused tier columns are compressed
//!    away so a Raw -> Manufacturing chain draws two columns,
//!    not ten.
//! 3. **Barycenter ordering.** Two down and two up sweeps order
//!    each layer by the mean position of its unflagged neighbors
//!    in the adjacent layer, which uncrosses the common
//!    bow-tie without any randomness.
//! 4. **Coordinates.** `x` by rank, `y` by layer order, each
//!    layer vertically centered against the tallest layer.
//!
//! [`LayoutCache`] keys the result on `(topology_hash,
//! quantity_fingerprint, spacing)`: pan/zoom frames and Build/Buy
//! toggles (neither changes topology or demanded quantities)
//! never re-solve. The solve counter is test-asserted.

use std::collections::{BTreeSet, HashMap, HashSet};

use petgraph::stable_graph::{EdgeIndex, NodeIndex};
use petgraph::visit::EdgeRef;
use petgraph::Direction;

use super::{DagGraph, Tier};

/// Node card size and inter-card spacing in graph units. The
/// canvas fills this from `DesignTokens`; tests pass literals.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutSpacing {
    pub node_width: f32,
    pub node_height: f32,
    pub rank_gap: f32,
    pub layer_gap: f32,
}

/// Where one node sits: compressed rank (column), order within
/// the column, and the top-left graph-space coordinate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodePlacement {
    pub node: NodeIndex,
    pub rank: usize,
    pub order: usize,
    pub x: f32,
    pub y: f32,
}

/// One solved layout. `feedback_edges` lists every edge excluded
/// from ranking (pre-flagged credits plus cycle breaks), sorted
/// by edge index for deterministic rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphLayout {
    pub placements: Vec<NodePlacement>,
    pub feedback_edges: Vec<EdgeIndex>,
    pub spacing: LayoutSpacing,
    pub width: f32,
    pub height: f32,
    lookup: HashMap<NodeIndex, usize>,
}

impl GraphLayout {
    pub fn placement(&self, node: NodeIndex) -> Option<&NodePlacement> {
        self.lookup.get(&node).map(|&at| &self.placements[at])
    }

    /// Right-center anchor: where outgoing ribbons leave.
    pub fn out_anchor(&self, node: NodeIndex) -> Option<(f32, f32)> {
        let placed = self.placement(node)?;
        Some((
            placed.x + self.spacing.node_width,
            placed.y + self.spacing.node_height / 2.0,
        ))
    }

    /// Left-center anchor: where incoming ribbons arrive.
    pub fn in_anchor(&self, node: NodeIndex) -> Option<(f32, f32)> {
        let placed = self.placement(node)?;
        Some((placed.x, placed.y + self.spacing.node_height / 2.0))
    }

    pub fn is_feedback(&self, edge: EdgeIndex) -> bool {
        self.feedback_edges.contains(&edge)
    }
}

/// Fit-to-viewport scale for one solved layout (#643 repair
/// P1-1): the uniform scale that fits the layout extents plus
/// `pad` graph units on every side inside the viewport, clamped
/// to `[min_scale, max_scale]`. Degenerate inputs (zero or
/// non-finite extents/viewport) fall back to `min_scale` rather
/// than producing NaN geometry; an empty layout fits at 1.0.
pub fn fit_scale(
    layout_width: f32,
    layout_height: f32,
    viewport_width: f32,
    viewport_height: f32,
    pad: f32,
    min_scale: f32,
    max_scale: f32,
) -> f32 {
    if !min_scale.is_finite() || !max_scale.is_finite() || min_scale <= 0.0 || min_scale > max_scale
    {
        return 1.0;
    }
    if layout_width <= 0.0 && layout_height <= 0.0 {
        return 1.0f32.clamp(min_scale, max_scale);
    }
    if !layout_width.is_finite()
        || !layout_height.is_finite()
        || !viewport_width.is_finite()
        || !viewport_height.is_finite()
        || viewport_width <= 0.0
        || viewport_height <= 0.0
    {
        return min_scale;
    }
    let padded_w = layout_width.max(0.0) + pad.max(0.0) * 2.0;
    let padded_h = layout_height.max(0.0) + pad.max(0.0) * 2.0;
    let scale = (viewport_width / padded_w).min(viewport_height / padded_h);
    if scale.is_finite() {
        scale.clamp(min_scale, max_scale)
    } else {
        min_scale
    }
}

/// Spec ribbon width: `clamp(log10(volume) * scale, min, max)`
/// (`visual-design-tokens-and-canvases.md` section 2.3). Volumes
/// below 1 clamp to the minimum; non-finite parameters fall back
/// to the minimum width rather than painting NaN geometry.
pub fn flow_width(quantity: i64, min: f32, max: f32, scale: f32) -> f32 {
    if !min.is_finite() || !max.is_finite() || !scale.is_finite() || min > max {
        return min.max(0.0);
    }
    if quantity <= 1 {
        return min;
    }
    let width = (quantity as f64).log10() as f32 * scale;
    if width.is_finite() {
        width.clamp(min, max)
    } else {
        min
    }
}

fn node_sort_key(graph: &DagGraph, node: NodeIndex) -> (Tier, i64, usize) {
    let payload = &graph[node];
    (payload.tier, payload.type_id, node.index())
}

/// Phase 1: every edge that must be ignored for ranking so the
/// remainder is a DAG. Pre-flagged credit edges first, then
/// deterministic Kahn cycle breaks.
fn feedback_arc_set(graph: &DagGraph) -> HashSet<EdgeIndex> {
    let mut feedback: HashSet<EdgeIndex> = graph
        .edge_indices()
        .filter(|&edge| graph[edge].feedback_credit)
        .collect();
    let mut remaining: HashSet<NodeIndex> = graph.node_indices().collect();
    loop {
        // One Kahn pass over the remaining subgraph.
        let mut progressed = true;
        while progressed {
            progressed = false;
            let ready: Vec<NodeIndex> = remaining
                .iter()
                .copied()
                .filter(|&node| {
                    graph.edges_directed(node, Direction::Incoming).all(|edge| {
                        feedback.contains(&edge.id()) || !remaining.contains(&edge.source())
                    })
                })
                .collect();
            for node in ready {
                remaining.remove(&node);
                progressed = true;
            }
        }
        if remaining.is_empty() {
            return feedback;
        }
        // Stuck on a cycle: flag the incoming cyclic edges of the
        // deterministically smallest remaining node, then retry.
        let breaker = remaining
            .iter()
            .copied()
            .min_by_key(|&node| node_sort_key(graph, node))
            .expect("remaining is non-empty");
        let mut flagged_any = false;
        for edge in graph.edges_directed(breaker, Direction::Incoming) {
            if remaining.contains(&edge.source()) && !feedback.contains(&edge.id()) {
                feedback.insert(edge.id());
                flagged_any = true;
            }
        }
        if !flagged_any {
            // Self-contained guard: a remaining node with no
            // cyclic incoming edge would have been Kahn-ready.
            remaining.remove(&breaker);
        }
    }
}

/// Deterministic topological order over unflagged edges (the
/// graph minus `feedback` is acyclic by construction).
fn topo_order(graph: &DagGraph, feedback: &HashSet<EdgeIndex>) -> Vec<NodeIndex> {
    let mut indegree: HashMap<NodeIndex, usize> = graph
        .node_indices()
        .map(|node| {
            let degree = graph
                .edges_directed(node, Direction::Incoming)
                .filter(|edge| !feedback.contains(&edge.id()))
                .count();
            (node, degree)
        })
        .collect();
    let mut ready: BTreeSet<(Tier, i64, usize)> = indegree
        .iter()
        .filter(|(_, &degree)| degree == 0)
        .map(|(&node, _)| node_sort_key(graph, node))
        .collect();
    let mut by_key: HashMap<(Tier, i64, usize), NodeIndex> = graph
        .node_indices()
        .map(|node| (node_sort_key(graph, node), node))
        .collect();
    let mut order = Vec::with_capacity(graph.node_count());
    while let Some(key) = ready.pop_first() {
        let Some(node) = by_key.remove(&key) else {
            continue;
        };
        order.push(node);
        for edge in graph.edges_directed(node, Direction::Outgoing) {
            if feedback.contains(&edge.id()) {
                continue;
            }
            let target = edge.target();
            if let Some(degree) = indegree.get_mut(&target) {
                *degree = degree.saturating_sub(1);
                if *degree == 0 {
                    ready.insert(node_sort_key(graph, target));
                }
            }
        }
    }
    // Acyclic remainder guarantees full coverage; any straggler
    // (impossible unless the feedback phase regresses) appends
    // in sort order so layout never silently drops a node.
    if order.len() < graph.node_count() {
        let mut rest: Vec<NodeIndex> = graph
            .node_indices()
            .filter(|node| !order.contains(node))
            .collect();
        rest.sort_by_key(|&node| node_sort_key(graph, node));
        order.extend(rest);
    }
    order
}

fn barycenter_sweep(
    graph: &DagGraph,
    feedback: &HashSet<EdgeIndex>,
    layers: &mut [Vec<NodeIndex>],
    downward: bool,
) {
    let layer_range: Vec<usize> = if downward {
        (1..layers.len()).collect()
    } else {
        (0..layers.len().saturating_sub(1)).rev().collect()
    };
    for layer_at in layer_range {
        let reference_at = if downward { layer_at - 1 } else { layer_at + 1 };
        let reference_pos: HashMap<NodeIndex, f64> = layers[reference_at]
            .iter()
            .enumerate()
            .map(|(position, &node)| (node, position as f64))
            .collect();
        let direction = if downward {
            Direction::Incoming
        } else {
            Direction::Outgoing
        };
        let current: Vec<NodeIndex> = layers[layer_at].clone();
        let mut keyed: Vec<(f64, Tier, i64, usize, NodeIndex)> = current
            .iter()
            .enumerate()
            .map(|(position, &node)| {
                let mut sum = 0.0f64;
                let mut count = 0usize;
                for edge in graph.edges_directed(node, direction) {
                    if feedback.contains(&edge.id()) {
                        continue;
                    }
                    let neighbor = if downward {
                        edge.source()
                    } else {
                        edge.target()
                    };
                    if let Some(&neighbor_pos) = reference_pos.get(&neighbor) {
                        sum += neighbor_pos;
                        count += 1;
                    }
                }
                let barycenter = if count > 0 {
                    sum / count as f64
                } else {
                    position as f64
                };
                let (tier, type_id, index) = node_sort_key(graph, node);
                (barycenter, tier, type_id, index, node)
            })
            .collect();
        keyed.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        layers[layer_at] = keyed.into_iter().map(|entry| entry.4).collect();
    }
}

/// Solve one layout from scratch. Pure: same graph and spacing
/// in, byte-identical placements out.
pub fn compute_layout(graph: &DagGraph, spacing: LayoutSpacing) -> GraphLayout {
    let feedback = feedback_arc_set(graph);
    let order = topo_order(graph, &feedback);

    // Phase 2: tier-seeded longest-path ranks.
    let mut rank: HashMap<NodeIndex, usize> = HashMap::new();
    for &node in &order {
        let mut assigned = graph[node].tier.base_rank();
        for edge in graph.edges_directed(node, Direction::Incoming) {
            if feedback.contains(&edge.id()) {
                continue;
            }
            if let Some(&pred_rank) = rank.get(&edge.source()) {
                assigned = assigned.max(pred_rank + 1);
            }
        }
        rank.insert(node, assigned);
    }
    // Compress unused tier columns, preserving order.
    let used: BTreeSet<usize> = rank.values().copied().collect();
    let compressed: HashMap<usize, usize> = used
        .iter()
        .enumerate()
        .map(|(at, &raw)| (raw, at))
        .collect();
    let layer_count = used.len();
    let mut layers: Vec<Vec<NodeIndex>> = vec![Vec::new(); layer_count];
    for &node in &order {
        let at = compressed[&rank[&node]];
        layers[at].push(node);
    }
    for layer in &mut layers {
        layer.sort_by_key(|&node| node_sort_key(graph, node));
    }

    // Phase 3: barycenter uncrossing (fixed sweep count).
    if layer_count > 1 {
        barycenter_sweep(graph, &feedback, &mut layers, true);
        barycenter_sweep(graph, &feedback, &mut layers, false);
        barycenter_sweep(graph, &feedback, &mut layers, true);
        barycenter_sweep(graph, &feedback, &mut layers, false);
    }

    // Phase 4: coordinates, layers vertically centered AND the
    // whole layout centered on the graph origin (#643 repair
    // P1-1): egui-snarl's initial view and double-click centering
    // both frame the node bounding box around (0, 0) semantics,
    // so a layout growing only into positive x/y opened with
    // its output column off-canvas. Subtracting half extents
    // puts the layout center at the origin; `width`/`height`
    // stay the full extents for fit-to-viewport math.
    let tallest = layers.iter().map(Vec::len).max().unwrap_or(0);
    let max_height = if tallest == 0 {
        0.0
    } else {
        tallest as f32 * spacing.node_height + (tallest - 1) as f32 * spacing.layer_gap
    };
    let width = if layer_count == 0 {
        0.0
    } else {
        layer_count as f32 * spacing.node_width + (layer_count - 1) as f32 * spacing.rank_gap
    };
    let mut placements = Vec::with_capacity(graph.node_count());
    let mut lookup = HashMap::with_capacity(graph.node_count());
    for (layer_at, layer) in layers.iter().enumerate() {
        let layer_height = if layer.is_empty() {
            0.0
        } else {
            layer.len() as f32 * spacing.node_height + (layer.len() - 1) as f32 * spacing.layer_gap
        };
        let y_offset = (max_height - layer_height) / 2.0;
        for (position, &node) in layer.iter().enumerate() {
            let placement = NodePlacement {
                node,
                rank: layer_at,
                order: position,
                x: layer_at as f32 * (spacing.node_width + spacing.rank_gap) - width / 2.0,
                y: y_offset + position as f32 * (spacing.node_height + spacing.layer_gap)
                    - max_height / 2.0,
            };
            lookup.insert(node, placements.len());
            placements.push(placement);
        }
    }
    let mut feedback_edges: Vec<EdgeIndex> = feedback.into_iter().collect();
    feedback_edges.sort_by_key(|edge| edge.index());
    tracing::debug!(
        "[INDUSTRY] sankey layout solved nodes={} layers={} feedback_edges={}",
        placements.len(),
        layer_count,
        feedback_edges.len()
    );
    GraphLayout {
        placements,
        feedback_edges,
        spacing,
        width,
        height: max_height,
        lookup,
    }
}

// FxHash-style combine, mirrored from the Pantry fingerprint so
// cache keys stay a few ops per field even in debug builds.
fn mix_u64(state: u64, value: u64) -> u64 {
    (state.rotate_left(5) ^ value).wrapping_mul(0x517C_C1B7_2722_0A95)
}

fn finalize_mix(state: u64) -> u64 {
    let mut z = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn sorted_nodes(graph: &DagGraph) -> Vec<NodeIndex> {
    let mut nodes: Vec<NodeIndex> = graph.node_indices().collect();
    nodes.sort_by_key(|&node| (graph[node].type_id, node.index()));
    nodes
}

/// Topology identity: node identities/tiers/kinds plus the edge
/// set (endpoints by type, credit flag) — everything about the
/// graph's SHAPE, nothing about demanded quantities.
pub fn topology_hash(graph: &DagGraph) -> u64 {
    let mut state = mix_u64(0x5341_4E4B_4559_0001, graph.node_count() as u64);
    for node in sorted_nodes(graph) {
        let payload = &graph[node];
        state = mix_u64(state, payload.type_id as u64);
        state = mix_u64(state, payload.tier.base_rank() as u64);
        state = mix_u64(state, payload.kind as u64);
        state = mix_u64(state, payload.production_activity_id.unwrap_or(0) as u64);
    }
    let mut edges: Vec<(i64, i64, bool)> = graph
        .edge_indices()
        .filter_map(|edge| {
            let (from, to) = graph.edge_endpoints(edge)?;
            Some((
                graph[from].type_id,
                graph[to].type_id,
                graph[edge].feedback_credit,
            ))
        })
        .collect();
    edges.sort_unstable();
    state = mix_u64(state, edges.len() as u64);
    for (from, to, credit) in edges {
        state = mix_u64(state, from as u64);
        state = mix_u64(state, to as u64);
        state = mix_u64(state, u64::from(credit));
    }
    finalize_mix(state)
}

/// Demanded-quantity identity (the run counts driver): per-type
/// `quantity_required`, which is what whole-run counts derive
/// from. A quantity edit re-solves layout; a Build/Buy toggle
/// (which changes neither topology nor quantities) does not.
pub fn quantity_fingerprint(graph: &DagGraph) -> u64 {
    let mut state = mix_u64(0x5341_4E4B_4559_0002, graph.node_count() as u64);
    for node in sorted_nodes(graph) {
        state = mix_u64(state, graph[node].type_id as u64);
        state = mix_u64(state, graph[node].quantity_required as u64);
        state = mix_u64(state, graph[node].quantity_supplied as u64);
    }
    finalize_mix(state)
}

/// The full cache key: topology, run-driving quantities, and the
/// spacing the coordinates were solved in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutKey {
    pub topology_hash: u64,
    pub quantity_fingerprint: u64,
    pub spacing_bits: [u32; 4],
}

impl LayoutKey {
    pub fn new(graph: &DagGraph, spacing: LayoutSpacing) -> Self {
        Self {
            topology_hash: topology_hash(graph),
            quantity_fingerprint: quantity_fingerprint(graph),
            spacing_bits: [
                spacing.node_width.to_bits(),
                spacing.node_height.to_bits(),
                spacing.rank_gap.to_bits(),
                spacing.layer_gap.to_bits(),
            ],
        }
    }
}

/// Layout memo: `ensure` solves at most once per key. `revision`
/// increments on every solve and keys the canvas ribbon
/// tessellation cache.
#[derive(Debug, Clone, Default)]
pub struct LayoutCache {
    key: Option<LayoutKey>,
    layout: Option<GraphLayout>,
    solve_count: usize,
    revision: u64,
}

impl LayoutCache {
    pub fn ensure(&mut self, graph: &DagGraph, spacing: LayoutSpacing) -> &GraphLayout {
        let key = LayoutKey::new(graph, spacing);
        if self.key != Some(key) {
            self.layout = Some(compute_layout(graph, spacing));
            self.key = Some(key);
            self.solve_count = self.solve_count.saturating_add(1);
            self.revision = self.revision.saturating_add(1);
            tracing::debug!(
                "[INDUSTRY] sankey layout cache solve #{} revision={}",
                self.solve_count,
                self.revision
            );
        }
        self.layout.as_ref().expect("solved above")
    }

    /// How many times the Sugiyama solver actually ran. The
    /// frame path asserts this never moves across pan/zoom.
    pub fn solve_count(&self) -> usize {
        self.solve_count
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn current_key(&self) -> Option<LayoutKey> {
        self.key
    }
}

#[cfg(test)]
mod tests {
    use super::super::{graph_from_chain, DagNodeKind, EdgeFlow, NodePayload};
    use super::*;
    use crate::names::industry_ref::IndustryRef;
    use crate::production_chain::build_chain;
    use petgraph::stable_graph::StableDiGraph;
    use std::time::{Duration, Instant};

    const SPACING: LayoutSpacing = LayoutSpacing {
        node_width: 200.0,
        node_height: 80.0,
        rank_gap: 60.0,
        layer_gap: 20.0,
    };

    fn fixture() -> IndustryRef {
        let json = r#"{"materials":[{"typeId":100,"activityId":1,"materialTypeId":200,"quantity":2},{"typeId":100,"activityId":1,"materialTypeId":34,"quantity":5},{"typeId":101,"activityId":11,"materialTypeId":34,"quantity":7},{"typeId":102,"activityId":1,"materialTypeId":401,"quantity":1},{"typeId":103,"activityId":1,"materialTypeId":400,"quantity":3},{"typeId":103,"activityId":1,"materialTypeId":34,"quantity":2}],"products":[{"typeId":100,"activityId":1,"productTypeId":300,"quantity":1},{"typeId":101,"activityId":11,"productTypeId":200,"quantity":10},{"typeId":102,"activityId":1,"productTypeId":400,"quantity":1},{"typeId":103,"activityId":1,"productTypeId":401,"quantity":1}]}"#;
        IndustryRef::from_json(json).expect("fixture loads")
    }

    fn payload(type_id: i64, tier: Tier) -> NodePayload {
        NodePayload {
            type_id,
            tier,
            kind: DagNodeKind::Produced,
            production_activity_id: None,
            quantity_required: 1,
            quantity_supplied: 0,
        }
    }

    fn flow() -> EdgeFlow {
        EdgeFlow {
            quantity: 1,
            feedback_credit: false,
        }
    }

    #[test]
    fn layout_is_deterministic_and_tier_ordered() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let graph = graph_from_chain(&tree).expect("graph");
        let first = compute_layout(&graph, SPACING);
        let second = compute_layout(&graph, SPACING);
        assert_eq!(first.placements, second.placements);
        let by_type = super::super::node_index_by_type(&graph);
        let rank = |type_id: i64| first.placement(by_type[&type_id]).expect("placed").rank;
        // Raw -> Reaction -> Manufacturing, strictly rightward.
        assert!(rank(34) < rank(200));
        assert!(rank(200) < rank(300));
        assert!(first.feedback_edges.is_empty());
        // Anchors sit on the card edges.
        let (x, y) = first.out_anchor(by_type[&34]).expect("anchor");
        let placed = first.placement(by_type[&34]).expect("placed");
        assert_eq!(x, placed.x + SPACING.node_width);
        assert_eq!(y, placed.y + SPACING.node_height / 2.0);
        // Layout is centered on the origin (P1-1): the node
        // bounding box (placements + card size) is symmetric
        // about (0, 0) and matches the reported extents.
        let min_x = first
            .placements
            .iter()
            .map(|p| p.x)
            .fold(f32::MAX, f32::min);
        let max_x = first
            .placements
            .iter()
            .map(|p| p.x + SPACING.node_width)
            .fold(f32::MIN, f32::max);
        let min_y = first
            .placements
            .iter()
            .map(|p| p.y)
            .fold(f32::MAX, f32::min);
        let max_y = first
            .placements
            .iter()
            .map(|p| p.y + SPACING.node_height)
            .fold(f32::MIN, f32::max);
        assert_eq!((min_x, max_x), (-first.width / 2.0, first.width / 2.0));
        assert_eq!((min_y, max_y), (-first.height / 2.0, first.height / 2.0));
    }

    #[test]
    fn cycle_credit_is_flagged_and_product_stays_right() {
        let fx = fixture();
        let tree = build_chain(&fx, 400, 1).expect("400 x1");
        let graph = graph_from_chain(&tree).expect("graph");
        let layout = compute_layout(&graph, SPACING);
        let by_type = super::super::node_index_by_type(&graph);
        let credit = graph
            .find_edge(by_type[&400], by_type[&401])
            .expect("credit edge");
        assert!(layout.is_feedback(credit));
        assert_eq!(layout.placements.len(), 3);
        let rank = |type_id: i64| layout.placement(by_type[&type_id]).expect("placed").rank;
        // The credit loop must not pull 400 left of its input 401.
        assert!(rank(401) < rank(400));
        assert!(rank(34) < rank(401));
    }

    #[test]
    fn unflagged_cycle_breaks_deterministically() {
        let mut graph: DagGraph = StableDiGraph::default();
        let a = graph.add_node(payload(10, Tier::Raw));
        let b = graph.add_node(payload(20, Tier::Raw));
        let c = graph.add_node(payload(30, Tier::Raw));
        graph.add_edge(a, b, flow());
        graph.add_edge(b, c, flow());
        let closing = graph.add_edge(c, a, flow());
        let layout = compute_layout(&graph, SPACING);
        assert_eq!(layout.placements.len(), 3);
        // Smallest remaining node is type 10, so C -> A breaks.
        assert_eq!(layout.feedback_edges, vec![closing]);
        let rank = |node: NodeIndex| layout.placement(node).expect("placed").rank;
        assert!(rank(a) < rank(b));
        assert!(rank(b) < rank(c));
        // And the break choice is stable across solves.
        assert_eq!(
            compute_layout(&graph, SPACING).placements,
            layout.placements
        );
    }

    #[test]
    fn barycenter_uncrosses_a_bow_tie() {
        let mut graph: DagGraph = StableDiGraph::default();
        let s1 = graph.add_node(payload(1, Tier::Raw));
        let s2 = graph.add_node(payload(2, Tier::Raw));
        let t1 = graph.add_node(payload(3, Tier::Manufacturing));
        let t2 = graph.add_node(payload(4, Tier::Manufacturing));
        // Initial type order would stack T1 above T2 and cross.
        graph.add_edge(s1, t2, flow());
        graph.add_edge(s2, t1, flow());
        let layout = compute_layout(&graph, SPACING);
        let order = |node: NodeIndex| layout.placement(node).expect("placed").order;
        assert!(order(t2) < order(t1), "barycenter must uncross");
    }

    #[test]
    fn cache_never_resolves_for_the_same_key() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let mut graph = graph_from_chain(&tree).expect("graph");
        let mut cache = LayoutCache::default();
        cache.ensure(&graph, SPACING);
        assert_eq!(cache.solve_count(), 1);
        let revision = cache.revision();
        // Simulated pan/zoom frames: identical inputs, no solves.
        for _ in 0..120 {
            cache.ensure(&graph, SPACING);
        }
        assert_eq!(cache.solve_count(), 1);
        assert_eq!(cache.revision(), revision);
        // A quantity (run-count driver) change re-solves once.
        let some_node = graph.node_indices().next().expect("node");
        graph[some_node].quantity_required += 1;
        cache.ensure(&graph, SPACING);
        assert_eq!(cache.solve_count(), 2);
        // A spacing change re-solves once more, then settles.
        let wider = LayoutSpacing {
            rank_gap: 90.0,
            ..SPACING
        };
        cache.ensure(&graph, wider);
        cache.ensure(&graph, wider);
        assert_eq!(cache.solve_count(), 3);
    }

    #[test]
    fn fit_scale_fits_extents_and_clamps() {
        // 1000x500 layout + 16 pad into 516x266 viewport: both
        // axes give exactly 0.5.
        assert_eq!(fit_scale(1000.0, 500.0, 516.0, 266.0, 16.0, 0.05, 2.0), 0.5);
        // Tiny graph in a big viewport clamps at max scale.
        assert_eq!(fit_scale(100.0, 50.0, 2000.0, 1000.0, 0.0, 0.05, 2.0), 2.0);
        // Huge graph clamps at min scale instead of vanishing.
        assert_eq!(
            fit_scale(2400.0, 4340.0, 545.0, 560.0, 16.0, 0.05, 2.0),
            560.0 / 4372.0
        );
        // Degenerate inputs never produce NaN.
        assert_eq!(fit_scale(0.0, 0.0, 100.0, 100.0, 0.0, 0.05, 2.0), 1.0);
        assert_eq!(fit_scale(100.0, 100.0, 0.0, 100.0, 0.0, 0.05, 2.0), 0.05);
        assert!(fit_scale(f32::NAN, 10.0, 100.0, 100.0, 0.0, 0.05, 2.0).is_finite());
    }

    #[test]
    fn flow_width_matches_spec_literals() {
        // w = clamp(log10(v) * 3.2, 1.5, 14.0), hand-computed.
        assert_eq!(flow_width(0, 1.5, 14.0, 3.2), 1.5);
        assert_eq!(flow_width(1, 1.5, 14.0, 3.2), 1.5);
        assert_eq!(flow_width(10, 1.5, 14.0, 3.2), 3.2);
        assert_eq!(flow_width(100, 1.5, 14.0, 3.2), 6.4);
        assert_eq!(flow_width(10_000, 1.5, 14.0, 3.2), 12.8);
        assert_eq!(flow_width(1_000_000, 1.5, 14.0, 3.2), 14.0);
        assert_eq!(flow_width(100, 1.5, 14.0, f32::NAN), 1.5);
    }

    fn synthetic_150() -> DagGraph {
        // 10 layers of 15: a Capital/T2-shaped fan-in without
        // touching bundled data, tiers cycling the PI ladder into
        // Reaction/Manufacturing so rank seeding is exercised.
        let mut graph: DagGraph = StableDiGraph::default();
        let tiers = [
            Tier::P0,
            Tier::P1,
            Tier::P2,
            Tier::P3,
            Tier::P4,
            Tier::Moon,
            Tier::Reaction,
            Tier::Reaction,
            Tier::Manufacturing,
            Tier::Manufacturing,
        ];
        let mut layers: Vec<Vec<NodeIndex>> = Vec::new();
        for (layer_at, tier) in tiers.iter().enumerate() {
            let mut layer = Vec::new();
            for slot in 0..15usize {
                let type_id = (layer_at * 100 + slot + 1) as i64;
                layer.push(graph.add_node(NodePayload {
                    type_id,
                    tier: *tier,
                    kind: DagNodeKind::Produced,
                    production_activity_id: None,
                    quantity_required: (slot * 7 + layer_at + 1) as i64,
                    quantity_supplied: 0,
                }));
            }
            layers.push(layer);
        }
        for pair in layers.windows(2) {
            for (slot, &to) in pair[1].iter().enumerate() {
                let from_a = pair[0][slot];
                let from_b = pair[0][(slot + 5) % 15];
                graph.add_edge(
                    from_a,
                    to,
                    EdgeFlow {
                        quantity: 10 + slot as i64,
                        feedback_credit: false,
                    },
                );
                if from_b != from_a {
                    graph.add_edge(
                        from_b,
                        to,
                        EdgeFlow {
                            quantity: 3,
                            feedback_credit: false,
                        },
                    );
                }
            }
        }
        graph
    }

    #[test]
    fn layout_150_nodes_under_5ms_best_of_n() {
        let graph = synthetic_150();
        assert_eq!(graph.node_count(), 150);
        // Warm-up so lazy statics never pollute the samples.
        let layout = compute_layout(&graph, SPACING);
        assert_eq!(layout.placements.len(), 150);
        let mut best = Duration::MAX;
        for _ in 0..9 {
            let started = Instant::now();
            let solved = compute_layout(&graph, SPACING);
            best = best.min(started.elapsed());
            std::hint::black_box(&solved);
        }
        assert!(
            best < Duration::from_millis(5),
            "150-node Sugiyama layout took {best:?} (best of 9), budget 5.0 ms"
        );
        // Tier columns are ordered P0 .. Manufacturing left to
        // right by construction of the synthetic ladder.
        let min_rank = layout.placements.iter().map(|p| p.rank).min().expect("min");
        let max_rank = layout.placements.iter().map(|p| p.rank).max().expect("max");
        assert_eq!((min_rank, max_rank), (0, 9));
    }
}
