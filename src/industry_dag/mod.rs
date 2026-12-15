//! Industry and Planetary Industry Sankey-DAG domain (#643).
//!
//! [`mod@layout`] owns the cached Sugiyama layered layout over a
//! `petgraph::stable_graph::StableDiGraph`; [`make_vs_buy`] owns
//! the slippage-aware market valuation. This module owns the
//! graph itself: the deterministic tier vocabulary and the two
//! builders that turn existing deterministic calculators into a
//! flow graph — [`graph_from_chain`] over a
//! [`crate::production_chain::ChainNode`] tree (the quantity
//! truth; this module only merges repeated types and re-aims
//! edges along material flow) and [`graph_from_schematics`] over
//! bundled planet schematics for one colony's factories.
//!
//! Flow direction is material -> product (left to right on the
//! canvas). A tree `Cycle` leaf becomes a flagged feedback-credit
//! edge back into its ancestor type: flagged, valued, and drawn,
//! never dropped. No economics is computed here.

pub mod layout;
pub mod make_vs_buy;
pub mod slot_scheduler;

use std::collections::BTreeMap;

use petgraph::stable_graph::{NodeIndex, StableDiGraph};

use crate::names::industry_ref::{MANUFACTURING_ACTIVITY_ID, REACTION_ACTIVITY_ID};
use crate::names::planet_schematics::{PlanetSchematic, PlanetSchematicsRef};
use crate::production_chain::{ChainNode, ChainNodeKind};

/// Deterministic left-to-right tier vocabulary. Declaration order
/// IS the rank order: raw inputs first, then the Planetary
/// Industry ladder `P0..P4`, Moon, Reaction, Invention, and
/// Manufacturing last (issue #643 tier contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Raw,
    P0,
    P1,
    P2,
    P3,
    P4,
    Moon,
    Reaction,
    Invention,
    Manufacturing,
}

impl Tier {
    /// Every tier in rank order (test and legend enumeration).
    pub const ALL: [Tier; 10] = [
        Tier::Raw,
        Tier::P0,
        Tier::P1,
        Tier::P2,
        Tier::P3,
        Tier::P4,
        Tier::Moon,
        Tier::Reaction,
        Tier::Invention,
        Tier::Manufacturing,
    ];

    /// Base Sugiyama rank before edge constraints push a consumer
    /// right of its suppliers.
    pub fn base_rank(self) -> usize {
        self as usize
    }

    /// Short canvas word (never a numeric id).
    pub fn label(self) -> &'static str {
        match self {
            Tier::Raw => "Raw",
            Tier::P0 => "P0",
            Tier::P1 => "P1",
            Tier::P2 => "P2",
            Tier::P3 => "P3",
            Tier::P4 => "P4",
            Tier::Moon => "Moon",
            Tier::Reaction => "Reaction",
            Tier::Invention => "Invention",
            Tier::Manufacturing => "Manufacturing",
        }
    }
}

/// What a DAG node is in production terms. `Produced` nodes are
/// the only Build/Buy-toggleable ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DagNodeKind {
    Produced,
    RawMaterial,
    PlanetFactory,
    MultipleBlueprints,
    Truncated,
}

/// One merged graph node: every tree occurrence of a type summed
/// into one payload so repeated materials draw once. Demand and
/// supply stay separate (#643 repair P2-6): `quantity_required`
/// is what consumers demand of this type, `quantity_supplied`
/// what producers on this graph make of it (colony factories;
/// always 0 for production-chain graphs, whose tree quantities
/// are all demand). A type made and used on one colony carries
/// both, and coverage rings compare stock against demand only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePayload {
    pub type_id: i64,
    pub tier: Tier,
    pub kind: DagNodeKind,
    pub production_activity_id: Option<i64>,
    pub quantity_required: i64,
    pub quantity_supplied: i64,
}

/// One material-flow edge (material -> product). Feedback-credit
/// edges are byproduct loops preserved from tree cycle leaves:
/// excluded from rank assignment, included in every total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeFlow {
    pub quantity: i64,
    pub feedback_credit: bool,
}

/// The canonical Sankey graph type (stable indices so layout and
/// canvas caches can key on node identity across rebuilds).
pub type DagGraph = StableDiGraph<NodePayload, EdgeFlow>;

