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

use egui_snarl::ui::{BackgroundPattern, PinInfo, SnarlStyle, SnarlViewer, SnarlWidget};
use egui_snarl::{InPin, InPinId, NodeId, OutPin, OutPinId, Snarl};
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use petgraph::Direction;

use crate::industry_dag::layout::{flow_width, GraphLayout, LayoutCache, LayoutSpacing};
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
pub const SANKEY_HEADING: &str = "Production Flow (Sankey)";
pub const SANKEY_EMPTY_GRAPH: &str = "No production flow to draw for this selection yet.";
pub const SANKEY_SLOT_HOURS_UNAVAILABLE: &str = "Slot hours: job time data unavailable";
pub const SANKEY_STOCK_NOT_LOADED: &str = "Pantry coverage: stock not loaded";
pub const SANKEY_SCI_NOT_LOADED: &str = "Job fees: System Cost Index not loaded";
pub const SANKEY_MULTIBUY_HEADING: &str = "Multibuy (missing after Pantry stock)";

/// One tessellated throughput ribbon in graph space.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonMesh {
    pub vertices: Vec<(f32, f32)>,
    pub indices: Vec<u32>,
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
}

impl RibbonStyle {
    pub fn from_tokens() -> Self {
        Self {
            min_width: TOKENS.sankey_ribbon_min_width,
            max_width: TOKENS.sankey_ribbon_max_width,
            scale: TOKENS.sankey_ribbon_scale,
            segments: TOKENS.sankey_ribbon_segments,
        }
    }
}

