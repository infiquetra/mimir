//! Pure production chain calculation for the Industry view's
//! Production Chain Calculator block.
//!
//! The traversal corrects the retired Flutter builder at `ed698d3`
//! (`lib/features/industry/domain/production_chain_builder.dart`), whose
//! probe treated each material type as if it were its own blueprint type.
//! Scripted over the shipped industry file, no product or material type is
//! also a blueprint type, so that probe expanded nothing on real data.
//! This module walks product to blueprint through the reverse index in
//! `crate::names::industry_ref` (`blueprints_producing`), then blueprint to
//! materials through the per-activity accessors, keeping Flutter's tree
//! shape, file-order children, and manufacturing-before-reaction candidate
//! ordering (observable only in ordering, never a tie-break).
//!
//! Quantities are whole-run arithmetic derived from the per-run meanings
//! the shipped reaction slice locked: materials are per-run inputs and the
//! product quantity is per-run output. For a wanted quantity the runs
//! needed are the smallest whole number making at least that quantity,
//! `runs = (quantity - 1) / batch + 1`, and each child input scales by
//! runs with checked multiplication. No efficiency, bonus, skill, or
//! leftover-netting adjustment is applied. See
//! `docs/production-chain-design.md`.
//!
//! Ambiguous products (more than one producing blueprint) are never
//! expanded as if one recipe were the recipe, and a product already on the
//! ancestor path is rendered once as a cycle leaf and never expanded
//! again. Depth and expansion budgets render honest truncated leaves.
//!
//! The module is pure computation — no egui, no `AppState`, no network,
//! no database, no `include_str!`. It logs nothing: it runs at render
//! cadence, so per-frame logging would spam the log. Data comes from the
//! bundled industry data via `&IndustryRef`; tests build graphs through
//! `IndustryRef::from_json` fixtures.
//!
//! The Sankey-DAG card (#643) adds [`build_plan`] below: a pure
//! aggregation of a built tree into job runs and purchase leaves
//! under a caller-chosen Build/Buy set. It changes no quantity
//! the tree already computed — every figure is a checked sum of
//! `quantity_required` values — so the oracle tests above keep
//! asserting the same literals.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::names::industry_ref::IndustryRef;

/// Flutter's starting quantity (`1`, units of the chosen item): the
/// `AppState` draft seed, labelled as a user-entered starting value,
/// never a derived figure. Quantity is units wanted, not runs.
pub const DEFAULT_QUANTITY: i64 = 1;

/// Implementation safety bound on chain depth (root = 0), above the
/// shipped data's scripted maximum depth of 7. A node at this depth is
/// rendered as a truncated leaf, never silently cut. Not an EVE rule.
pub const MAX_CHAIN_DEPTH: usize = 16;

/// Implementation safety bound on expanded produced nodes per chain,
/// above the shipped data's worst tree of 2,265 nodes. A node reached
/// with the budget exhausted is rendered as a truncated leaf. Not an
/// EVE rule.
pub const MAX_CHAIN_EXPANSIONS: usize = 5_000;

/// Classification of one chain node: whether it was expanded, or why
/// it is an honest leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainNodeKind {
    Produced,
    RawMaterial,
    Cycle,
    MultipleBlueprints,
    Truncated,
}

/// One node of the production chain tree. `production_activity_id` is
/// `Some(activity)` exactly for `Produced` and `Truncated` nodes (a
/// truncated node has a known single producer it did not expand) and
/// `None` for leaf kinds. `dependencies` is non-empty exactly for
/// `Produced`. Names are resolved by the view, never here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainNode {
    pub type_id: i64,
    pub quantity_required: i64,
    pub production_activity_id: Option<i64>,
    pub kind: ChainNodeKind,
    pub dependencies: Vec<ChainNode>,
}

/// Parse a quantity draft: trim, parse as `i64`, accept only a value of
/// at least 1. No comma stripping — on a whole-number count a comma is a
/// typo, not a thousands separator. No upper bound at parse time.
pub fn parse_quantity(text: &str) -> Option<i64> {
    let value: i64 = text.trim().parse().ok()?;
    if value >= 1 {
        Some(value)
    } else {
        None
    }
}

/// Whole-run count for a wanted quantity and a per-run batch: the
/// smallest whole number of runs making at least the quantity.
fn whole_runs(quantity: i64, batch: i64) -> Option<i64> {
    if quantity < 1 || batch < 1 {
        return None;
    }
    Some((quantity - 1) / batch + 1)
}

struct ChainBudget {
    expansions: usize,
    edges: usize,
}

