//! Interactive Bézier Sankey-DAG canvas (#643): `egui-snarl`
//! node chrome over the cached Sugiyama layout, `kurbo`
//! cubic-Bézier throughput ribbons tessellated by `lyon` and
//! cached per layout revision, Pantry coverage rings, bottleneck
//! highlighting, and Build <-> Buy node toggles.
//!
//! Layering contract: snarl owns pan/zoom and node cards; its
//! own wires are drawn transparent because the real edges are
//! the width-encoded ribbons painted in graph space in the
//! viewer's background pass under the nodes (snarl's layer
//! transform applies pan/zoom at paint time). Node positions re-sync
//! from the cached layout every frame — this is a computed
//! instrument view, not a graph editor, and topology changes
//! only through the calculators (connect/disconnect are no-ops).
//!
//! Economics never originates here: quantities come from
//! `production_chain::build_plan`, prices from
//! `industry_dag::make_vs_buy::value_plan`, coverage from the
//! Pantry snapshot totals. All colors and geometry resolve
//! through `TOKENS`; all names arrive resolved (zero raw ids).

use std::collections::{BTreeMap, HashMap, HashSet};

use egui_snarl::ui::{
    BackgroundPattern, PinInfo, PinPlacement, SnarlStyle, SnarlViewer, SnarlWidget,
};
use egui_snarl::{InPin, InPinId, NodeId, OutPin, OutPinId, Snarl};
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use petgraph::Direction;

use crate::industry_dag::layout::{fit_scale, flow_width, GraphLayout, LayoutCache, LayoutSpacing};
use crate::industry_dag::make_vs_buy::{
    quote_batch, OrderBooks, PlanValuation, MARKET_QUOTE_NEEDED_LABEL,
};
use crate::industry_dag::{DagGraph, DagNodeKind};
use crate::pantry::readiness::{
    build_multibuy_block, compute_readiness, FitRequirement, MissingItem,
};
use crate::production_chain::BuildPlan;
use crate::ui::tokens::TOKENS;
use crate::ui::widgets;

/// Canvas headings and honest-state lines (asserted verbatim).
/// Unknowns name their exact blocker (#643 repair P2-1): System
/// Cost Index required, Job time required, or Market Quote
/// Needed — never one label standing in for another cause.
pub const SANKEY_HEADING: &str = "Production Flow (Sankey)";
pub const SANKEY_EMPTY_GRAPH: &str = "No production flow to draw for this selection yet.";
pub const SANKEY_SLOT_HOURS_UNAVAILABLE: &str = "Slot hours: Job time required";
pub const SANKEY_STOCK_NOT_LOADED: &str = "Pantry coverage: stock not loaded";
pub const SANKEY_SCI_NOT_LOADED: &str = "Job fees: System Cost Index required";
pub const SANKEY_NET_SCI_REQUIRED: &str = "Net profit: System Cost Index required";
pub const SANKEY_MULTIBUY_HEADING: &str = "Multibuy (missing after Pantry stock)";

/// One tessellated throughput ribbon in graph space.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonMesh {
    pub vertices: Vec<(f32, f32)>,
    pub indices: Vec<u32>,
    pub source_type_id: i64,
    pub target_type_id: i64,
    pub feedback_credit: bool,
}

/// Ribbon tessellation inputs (filled from `TOKENS` by the
/// canvas, literals in tests).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonStyle {
    pub min_width: f32,
    pub max_width: f32,
    pub scale: f32,
    pub segments: usize,
    pub route_skipped_ranks: bool,
}

impl RibbonStyle {
    pub fn from_tokens() -> Self {
        Self {
            min_width: TOKENS.sankey_ribbon_min_width,
            max_width: TOKENS.sankey_ribbon_max_width,
            scale: TOKENS.sankey_ribbon_scale,
            segments: TOKENS.sankey_ribbon_segments,
            route_skipped_ranks: false,
        }
    }
}

/// The ribbon centerline: samples of the cubic Bézier whose
/// control handles extend half the horizontal travel from each
/// anchor, so flow leaves and arrives horizontally.
fn ribbon_centerline(
    from: (f32, f32),
    to: (f32, f32),
    segments: usize,
    skip_rank: bool,
) -> Vec<(f32, f32)> {
    use kurbo::ParamCurve;
    let dx = (to.0 - from.0) as f64;
    // Let links across more than one rank clear the intervening cards first.
    let (outgoing, incoming) = if skip_rank {
        (0.80, 0.05)
    } else {
        (0.50, 0.50)
    };
    let bez = kurbo::CubicBez::new(
        kurbo::Point::new(from.0 as f64, from.1 as f64),
        kurbo::Point::new(from.0 as f64 + dx * outgoing, from.1 as f64),
        kurbo::Point::new(to.0 as f64 - dx * incoming, to.1 as f64),
        kurbo::Point::new(to.0 as f64, to.1 as f64),
    );
    let steps = segments.max(2);
    (0..=steps)
        .map(|step| {
            let point = bez.eval(step as f64 / steps as f64);
            (point.x as f32, point.y as f32)
        })
        .collect()
}

/// Tessellate every graph edge into a ribbon mesh against one
/// solved layout: each ribbon is its centerline stroked at the
/// flow width by `lyon`'s stroke tessellator (a ribbon is a
/// constant-width strip, so stroking it is both the honest
/// geometry and an order of magnitude cheaper than sweep-line
/// filling its outline — measured 15 ms vs the 1.5 ms budget
/// for 150 nodes in a debug test binary). Pure and headless:
/// the draw path only transforms these vertices, and the timing
/// test measures this function as the draw-prep budget. An edge
/// whose tessellation fails is skipped and counted, never drawn
/// as a degenerate placeholder.
pub fn tessellate_ribbons(
    graph: &DagGraph,
    layout: &GraphLayout,
    style: RibbonStyle,
) -> Vec<RibbonMesh> {
    use lyon::tessellation::{
        BuffersBuilder, LineCap, LineJoin, StrokeOptions, StrokeTessellator, VertexBuffers,
    };
    let mut tessellator = StrokeTessellator::new();
    let mut meshes = Vec::with_capacity(graph.edge_count());
    let mut skipped = 0usize;
    for edge_ref in graph.edge_references() {
        let (Some(from), Some(to)) = (
            layout.out_anchor(edge_ref.source()),
            layout.in_anchor(edge_ref.target()),
        ) else {
            skipped += 1;
            continue;
        };
        let flow = edge_ref.weight();
        let width = flow_width(flow.quantity, style.min_width, style.max_width, style.scale);
        let skip_rank = style.route_skipped_ranks
            && to.0 - from.0 > layout.spacing.rank_gap + layout.spacing.node_width;
        let centerline = ribbon_centerline(from, to, style.segments, skip_rank);
        // Feed path events directly: building a `lyon::Path` per
        // ribbon was measurable allocation churn across hundreds
        // of edges for zero geometry gain.
        let mut events: Vec<lyon::path::PathEvent> = Vec::with_capacity(centerline.len() + 1);
        let mut points = centerline.iter().map(|&(x, y)| lyon::math::point(x, y));
        let Some(first) = points.next() else {
            skipped += 1;
            continue;
        };
        events.push(lyon::path::PathEvent::Begin { at: first });
        let mut previous = first;
        for point in points {
            events.push(lyon::path::PathEvent::Line {
                from: previous,
                to: point,
            });
            previous = point;
        }
        events.push(lyon::path::PathEvent::End {
            last: previous,
            first,
            close: false,
        });
        let options = StrokeOptions::default()
            .with_line_width(width)
            .with_start_cap(LineCap::Butt)
            .with_end_cap(LineCap::Butt)
            .with_line_join(LineJoin::Round);
        let mut buffers: VertexBuffers<(f32, f32), u32> = VertexBuffers::with_capacity(96, 224);
        let result = tessellator.tessellate(
            events,
            &options,
            &mut BuffersBuilder::new(
                &mut buffers,
                |vertex: lyon::tessellation::StrokeVertex<'_, '_>| {
                    let position = vertex.position();
                    (position.x, position.y)
                },
            ),
        );
        if result.is_err() || buffers.indices.is_empty() {
            skipped += 1;
            continue;
        }
        meshes.push(RibbonMesh {
            vertices: buffers.vertices,
            indices: buffers.indices,
            source_type_id: graph[edge_ref.source()].type_id,
            target_type_id: graph[edge_ref.target()].type_id,
            feedback_credit: flow.feedback_credit || layout.is_feedback(edge_ref.id()),
        });
    }
    if skipped > 0 {
        tracing::warn!("[INDUSTRY] sankey ribbons skipped={skipped}");
    }
    meshes
}

/// Tessellation memo keyed on the layout revision: pan/zoom and
/// Build/Buy toggles never re-tessellate, a re-solved layout
/// always does. `tessellate_count` is test-asserted.
#[derive(Debug, Clone, Default)]
pub struct RibbonCache {
    revision: Option<u64>,
    style: Option<RibbonStyle>,
    pub meshes: Vec<RibbonMesh>,
    tessellate_count: usize,
}

impl RibbonCache {
    pub fn ensure(
        &mut self,
        revision: u64,
        graph: &DagGraph,
        layout: &GraphLayout,
        style: RibbonStyle,
    ) -> &[RibbonMesh] {
        if self.revision != Some(revision) || self.style != Some(style) {
            self.meshes = tessellate_ribbons(graph, layout, style);
            self.revision = Some(revision);
            self.style = Some(style);
            self.tessellate_count = self.tessellate_count.saturating_add(1);
            tracing::debug!(
                "[INDUSTRY] sankey ribbons tessellated revision={revision} meshes={}",
                self.meshes.len()
            );
        }
        &self.meshes
    }

    pub fn tessellate_count(&self) -> usize {
        self.tessellate_count
    }
}

/// Ribbon color role for one mesh, resolved at draw time from
/// the frame's bottleneck set so a Pantry refresh recolors
/// without re-tessellating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RibbonRole {
    Flow,
    FeedbackCredit,
    Bottleneck,
}