/// The ribbon centerline: samples of the cubic Bézier whose
/// control handles extend half the horizontal travel from each
/// anchor, so flow leaves and arrives horizontally.
fn ribbon_centerline(from: (f32, f32), to: (f32, f32), segments: usize) -> Vec<(f32, f32)> {
    use kurbo::ParamCurve;
    let dx = (to.0 - from.0) as f64;
    let bez = kurbo::CubicBez::new(
        kurbo::Point::new(from.0 as f64, from.1 as f64),
        kurbo::Point::new(from.0 as f64 + dx * 0.5, from.1 as f64),
        kurbo::Point::new(to.0 as f64 - dx * 0.5, to.1 as f64),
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
        let centerline = ribbon_centerline(from, to, style.segments);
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
    ribbons
        .iter()
        .map(|ribbon| {
            let color = color_for_role(ribbon_role(ribbon, bottleneck_targets));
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
    pub tier_label: &'static str,
    pub mode: NodeMode,
    pub toggleable: bool,
    pub coverage: Option<f64>,
    pub bottleneck: bool,
    /// Unit buy VWAP label or `Market Quote Needed`.
    pub quote_label: String,
}

/// Build the per-node display map. `pantry_available` is `None`
/// when no Pantry snapshot is loaded (rings unknown); `Some`
/// with a missing type means known-zero stock (bottleneck).
pub fn build_node_display(
    graph: &DagGraph,
    pantry_available: Option<&BTreeMap<i64, i64>>,
    books: &OrderBooks,
    buy_type_ids: &HashSet<i64>,
    root_type_id: Option<i64>,
    name_for: &dyn Fn(i64) -> String,
) -> HashMap<i64, NodeDisplay> {
    let mut display = HashMap::with_capacity(graph.node_count());
    for node in graph.node_indices() {
        let payload = &graph[node];
        let coverage = pantry_available.and_then(|available| {
            coverage_fraction(
                available.get(&payload.type_id).copied().unwrap_or(0),
                payload.quantity_required,
            )
        });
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
            Some(unit) => format!("{} ISK/unit", widgets::format_isk(unit)),
            None => MARKET_QUOTE_NEEDED_LABEL.to_string(),
        };
        display.insert(
            payload.type_id,
            NodeDisplay {
                type_id: payload.type_id,
                type_name: name_for(payload.type_id),
                quantity_required: payload.quantity_required,
                tier_label: payload.tier.label(),
                mode,
                toggleable: payload.kind == DagNodeKind::Produced
                    && Some(payload.type_id) != root_type_id,
                coverage,
                bottleneck: is_bottleneck(coverage),
                quote_label,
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
    let mut lines = Vec::new();
    match valuation.net_profit_isk {
        Some(net) => lines.push(format!(
            "Net profit: {} ISK",
            widgets::format_isk_signed(net)
        )),
        None => lines.push(format!("Net profit: {MARKET_QUOTE_NEEDED_LABEL}")),
    }
    match valuation.buy_cost_isk {
        Some(cost) => lines.push(format!("Buy cost: {} ISK", widgets::format_isk(cost))),
        None => lines.push(format!(
            "Buy cost (priced subtotal): {} ISK + {} ({} items)",
            widgets::format_isk(valuation.priced_buy_subtotal_isk),
            MARKET_QUOTE_NEEDED_LABEL,
            valuation.unquoted_type_ids.len()
        )),
    }
    match valuation.job_fees_isk {
        Some(fees) => lines.push(format!(
            "Job fees (SCI estimate): {} ISK",
            widgets::format_isk(fees)
        )),
        None if !sci_loaded => lines.push(SANKEY_SCI_NOT_LOADED.to_string()),
        None => lines.push(format!("Job fees: {MARKET_QUOTE_NEEDED_LABEL}")),
    }
    match valuation.product_revenue_net_isk {
        Some(revenue) => lines.push(format!(
            "Sell revenue (after broker fee and {:.3}% sales tax): {} ISK",
            valuation.sales_tax_rate * 100.0,
            widgets::format_isk(revenue)
        )),
        None => lines.push(format!("Sell revenue: {MARKET_QUOTE_NEEDED_LABEL}")),
    }
    lines.push(format!("Job runs: {}", plan.total_runs));
    match slot_hours {
        Some(hours) => lines.push(format!("Slot hours: {hours:.2}")),
        None => lines.push(SANKEY_SLOT_HOURS_UNAVAILABLE.to_string()),
    }
    match (stock_loaded, coverage) {
        (true, Some(coverage)) => {
            lines.push(format!("Pantry coverage: {:.0}%", coverage.ratio * 100.0))
        }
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
    ribbons: &'a [RibbonMesh],
    bottleneck_targets: HashSet<i64>,
    toggles: Vec<i64>,
    /// AccessKit bounds repair state (see `final_node_rect`):
    /// the graph container id captured from the live Ui stack
    /// this frame, and the running union of node card rects.
    graph_ui_id: Option<egui::Id>,
    node_union: Option<egui::Rect>,
}

impl SankeyViewer<'_> {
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

    fn node_frame(
        &mut self,
        default: egui::Frame,
        node: NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        snarl: &Snarl<SankeyNode>,
    ) -> egui::Frame {
        let mut frame = default;
        frame.fill = TOKENS.bg_card;
        frame.stroke = egui::Stroke::new(1.0, TOKENS.stroke_hairline);
        if let Some(shown) = snarl
            .get_node(node)
            .and_then(|n| self.display.get(&n.type_id))
        {
            if shown.bottleneck {
                // Red bottleneck glow: deficit nodes get the
                // negative frame so the constraint is visible
                // before any number is read.
                frame.fill = TOKENS.negative_bg;
                frame.stroke = egui::Stroke::new(TOKENS.sankey_bottleneck_stroke, TOKENS.negative);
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
        ui.label(
            egui::RichText::new("in")
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_disabled),
        );
        PinInfo::circle()
            .with_fill(TOKENS.cyan_telemetry)
            .with_wire_color(egui::Color32::TRANSPARENT)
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
        ui.label(
            egui::RichText::new("out")
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_disabled),
        );
        PinInfo::circle()
            .with_fill(TOKENS.cyan_telemetry)
            .with_wire_color(egui::Color32::TRANSPARENT)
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
        // Snarl sizes node cards from first-frame content;
        // without an explicit floor the body wraps to a
        // few pixels wide. The layout token width is the
        // card's designed width.
        ui.set_min_width(TOKENS.sankey_node_width * 0.85);
        ui.set_max_width(TOKENS.sankey_node_width);
        ui.horizontal(|ui| {
            self.paint_coverage_ring(ui, &shown);
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} x {}",
                        shown.type_name,
                        widgets::format_count(shown.quantity_required)
                    ))
                    .font(TOKENS.typography.body_font())
                    .color(TOKENS.text_primary),
                );
                ui.label(
                    egui::RichText::new(format!(
                        "{} | Mode: {}",
                        shown.tier_label,
                        shown.mode.label()
                    ))
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
                );
                let quote_color = if shown.quote_label == MARKET_QUOTE_NEEDED_LABEL {
                    TOKENS.warning
                } else {
                    TOKENS.text_muted
                };
                ui.label(
                    egui::RichText::new(&shown.quote_label)
                        .font(TOKENS.typography.mono_font())
                        .color(quote_color),
                );
                if let Some(fraction) = shown.coverage {
                    ui.label(
                        egui::RichText::new(format!("Pantry: {:.0}%", fraction * 100.0))
                            .font(TOKENS.typography.mono_font())
                            .color(TOKENS.text_muted),
                    );
                }
            });
        });
        if shown.toggleable {
            let action = match shown.mode {
                NodeMode::Buy => format!("Build {}", shown.type_name),
                _ => format!("Buy {}", shown.type_name),
            };
            if ui.button(action).clicked() {
                self.toggles.push(type_id);
            }
        }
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
        let meshes = build_ribbon_meshes(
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
        );
        for mesh in meshes {
            painter.add(egui::Shape::mesh(mesh));
        }
    }
}