/// Recursive walk for `build_chain`. `ancestors` holds the products from
/// the root to the parent of `product`; `budget` counts the produced
/// nodes still allowed for the whole tree. Returns `None` for any input
/// or row that fails section 7 validation, failing the whole build.
#[allow(clippy::too_many_arguments)]
fn build_node(
    industry_data: &IndustryRef,
    product: i64,
    quantity: i64,
    depth: usize,
    ancestors: &[i64],
    budget: &mut ChainBudget,
    buy_type_ids: &HashSet<i64>,
) -> Option<ChainNode> {
    if product <= 0 || quantity < 1 {
        return None;
    }
    if buy_type_ids.contains(&product) {
        return Some(ChainNode {
            type_id: product,
            quantity_required: quantity,
            production_activity_id: None,
            kind: ChainNodeKind::RawMaterial,
            dependencies: Vec::new(),
        });
    }
    if ancestors.contains(&product) {
        return Some(ChainNode {
            type_id: product,
            quantity_required: quantity,
            production_activity_id: None,
            kind: ChainNodeKind::Cycle,
            dependencies: Vec::new(),
        });
    }
    let candidates = industry_data.blueprints_producing(product);
    if candidates.is_empty() {
        return Some(ChainNode {
            type_id: product,
            quantity_required: quantity,
            production_activity_id: None,
            kind: ChainNodeKind::RawMaterial,
            dependencies: Vec::new(),
        });
    }
    if candidates.len() > 1 {
        return Some(ChainNode {
            type_id: product,
            quantity_required: quantity,
            production_activity_id: None,
            kind: ChainNodeKind::MultipleBlueprints,
            dependencies: Vec::new(),
        });
    }
    let blueprint = candidates[0];
    let product_row = industry_data.product_row_for(blueprint, product)?;
    if product_row.type_id <= 0
        || product_row.product_type_id <= 0
        || product_row.quantity <= 0
        || blueprint <= 0
    {
        return None;
    }
    let activity = product_row.activity_id;
    let materials = match activity {
        crate::names::industry_ref::MANUFACTURING_ACTIVITY_ID => {
            industry_data.manufacturing_materials(blueprint)?
        }
        crate::names::industry_ref::REACTION_ACTIVITY_ID => {
            industry_data.reaction_materials(blueprint)?
        }
        _ => return None,
    };
    if materials.is_empty() {
        return None;
    }
    for row in &materials {
        if row.type_id <= 0 || row.material_type_id <= 0 || row.quantity <= 0 {
            return None;
        }
    }
    if depth == MAX_CHAIN_DEPTH || budget.expansions == 0 || budget.edges < materials.len() {
        return Some(ChainNode {
            type_id: product,
            quantity_required: quantity,
            production_activity_id: Some(activity),
            kind: ChainNodeKind::Truncated,
            dependencies: Vec::new(),
        });
    }
    budget.expansions -= 1;
    // A single produced node can fan out to thousands of raw leaves.
    // Reserve its whole edge list before allocating the child vector.
    budget.edges -= materials.len();
    let batch = product_row.quantity;
    let runs = whole_runs(quantity, batch)?;
    let mut child_ancestors: Vec<i64> = ancestors.to_vec();
    child_ancestors.push(product);
    let mut dependencies = Vec::with_capacity(materials.len());
    for row in &materials {
        let child_qty = row.quantity.checked_mul(runs)?;
        let child = build_node(
            industry_data,
            row.material_type_id,
            child_qty,
            depth + 1,
            &child_ancestors,
            budget,
            buy_type_ids,
        )?;
        dependencies.push(child);
    }
    Some(ChainNode {
        type_id: product,
        quantity_required: quantity,
        production_activity_id: Some(activity),
        kind: ChainNodeKind::Produced,
        dependencies,
    })
}

/// Build the production chain for one product and wanted quantity, or
/// `None` when the ids or quantity are invalid, any row the expansion
/// reads is invalid or unreadable, or any multiplication overflows
/// `i64`. Cycle, ambiguous, and truncated nodes are `Some` results.
pub fn build_chain(
    industry_data: &IndustryRef,
    product_type_id: i64,
    quantity: i64,
) -> Option<ChainNode> {
    build_chain_for_plan(industry_data, product_type_id, quantity, &HashSet::new())
}

/// Use the same whole-run traversal as `build_chain`, stopping at
/// an explicit purchase before it can consume the expansion budget
/// or fail on a recipe the saved plan does not use.
pub(crate) fn build_chain_for_plan(
    industry_data: &IndustryRef,
    product_type_id: i64,
    quantity: i64,
    buy_type_ids: &HashSet<i64>,
) -> Option<ChainNode> {
    let mut budget = ChainBudget {
        expansions: MAX_CHAIN_EXPANSIONS,
        edges: 100_000,
    };
    build_node(
        industry_data,
        product_type_id,
        quantity,
        0,
        &[],
        &mut budget,
        buy_type_ids,
    )
}

/// One aggregated job line of a [`BuildPlan`]: how many whole runs
/// of one blueprint the built part of the tree needs, and the
/// direct materials those runs consume (the tree's child
/// quantities, merged by type and sorted by type id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobLine {
    pub product_type_id: i64,
    pub blueprint_type_id: i64,
    pub production_activity_id: i64,
    pub runs: i64,
    pub output_quantity: i64,
    pub materials: Vec<(i64, i64)>,
}

/// A built tree aggregated under a Build/Buy choice: the jobs to
/// run and the items to purchase. Purchase leaves are every
/// honest tree leaf (raw, cycle, ambiguous, truncated) plus every
/// produced type the caller chose to buy instead of build — a
/// bought intermediate is purchased at its full tree quantity and
/// its subtree is never expanded. Both vectors sort by type id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildPlan {
    pub jobs: Vec<JobLine>,
    pub purchases: Vec<(i64, i64)>,
    pub total_runs: i64,
}