pub fn ribbon_role(ribbon: &RibbonMesh, bottleneck_targets: &HashSet<i64>) -> RibbonRole {
    if ribbon.feedback_credit {
        RibbonRole::FeedbackCredit
    } else if bottleneck_targets.contains(&ribbon.target_type_id) {
        RibbonRole::Bottleneck
    } else {
        RibbonRole::Flow
    }
}

/// The per-frame draw prep: turn cached ribbon vertices into
/// egui meshes in GRAPH space. Snarl paints its background on a
/// transform layer, so egui applies pan/zoom itself — applying
/// the transform here too would move ribbons twice. This
/// vertex/color assembly is the work every pan/zoom frame pays
/// (the 1.5 ms budget); tessellation happens only on layout
/// revision changes and is bounded separately.
pub fn build_ribbon_meshes(
    ribbons: &[RibbonMesh],
    color_for_role: &dyn Fn(RibbonRole) -> egui::Color32,
    bottleneck_targets: &HashSet<i64>,
) -> Vec<egui::Mesh> {
    build_colored_ribbon_meshes(ribbons, |ribbon| {
        color_for_role(ribbon_role(ribbon, bottleneck_targets))
    })
}

fn build_colored_ribbon_meshes(
    ribbons: &[RibbonMesh],
    color_for: impl Fn(&RibbonMesh) -> egui::Color32,
) -> Vec<egui::Mesh> {
    ribbons
        .iter()
        .map(|ribbon| {
            let color = color_for(ribbon);
            let mut mesh = egui::Mesh::default();
            mesh.indices.clone_from(&ribbon.indices);
            mesh.vertices = ribbon
                .vertices
                .iter()
                .map(|&(x, y)| egui::epaint::Vertex {
                    pos: egui::pos2(x, y),
                    uv: egui::epaint::WHITE_UV,
                    color,
                })
                .collect();
            mesh
        })
        .collect()
}

/// One-slot memo for host-view frame caching (#643 repair
/// P2-3): `ensure` rebuilds only when the key changes, so a
/// second identical frame performs zero rebuilds. `builds` is
/// the rebuild counter the cache-layer test asserts on; hosts
/// log on the `rebuilt` flag, never per frame.
#[derive(Debug, Clone)]
pub struct Memo<K, V> {
    key: Option<K>,
    value: Option<V>,
    builds: usize,
}

// Manual Default: the empty memo must not require K/V: Default
// (host key structs carry no meaningful default).
impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self {
            key: None,
            value: None,
            builds: 0,
        }
    }
}

impl<K: PartialEq, V> Memo<K, V> {
    pub fn ensure(&mut self, key: K, build: impl FnOnce() -> V) -> (&V, bool) {
        let rebuilt = self.key.as_ref() != Some(&key);
        if rebuilt {
            self.value = Some(build());
            self.key = Some(key);
            self.builds = self.builds.saturating_add(1);
        }
        (self.value.as_ref().expect("built above"), rebuilt)
    }

    /// Whether `key` is the memoized key (for hosts whose build
    /// needs references into sibling memos: check, build outside
    /// the borrow, then [`Self::store`]).
    pub fn is_current(&self, key: &K) -> bool {
        self.key.as_ref() == Some(key)
    }

    pub fn store(&mut self, key: K, value: V) {
        self.key = Some(key);
        self.value = Some(value);
        self.builds = self.builds.saturating_add(1);
    }

    pub fn get(&self) -> Option<&V> {
        self.value.as_ref()
    }

    pub fn builds(&self) -> usize {
        self.builds
    }
}

/// Displayed coverage percent: FLOORED, so 2430/2431 renders
/// 99%, never a rounded-up 100% beside a non-empty Multibuy
/// list (#643 repair P2-5). Exactly 1.0 still renders 100.
pub fn coverage_percent_display(ratio: f64) -> i64 {
    (ratio.clamp(0.0, 1.0) * 100.0).floor() as i64
}

/// Pantry coverage of one demanded type: `have / need` in
/// `0.0..=1.0`, or `None` when nothing is demanded.
pub fn coverage_fraction(have: i64, need: i64) -> Option<f64> {
    if need <= 0 {
        return None;
    }
    Some((have.max(0) as f64 / need as f64).clamp(0.0, 1.0))
}

/// A node is a bottleneck exactly when loaded stock is known to
/// fall short of demand. Unknown stock (`None`) renders an
/// unknown ring, never a red one.
pub fn is_bottleneck(coverage: Option<f64>) -> bool {
    coverage.is_some_and(|fraction| fraction < 1.0)
}

/// Build/Buy presentation state of one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeMode {
    Output,
    Build,
    Buy,
    Factory,
    Input,
}

impl NodeMode {
    pub fn label(self) -> &'static str {
        match self {
            NodeMode::Output => "Output",
            NodeMode::Build => "Build",
            NodeMode::Buy => "Buy",
            NodeMode::Factory => "Factory",
            NodeMode::Input => "Input",
        }
    }
}

/// Everything one node card renders, computed by the host view
/// from plan + valuation + pantry totals each frame.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeDisplay {
    pub type_id: i64,
    pub type_name: String,
    pub quantity_required: i64,
    pub quantity_supplied: i64,
    pub tier_label: &'static str,
    pub mode: NodeMode,
    pub toggleable: bool,
    /// True only for purchase leaves (see [`build_node_display`]):
    /// the card paints a coverage ring and may glow bottleneck
    /// red. Produced/Output nodes never show a deficit ring —
    /// not owning what you are about to build is not a deficit.
    pub show_ring: bool,
    pub coverage: Option<f64>,
    pub bottleneck: bool,
    /// Unit buy VWAP label or `Market Quote Needed`.
    pub quote_label: String,
    /// Pantry or bill-of-materials readout when the Industry card has no unit price.
    pub material_detail: String,
}

/// Build the per-node display map. `pantry_available` is `None`
/// when no Pantry snapshot is loaded (rings unknown); `Some`
/// with a missing type means known-zero stock (bottleneck).
///
/// Coverage rings and bottleneck flags exist ONLY on purchase
/// leaves (#643 repair P1-2): with `Some(purchase_type_ids)`
/// (the active plan's purchase list — raw materials, Buy-toggled
/// intermediates, truncated/ambiguous leaves) a node rings iff
/// the plan actually buys it; with `None` (the PI canvas, which
/// has no build plan) raw-material nodes ring. The Output root
/// never rings even when a byproduct cycle puts its type on the
/// purchase list, and Build-mode intermediates never ring: an
/// item you are about to produce is not a stock deficit.
#[allow(clippy::too_many_arguments)]
pub fn build_node_display(
    graph: &DagGraph,
    pantry_available: Option<&BTreeMap<i64, i64>>,
    books: &OrderBooks,
    buy_type_ids: &HashSet<i64>,
    purchase_type_ids: Option<&HashSet<i64>>,
    root_type_id: Option<i64>,
    name_for: &dyn Fn(i64) -> String,
) -> HashMap<i64, NodeDisplay> {
    let mut display = HashMap::with_capacity(graph.node_count());
    for node in graph.node_indices() {
        let payload = &graph[node];
        let show_ring = match purchase_type_ids {
            Some(purchases) => {
                purchases.contains(&payload.type_id) && Some(payload.type_id) != root_type_id
            }
            None => payload.kind == DagNodeKind::RawMaterial,
        };
        let stock = pantry_available
            .filter(|_| show_ring)
            .map(|available| available.get(&payload.type_id).copied().unwrap_or(0).max(0));
        let coverage = stock.and_then(|have| coverage_fraction(have, payload.quantity_required));
        let mode = if Some(payload.type_id) == root_type_id {
            NodeMode::Output
        } else {
            match payload.kind {
                DagNodeKind::Produced => {
                    if buy_type_ids.contains(&payload.type_id) {
                        NodeMode::Buy
                    } else {
                        NodeMode::Build
                    }
                }
                DagNodeKind::PlanetFactory => NodeMode::Factory,
                DagNodeKind::Truncated => NodeMode::Buy,
                DagNodeKind::MultipleBlueprints | DagNodeKind::RawMaterial => NodeMode::Input,
            }
        };
        let quote = quote_batch(books.asks_for(payload.type_id), payload.quantity_required);
        let quote_label = match quote.unit_vwap() {
            // format_isk already appends " ISK" (P2-5).
            Some(unit) => format!("{}/unit", widgets::format_isk(unit)),
            None => MARKET_QUOTE_NEEDED_LABEL.to_string(),
        };
        let material_detail = if let Some(have) = stock {
            let missing = payload.quantity_required.saturating_sub(have);
            if missing > 0 {
                format!("Deficit · {} needed", widgets::format_count(missing))
            } else {
                "In Pantry".into()
            }
        } else if show_ring {
            "Stock unavailable".into()
        } else {
            match graph.edges_directed(node, Direction::Incoming).count() {
                0 => "Recipe input".into(),
                1 => "1 direct input".into(),
                inputs => format!("{} direct inputs", widgets::format_count(inputs as i64)),
            }
        };
        display.insert(
            payload.type_id,
            NodeDisplay {
                type_id: payload.type_id,
                type_name: name_for(payload.type_id),
                quantity_required: payload.quantity_required,
                quantity_supplied: payload.quantity_supplied,
                tier_label: payload.tier.label(),
                mode,
                toggleable: payload.kind == DagNodeKind::Produced
                    && Some(payload.type_id) != root_type_id,
                show_ring,
                coverage,
                bottleneck: show_ring && is_bottleneck(coverage),
                quote_label,
                material_detail,
            },
        );
    }
    display
}

/// Plan-level Pantry coverage and the Multibuy block for what
/// stock does not cover. The ratio reuses the Fit-Readiness
/// solver's per-copy definition over the purchase list.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanCoverage {
    pub ratio: f64,
    pub missing: Vec<MissingItem>,
    pub multibuy_block: String,
    pub unresolved_missing_count: usize,
}