/// Render the canvas into `ui`. `id_salt` must differ per host
/// view so two canvases in one tile tree keep separate snarl
/// widget state. Returns the node toggle events from this frame
/// (already applied to `canvas.buy_type_ids`) so the host can
/// recompute its plan summary in the same frame.
pub fn show(
    ui: &mut egui::Ui,
    canvas: &mut SankeyCanvasState,
    graph: &DagGraph,
    display: &HashMap<i64, NodeDisplay>,
    name_for: &dyn Fn(i64) -> String,
    id_salt: &'static str,
) -> Vec<i64> {
    if graph.node_count() == 0 {
        ui.label(SANKEY_EMPTY_GRAPH);
        return Vec::new();
    }
    let spacing = LayoutSpacing {
        node_width: TOKENS.sankey_node_width,
        node_height: TOKENS.sankey_node_height,
        rank_gap: TOKENS.sankey_rank_gap,
        layer_gap: TOKENS.sankey_layer_gap,
    };
    let layout = canvas.layout_cache.ensure(graph, spacing).clone();
    let revision = canvas.layout_cache.revision();
    canvas
        .ribbon_cache
        .ensure(revision, graph, &layout, RibbonStyle::from_tokens());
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
    let mut viewer = SankeyViewer {
        display,
        ribbons: &canvas.ribbon_cache.meshes,
        bottleneck_targets,
        toggles: Vec::new(),
        graph_ui_id: None,
        node_union: None,
    };
    let mut style = SnarlStyle::new();
    style.collapsible = Some(false);
    let width = ui.available_width();
    let height = TOKENS.sankey_min_height;
    if let Some(snarl) = canvas.snarl.as_mut() {
        SnarlWidget::new()
            .id_salt(id_salt)
            .style(style)
            .min_size(egui::vec2(width, height))
            .max_size(egui::vec2(width, height))
            .show(snarl, &mut viewer, ui);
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
        let display = build_node_display(
            &graph,
            Some(&pantry),
            &books,
            &HashSet::new(),
            Some(300),
            &name_for,
        );
        let raw = &display[&34];
        assert_eq!(raw.mode, NodeMode::Input);
        assert_eq!(raw.coverage, Some(0.5)); // 22 of 44 demanded
        assert!(raw.bottleneck);
        assert!(!raw.toggleable);
        assert!(raw.quote_label.contains("ISK/unit"));
        let intermediate = &display[&200];
        assert_eq!(intermediate.mode, NodeMode::Build);
        assert!(intermediate.toggleable);
        // No loaded book for 200: badge, never 0 ISK.
        assert_eq!(intermediate.quote_label, MARKET_QUOTE_NEEDED_LABEL);
        assert_eq!(intermediate.coverage, Some(0.0));
        let root = &display[&300];
        assert_eq!(root.mode, NodeMode::Output);
        assert!(!root.toggleable);
        // Buying the intermediate flips only its mode.
        let display = build_node_display(
            &graph,
            Some(&pantry),
            &books,
            &[200].into_iter().collect(),
            Some(300),
            &name_for,
        );
        assert_eq!(display[&200].mode, NodeMode::Buy);
        // Without a loaded snapshot every ring is unknown.
        let display =
            build_node_display(&graph, None, &books, &HashSet::new(), Some(300), &name_for);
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
            broker_fee_isk: None,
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
        assert!(lines.iter().any(|l| l == "Net profit: Market Quote Needed"));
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
        let valuation = PlanValuation {
            buy_cost_isk: Some(240.0),
            priced_buy_subtotal_isk: 240.0,
            unquoted_type_ids: vec![],
            broker_fee_isk: Some(4.0),
            sales_tax_rate: 0.03375,
            sales_tax_isk: Some(13.5),
            product_revenue_net_isk: Some(382.5),
            job_fees_isk: Some(12.0),
            net_profit_isk: Some(130.5),
            ..valuation
        };
        let pantry: BTreeMap<i64, i64> = [(34, 20)].into_iter().collect();
        let coverage = plan_coverage(&plan.purchases, &pantry, &name_for);
        let lines = sankey_summary_lines(&valuation, &plan, Some(2.5), true, true, Some(&coverage));
        assert!(lines[0].starts_with("Net profit: "));
        assert!(lines[0].contains("130"));
        assert!(lines.iter().any(|l| l == "Slot hours: 2.50"));
        assert!(lines.iter().any(|l| l == "Pantry coverage: 100%"));
        assert!(lines.iter().any(|l| l.contains("3.375% sales tax")));
        assert_eq!(coverage.multibuy_block, "");
    }
}