fn plan_walk(
    industry_data: &IndustryRef,
    node: &ChainNode,
    buy_type_ids: &HashSet<i64>,
    jobs: &mut BTreeMap<i64, JobLine>,
    purchases: &mut BTreeMap<i64, i64>,
) -> Option<()> {
    let built = node.kind == ChainNodeKind::Produced && !buy_type_ids.contains(&node.type_id);
    if !built {
        let entry = purchases.entry(node.type_id).or_insert(0);
        *entry = entry.checked_add(node.quantity_required)?;
        return Some(());
    }
    let candidates = industry_data.blueprints_producing(node.type_id);
    if candidates.len() != 1 {
        return None;
    }
    let blueprint = candidates[0];
    let product_row = industry_data.product_row_for(blueprint, node.type_id)?;
    let runs = whole_runs(node.quantity_required, product_row.quantity)?;
    let activity = node.production_activity_id?;
    match jobs.get_mut(&node.type_id) {
        Some(existing) => {
            if existing.blueprint_type_id != blueprint
                || existing.production_activity_id != activity
            {
                return None;
            }
            existing.runs = existing.runs.checked_add(runs)?;
            existing.output_quantity = existing
                .output_quantity
                .checked_add(node.quantity_required)?;
            let mut merged: BTreeMap<i64, i64> = existing.materials.iter().copied().collect();
            for child in &node.dependencies {
                let entry = merged.entry(child.type_id).or_insert(0);
                *entry = entry.checked_add(child.quantity_required)?;
            }
            existing.materials = merged.into_iter().collect();
        }
        None => {
            let mut merged: BTreeMap<i64, i64> = BTreeMap::new();
            for child in &node.dependencies {
                let entry = merged.entry(child.type_id).or_insert(0);
                *entry = entry.checked_add(child.quantity_required)?;
            }
            jobs.insert(
                node.type_id,
                JobLine {
                    product_type_id: node.type_id,
                    blueprint_type_id: blueprint,
                    production_activity_id: activity,
                    runs,
                    output_quantity: node.quantity_required,
                    materials: merged.into_iter().collect(),
                },
            );
        }
    }
    for child in &node.dependencies {
        plan_walk(industry_data, child, buy_type_ids, jobs, purchases)?;
    }
    Some(())
}

/// Aggregate a chain built by [`build_chain`] into job runs and
/// purchase leaves under the caller's buy set (types to purchase
/// instead of produce). Returns `None` when any produced node no
/// longer resolves to exactly one producing blueprint in
/// `industry_data` (the tree and the data disagree) or any checked
/// sum overflows `i64`. With an empty buy set the purchases are
/// exactly the tree's leaves — the Sankey-DAG valuation layer
/// asserts that equivalence as its own oracle.
pub fn build_plan(
    industry_data: &IndustryRef,
    tree: &ChainNode,
    buy_type_ids: &HashSet<i64>,
) -> Option<BuildPlan> {
    let mut jobs: BTreeMap<i64, JobLine> = BTreeMap::new();
    let mut purchases: BTreeMap<i64, i64> = BTreeMap::new();
    plan_walk(industry_data, tree, buy_type_ids, &mut jobs, &mut purchases)?;
    let mut total_runs: i64 = 0;
    for job in jobs.values() {
        total_runs = total_runs.checked_add(job.runs)?;
    }
    Some(BuildPlan {
        jobs: jobs.into_values().collect(),
        purchases: purchases.into_iter().collect(),
        total_runs,
    })
}

/// One product an order builds: its single producing blueprint,
/// the per-run batch and materials, and `level`, the longest
/// path from any ordered product down to it. Every consumer of
/// a product sits at a lower level than the product itself, so
/// walking recipes by rising level sees all demand for a product
/// before sizing its batch, and walking by falling level places
/// every producer before its consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    pub product_type_id: i64,
    pub blueprint_type_id: i64,
    pub production_activity_id: i64,
    pub batch: i64,
    pub materials: Vec<(i64, i64)>,
    pub level: usize,
}

/// The recipes an order builds, and the products it cannot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OrderRecipes {
    /// Sorted by level, then product.
    pub built: Vec<Recipe>,
    /// Products that should be buildable but whose recipe this
    /// catalogue cannot give: several blueprints make them, the
    /// tree was cut short there, or their only recipe is unusable.
    /// They are not raw materials, so buying them is a choice the
    /// pilot has to make, not a default.
    pub unresolved: BTreeSet<i64>,
}

fn recipe_walk(
    industry_data: &IndustryRef,
    node: &ChainNode,
    level: usize,
    buy_type_ids: &HashSet<i64>,
    recipes: &mut BTreeMap<i64, Recipe>,
    unresolved: &mut BTreeSet<i64>,
) -> Option<()> {
    if buy_type_ids.contains(&node.type_id) {
        return Some(());
    }
    if node.kind != ChainNodeKind::Produced {
        if matches!(
            node.kind,
            ChainNodeKind::MultipleBlueprints | ChainNodeKind::Truncated
        ) || !industry_data
            .unusable_production_blueprints(node.type_id)
            .is_empty()
        {
            unresolved.insert(node.type_id);
        }
        return Some(());
    }
    if let Some(known) = recipes.get_mut(&node.type_id) {
        known.level = known.level.max(level);
    } else {
        let candidates = industry_data.blueprints_producing(node.type_id);
        if candidates.len() != 1 {
            return None;
        }
        let blueprint = candidates[0];
        let activity = node.production_activity_id?;
        let rows = match activity {
            crate::names::industry_ref::MANUFACTURING_ACTIVITY_ID => {
                industry_data.manufacturing_materials(blueprint)?
            }
            crate::names::industry_ref::REACTION_ACTIVITY_ID => {
                industry_data.reaction_materials(blueprint)?
            }
            _ => return None,
        };
        let batch = industry_data
            .product_row_for(blueprint, node.type_id)?
            .quantity;
        if batch < 1 {
            return None;
        }
        recipes.insert(
            node.type_id,
            Recipe {
                product_type_id: node.type_id,
                blueprint_type_id: blueprint,
                production_activity_id: activity,
                batch,
                materials: rows
                    .iter()
                    .map(|row| (row.material_type_id, row.quantity))
                    .collect(),
                level,
            },
        );
    }
    for child in &node.dependencies {
        recipe_walk(
            industry_data,
            child,
            level + 1,
            buy_type_ids,
            recipes,
            unresolved,
        )?;
    }
    Some(())
}