pub fn plan_coverage(
    purchases: &[(i64, i64)],
    pantry_available: &BTreeMap<i64, i64>,
    name_for: &dyn Fn(i64) -> String,
) -> PlanCoverage {
    let requirements: Vec<FitRequirement> = purchases
        .iter()
        .map(|&(type_id, quantity)| FitRequirement {
            type_id,
            type_name: name_for(type_id),
            quantity_per_copy: quantity,
        })
        .collect();
    let available: HashMap<i64, i64> = pantry_available.iter().map(|(&k, &v)| (k, v)).collect();
    let readiness = compute_readiness(&requirements, &available);
    let missing: Vec<MissingItem> = purchases
        .iter()
        .filter_map(|&(type_id, quantity)| {
            let have = pantry_available.get(&type_id).copied().unwrap_or(0).max(0);
            let shortfall = quantity - have;
            (shortfall > 0).then(|| MissingItem {
                type_id,
                type_name: name_for(type_id),
                quantity: shortfall,
            })
        })
        .collect();
    let unresolved = missing
        .iter()
        .filter(|item| item.type_name == crate::pantry::readiness::UNKNOWN_ITEM_NAME)
        .count();
    PlanCoverage {
        ratio: readiness.completion_ratio,
        multibuy_block: build_multibuy_block(&missing),
        missing,
        unresolved_missing_count: unresolved,
    }
}

/// Group nonnegative solver hours after rounding to two decimals.
pub(crate) fn format_slot_hours(hours: f64) -> String {
    let decimal = format!("{hours:.2}");
    let Some((whole, fraction)) = decimal.split_once('.') else {
        return decimal;
    };
    let mut result = String::new();
    for (offset, digit) in whole.char_indices() {
        if offset > 0 && (whole.len() - offset).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result.push('.');
    result.push_str(fraction);
    result
}

/// The summary block under the canvas, pure over the valuation
/// so host-view tests assert the wording without a frame.
/// Unknowns render their honest labels, never `0 ISK`.
pub fn sankey_summary_lines(
    valuation: &PlanValuation,
    plan: &BuildPlan,
    slot_hours: Option<f64>,
    sci_loaded: bool,
    stock_loaded: bool,
    coverage: Option<&PlanCoverage>,
) -> Vec<String> {
    // format_isk/format_isk_signed already append " ISK" — no
    // line here adds a second suffix (#643 repair P2-5).
    let mut lines = Vec::new();
    match valuation.net_profit_isk {
        Some(net) => lines.push(format!("Net profit: {}", widgets::format_isk_signed(net))),
        // Name the real blocker (P2-1): without a System Cost
        // Index, loading market quotes can never unblock profit.
        None if !sci_loaded => lines.push(SANKEY_NET_SCI_REQUIRED.to_string()),
        None => lines.push(format!("Net profit: {MARKET_QUOTE_NEEDED_LABEL}")),
    }
    match valuation.buy_cost_isk {
        Some(cost) => lines.push(format!("Buy cost: {}", widgets::format_isk(cost))),
        None => lines.push(format!(
            "Buy cost (priced subtotal): {} + {} ({} items)",
            widgets::format_isk(valuation.priced_buy_subtotal_isk),
            MARKET_QUOTE_NEEDED_LABEL,
            widgets::format_count(valuation.unquoted_type_ids.len() as i64)
        )),
    }
    match valuation.job_fees_isk {
        Some(fees) => lines.push(format!(
            "Job fees (SCI estimate): {}",
            widgets::format_isk(fees)
        )),
        None if !sci_loaded => lines.push(SANKEY_SCI_NOT_LOADED.to_string()),
        None => lines.push(format!("Job fees: {MARKET_QUOTE_NEEDED_LABEL}")),
    }
    match valuation.product_revenue_net_isk {
        Some(revenue) => lines.push(format!(
            "Sell revenue (instant sell to buy orders, after {:.3}% sales tax): {}",
            valuation.sales_tax_rate * 100.0,
            widgets::format_isk(revenue)
        )),
        None => lines.push(format!("Sell revenue: {MARKET_QUOTE_NEEDED_LABEL}")),
    }
    lines.push(format!(
        "Job runs: {}",
        widgets::format_count(plan.total_runs)
    ));
    match slot_hours {
        Some(hours) => lines.push(format!("Slot hours: {}", format_slot_hours(hours))),
        None => lines.push(SANKEY_SLOT_HOURS_UNAVAILABLE.to_string()),
    }
    match (stock_loaded, coverage) {
        (true, Some(coverage)) => lines.push(format!(
            "Pantry coverage: {}%",
            coverage_percent_display(coverage.ratio)
        )),
        _ => lines.push(SANKEY_STOCK_NOT_LOADED.to_string()),
    }
    lines
}

/// Snarl node payload: identity plus pin presence only. Every
/// rendered figure comes from the host's [`NodeDisplay`] map so
/// a toggle or a fresh quote never needs a snarl rebuild.
#[derive(Debug, Clone, PartialEq)]
pub struct SankeyNode {
    pub type_id: i64,
    pub type_name: String,
    pub has_inputs: bool,
    pub has_outputs: bool,
}

/// Persistent per-host canvas state, kept in egui temp data by
/// the host views (see [`take_canvas_state`]): the layout and
/// ribbon caches, the snarl mirror of the current graph, and
/// the user's Build/Buy choices. `Clone` is the egui temp-data
/// bound; the state is moved in and out per frame, never cloned
/// on the hot path.
#[derive(Debug, Clone, Default)]
pub struct SankeyCanvasState {
    pub layout_cache: LayoutCache,
    pub ribbon_cache: RibbonCache,
    pub buy_type_ids: HashSet<i64>,
    snarl: Option<Snarl<SankeyNode>>,
    snarl_revision: Option<u64>,
    snarl_ids: HashMap<NodeIndex, NodeId>,
    /// Root product the Build/Buy choices belong to (#643 repair
    /// P3): picking a different product must not inherit the
    /// previous product's buy set.
    root_type_id: Option<i64>,
    /// Layout revision the viewport fit has SETTLED on (#643
    /// repair P1-1): fit starts on the revision's first frame
    /// and re-fits while the allocated rect is still moving
    /// (egui's first-frame discard passes and collapsing-header
    /// settling shift it by a pixel or two); once the rect is
    /// stable the fit is final and pan/zoom belongs to the user.
    fit_revision: Option<u64>,
    /// Last fitted `(revision, target rect, attempts)` while a
    /// fit is still settling.
    fit_pending: Option<(u64, egui::Rect, u32)>,
}

impl SankeyCanvasState {
    /// Flip one intermediate between Build and Buy.
    pub fn toggle_buy(&mut self, type_id: i64) {
        if !self.buy_type_ids.remove(&type_id) {
            self.buy_type_ids.insert(type_id);
        }
    }

    pub fn is_bought(&self, type_id: i64) -> bool {
        self.buy_type_ids.contains(&type_id)
    }

    /// Scope the Build/Buy set to `root_type_id`: when the root
    /// product changes, the previous product's choices clear and
    /// the viewport refits. Returns true when the scope changed.
    pub fn scope_to_root(&mut self, root_type_id: Option<i64>) -> bool {
        if self.root_type_id == root_type_id {
            return false;
        }
        self.root_type_id = root_type_id;
        self.buy_type_ids.clear();
        self.fit_revision = None;
        self.fit_pending = None;
        true
    }
}

/// The transform that centers `graph_bounds` in `target` at
/// `scale` (snarl's `to_global`: global = scaling * local +
/// translation). Pure so the fit math is unit-tested headlessly.
pub fn fit_transform(
    graph_bounds: egui::Rect,
    target: egui::Rect,
    scale: f32,
) -> egui::emath::TSTransform {
    egui::emath::TSTransform::new(
        target.center().to_vec2() - graph_bounds.center().to_vec2() * scale,
        scale,
    )
}

/// Graph-space bounding box of every placed node card (top-left
/// placements plus card size) — the rect fit-to-viewport frames.
/// `Rect::NOTHING` for an empty layout.
pub fn layout_bounds(layout: &GraphLayout) -> egui::Rect {
    let mut bounds = egui::Rect::NOTHING;
    for placed in &layout.placements {
        bounds = bounds.union(egui::Rect::from_min_size(
            egui::pos2(placed.x, placed.y),
            egui::vec2(layout.spacing.node_width, layout.spacing.node_height),
        ));
    }
    bounds
}

/// Take the canvas state out of egui temp data. Hosts must not
/// hold the temp-data borrow across `SnarlWidget::show` (snarl
/// reads the same store for its own widget state), so the state
/// moves out for the frame and back via [`put_canvas_state`].
pub fn take_canvas_state(ctx: &egui::Context, id: egui::Id) -> SankeyCanvasState {
    ctx.data_mut(|data| std::mem::take(data.get_temp_mut_or_default::<SankeyCanvasState>(id)))
}

/// Return the canvas state to egui temp data after the frame.
pub fn put_canvas_state(ctx: &egui::Context, id: egui::Id, state: SankeyCanvasState) {
    ctx.data_mut(|data| data.insert_temp(id, state));
}

fn build_snarl(
    graph: &DagGraph,
    layout: &GraphLayout,
    name_for: &dyn Fn(i64) -> String,
) -> (Snarl<SankeyNode>, HashMap<NodeIndex, NodeId>) {
    let mut snarl = Snarl::new();
    let mut ids: HashMap<NodeIndex, NodeId> = HashMap::with_capacity(graph.node_count());
    for node in graph.node_indices() {
        let payload = &graph[node];
        let position = layout
            .placement(node)
            .map_or(egui::Pos2::ZERO, |placed| egui::pos2(placed.x, placed.y));
        let id = snarl.insert_node(
            position,
            SankeyNode {
                type_id: payload.type_id,
                type_name: name_for(payload.type_id),
                has_inputs: graph
                    .edges_directed(node, Direction::Incoming)
                    .next()
                    .is_some(),
                has_outputs: graph
                    .edges_directed(node, Direction::Outgoing)
                    .next()
                    .is_some(),
            },
        );
        ids.insert(node, id);
    }
    for edge in graph.edge_references() {
        if let (Some(&from), Some(&to)) = (ids.get(&edge.source()), ids.get(&edge.target())) {
            snarl.connect(
                OutPinId {
                    node: from,
                    output: 0,
                },
                InPinId { node: to, input: 0 },
            );
        }
    }
    (snarl, ids)
}

/// The snarl viewer: node cards, coverage rings, Build/Buy
/// toggles, and the ribbon background pass.
struct SankeyViewer<'a> {
    display: &'a HashMap<i64, NodeDisplay>,
    industry: bool,
    ribbons: &'a [RibbonMesh],
    bottleneck_targets: HashSet<i64>,
    /// Advisor-highlighted node types (#644): a clicked
    /// validated recommendation marks its bottleneck nodes
    /// with the brass selection frame.
    highlighted_type_ids: &'a HashSet<i64>,
    toggles: Vec<i64>,
    /// Fit-to-viewport override for this frame only (first frame
    /// / layout revision change); `None` leaves pan/zoom to the
    /// user. Applied in `current_transform`.
    fit: Option<egui::emath::TSTransform>,
    /// AccessKit bounds repair state (see `final_node_rect`):
    /// the graph container id captured from the live Ui stack
    /// this frame, and the running union of node card rects.
    graph_ui_id: Option<egui::Id>,
    node_union: Option<egui::Rect>,
}