fn tier_for_chain_node(node: &ChainNode) -> Tier {
    match node.kind {
        ChainNodeKind::Produced | ChainNodeKind::Truncated => {
            match node.production_activity_id {
                Some(REACTION_ACTIVITY_ID) => Tier::Reaction,
                Some(MANUFACTURING_ACTIVITY_ID) => Tier::Manufacturing,
                // Produced nodes always carry one of the two
                // bundled activities; anything else is displayed
                // with the manufacturing column rather than lost.
                _ => Tier::Manufacturing,
            }
        }
        ChainNodeKind::RawMaterial | ChainNodeKind::Cycle | ChainNodeKind::MultipleBlueprints => {
            Tier::Raw
        }
    }
}

fn kind_for_chain_node(node: &ChainNode) -> DagNodeKind {
    match node.kind {
        ChainNodeKind::Produced => DagNodeKind::Produced,
        ChainNodeKind::RawMaterial | ChainNodeKind::Cycle => DagNodeKind::RawMaterial,
        ChainNodeKind::MultipleBlueprints => DagNodeKind::MultipleBlueprints,
        ChainNodeKind::Truncated => DagNodeKind::Truncated,
    }
}

/// Merge precedence when one type appears with several tree kinds:
/// a produced occurrence wins (the type IS producible in this
/// chain), then truncated, then ambiguous, then raw.
fn kind_precedence(kind: DagNodeKind) -> u8 {
    match kind {
        DagNodeKind::Produced => 4,
        DagNodeKind::PlanetFactory => 4,
        DagNodeKind::Truncated => 3,
        DagNodeKind::MultipleBlueprints => 2,
        DagNodeKind::RawMaterial => 1,
    }
}

fn ensure_node(
    graph: &mut DagGraph,
    index_by_type: &mut BTreeMap<i64, NodeIndex>,
    payload: NodePayload,
) -> Option<NodeIndex> {
    match index_by_type.get(&payload.type_id) {
        Some(&existing_index) => {
            let existing = &mut graph[existing_index];
            existing.quantity_required = existing
                .quantity_required
                .checked_add(payload.quantity_required)?;
            existing.quantity_supplied = existing
                .quantity_supplied
                .checked_add(payload.quantity_supplied)?;
            if kind_precedence(payload.kind) > kind_precedence(existing.kind) {
                existing.kind = payload.kind;
                existing.tier = payload.tier;
                existing.production_activity_id = payload.production_activity_id;
            }
            Some(existing_index)
        }
        None => {
            let type_id = payload.type_id;
            let index = graph.add_node(payload);
            index_by_type.insert(type_id, index);
            Some(index)
        }
    }
}

fn add_flow_edge(
    graph: &mut DagGraph,
    from: NodeIndex,
    to: NodeIndex,
    quantity: i64,
    feedback_credit: bool,
) -> Option<()> {
    if let Some(edge) = graph.find_edge(from, to) {
        let flow = &mut graph[edge];
        // A merged edge keeps the credit flag if ANY occurrence
        // was a byproduct loop; quantities always sum.
        flow.feedback_credit |= feedback_credit;
        flow.quantity = flow.quantity.checked_add(quantity)?;
        return Some(());
    }
    graph.add_edge(
        from,
        to,
        EdgeFlow {
            quantity,
            feedback_credit,
        },
    );
    Some(())
}

fn chain_walk(
    node: &ChainNode,
    graph: &mut DagGraph,
    index_by_type: &mut BTreeMap<i64, NodeIndex>,
) -> Option<NodeIndex> {
    // A cycle leaf's quantity is a byproduct credit back into
    // its ancestor, not fresh demand for that ancestor: merging
    // it into the ancestor's `quantity_required` inflated the
    // card (400 x1 showed demand 4). The credit lives on the
    // edge the caller adds, at the leaf's full quantity; the
    // node merge contributes zero demand (#643 repair P2-6).
    let demanded = if node.kind == ChainNodeKind::Cycle {
        0
    } else {
        node.quantity_required
    };
    let node_index = ensure_node(
        graph,
        index_by_type,
        NodePayload {
            type_id: node.type_id,
            tier: tier_for_chain_node(node),
            kind: kind_for_chain_node(node),
            production_activity_id: node.production_activity_id,
            quantity_required: demanded,
            quantity_supplied: 0,
        },
    )?;
    for child in &node.dependencies {
        let child_index = chain_walk(child, graph, index_by_type)?;
        add_flow_edge(
            graph,
            child_index,
            node_index,
            child.quantity_required,
            child.kind == ChainNodeKind::Cycle,
        )?;
    }
    // A cycle leaf has no dependencies: its edge into the parent
    // (added by the caller) points back at an ancestor type that
    // already exists as a node, which is exactly the feedback
    // loop the layout flags instead of dropping.
    Some(node_index)
}