/// The recipes a multi-line order builds, shared between lines:
/// a product two lines both need appears once, so its demand can
/// be summed into one batch instead of one batch per line. A
/// product in `buy_type_ids` and every raw or cycle leaf has no
/// recipe. A leaf that is not raw (ambiguous, truncated, or with
/// an unusable recipe) is returned as unresolved instead, so the
/// caller can refuse to treat it as a purchase. `None` when a
/// product id is invalid or the tree and the data disagree.
pub fn order_recipes(
    industry_data: &IndustryRef,
    products: &[i64],
    buy_type_ids: &HashSet<i64>,
) -> Option<OrderRecipes> {
    let mut recipes: BTreeMap<i64, Recipe> = BTreeMap::new();
    let mut unresolved = BTreeSet::new();
    for &product in products {
        let tree = build_chain_for_plan(industry_data, product, 1, buy_type_ids)?;
        recipe_walk(
            industry_data,
            &tree,
            0,
            buy_type_ids,
            &mut recipes,
            &mut unresolved,
        )?;
    }
    let mut built: Vec<Recipe> = recipes.into_values().collect();
    built.sort_by_key(|recipe| (recipe.level, recipe.product_type_id));
    Some(OrderRecipes { built, unresolved })
}

/// The renderer's one call: parse the quantity text and build the chain,
/// returning `Some` only when the parse and the build both succeed.
pub fn production_chain_result(
    industry_data: &IndustryRef,
    product_type_id: i64,
    quantity_text: &str,
) -> Option<ChainNode> {
    let quantity = parse_quantity(quantity_text)?;
    build_chain(industry_data, product_type_id, quantity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::industry_ref::IndustryRef;

    fn fixture() -> IndustryRef {
        let json = r#"{"materials":[{"typeId":100,"activityId":1,"materialTypeId":200,"quantity":2},{"typeId":100,"activityId":1,"materialTypeId":34,"quantity":5},{"typeId":101,"activityId":11,"materialTypeId":34,"quantity":7},{"typeId":102,"activityId":1,"materialTypeId":401,"quantity":1},{"typeId":103,"activityId":1,"materialTypeId":400,"quantity":3},{"typeId":103,"activityId":1,"materialTypeId":34,"quantity":2},{"typeId":104,"activityId":1,"materialTypeId":500,"quantity":1},{"typeId":104,"activityId":1,"materialTypeId":34,"quantity":3},{"typeId":105,"activityId":1,"materialTypeId":34,"quantity":1},{"typeId":106,"activityId":1,"materialTypeId":34,"quantity":9},{"typeId":107,"activityId":1,"materialTypeId":600,"quantity":2},{"typeId":107,"activityId":1,"materialTypeId":34,"quantity":1},{"typeId":108,"activityId":1,"materialTypeId":34,"quantity":2},{"typeId":109,"activityId":1,"materialTypeId":34,"quantity":1}],"products":[{"typeId":100,"activityId":1,"productTypeId":300,"quantity":1},{"typeId":101,"activityId":11,"productTypeId":200,"quantity":10},{"typeId":102,"activityId":1,"productTypeId":400,"quantity":1},{"typeId":103,"activityId":1,"productTypeId":401,"quantity":1},{"typeId":104,"activityId":1,"productTypeId":500,"quantity":1},{"typeId":105,"activityId":1,"productTypeId":600,"quantity":1},{"typeId":106,"activityId":1,"productTypeId":600,"quantity":1},{"typeId":107,"activityId":1,"productTypeId":700,"quantity":1},{"typeId":108,"activityId":1,"productTypeId":800,"quantity":1},{"typeId":109,"activityId":1,"productTypeId":900,"quantity":1}]}"#;
        IndustryRef::from_json(json).expect("fixture loads")
    }

    fn preorder(node: &ChainNode) -> Vec<(i64, i64, ChainNodeKind, Option<i64>, usize)> {
        let mut out = Vec::new();
        fn walk(
            node: &ChainNode,
            depth: usize,
            out: &mut Vec<(i64, i64, ChainNodeKind, Option<i64>, usize)>,
        ) {
            out.push((
                node.type_id,
                node.quantity_required,
                node.kind,
                node.production_activity_id,
                depth,
            ));
            for child in &node.dependencies {
                walk(child, depth + 1, out);
            }
        }
        walk(node, 0, &mut out);
        out
    }

    fn count_kind(node: &ChainNode, kind: &ChainNodeKind) -> usize {
        let mut count = if &node.kind == kind { 1 } else { 0 };
        for child in &node.dependencies {
            count += count_kind(child, kind);
        }
        count
    }

    #[test]
    fn production_deadline_order_recipes_share_an_intermediate_between_lines() {
        // 300 is made from the reaction product 200. 400 and 401
        // are each made from the other, so each is listed once, at
        // the depth the other's tree reaches it; the repeat inside
        // each tree is a cycle leaf and is bought.
        let data = fixture();
        let found = order_recipes(&data, &[400, 401, 300], &HashSet::new()).expect("recipes");
        assert!(found.unresolved.is_empty());
        let recipes = found.built;
        let rows: Vec<_> = recipes
            .iter()
            .map(|r| {
                (
                    r.product_type_id,
                    r.blueprint_type_id,
                    r.production_activity_id,
                    r.batch,
                    r.level,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (300, 100, 1, 1, 0),
                (200, 101, 11, 10, 1),
                (400, 102, 1, 1, 1),
                (401, 103, 1, 1, 1),
            ]
        );
        assert_eq!(recipes[1].materials, vec![(34, 7)]);
        // Ordered alone, 400 sits above the 401 it consumes.
        let alone = order_recipes(&data, &[400], &HashSet::new()).expect("recipes");
        assert_eq!(
            alone
                .built
                .iter()
                .map(|r| (r.product_type_id, r.level))
                .collect::<Vec<_>>(),
            vec![(400, 0), (401, 1)]
        );
        // A bought intermediate has no recipe and hides its inputs.
        let bought = order_recipes(&data, &[300], &HashSet::from([200]))
            .expect("recipes")
            .built;
        assert_eq!(bought.len(), 1);
        assert_eq!(bought[0].materials, vec![(200, 2), (34, 5)]);
        // An ambiguous product (600 has two blueprints) has no one
        // recipe. It is reported as unresolved, not as a raw material,
        // unless the caller chose to buy it.
        let ambiguous = order_recipes(&data, &[600], &HashSet::new()).expect("leaf");
        assert!(ambiguous.built.is_empty());
        assert_eq!(ambiguous.unresolved, BTreeSet::from([600]));
        let chosen = order_recipes(&data, &[600], &HashSet::from([600])).expect("leaf");
        assert!(chosen.built.is_empty() && chosen.unresolved.is_empty());
        // A raw material is neither built nor unresolved.
        let raw = order_recipes(&data, &[34], &HashSet::new()).expect("leaf");
        assert!(raw.built.is_empty() && raw.unresolved.is_empty());
        assert_eq!(order_recipes(&data, &[0], &HashSet::new()), None);
    }

    #[test]
    fn fixture_batch_runs_drive_children() {
        let fx = fixture();
        let chain = build_chain(&fx, 300, 1).expect("chain for 300 x1");
        assert_eq!(
            preorder(&chain),
            vec![
                (300, 1, ChainNodeKind::Produced, Some(1), 0),
                (200, 2, ChainNodeKind::Produced, Some(11), 1),
                (34, 7, ChainNodeKind::RawMaterial, None, 2),
                (34, 5, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        // 200 child qty 12: runs = ceil(12/10) = 2, so 7*2 = 14.
        // Direct 34 child qty 30: 5 * 6 runs of the root.
        let chain = build_chain(&fx, 300, 6).expect("chain for 300 x6");
        assert_eq!(
            preorder(&chain),
            vec![
                (300, 6, ChainNodeKind::Produced, Some(1), 0),
                (200, 12, ChainNodeKind::Produced, Some(11), 1),
                (34, 14, ChainNodeKind::RawMaterial, None, 2),
                (34, 30, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        // Exactly one batch of 10: runs 1, child 7.
        let chain = build_chain(&fx, 200, 10).expect("chain for 200 x10");
        assert_eq!(
            preorder(&chain),
            vec![
                (200, 10, ChainNodeKind::Produced, Some(11), 0),
                (34, 7, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        // One unit over: runs 2, child 14.
        let chain = build_chain(&fx, 200, 11).expect("chain for 200 x11");
        assert_eq!(
            preorder(&chain),
            vec![
                (200, 11, ChainNodeKind::Produced, Some(11), 0),
                (34, 14, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
    }

    #[test]
    fn fixture_cycle_ambiguous_and_leaves() {
        let fx = fixture();
        let chain = build_chain(&fx, 400, 1).expect("chain for 400");
        assert_eq!(
            preorder(&chain),
            vec![
                (400, 1, ChainNodeKind::Produced, Some(1), 0),
                (401, 1, ChainNodeKind::Produced, Some(1), 1),
                (400, 3, ChainNodeKind::Cycle, None, 2),
                (34, 2, ChainNodeKind::RawMaterial, None, 2),
            ]
        );
        let chain = build_chain(&fx, 500, 1).expect("chain for 500");
        assert_eq!(
            preorder(&chain),
            vec![
                (500, 1, ChainNodeKind::Produced, Some(1), 0),
                (500, 1, ChainNodeKind::Cycle, None, 1),
                (34, 3, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        let chain = build_chain(&fx, 600, 4).expect("chain for 600");
        assert_eq!(
            preorder(&chain),
            vec![(600, 4, ChainNodeKind::MultipleBlueprints, None, 0)]
        );
        assert!(chain.dependencies.is_empty());
        let chain = build_chain(&fx, 700, 1).expect("chain for 700");
        assert_eq!(
            preorder(&chain),
            vec![
                (700, 1, ChainNodeKind::Produced, Some(1), 0),
                (600, 2, ChainNodeKind::MultipleBlueprints, None, 1),
                (34, 1, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        let chain = build_chain(&fx, 34, 1).expect("chain for raw 34");
        assert_eq!(
            preorder(&chain),
            vec![(34, 1, ChainNodeKind::RawMaterial, None, 0)]
        );
        let chain = build_chain(&IndustryRef::default(), 300, 1).expect("chain on default");
        assert_eq!(
            preorder(&chain),
            vec![(300, 1, ChainNodeKind::RawMaterial, None, 0)]
        );
    }

    #[test]
    fn depth_limit_truncates_linear_chain() {
        let mut materials = String::new();
        let mut products = String::new();
        for i in 0..20 {
            let blueprint = 1000 + i;
            let product = 2000 + i;
            let child = 2001 + i;
            if i > 0 {
                materials.push(',');
                products.push(',');
            }
            materials.push_str(&format!(
                r#"{{"typeId":{blueprint},"activityId":1,"materialTypeId":{child},"quantity":1}}"#
            ));
            products.push_str(&format!(
                r#"{{"typeId":{blueprint},"activityId":1,"productTypeId":{product},"quantity":1}}"#
            ));
        }
        let json = format!(r#"{{"materials":[{materials}],"products":[{products}]}}"#);
        let data = IndustryRef::from_json(&json).expect("linear chain loads");
        let chain = build_chain(&data, 2000, 1).expect("linear chain builds");
        let rows = preorder(&chain);
        assert_eq!(rows.len(), 17);
        for (depth, row) in rows.iter().enumerate() {
            assert_eq!(row.4, depth);
            if depth < 16 {
                assert_eq!(row.2, ChainNodeKind::Produced, "depth {depth}");
                assert_eq!(row.3, Some(1));
            } else {
                assert_eq!(row.2, ChainNodeKind::Truncated);
                assert_eq!(row.3, Some(1));
            }
        }
        assert_eq!(count_kind(&chain, &ChainNodeKind::Produced), 16);
        assert_eq!(count_kind(&chain, &ChainNodeKind::Truncated), 1);
    }

    #[test]
    fn expansion_budget_truncates_fanout() {
        let mut materials = String::new();
        let mut products = String::new();
        let mut first = true;
        let mut first_product = true;
        let add = |blueprint: i64,
                   product: i64,
                   children: &[i64],
                   materials: &mut String,
                   products: &mut String,
                   first: &mut bool,
                   first_product: &mut bool| {
            for child in children {
                if !*first {
                    materials.push(',');
                }
                *first = false;
                materials.push_str(&format!(
                    r#"{{"typeId":{blueprint},"activityId":1,"materialTypeId":{child},"quantity":1}}"#
                ));
            }
            if !*first_product {
                products.push(',');
            }
            *first_product = false;
            products.push_str(&format!(
                r#"{{"typeId":{blueprint},"activityId":1,"productTypeId":{product},"quantity":1}}"#
            ));
        };
        let root_children: Vec<i64> = (0..10).map(|i| 3100 + i).collect();
        add(
            5000,
            3000,
            &root_children,
            &mut materials,
            &mut products,
            &mut first,
            &mut first_product,
        );
        for i in 0..10 {
            let level1: Vec<i64> = (0..10).map(|j| 3200 + j).collect();
            add(
                5100 + i,
                3100 + i,
                &level1,
                &mut materials,
                &mut products,
                &mut first,
                &mut first_product,
            );
        }
        for i in 0..10 {
            let level2: Vec<i64> = (0..10).map(|j| 3300 + j).collect();
            add(
                5200 + i,
                3200 + i,
                &level2,
                &mut materials,
                &mut products,
                &mut first,
                &mut first_product,
            );
        }
        for i in 0..10 {
            let level3: Vec<i64> = (0..10).map(|j| 3400 + j).collect();
            add(
                5300 + i,
                3300 + i,
                &level3,
                &mut materials,
                &mut products,
                &mut first,
                &mut first_product,
            );
        }
        for i in 0..10 {
            add(
                5400 + i,
                3400 + i,
                &[34],
                &mut materials,
                &mut products,
                &mut first,
                &mut first_product,
            );
        }
        let json = format!(r#"{{"materials":[{materials}],"products":[{products}]}}"#);
        let data = IndustryRef::from_json(&json).expect("fanout loads");
        let chain = build_chain(&data, 3000, 1).expect("fanout builds");
        assert_eq!(
            count_kind(&chain, &ChainNodeKind::Produced),
            MAX_CHAIN_EXPANSIONS
        );
        assert!(count_kind(&chain, &ChainNodeKind::Truncated) >= 1);
    }

    #[test]
    fn validation_and_overflow_matrix() {
        let fx = fixture();
        assert_eq!(build_chain(&fx, 0, 1), None);
        assert_eq!(build_chain(&fx, -1, 1), None);
        assert_eq!(build_chain(&fx, 300, 0), None);
        assert_eq!(build_chain(&fx, 300, -1), None);
        // 2 * i64::MAX overflows: blueprint 108 needs 2 of raw 34 per run.
        assert_eq!(build_chain(&fx, 800, i64::MAX), None);
        // 3 * i64::MAX wraps positive, so a wrapping multiply
        // would wrongly succeed: blueprint 104 needs 3 of raw 34.
        assert_eq!(build_chain(&fx, 500, i64::MAX), None);
        let chain = build_chain(&fx, 900, i64::MAX).expect("900 at max is exact");
        assert_eq!(
            preorder(&chain),
            vec![
                (900, i64::MAX, ChainNodeKind::Produced, Some(1), 0),
                (34, i64::MAX, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        let chain = build_chain(&fx, 34, i64::MAX).expect("raw at max has no multiply");
        assert_eq!(
            preorder(&chain),
            vec![(34, i64::MAX, ChainNodeKind::RawMaterial, None, 0)]
        );
    }

    #[test]
    fn parser_and_result_cases() {
        assert_eq!(parse_quantity("1"), Some(1));
        assert_eq!(parse_quantity(" 10 "), Some(10));
        assert_eq!(parse_quantity("9223372036854775807"), Some(i64::MAX));
        for text in ["", "0", "-1", "1.5", "1,000", "abc"] {
            assert_eq!(parse_quantity(text), None, "quantity text {text:?}");
        }
        let fx = fixture();
        let expected = build_chain(&fx, 300, 1).expect("300 x1");
        assert_eq!(
            production_chain_result(&fx, 300, "1"),
            Some(expected.clone())
        );
        assert_eq!(production_chain_result(&fx, 300, ""), None);
        assert_eq!(production_chain_result(&fx, 300, "0"), None);
        assert_eq!(
            production_chain_result(&fx, 800, "9223372036854775807"),
            None
        );
    }

    #[test]
    fn defaults_match_design() {
        assert_eq!(DEFAULT_QUANTITY, 1);
        assert_eq!(MAX_CHAIN_DEPTH, 16);
        assert_eq!(MAX_CHAIN_EXPANSIONS, 5_000);
    }

    #[test]
    fn real_data_small_blaster_battery_trees() {
        let data = IndustryRef::load_bundled().expect("bundled loads");
        let chain = build_chain(&data, 34, 1).expect("Tritanium chain");
        assert_eq!(
            preorder(&chain),
            vec![(34, 1, ChainNodeKind::RawMaterial, None, 0)]
        );
        let chain = build_chain(&data, 17404, 1).expect("Small Blaster Battery x1");
        assert_eq!(
            preorder(&chain),
            vec![
                (17404, 1, ChainNodeKind::Produced, Some(1), 0),
                (2872, 1, ChainNodeKind::RawMaterial, None, 1),
                (564, 1, ChainNodeKind::Produced, Some(1), 1),
                (34, 1596, ChainNodeKind::RawMaterial, None, 2),
                (35, 690, ChainNodeKind::RawMaterial, None, 2),
                (36, 144, ChainNodeKind::RawMaterial, None, 2),
            ]
        );
        let chain = build_chain(&data, 17404, 3).expect("Small Blaster Battery x3");
        assert_eq!(
            preorder(&chain),
            vec![
                (17404, 3, ChainNodeKind::Produced, Some(1), 0),
                (2872, 3, ChainNodeKind::RawMaterial, None, 1),
                (564, 3, ChainNodeKind::Produced, Some(1), 1),
                (34, 4788, ChainNodeKind::RawMaterial, None, 2),
                (35, 2070, ChainNodeKind::RawMaterial, None, 2),
                (36, 432, ChainNodeKind::RawMaterial, None, 2),
            ]
        );
    }

    #[test]
    fn real_data_carbon_fiber_trees() {
        let data = IndustryRef::load_bundled().expect("bundled loads");
        let chain = build_chain(&data, 57453, 1).expect("Carbon Fiber x1");
        assert_eq!(
            preorder(&chain),
            vec![
                (57453, 1, ChainNodeKind::Produced, Some(11), 0),
                (4246, 5, ChainNodeKind::Produced, Some(1), 1),
                (9848, 1, ChainNodeKind::RawMaterial, None, 2),
                (44, 4, ChainNodeKind::RawMaterial, None, 2),
                (3689, 4, ChainNodeKind::RawMaterial, None, 2),
                (9832, 9, ChainNodeKind::RawMaterial, None, 2),
                (16275, 20, ChainNodeKind::RawMaterial, None, 2),
                (3683, 22, ChainNodeKind::RawMaterial, None, 2),
                (16272, 170, ChainNodeKind::RawMaterial, None, 2),
                (16273, 350, ChainNodeKind::RawMaterial, None, 2),
                (17889, 450, ChainNodeKind::RawMaterial, None, 2),
                (16633, 100, ChainNodeKind::RawMaterial, None, 1),
                (16635, 100, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
        let chain = build_chain(&data, 57453, 201).expect("Carbon Fiber x201");
        assert_eq!(
            preorder(&chain),
            vec![
                (57453, 201, ChainNodeKind::Produced, Some(11), 0),
                (4246, 10, ChainNodeKind::Produced, Some(1), 1),
                (9848, 1, ChainNodeKind::RawMaterial, None, 2),
                (44, 4, ChainNodeKind::RawMaterial, None, 2),
                (3689, 4, ChainNodeKind::RawMaterial, None, 2),
                (9832, 9, ChainNodeKind::RawMaterial, None, 2),
                (16275, 20, ChainNodeKind::RawMaterial, None, 2),
                (3683, 22, ChainNodeKind::RawMaterial, None, 2),
                (16272, 170, ChainNodeKind::RawMaterial, None, 2),
                (16273, 350, ChainNodeKind::RawMaterial, None, 2),
                (17889, 450, ChainNodeKind::RawMaterial, None, 2),
                (16633, 200, ChainNodeKind::RawMaterial, None, 1),
                (16635, 200, ChainNodeKind::RawMaterial, None, 1),
            ]
        );
    }

    #[test]
    fn real_data_cycle_ambiguous_and_worst_trees() {
        let data = IndustryRef::load_bundled().expect("bundled loads");
        let chain = build_chain(&data, 12238, 1).expect("Reprocessing Array");
        assert_eq!(
            preorder(&chain),
            vec![
                (12238, 1, ChainNodeKind::Produced, Some(1), 0),
                (12238, 1, ChainNodeKind::Cycle, None, 1),
            ]
        );
        let chain = build_chain(&data, 11543, 1).expect("Tungsten Carbide Armor Plate");
        let rows = preorder(&chain);
        assert_eq!(rows.len(), 39);
        assert_eq!(
            rows[1],
            (16672, 44, ChainNodeKind::MultipleBlueprints, None, 1)
        );
        assert_eq!(rows[2], (16678, 11, ChainNodeKind::Produced, Some(11), 1));
        let chain = build_chain(&data, 16672, 1).expect("ambiguous root");
        assert_eq!(
            preorder(&chain),
            vec![(16672, 1, ChainNodeKind::MultipleBlueprints, None, 0)]
        );
        let chain = build_chain(&data, 77288, 1).expect("Valravn");
        let rows = preorder(&chain);
        assert_eq!(rows.len(), 2265);
        assert_eq!(rows.iter().map(|row| row.4).max(), Some(7));
    }

    fn cycle_parents_only_and_at_qty1(node: &ChainNode) -> bool {
        if node.kind == ChainNodeKind::Cycle {
            return true;
        }
        for child in &node.dependencies {
            if child.kind == ChainNodeKind::Cycle
                && (node.dependencies.len() != 1 || child.quantity_required != 1)
            {
                return false;
            }
            if !cycle_parents_only_and_at_qty1(child) {
                return false;
            }
        }
        true
    }

    #[test]
    fn caps_unreachable_over_shipped_catalogue() {
        let data = IndustryRef::load_bundled().expect("bundled loads");
        let mut max_depth = 0;
        let mut max_nodes = 0;
        let mut cycle_trees = 0;
        for &product in data.buildable_product_type_ids() {
            let chain = build_chain(&data, product, 1)
                .unwrap_or_else(|| panic!("chain for buildable product {product} must be Some"));
            let rows = preorder(&chain);
            max_depth = max_depth.max(rows.iter().map(|row| row.4).max().unwrap_or(0));
            max_nodes = max_nodes.max(rows.len());
            assert_eq!(
                count_kind(&chain, &ChainNodeKind::Truncated),
                0,
                "no Truncated node for product {product}"
            );
            if rows.iter().any(|row| row.2 == ChainNodeKind::Cycle) {
                cycle_trees += 1;
                assert!(
                    cycle_parents_only_and_at_qty1(&chain),
                    "cycle parent shape for product {product}"
                );
            }
        }
        assert_eq!(max_depth, 7);
        assert_eq!(max_nodes, 2265);
        assert_eq!(cycle_trees, 51);
    }

    #[test]
    fn build_plan_all_build_aggregates_jobs_and_leaves() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let plan = build_plan(&fx, &tree, &HashSet::new()).expect("plan");
        // Hand-derived from the fixture tree above: 300 runs 6
        // (batch 1), 200 runs ceil(12/10) = 2; raw 34 appears as
        // 30 direct + 14 through 200 = 44 purchased.
        assert_eq!(
            plan.jobs,
            vec![
                JobLine {
                    product_type_id: 200,
                    blueprint_type_id: 101,
                    production_activity_id: 11,
                    runs: 2,
                    output_quantity: 12,
                    materials: vec![(34, 14)],
                },
                JobLine {
                    product_type_id: 300,
                    blueprint_type_id: 100,
                    production_activity_id: 1,
                    runs: 6,
                    output_quantity: 6,
                    materials: vec![(34, 30), (200, 12)],
                },
            ]
        );
        assert_eq!(plan.purchases, vec![(34, 44)]);
        assert_eq!(plan.total_runs, 8);
    }

    #[test]
    fn build_plan_buy_toggle_prunes_the_subtree() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let buy: HashSet<i64> = [200].into_iter().collect();
        let plan = build_plan(&fx, &tree, &buy).expect("plan");
        assert_eq!(plan.jobs.len(), 1);
        assert_eq!(plan.jobs[0].product_type_id, 300);
        assert_eq!(plan.jobs[0].runs, 6);
        // 200 is bought whole (12); its own 14 of raw 34 vanish
        // from the purchase list, the direct 30 remain.
        assert_eq!(plan.purchases, vec![(34, 30), (200, 12)]);
        assert_eq!(plan.total_runs, 6);
    }

    #[test]
    fn build_plan_cycle_leaf_stays_a_purchase_credit() {
        let fx = fixture();
        let tree = build_chain(&fx, 400, 1).expect("400 x1");
        let plan = build_plan(&fx, &tree, &HashSet::new()).expect("plan");
        // The 400 -> 401 -> 400 cycle leaf (quantity 3) is a
        // purchase demand, never dropped and never expanded.
        assert_eq!(plan.purchases, vec![(34, 2), (400, 3)]);
        assert_eq!(plan.jobs.len(), 2);
        assert_eq!(plan.total_runs, 2);
    }

    #[test]
    fn build_plan_overflow_and_stale_data_are_none() {
        let fx = fixture();
        let raw = |quantity_required: i64| ChainNode {
            type_id: 34,
            quantity_required,
            production_activity_id: None,
            kind: ChainNodeKind::RawMaterial,
            dependencies: Vec::new(),
        };
        let tree = ChainNode {
            type_id: 300,
            quantity_required: 1,
            production_activity_id: Some(1),
            kind: ChainNodeKind::Produced,
            dependencies: vec![raw(i64::MAX), raw(i64::MAX)],
        };
        assert_eq!(build_plan(&fx, &tree, &HashSet::new()), None);
        // A tree built from richer data must not plan against an
        // empty catalogue: the single-producer check refuses.
        let tree = build_chain(&fx, 300, 1).expect("300 x1");
        assert_eq!(
            build_plan(&IndustryRef::default(), &tree, &HashSet::new()),
            None
        );
    }
}