impl SankeyViewer<'_> {
    fn connection_pin(&self) -> PinInfo {
        // Industry ribbons meet the card boundary at the graph's flow anchor.
        // Snarl's default pin marks a different point on the card's content row.
        let pin = PinInfo::circle().with_wire_color(egui::Color32::TRANSPARENT);
        if self.industry {
            pin.with_fill(egui::Color32::TRANSPARENT)
                .with_stroke(egui::Stroke::NONE)
        } else {
            pin.with_fill(TOKENS.cyan_telemetry)
        }
    }

    fn industry_ribbon_color(&self, ribbon: &RibbonMesh) -> egui::Color32 {
        let source = self.display.get(&ribbon.source_type_id);
        let target = self.display.get(&ribbon.target_type_id);
        if ribbon.feedback_credit {
            TOKENS.brass_sight
        } else if source.is_some_and(|node| node.bottleneck) {
            TOKENS.danger
        } else if source
            .and_then(|node| node.coverage)
            .is_some_and(|coverage| coverage >= 1.0)
        {
            TOKENS.positive
        } else if target.is_some_and(|node| node.mode == NodeMode::Output) {
            TOKENS.brass_sight
        } else {
            TOKENS.cyan_telemetry
        }
    }

    fn show_toggle(&mut self, ui: &mut egui::Ui, shown: &NodeDisplay) {
        let action = match shown.mode {
            NodeMode::Buy => "Build",
            _ => "Buy",
        };
        let response = ui.button(action);
        let full_action = format!("{action} {}", shown.type_name);
        response.widget_info(move || {
            egui::WidgetInfo::labeled(egui::Role::Button, true, full_action.clone())
        });
        if response.clicked() {
            self.toggles.push(shown.type_id);
        }
    }

    fn show_industry_node(&mut self, ui: &mut egui::Ui, shown: &NodeDisplay) {
        let body_width = TOKENS.sankey_node_width - 2.0 * TOKENS.spacing_item_x;
        ui.set_min_width(body_width);
        ui.set_max_width(body_width);
        ui.vertical(|ui| {
            let quantity = if shown.quantity_required > 0 {
                shown.quantity_required
            } else {
                shown.quantity_supplied
            };
            ui.horizontal(|ui| {
                ui.label(widgets::numeric_text(format!(
                    "x {}",
                    widgets::format_count(quantity)
                )));
                if shown.show_ring {
                    self.paint_coverage_ring(ui, shown);
                    if let Some(fraction) = shown.coverage {
                        ui.label(widgets::numeric_text(format!(
                            "{}%",
                            coverage_percent_display(fraction)
                        )))
                        .on_hover_text("Pantry stock coverage");
                    }
                }
            });
            let detail = if shown.quote_label == MARKET_QUOTE_NEEDED_LABEL {
                &shown.material_detail
            } else {
                shown.quote_label.trim_end_matches("/unit")
            };
            ui.label(widgets::numeric_text(detail).color(TOKENS.text_muted))
                .on_hover_text(&shown.quote_label);
            if shown.toggleable {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(shown.mode.label())
                            .font(TOKENS.typography.small_font())
                            .color(TOKENS.text_muted),
                    );
                    self.show_toggle(ui, shown);
                });
            }
        });
    }

    fn paint_coverage_ring(&self, ui: &mut egui::Ui, shown: &NodeDisplay) {
        let size = TOKENS.sankey_ring_size;
        let (rect, _response) =
            ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        let painter = ui.painter();
        let center = rect.center();
        let radius = (size / 2.0 - TOKENS.sankey_ring_stroke).max(1.0);
        painter.circle_stroke(
            center,
            radius,
            egui::Stroke::new(TOKENS.sankey_ring_stroke, TOKENS.stroke_hairline),
        );
        match shown.coverage {
            Some(fraction) => {
                let color = if shown.bottleneck {
                    TOKENS.negative
                } else if fraction >= 1.0 {
                    TOKENS.positive
                } else {
                    TOKENS.warning
                };
                let segments = TOKENS.sankey_ring_segments.max(4);
                let filled =
                    ((fraction.clamp(0.0, 1.0) * segments as f64).round() as usize).min(segments);
                if filled > 0 {
                    let start = -std::f32::consts::FRAC_PI_2;
                    let sweep = std::f32::consts::TAU * fraction.clamp(0.0, 1.0) as f32;
                    let points: Vec<egui::Pos2> = (0..=filled)
                        .map(|step| {
                            let angle = start + sweep * (step as f32 / filled.max(1) as f32);
                            egui::pos2(
                                center.x + radius * angle.cos(),
                                center.y + radius * angle.sin(),
                            )
                        })
                        .collect();
                    painter.add(egui::Shape::line(
                        points,
                        egui::Stroke::new(TOKENS.sankey_ring_stroke, color),
                    ));
                }
            }
            None => {
                painter.text(
                    center,
                    egui::Align2::CENTER_CENTER,
                    "?",
                    TOKENS.typography.small_font(),
                    TOKENS.text_disabled,
                );
            }
        }
    }
}