/// Build the flow DAG for one production-chain tree. Returns
/// `None` only on a checked-sum overflow while merging repeated
/// types. Node insertion order is tree preorder — deterministic
/// for a given tree.
pub fn graph_from_chain(tree: &ChainNode) -> Option<DagGraph> {
    let mut graph = StableDiGraph::default();
    let mut index_by_type: BTreeMap<i64, NodeIndex> = BTreeMap::new();
    chain_walk(tree, &mut graph, &mut index_by_type)?;
    tracing::debug!(
        "[INDUSTRY] sankey graph from chain nodes={} edges={}",
        graph.node_count(),
        graph.edge_count()
    );
    Some(graph)
}

/// Infer the PI tier of every type in the bundled schematics by
/// longest chain: a type that only ever appears as an input is
/// `P0`; an output sits one tier above its highest input. The
/// bundled catalogue's deepest chain is `P4` — anything deeper
/// (corrupt or future data) clamps to `P4` rather than inventing
/// a tier. Deterministic: independent of schematic file order.
pub fn infer_pi_tiers(schematics: &PlanetSchematicsRef) -> BTreeMap<i64, Tier> {
    fn tier_at(depth: usize) -> Tier {
        match depth {
            0 => Tier::P0,
            1 => Tier::P1,
            2 => Tier::P2,
            3 => Tier::P3,
            _ => Tier::P4,
        }
    }
    // Relax to a fixed point: at most one pass per chain link,
    // and the catalogue is acyclic by loader validation (no
    // schematic output repeats any of its own inputs and the
    // bundled chains are 4 deep), so a bounded loop suffices.
    let mut depth_by_type: BTreeMap<i64, usize> = BTreeMap::new();
    for schematic in &schematics.schematics {
        for input in &schematic.inputs {
            depth_by_type.entry(input.type_id).or_insert(0);
        }
        depth_by_type.entry(schematic.output.type_id).or_insert(0);
    }
    for _ in 0..schematics.schematics.len().max(1) {
        let mut changed = false;
        for schematic in &schematics.schematics {
            let needed = schematic
                .inputs
                .iter()
                .filter_map(|input| depth_by_type.get(&input.type_id).copied())
                .max()
                .map_or(1, |deepest| deepest + 1);
            let entry = depth_by_type.entry(schematic.output.type_id).or_insert(0);
            if needed > *entry {
                *entry = needed;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    tracing::debug!("[PI] inferred pi tiers types={}", depth_by_type.len());
    depth_by_type
        .into_iter()
        .map(|(type_id, depth)| (type_id, tier_at(depth)))
        .collect()
}

/// Build the flow DAG for a set of installed colony factories:
/// one `(schematic, pin_count)` per distinct installed schematic.
/// Edge quantities are per-cycle amounts times pin count. Node
/// demand (`quantity_required`) aggregates INPUT occurrences and
/// supply (`quantity_supplied`) OUTPUT occurrences separately
/// (#643 repair P2-6): an intermediate made and used on the same
/// colony carries both, never their sum. Ribbon-width unit:
/// per-cycle quantities as-is — PI tiers run different cycle
/// lengths (P1 30 min, P2 1 h, ...), so widths compare batch
/// sizes, not per-hour rates; normalizing to a rate would need
/// cycle-time data per schematic (see DECISIONS #643 repair).
/// Returns `None` on a checked-arithmetic overflow.
pub fn graph_from_schematics(
    factories: &[(&PlanetSchematic, i64)],
    pi_tiers: &BTreeMap<i64, Tier>,
) -> Option<DagGraph> {
    let mut graph = StableDiGraph::default();
    let mut index_by_type: BTreeMap<i64, NodeIndex> = BTreeMap::new();
    for (schematic, pin_count) in factories {
        if *pin_count < 1 {
            continue;
        }
        let output_qty = schematic.output.quantity.checked_mul(*pin_count)?;
        let output_index = ensure_node(
            &mut graph,
            &mut index_by_type,
            NodePayload {
                type_id: schematic.output.type_id,
                tier: pi_tiers
                    .get(&schematic.output.type_id)
                    .copied()
                    .unwrap_or(Tier::P1),
                kind: DagNodeKind::PlanetFactory,
                production_activity_id: None,
                quantity_required: 0,
                quantity_supplied: output_qty,
            },
        )?;
        for input in &schematic.inputs {
            let input_qty = input.quantity.checked_mul(*pin_count)?;
            let input_kind = if pi_tiers.contains_key(&input.type_id)
                && factories
                    .iter()
                    .any(|(other, _)| other.output.type_id == input.type_id)
            {
                DagNodeKind::PlanetFactory
            } else {
                DagNodeKind::RawMaterial
            };
            let input_index = ensure_node(
                &mut graph,
                &mut index_by_type,
                NodePayload {
                    type_id: input.type_id,
                    tier: pi_tiers.get(&input.type_id).copied().unwrap_or(Tier::P0),
                    kind: input_kind,
                    production_activity_id: None,
                    quantity_required: input_qty,
                    quantity_supplied: 0,
                },
            )?;
            add_flow_edge(&mut graph, input_index, output_index, input_qty, false)?;
        }
    }
    tracing::debug!(
        "[PI] sankey graph from schematics nodes={} edges={}",
        graph.node_count(),
        graph.edge_count()
    );
    Some(graph)
}

/// Payload lookup by EVE type id (linear; graphs are a few
/// hundred merged nodes at most and this runs per rebuild, never
/// per frame across all nodes — callers build their own map when
/// they need every node).
pub fn node_index_by_type(graph: &DagGraph) -> BTreeMap<i64, NodeIndex> {
    graph
        .node_indices()
        .map(|index| (graph[index].type_id, index))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::industry_ref::IndustryRef;
    use crate::production_chain::build_chain;

    fn fixture() -> IndustryRef {
        let json = r#"{"materials":[{"typeId":100,"activityId":1,"materialTypeId":200,"quantity":2},{"typeId":100,"activityId":1,"materialTypeId":34,"quantity":5},{"typeId":101,"activityId":11,"materialTypeId":34,"quantity":7},{"typeId":102,"activityId":1,"materialTypeId":401,"quantity":1},{"typeId":103,"activityId":1,"materialTypeId":400,"quantity":3},{"typeId":103,"activityId":1,"materialTypeId":34,"quantity":2}],"products":[{"typeId":100,"activityId":1,"productTypeId":300,"quantity":1},{"typeId":101,"activityId":11,"productTypeId":200,"quantity":10},{"typeId":102,"activityId":1,"productTypeId":400,"quantity":1},{"typeId":103,"activityId":1,"productTypeId":401,"quantity":1}]}"#;
        IndustryRef::from_json(json).expect("fixture loads")
    }

    #[test]
    fn tier_rank_order_is_the_issue_contract() {
        let ranks: Vec<usize> = Tier::ALL.iter().map(|tier| tier.base_rank()).collect();
        assert_eq!(ranks, (0..10).collect::<Vec<_>>());
        assert!(Tier::P0 < Tier::P4);
        assert!(Tier::P4 < Tier::Moon);
        assert!(Tier::Moon < Tier::Reaction);
        assert!(Tier::Reaction < Tier::Invention);
        assert!(Tier::Invention < Tier::Manufacturing);
        assert_eq!(Tier::Manufacturing.label(), "Manufacturing");
    }

    #[test]
    fn chain_graph_merges_repeats_and_aims_flow_forward() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let graph = graph_from_chain(&tree).expect("graph");
        // Tree preorder is 300, 200, 34(14), 34(30): three merged
        // nodes, raw 34 summed to 44, edges material -> product.
        assert_eq!(graph.node_count(), 3);
        assert_eq!(graph.edge_count(), 3);
        let by_type = node_index_by_type(&graph);
        let raw = &graph[by_type[&34]];
        assert_eq!(raw.quantity_required, 44);
        assert_eq!(raw.tier, Tier::Raw);
        assert_eq!(raw.kind, DagNodeKind::RawMaterial);
        let intermediate = &graph[by_type[&200]];
        assert_eq!(intermediate.tier, Tier::Reaction);
        assert_eq!(intermediate.kind, DagNodeKind::Produced);
        let product = &graph[by_type[&300]];
        assert_eq!(product.tier, Tier::Manufacturing);
        let edge = graph
            .find_edge(by_type[&200], by_type[&300])
            .expect("200 -> 300 flow");
        assert_eq!(graph[edge].quantity, 12);
        assert!(!graph[edge].feedback_credit);
        assert!(graph.find_edge(by_type[&300], by_type[&200]).is_none());
    }

    #[test]
    fn chain_graph_flags_cycle_credit_without_dropping_it() {
        let fx = fixture();
        let tree = build_chain(&fx, 400, 1).expect("400 x1");
        let graph = graph_from_chain(&tree).expect("graph");
        let by_type = node_index_by_type(&graph);
        // 401 -> 400 is the ordinary flow; 400 -> 401 quantity 3
        // is the preserved byproduct credit loop.
        let forward = graph
            .find_edge(by_type[&401], by_type[&400])
            .expect("401 -> 400");
        assert_eq!(graph[forward].quantity, 1);
        assert!(!graph[forward].feedback_credit);
        let credit = graph
            .find_edge(by_type[&400], by_type[&401])
            .expect("400 -> 401 credit loop");
        assert_eq!(graph[credit].quantity, 3);
        assert!(graph[credit].feedback_credit);
        // Total flow preserved: 1 + 3 + 2 (raw into 401).
        let total: i64 = graph.edge_weights().map(|flow| flow.quantity).sum();
        assert_eq!(total, 6);
        // The cycle credit is an edge, not demand inflation:
        // node 400 was built x1, so its card demand stays 1
        // (before the P2-6 repair the x3 credit merged to 4).
        assert_eq!(graph[by_type[&400]].quantity_required, 1);
        assert_eq!(graph[by_type[&401]].quantity_required, 1);
    }

    #[test]
    fn pi_tiers_match_the_bundled_ladder() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let tiers = infer_pi_tiers(&schematics);
        // Aqueous Liquids is extractor raw; Water is its P1;
        // Superconductors (P1 + P1) is P2; Ukomi Superconductor
        // (P2 inputs) is P3; Organic Mortar Applicators is P4.
        assert_eq!(tiers.get(&2268), Some(&Tier::P0));
        assert_eq!(tiers.get(&3645), Some(&Tier::P1));
        assert_eq!(tiers.get(&9838), Some(&Tier::P2));
        assert_eq!(tiers.get(&17136), Some(&Tier::P3));
        assert_eq!(tiers.get(&2870), Some(&Tier::P4));
        // Full determinism: inferring twice is byte-identical.
        assert_eq!(tiers, infer_pi_tiers(&schematics));
    }

    #[test]
    fn schematic_graph_scales_with_pin_count() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let tiers = infer_pi_tiers(&schematics);
        let water = schematics.schematic(121).expect("Water schematic");
        let graph = graph_from_schematics(&[(water, 3)], &tiers).expect("graph");
        assert_eq!(graph.node_count(), 2);
        let by_type = node_index_by_type(&graph);
        // Supply and demand stay separate (P2-6): Water is only
        // supplied here, Aqueous Liquids only demanded.
        assert_eq!(graph[by_type[&3645]].quantity_required, 0);
        assert_eq!(graph[by_type[&3645]].quantity_supplied, 60);
        assert_eq!(graph[by_type[&3645]].tier, Tier::P1);
        assert_eq!(graph[by_type[&2268]].quantity_required, 9_000);
        assert_eq!(graph[by_type[&2268]].quantity_supplied, 0);
        let edge = graph
            .find_edge(by_type[&2268], by_type[&3645])
            .expect("liquids -> water");
        assert_eq!(graph[edge].quantity, 9_000);
    }

    #[test]
    fn schematic_graph_keeps_made_and_used_quantities_separate() {
        // Water made x2 pins (supplies 40/cycle) and used by one
        // Coolant factory (demands 40/cycle): the node carries
        // demand 40 and supply 40, never the summed 80 the
        // pre-repair merge showed (review P2-6).
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let tiers = infer_pi_tiers(&schematics);
        let water = schematics.schematic(121).expect("Water schematic");
        let coolant = schematics.schematic(66).expect("Coolant schematic");
        let graph = graph_from_schematics(&[(water, 2), (coolant, 1)], &tiers).expect("graph");
        let by_type = node_index_by_type(&graph);
        let water_node = &graph[by_type[&3645]];
        assert_eq!(water_node.quantity_required, 40);
        assert_eq!(water_node.quantity_supplied, 40);
        assert_eq!(water_node.kind, DagNodeKind::PlanetFactory);
        let coolant_node = &graph[by_type[&9832]];
        assert_eq!(coolant_node.quantity_required, 0);
        assert_eq!(coolant_node.quantity_supplied, 5);
        let flow = graph
            .find_edge(by_type[&3645], by_type[&9832])
            .expect("water -> coolant");
        assert_eq!(graph[flow].quantity, 40);
    }
}