impl SnarlViewer<SankeyNode> for SankeyViewer<'_> {
    fn title(&mut self, node: &SankeyNode) -> String {
        node.type_name.clone()
    }

    fn show_header(
        &mut self,
        node: NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<SankeyNode>,
    ) {
        let title = self.title(&snarl[node]);
        if self.industry {
            ui.set_max_width(TOKENS.sankey_node_width - 2.0 * TOKENS.spacing_item_x);
            let response = ui.add(egui::Label::new(&title).wrap());
            if let Some(shown) = self.display.get(&snarl[node].type_id) {
                response.on_hover_text(format!(
                    "{title}\n{} · {}",
                    shown.tier_label,
                    shown.mode.label()
                ));
            }
        } else {
            ui.add(egui::Label::new(&title).truncate());
        }
    }

    fn current_transform(
        &mut self,
        to_global: &mut egui::emath::TSTransform,
        _snarl: &mut Snarl<SankeyNode>,
    ) {
        // Fit-to-viewport (P1-1): snarl calls this after its own
        // pan/zoom handling and persists what we leave, so the
        // override lands exactly on fit frames and the user's
        // later pan/zoom is untouched.
        if let Some(fit) = self.fit {
            *to_global = fit;
        }
    }

    fn node_frame(
        &mut self,
        default: egui::Frame,
        node: NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        snarl: &Snarl<SankeyNode>,
    ) -> egui::Frame {
        let mut frame = default;
        if self.industry {
            frame.inner_margin = egui::Margin::same(TOKENS.spacing_item_x as i8);
        }
        frame.fill = TOKENS.bg_card;
        frame.stroke = egui::Stroke::new(TOKENS.sankey_node_stroke, TOKENS.stroke_hairline);
        if let Some(payload) = snarl.get_node(node) {
            if let Some(shown) = self.display.get(&payload.type_id) {
                if shown.bottleneck {
                    // Red bottleneck glow: deficit nodes get the
                    // negative frame so the constraint is visible
                    // before any number is read.
                    frame.fill = TOKENS.negative_bg;
                    frame.stroke =
                        egui::Stroke::new(TOKENS.sankey_bottleneck_stroke, TOKENS.negative);
                }
            }
            if self.highlighted_type_ids.contains(&payload.type_id) {
                // Advisor highlight (#644) wins over the
                // bottleneck frame: the click must visibly
                // change the node (its targets usually ARE
                // deficits, already red before the click).
                frame.fill = TOKENS.bg_card_elevated;
                frame.stroke =
                    egui::Stroke::new(TOKENS.sankey_bottleneck_stroke, TOKENS.brass_sight);
            }
        }
        frame
    }

    fn inputs(&mut self, node: &SankeyNode) -> usize {
        usize::from(node.has_inputs)
    }

    fn show_input(
        &mut self,
        _pin: &InPin,
        ui: &mut egui::Ui,
        _snarl: &mut Snarl<SankeyNode>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        if !self.industry {
            ui.label(
                egui::RichText::new("in")
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_disabled),
            );
        }
        self.connection_pin()
    }

    fn outputs(&mut self, node: &SankeyNode) -> usize {
        usize::from(node.has_outputs)
    }

    fn show_output(
        &mut self,
        _pin: &OutPin,
        ui: &mut egui::Ui,
        _snarl: &mut Snarl<SankeyNode>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        if !self.industry {
            ui.label(
                egui::RichText::new("out")
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_disabled),
            );
        }
        self.connection_pin()
    }

    fn has_body(&mut self, _node: &SankeyNode) -> bool {
        true
    }

    fn show_body(
        &mut self,
        node: NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<SankeyNode>,
    ) {
        let Some(payload) = snarl.get_node(node) else {
            return;
        };
        let type_id = payload.type_id;
        let Some(shown) = self.display.get(&type_id).cloned() else {
            return;
        };
        if self.industry {
            self.show_industry_node(ui, &shown);
            return;
        }
        // Snarl sizes node cards from first-frame content;
        // without an explicit floor the body wraps to a few
        // pixels wide. Pin the body to exactly the token body
        // width (layout card width minus snarl's frame/pin
        // chrome, so the total card lands on the layout pitch
        // and ribbons keep their gap): measurement then
        // converges on the first pass with no wrap-dependent
        // heights — a width RANGE left card heights at the
        // mercy of snarl's discard-pass measurement order.
        ui.set_min_width(TOKENS.sankey_node_body_width);
        ui.set_max_width(TOKENS.sankey_node_body_width);
        // egui-snarl calls show_body inside a HORIZONTAL
        // layout: without this outer vertical stack the
        // stats row and toggle row sit side by side and the
        // toggle collides with the quantity/out-pin row.
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                // Ring only on purchase leaves (P1-2): produced and
                // output cards carry no deficit signal at all.
                if shown.show_ring {
                    self.paint_coverage_ring(ui, &shown);
                }
                ui.vertical(|ui| {
                    // The title bar already names the node (P3): the
                    // body keeps only the quantity. PI factory
                    // outputs demand nothing, so fall back to supply.
                    // Every line is Extend (never wraps): card height
                    // is then a fixed line count, independent of
                    // snarl's discard-pass measurement order.
                    let shown_qty = if shown.quantity_required > 0 {
                        shown.quantity_required
                    } else {
                        shown.quantity_supplied
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("x {}", widgets::format_count(shown_qty)))
                                .font(TOKENS.typography.body_font())
                                .color(TOKENS.text_primary),
                        )
                        .wrap_mode(egui::TextWrapMode::Truncate),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{} | Mode: {}",
                                shown.tier_label,
                                shown.mode.label()
                            ))
                            .font(TOKENS.typography.small_font())
                            .color(TOKENS.text_muted),
                        )
                        .wrap_mode(egui::TextWrapMode::Truncate),
                    );
                    let quote_color = if shown.quote_label == MARKET_QUOTE_NEEDED_LABEL {
                        TOKENS.warning
                    } else {
                        TOKENS.text_muted
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&shown.quote_label)
                                .font(TOKENS.typography.mono_font())
                                .color(quote_color),
                        )
                        .wrap_mode(egui::TextWrapMode::Truncate),
                    );
                    if shown.show_ring {
                        if let Some(fraction) = shown.coverage {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!(
                                        "Pantry: {}%",
                                        coverage_percent_display(fraction)
                                    ))
                                    .font(TOKENS.typography.mono_font())
                                    .color(TOKENS.text_muted),
                                )
                                .wrap_mode(egui::TextWrapMode::Truncate),
                            );
                        }
                    }
                });
            });
            if shown.toggleable {
                // Toggle sits in its own row of the vertical
                // stack, clear of the in/out pin row: the button
                // is left-aligned and trailing space reserves
                // the pin zone so text never collides with pins.
                ui.horizontal(|ui| {
                    self.show_toggle(ui, &shown);
                    ui.add_space(TOKENS.sankey_pin_clearance);
                });
            }
        });
    }

    fn final_node_rect(
        &mut self,
        _node: NodeId,
        rect: egui::Rect,
        ui: &mut egui::Ui,
        _snarl: &mut Snarl<SankeyNode>,
    ) {
        // AccessKit bounds repair. egui-snarl 0.13 hosts the
        // graph in a child Ui with `max_rect == EVERYTHING` and
        // a focusable click-and-drag sense; egui 0.37 writes
        // that container's AccessKit bounds once, at creation,
        // from the placeholder `Rect::NOTHING`, producing a
        // non-finite GenericContainer (reproduced with a bare
        // two-node snarl and no Alidade code). Until upstream
        // fixes it, replace that node's bounds with the true
        // union of node card rects (graph space, matching the
        // node bounds egui emits for this transformed layer) —
        // only while the stored bounds are missing or
        // non-finite, so a fixed upstream value is respected.
        if rect.is_finite() {
            self.node_union = Some(match self.node_union {
                Some(existing) => existing.union(rect),
                None => rect,
            });
        }
        if self.graph_ui_id.is_none() {
            let mut stack: Option<&egui::UiStack> = Some(ui.stack().as_ref());
            while let Some(level) = stack {
                if level.max_rect == egui::Rect::EVERYTHING {
                    self.graph_ui_id = Some(level.unique_id);
                    break;
                }
                stack = level.parent.as_deref();
            }
        }
        if let (Some(graph_ui_id), Some(union)) = (self.graph_ui_id, self.node_union) {
            ui.ctx().accesskit_node_builder(graph_ui_id, |node| {
                let broken = node.bounds().is_none_or(|bounds| {
                    !(bounds.x0.is_finite()
                        && bounds.y0.is_finite()
                        && bounds.x1.is_finite()
                        && bounds.y1.is_finite())
                });
                if broken {
                    node.set_bounds(egui::accesskit::Rect {
                        x0: union.min.x as f64,
                        y0: union.min.y as f64,
                        x1: union.max.x as f64,
                        y1: union.max.y as f64,
                    });
                }
            });
        }
    }

    // Topology belongs to the calculators: the canvas never
    // edits wires, so every wire mutation is a no-op.
    fn connect(&mut self, _from: &OutPin, _to: &InPin, _snarl: &mut Snarl<SankeyNode>) {}

    fn disconnect(&mut self, _from: &OutPin, _to: &InPin, _snarl: &mut Snarl<SankeyNode>) {}

    fn drop_outputs(&mut self, _pin: &OutPin, _snarl: &mut Snarl<SankeyNode>) {}

    fn drop_inputs(&mut self, _pin: &InPin, _snarl: &mut Snarl<SankeyNode>) {}

    fn draw_background(
        &mut self,
        background: Option<&BackgroundPattern>,
        viewport: &egui::Rect,
        snarl_style: &SnarlStyle,
        style: &egui::Style,
        painter: &egui::Painter,
        _snarl: &Snarl<SankeyNode>,
    ) {
        if let Some(pattern) = background {
            pattern.draw(viewport, snarl_style, style, painter);
        }
        let meshes = if self.industry {
            build_colored_ribbon_meshes(self.ribbons, |ribbon| self.industry_ribbon_color(ribbon))
        } else {
            build_ribbon_meshes(
                self.ribbons,
                &|role| match role {
                    RibbonRole::FeedbackCredit => TOKENS
                        .brass_sight
                        .gamma_multiply(TOKENS.sankey_ribbon_gamma),
                    RibbonRole::Bottleneck => {
                        TOKENS.negative.gamma_multiply(TOKENS.sankey_ribbon_gamma)
                    }
                    RibbonRole::Flow => TOKENS
                        .cyan_telemetry
                        .gamma_multiply(TOKENS.sankey_ribbon_gamma),
                },
                &self.bottleneck_targets,
            )
        };
        for mesh in meshes {
            painter.add(egui::Shape::mesh(mesh));
        }
    }
}

/// Render the canvas into `ui`. `id_salt` must differ per host
/// view so two canvases in one tile tree keep separate snarl
/// widget state. `root_type_id` scopes the Build/Buy set to one
/// product (see [`SankeyCanvasState::scope_to_root`]). Returns
/// the node toggle events from this frame (already applied to
/// `canvas.buy_type_ids`) so the host can recompute its plan
/// summary in the same frame.
///
/// The canvas height follows the tallest layer, clamped to the token range.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    canvas: &mut SankeyCanvasState,
    graph: &DagGraph,
    display: &HashMap<i64, NodeDisplay>,
    name_for: &dyn Fn(i64) -> String,
    root_type_id: Option<i64>,
    highlighted_type_ids: &HashSet<i64>,
    id_salt: &'static str,
) -> Vec<i64> {
    show_with_height(
        ui,
        canvas,
        graph,
        display,
        name_for,
        root_type_id,
        highlighted_type_ids,
        id_salt,
        None,
    )
}

/// Render in the host's allocated height, or size to the layout when absent.
/// Each new layout is fitted until the view settles, then pan and zoom are
/// controlled by the user.
#[allow(clippy::too_many_arguments)]
pub fn show_with_height(
    ui: &mut egui::Ui,
    canvas: &mut SankeyCanvasState,
    graph: &DagGraph,
    display: &HashMap<i64, NodeDisplay>,
    name_for: &dyn Fn(i64) -> String,
    root_type_id: Option<i64>,
    highlighted_type_ids: &HashSet<i64>,
    id_salt: &'static str,
    height: Option<f32>,
) -> Vec<i64> {
    if canvas.scope_to_root(root_type_id) {
        tracing::debug!("[INDUSTRY] sankey canvas rescoped to new root product, buy set cleared");
    }
    if graph.node_count() == 0 {
        ui.label(SANKEY_EMPTY_GRAPH);
        return Vec::new();
    }
    let industry = height.is_some();
    let mut spacing = LayoutSpacing {
        node_width: TOKENS.sankey_node_width,
        node_height: TOKENS.sankey_node_height,
        rank_gap: TOKENS.sankey_rank_gap,
        layer_gap: TOKENS.sankey_layer_gap,
    };
    if industry {
        // Compact cards need less vertical pitch. Wider rank gutters make the
        // intermediate-to-output ribbon visible and use space freed by the rows.
        spacing.node_height -= TOKENS.sankey_layer_gap;
        spacing.rank_gap *= 3.0;
    }
    let mut layout = canvas.layout_cache.ensure(graph, spacing).clone();
    let revision = canvas.layout_cache.revision();
    let mut ribbon_style = RibbonStyle::from_tokens();
    if industry {
        // When a rank is centered between rows, keep components above the
        // midpoint and land the output below it. Both sit on the input grid.
        let row_pitch = spacing.node_height + spacing.layer_gap;
        let top = -layout.height / 2.0;
        let output_rank = layout
            .placements
            .iter()
            .find(|node| Some(graph[node.node].type_id) == root_type_id)
            .map(|node| node.rank);
        for node in &mut layout.placements {
            let row = (node.y - top) / row_pitch;
            let row = if Some(node.rank) == output_rank {
                row.round()
            } else {
                row.floor()
            };
            node.y = top + row * row_pitch;
        }
        ribbon_style.min_width *= 2.0;
        ribbon_style.route_skipped_ranks = true;
    }
    canvas
        .ribbon_cache
        .ensure(revision, graph, &layout, ribbon_style);
    if canvas.snarl_revision != Some(revision) || canvas.snarl.is_none() {
        let (snarl, ids) = build_snarl(graph, &layout, name_for);
        canvas.snarl = Some(snarl);
        canvas.snarl_ids = ids;
        canvas.snarl_revision = Some(revision);
        tracing::debug!(
            "[INDUSTRY] sankey snarl rebuilt revision={revision} nodes={}",
            graph.node_count()
        );
    }
    // Positions are layout truth: re-sync every frame so a drag
    // can never detach cards from their ribbons.
    if let Some(snarl) = canvas.snarl.as_mut() {
        for (&node, &snarl_id) in &canvas.snarl_ids {
            if let (Some(placed), Some(info)) =
                (layout.placement(node), snarl.get_node_info_mut(snarl_id))
            {
                info.pos = egui::pos2(placed.x, placed.y);
            }
        }
    }
    let bottleneck_targets: HashSet<i64> = display
        .values()
        .filter(|shown| shown.bottleneck)
        .map(|shown| shown.type_id)
        .collect();
    let width = ui.available_width();
    let height = height.map_or_else(
        || {
            layout
                .height
                .clamp(TOKENS.sankey_min_height, TOKENS.sankey_max_height)
        },
        |height| height.max(1.0),
    );
    // Fit from the revision's first frame until the allocated
    // rect settles: predict the rect SnarlWidget will allocate
    // (min == max size at the cursor) and frame the full layout
    // inside it. First-frame discard passes can shift that rect
    // by a pixel, so a fit baked on frame one would be off by
    // exactly that much — re-fit while it moves (bounded).
    let target = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(width, height),
    );
    let settling = canvas.fit_revision != Some(revision);
    let (fit, settle_now) = if settling {
        let bounds = layout_bounds(&layout);
        let scale = fit_scale(
            bounds.width(),
            bounds.height(),
            target.width(),
            target.height(),
            TOKENS.sankey_fit_pad,
            // Initial fit keeps a readable floor: a wide
            // chain opens readable and pans, instead of
            // shrinking to smeared sub-0.5x text.
            TOKENS.sankey_fit_min_scale,
            TOKENS.sankey_max_scale,
        );
        let (stable, attempts) = match canvas.fit_pending {
            Some((pending_revision, pending_target, attempts)) if pending_revision == revision => {
                (pending_target == target, attempts + 1)
            }
            _ => (false, 1),
        };
        let settle = stable || attempts >= 8;
        if settle {
            tracing::debug!(
                "[INDUSTRY] sankey fit settled revision={revision} scale={scale:.3} attempts={attempts} nodes={}",
                graph.node_count()
            );
        } else {
            canvas.fit_pending = Some((revision, target, attempts));
        }
        (Some(fit_transform(bounds, target, scale)), settle)
    } else {
        (None, false)
    };
    let mut viewer = SankeyViewer {
        display,
        industry,
        ribbons: &canvas.ribbon_cache.meshes,
        bottleneck_targets,
        highlighted_type_ids,
        toggles: Vec::new(),
        fit,
        graph_ui_id: None,
        node_union: None,
    };
    let mut style = SnarlStyle::new();
    style.collapsible = Some(false);
    if industry {
        style.pin_placement = Some(PinPlacement::Edge);
        style.bg_frame = Some(egui::Frame::canvas(ui.style()).fill(TOKENS.bg_abyss));
        style.header_drag_space = Some(egui::Vec2::ZERO);
        style.header_frame = Some(egui::Frame::new().inner_margin(egui::Margin::symmetric(
            TOKENS.spacing_item_x as i8,
            TOKENS.spacing_item_y as i8,
        )));
    }
    // The token scale band must contain the fit scale or
    // snarl's own clamp would undo the fit next frame.
    style.min_scale = Some(TOKENS.sankey_min_scale);
    style.max_scale = Some(TOKENS.sankey_max_scale);
    if let Some(snarl) = canvas.snarl.as_mut() {
        SnarlWidget::new()
            .id_salt(id_salt)
            .style(style)
            .min_size(egui::vec2(width, height))
            .max_size(egui::vec2(width, height))
            .show(snarl, &mut viewer, ui);
    }
    if settle_now {
        canvas.fit_revision = Some(revision);
        canvas.fit_pending = None;
    }
    let toggles = viewer.toggles;
    for &type_id in &toggles {
        canvas.toggle_buy(type_id);
        tracing::debug!(
            "[INDUSTRY] sankey node toggled to {} ({})",
            if canvas.is_bought(type_id) {
                "Buy"
            } else {
                "Build"
            },
            name_for(type_id)
        );
    }
    toggles
}

#[cfg(test)]
mod tests {
    use super::*;

    // #644 repair (P2-5): the advisor highlight frame is
    // proven at the viewer seam — a highlighted type gets
    // the brass selection frame (winning over the red
    // bottleneck frame), others keep the hairline.
    #[test]
    fn highlighted_node_gets_brass_frame_others_keep_hairline() {
        use egui_snarl::ui::SnarlViewer as _;
        let mut snarl = Snarl::<SankeyNode>::new();
        let node = snarl.insert_node(
            egui::pos2(0.0, 0.0),
            SankeyNode {
                type_id: 34,
                type_name: "Tritanium".to_string(),
                has_inputs: false,
                has_outputs: true,
            },
        );
        let mut display = HashMap::new();
        display.insert(
            34,
            NodeDisplay {
                type_id: 34,
                type_name: "Tritanium".to_string(),
                quantity_required: 100,
                quantity_supplied: 0,
                tier_label: "Raw",
                mode: NodeMode::Input,
                toggleable: false,
                show_ring: true,
                coverage: Some(0.1),
                bottleneck: true,
                quote_label: "1.00 ISK".to_string(),
                material_detail: "Deficit · 90 needed".to_string(),
            },
        );
        let highlighted: HashSet<i64> = [34].into_iter().collect();
        let mut viewer = SankeyViewer {
            display: &display,
            industry: false,
            ribbons: &[],
            bottleneck_targets: HashSet::new(),
            highlighted_type_ids: &highlighted,
            toggles: Vec::new(),
            fit: None,
            graph_ui_id: None,
            node_union: None,
        };
        let frame = viewer.node_frame(egui::Frame::default(), node, &[], &[], &snarl);
        assert_eq!(frame.stroke.color, TOKENS.brass_sight);
        assert_eq!(frame.stroke.width, TOKENS.sankey_bottleneck_stroke);
        assert_eq!(frame.fill, TOKENS.bg_card_elevated);

        let empty: HashSet<i64> = HashSet::new();
        viewer.highlighted_type_ids = &empty;
        let plain = viewer.node_frame(egui::Frame::default(), node, &[], &[], &snarl);
        assert_ne!(plain.stroke.color, TOKENS.brass_sight);
    }
    use crate::industry_dag::layout::compute_layout;
    use crate::industry_dag::make_vs_buy::{BatchQuote, BookLevel};
    use crate::industry_dag::{graph_from_chain, DagNodeKind, EdgeFlow, NodePayload, Tier};
    use crate::names::industry_ref::IndustryRef;
    use crate::production_chain::{build_chain, build_plan, JobLine};
    use petgraph::stable_graph::StableDiGraph;
    use std::time::{Duration, Instant};

    const SPACING: LayoutSpacing = LayoutSpacing {
        node_width: 210.0,
        node_height: 92.0,
        rank_gap: 72.0,
        layer_gap: 26.0,
    };
    const RIBBONS: RibbonStyle = RibbonStyle {
        min_width: 1.5,
        max_width: 14.0,
        scale: 3.2,
        segments: 14,
        route_skipped_ranks: false,
    };

    fn fixture() -> IndustryRef {
        let json = r#"{"materials":[{"typeId":100,"activityId":1,"materialTypeId":200,"quantity":2},{"typeId":100,"activityId":1,"materialTypeId":34,"quantity":5},{"typeId":101,"activityId":11,"materialTypeId":34,"quantity":7},{"typeId":102,"activityId":1,"materialTypeId":401,"quantity":1},{"typeId":103,"activityId":1,"materialTypeId":400,"quantity":3},{"typeId":103,"activityId":1,"materialTypeId":34,"quantity":2}],"products":[{"typeId":100,"activityId":1,"productTypeId":300,"quantity":1},{"typeId":101,"activityId":11,"productTypeId":200,"quantity":10},{"typeId":102,"activityId":1,"productTypeId":400,"quantity":1},{"typeId":103,"activityId":1,"productTypeId":401,"quantity":1}]}"#;
        IndustryRef::from_json(json).expect("fixture loads")
    }

    fn name_for(type_id: i64) -> String {
        match type_id {
            34 => "Tritanium".to_string(),
            200 => "Intermediate".to_string(),
            300 => "Final Product".to_string(),
            400 => "Looper".to_string(),
            401 => "Loop Part".to_string(),
            other => format!("Type {other}"),
        }
    }

    #[test]
    fn coverage_and_bottleneck_semantics() {
        assert_eq!(coverage_fraction(50, 100), Some(0.5));
        assert_eq!(coverage_fraction(150, 100), Some(1.0));
        assert_eq!(coverage_fraction(-5, 100), Some(0.0));
        assert_eq!(coverage_fraction(10, 0), None);
        assert!(is_bottleneck(Some(0.99)));
        assert!(is_bottleneck(Some(0.0)));
        assert!(!is_bottleneck(Some(1.0)));
        // Unknown stock is never painted as a deficit.
        assert!(!is_bottleneck(None));
    }

    #[test]
    fn ribbons_tessellate_every_edge_including_credit_loops() {
        let fx = fixture();
        let tree = build_chain(&fx, 400, 1).expect("400 x1");
        let graph = graph_from_chain(&tree).expect("graph");
        let layout = compute_layout(&graph, SPACING);
        let meshes = tessellate_ribbons(&graph, &layout, RIBBONS);
        assert_eq!(meshes.len(), graph.edge_count());
        for mesh in &meshes {
            assert!(!mesh.vertices.is_empty());
            assert_eq!(mesh.indices.len() % 3, 0);
            assert!(mesh
                .indices
                .iter()
                .all(|&index| (index as usize) < mesh.vertices.len()));
            assert!(mesh
                .vertices
                .iter()
                .all(|(x, y)| x.is_finite() && y.is_finite()));
        }
        // Exactly one ribbon is the byproduct credit loop.
        let credits = meshes.iter().filter(|mesh| mesh.feedback_credit).count();
        assert_eq!(credits, 1);
    }

    #[test]
    fn ribbon_cache_invalidates_only_on_revision_or_style() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let graph = graph_from_chain(&tree).expect("graph");
        let layout = compute_layout(&graph, SPACING);
        let mut cache = RibbonCache::default();
        cache.ensure(7, &graph, &layout, RIBBONS);
        assert_eq!(cache.tessellate_count(), 1);
        // Pan/zoom frames at the same revision never re-tessellate.
        for _ in 0..60 {
            cache.ensure(7, &graph, &layout, RIBBONS);
        }
        assert_eq!(cache.tessellate_count(), 1);
        cache.ensure(8, &graph, &layout, RIBBONS);
        assert_eq!(cache.tessellate_count(), 2);
        let wider = RibbonStyle {
            max_width: 20.0,
            ..RIBBONS
        };
        cache.ensure(8, &graph, &layout, wider);
        assert_eq!(cache.tessellate_count(), 3);
    }

    fn synthetic_150() -> DagGraph {
        // Same ladder shape as the layout budget test so the
        // draw-prep budget is measured on identical topology.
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
                layer.push(graph.add_node(NodePayload {
                    type_id: (layer_at * 100 + slot + 1) as i64,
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
                for from in [pair[0][slot], pair[0][(slot + 5) % 15]] {
                    if graph.find_edge(from, to).is_none() {
                        graph.add_edge(
                            from,
                            to,
                            EdgeFlow {
                                quantity: 10 + slot as i64,
                                feedback_credit: false,
                            },
                        );
                    }
                }
            }
        }
        graph
    }

    #[test]
    fn draw_prep_150_nodes_under_1_5ms_best_of_n() {
        // Draw prep is the pan/zoom frame path: cached ribbons
        // transformed into screen meshes. Tessellation is
        // per-layout-revision work bounded by the next test.
        let graph = synthetic_150();
        let layout = compute_layout(&graph, SPACING);
        let ribbons = tessellate_ribbons(&graph, &layout, RIBBONS);
        assert_eq!(ribbons.len(), graph.edge_count());
        let bottlenecks: HashSet<i64> = [501].into_iter().collect();
        let colors = |role: RibbonRole| match role {
            RibbonRole::FeedbackCredit => TOKENS.brass_sight,
            RibbonRole::Bottleneck => TOKENS.negative,
            RibbonRole::Flow => TOKENS.cyan_telemetry,
        };
        // Warm-up so lazy statics never pollute the samples.
        let warm = build_ribbon_meshes(&ribbons, &colors, &bottlenecks);
        assert_eq!(warm.len(), ribbons.len());
        assert!(warm
            .iter()
            .all(|mesh| !mesh.vertices.is_empty() && mesh.indices.len() % 3 == 0));
        // Role routing: the seeded bottleneck target recolors.
        let bottlenecked = ribbons
            .iter()
            .filter(|ribbon| ribbon_role(ribbon, &bottlenecks) == RibbonRole::Bottleneck)
            .count();
        assert!(bottlenecked >= 1);
        let mut best = Duration::MAX;
        for _ in 0..9 {
            let started = Instant::now();
            let prepared = build_ribbon_meshes(&ribbons, &colors, &bottlenecks);
            best = best.min(started.elapsed());
            std::hint::black_box(&prepared);
        }
        assert!(
            best < Duration::from_micros(1500),
            "150-node draw prep took {best:?} (best of 9), budget 1.5 ms"
        );
    }

    #[test]
    fn tessellation_150_nodes_sanity_bound_best_of_n() {
        // Per-revision tessellation over 270 ribbons through the
        // stroke tessellator. The shipped binary is a release
        // build; this debug test binary runs lyon/kurbo at
        // opt-level 0, so the bound is a sanity ceiling with
        // headroom (same convention as the Pantry rebuild bound)
        // that still catches an accidental quadratic blow-up.
        // Fill-tessellating ribbon outlines instead measured
        // 15.2 ms here, which is why ribbons are stroked strips.
        let graph = synthetic_150();
        let layout = compute_layout(&graph, SPACING);
        let warm = tessellate_ribbons(&graph, &layout, RIBBONS);
        assert_eq!(warm.len(), graph.edge_count());
        let mut best = Duration::MAX;
        for _ in 0..9 {
            let started = Instant::now();
            let prepared = tessellate_ribbons(&graph, &layout, RIBBONS);
            best = best.min(started.elapsed());
            std::hint::black_box(&prepared);
        }
        assert!(
            best < Duration::from_millis(25),
            "150-node ribbon tessellation took {best:?} (best of 9), sanity bound 25 ms"
        );
    }

    #[test]
    fn node_display_modes_quotes_and_bottlenecks() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let graph = graph_from_chain(&tree).expect("graph");
        let mut books = OrderBooks::default();
        books.asks.insert(
            34,
            vec![BookLevel {
                price: 5.0,
                volume: 1_000,
            }],
        );
        let pantry: BTreeMap<i64, i64> = [(34, 22)].into_iter().collect();
        // All-build plan purchases only raw 34 (build_plan oracle
        // in the toggle test below pins the same list).
        let purchases: HashSet<i64> = [34].into_iter().collect();
        let display = build_node_display(
            &graph,
            Some(&pantry),
            &books,
            &HashSet::new(),
            Some(&purchases),
            Some(300),
            &name_for,
        );
        let raw = &display[&34];
        assert_eq!(raw.mode, NodeMode::Input);
        assert_eq!(raw.coverage, Some(0.5)); // 22 of 44 demanded
        assert!(raw.bottleneck);
        assert!(raw.show_ring);
        assert!(!raw.toggleable);
        assert!(raw.quote_label.contains("ISK/unit"));
        assert!(!raw.quote_label.contains("ISK ISK"));
        let intermediate = &display[&200];
        assert_eq!(intermediate.mode, NodeMode::Build);
        assert!(intermediate.toggleable);
        // No loaded book for 200: badge, never 0 ISK.
        assert_eq!(intermediate.quote_label, MARKET_QUOTE_NEEDED_LABEL);
        // P1-2: a Build-mode intermediate is never a deficit —
        // no ring, no bottleneck, even at zero stock.
        assert_eq!(intermediate.coverage, None);
        assert!(!intermediate.show_ring);
        assert!(!intermediate.bottleneck);
        let root = &display[&300];
        assert_eq!(root.mode, NodeMode::Output);
        assert!(!root.toggleable);
        // P1-2: the finished product never rings either.
        assert_eq!(root.coverage, None);
        assert!(!root.show_ring);
        assert!(!root.bottleneck);
        // Buying the intermediate flips its mode AND makes it a
        // purchase leaf: now its zero stock IS a bottleneck.
        let purchases: HashSet<i64> = [34, 200].into_iter().collect();
        let display = build_node_display(
            &graph,
            Some(&pantry),
            &books,
            &[200].into_iter().collect(),
            Some(&purchases),
            Some(300),
            &name_for,
        );
        assert_eq!(display[&200].mode, NodeMode::Buy);
        assert!(display[&200].show_ring);
        assert_eq!(display[&200].coverage, Some(0.0));
        assert!(display[&200].bottleneck);
        // Even if a cycle puts the root type on the purchase
        // list, the Output card itself never rings.
        let purchases: HashSet<i64> = [34, 300].into_iter().collect();
        let display = build_node_display(
            &graph,
            Some(&pantry),
            &books,
            &HashSet::new(),
            Some(&purchases),
            Some(300),
            &name_for,
        );
        assert!(!display[&300].show_ring);
        assert!(!display[&300].bottleneck);
        // Without a loaded snapshot every ring is unknown.
        let display = build_node_display(
            &graph,
            None,
            &books,
            &HashSet::new(),
            Some(&purchases),
            Some(300),
            &name_for,
        );
        assert!(display.values().all(|shown| shown.coverage.is_none()));
        assert!(display.values().all(|shown| !shown.bottleneck));
    }

    #[test]
    fn toggle_recomputes_purchases_coverage_and_multibuy() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let mut canvas = SankeyCanvasState::default();
        let pantry: BTreeMap<i64, i64> = [(34, 10)].into_iter().collect();

        // All-build: 44 of raw 34 needed, 10 in the Pantry ->
        // multibuy asks for the 34-unit shortfall.
        let plan = build_plan(&fx, &tree, &canvas.buy_type_ids).expect("plan");
        assert_eq!(plan.purchases, vec![(34, 44)]);
        let coverage = plan_coverage(&plan.purchases, &pantry, &name_for);
        assert_eq!(coverage.multibuy_block, "Tritanium x34");
        assert!((coverage.ratio - 10.0 / 44.0).abs() < 1e-9);

        // Toggle the intermediate to Buy: purchases become
        // 30 of 34 (20 still missing) plus 12 of Intermediate
        // (none stocked), and job runs drop from 8 to 6.
        canvas.toggle_buy(200);
        assert!(canvas.is_bought(200));
        let plan = build_plan(&fx, &tree, &canvas.buy_type_ids).expect("plan");
        assert_eq!(plan.purchases, vec![(34, 30), (200, 12)]);
        assert_eq!(plan.total_runs, 6);
        let coverage = plan_coverage(&plan.purchases, &pantry, &name_for);
        assert_eq!(coverage.multibuy_block, "Intermediate x12\nTritanium x20");
        assert!((coverage.ratio - 10.0 / 42.0).abs() < 1e-9);

        // Toggling back restores the build plan exactly.
        canvas.toggle_buy(200);
        assert!(!canvas.is_bought(200));
        let plan = build_plan(&fx, &tree, &canvas.buy_type_ids).expect("plan");
        assert_eq!(plan.purchases, vec![(34, 44)]);
        assert_eq!(plan.total_runs, 8);
    }

    #[test]
    fn canvas_accesskit_bounds_are_finite_and_toggle_is_named() {
        // Structural gate for the snarl host: every AccessKit
        // bounds rect must be finite (the upstream snarl graph
        // container needs the `final_node_rect` repair) and the
        // Build/Buy toggle must be findable by its distinct
        // per-node label, never a bare "Buy".
        use egui_kittest::kittest::NodeT;
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let graph = graph_from_chain(&tree).expect("graph");
        let display = build_node_display(
            &graph,
            None,
            &OrderBooks::default(),
            &HashSet::new(),
            Some(&[34].into_iter().collect()),
            Some(300),
            &name_for,
        );
        struct Hosted {
            canvas: SankeyCanvasState,
            graph: DagGraph,
            display: HashMap<i64, NodeDisplay>,
        }
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(900.0, 600.0))
            .build_ui_state(
                |ui, hosted: &mut Hosted| {
                    show(
                        ui,
                        &mut hosted.canvas,
                        &hosted.graph,
                        &hosted.display,
                        &name_for,
                        Some(300),
                        &HashSet::new(),
                        "structural_sankey",
                    );
                },
                Hosted {
                    canvas: SankeyCanvasState::default(),
                    graph,
                    display,
                },
            );
        harness.run_steps(4);
        harness.check_accessibility();
        let mut nonfinite = 0usize;
        let mut labels: Vec<String> = Vec::new();
        for node in harness.root().children_recursive() {
            let ak = node.accesskit_node();
            if let Some(label) = ak.label() {
                labels.push(label.to_string());
            }
            if let Some(bounds) = ak.bounding_box() {
                let finite = bounds.x0.is_finite()
                    && bounds.y0.is_finite()
                    && bounds.x1.is_finite()
                    && bounds.y1.is_finite();
                if !finite {
                    nonfinite += 1;
                }
            }
        }
        assert_eq!(nonfinite, 0, "non-finite AccessKit bounds: {labels:?}");
        assert!(
            labels.iter().any(|label| label == "Buy Intermediate"),
            "toggle label not found in {labels:?}"
        );
    }

    #[test]
    fn summary_lines_are_honest_about_every_unknown() {
        let valuation = PlanValuation {
            purchase_lines: vec![],
            buy_cost_isk: None,
            priced_buy_subtotal_isk: 20.0,
            unquoted_type_ids: vec![35],
            product_quote: BatchQuote::QuoteNeeded {
                wanted: 1,
                filled: 0,
            },
            sales_tax_rate: 0.075,
            sales_tax_isk: None,
            product_revenue_net_isk: None,
            job_fees_isk: None,
            net_profit_isk: None,
        };
        let plan = BuildPlan {
            jobs: vec![JobLine {
                product_type_id: 300,
                blueprint_type_id: 100,
                production_activity_id: 1,
                runs: 4,
                output_quantity: 4,
                materials: vec![(34, 20)],
            }],
            purchases: vec![(34, 20)],
            total_runs: 4,
        };
        let lines = sankey_summary_lines(&valuation, &plan, None, false, false, None);
        // P2-1: with no SCI configured the net line names the
        // real blocker, not the market.
        assert!(lines.iter().any(|l| l == SANKEY_NET_SCI_REQUIRED));
        // With SCI configured the same unknowns are market ones.
        let lines_sci = sankey_summary_lines(&valuation, &plan, None, true, false, None);
        assert!(lines_sci
            .iter()
            .any(|l| l == "Net profit: Market Quote Needed"));
        assert!(lines
            .iter()
            .any(|l| l.contains("priced subtotal") && l.contains("(1 items)")));
        assert!(lines.iter().any(|l| l == SANKEY_SCI_NOT_LOADED));
        assert!(lines
            .iter()
            .any(|l| l == "Sell revenue: Market Quote Needed"));
        assert!(lines.iter().any(|l| l == "Job runs: 4"));
        assert!(lines.iter().any(|l| l == SANKEY_SLOT_HOURS_UNAVAILABLE));
        assert!(lines.iter().any(|l| l == SANKEY_STOCK_NOT_LOADED));
        // No unknown is ever presented as a zero amount.
        assert!(lines
            .iter()
            .all(|l| !l.contains(": 0 ISK") && !l.contains(": 0.0")));

        // Fully quoted: every figure renders as a number.
        // Instant-sell literals mirror the valuation stack test:
        // revenue 386.5 (400 gross - 13.5 tax, no broker fee),
        // net 134.5 (386.5 - 240 - 12).
        let valuation = PlanValuation {
            buy_cost_isk: Some(240.0),
            priced_buy_subtotal_isk: 240.0,
            unquoted_type_ids: vec![],
            sales_tax_rate: 0.03375,
            sales_tax_isk: Some(13.5),
            product_revenue_net_isk: Some(386.5),
            job_fees_isk: Some(12.0),
            net_profit_isk: Some(134.5),
            ..valuation
        };
        let pantry: BTreeMap<i64, i64> = [(34, 20)].into_iter().collect();
        let coverage = plan_coverage(&plan.purchases, &pantry, &name_for);
        let lines = sankey_summary_lines(&valuation, &plan, Some(2.5), true, true, Some(&coverage));
        assert!(lines[0].starts_with("Net profit: "));
        assert!(lines[0].contains("134"));
        assert!(lines.iter().any(|l| l == "Slot hours: 2.50"));
        assert!(lines.iter().any(|l| l == "Pantry coverage: 100%"));
        assert!(lines.iter().any(|l| l.contains("3.375% sales tax")));
        assert!(lines
            .iter()
            .any(|l| l.contains("instant sell to buy orders")));
        assert_eq!(coverage.multibuy_block, "");
        // No line ever doubles the ISK suffix (P2-5).
        assert!(lines.iter().all(|l| !l.contains("ISK ISK")));

        // 2430 of 2431 in stock: floored 99%, never a rounded
        // 100% beside the non-empty Multibuy block (P2-5).
        let pantry: BTreeMap<i64, i64> = [(34, 2430)].into_iter().collect();
        let coverage = plan_coverage(&[(34, 2431)], &pantry, &name_for);
        assert_eq!(coverage.multibuy_block, "Tritanium x1");
        let lines = sankey_summary_lines(&valuation, &plan, Some(2.5), true, true, Some(&coverage));
        assert!(lines.iter().any(|l| l == "Pantry coverage: 99%"));
        assert_eq!(coverage_percent_display(2430.0 / 2431.0), 99);
        assert_eq!(coverage_percent_display(1.0), 100);
        assert_eq!(coverage_percent_display(0.5), 50);
    }

    #[test]
    fn memo_rebuilds_only_on_key_change() {
        let mut memo: Memo<(i64, String), i64> = Memo::default();
        let mut builds = 0usize;
        let key = (300i64, "6".to_string());
        let (value, rebuilt) = memo.ensure(key.clone(), || {
            builds += 1;
            42
        });
        assert_eq!((*value, rebuilt), (42, true));
        // Second identical frame: zero rebuilds.
        for _ in 0..30 {
            let (value, rebuilt) = memo.ensure(key.clone(), || {
                builds += 1;
                7
            });
            assert_eq!((*value, rebuilt), (42, false));
        }
        assert_eq!(builds, 1);
        assert_eq!(memo.builds(), 1);
        let (_value, rebuilt) = memo.ensure((300, "7".to_string()), || 9);
        assert!(rebuilt);
        assert_eq!(memo.builds(), 2);
    }

    #[test]
    fn canvas_buy_set_scopes_to_the_root_product() {
        let mut canvas = SankeyCanvasState::default();
        assert!(!canvas.scope_to_root(Some(300)) || canvas.buy_type_ids.is_empty());
        canvas.scope_to_root(Some(300));
        canvas.toggle_buy(200);
        assert!(canvas.is_bought(200));
        // Same root: choices survive.
        assert!(!canvas.scope_to_root(Some(300)));
        assert!(canvas.is_bought(200));
        // New root: previous product's choices clear.
        assert!(canvas.scope_to_root(Some(400)));
        assert!(!canvas.is_bought(200));
        assert!(canvas.buy_type_ids.is_empty());
    }

    #[test]
    fn fit_transform_centers_bounds_inside_target() {
        // Origin-centered 1000x500 graph into an offset target.
        let bounds = egui::Rect::from_min_max(egui::pos2(-500.0, -250.0), egui::pos2(500.0, 250.0));
        let target = egui::Rect::from_min_size(egui::pos2(100.0, 40.0), egui::vec2(516.0, 266.0));
        let scale = fit_scale(1000.0, 500.0, 516.0, 266.0, 16.0, 0.05, 2.0);
        let transform = fit_transform(bounds, target, scale);
        let mapped = transform * bounds;
        assert_eq!(mapped.center(), target.center());
        assert!(
            target.contains_rect(mapped),
            "fitted {mapped:?} must sit inside {target:?}"
        );
        // The output (right) edge is inside, not clipped (P1-1).
        assert!(mapped.max.x <= target.max.x);
        assert!(mapped.min.x >= target.min.x);
    }
}
