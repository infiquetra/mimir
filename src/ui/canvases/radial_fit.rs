//! Concentric radial ship fitting wheel (#640).
//!
//! Rings (High, Medium, Low, Rig, and Subsystem only on
//! tech-3 hulls whose layout comes from subsystems) are
//! built from the selected fitting's real slot layout
//! ([`slot_layout`]): ring capacity is the hull's base slot
//! count, occupied slots come from distinct fitting flags,
//! and a fitted module is never hidden when occupancy
//! exceeds a suppressed or unknown capacity. Ring radii
//! are derived from pixel spacing (slot size + gap between
//! adjacent ring centers, hub at least the token hub
//! radius), so the 32px slot hit rects cannot overlap at
//! the wheel's required size. Ring bands are `kurbo` arcs
//! tessellated through `lyon` into one `epaint::Mesh` per
//! ring; interactive 32px slot buttons sit at polar
//! coordinates with full AccessKit labels ("High Slot 1:
//! <resolved name> (<state>)"), and empty slots carry
//! labeled non-interactive AccessKit nodes. Clicking an
//! occupied slot cycles its module state; the state itself
//! lives in `AppState` beside the other fitting-editor
//! fields and is applied by the caller — this canvas holds
//! no parallel state. Module states bite (#640 repair):
//! offline modules are withheld from the gauge/resist
//! calculators below, matching `dogma_pipeline` (offline
//! modifiers never apply); overheated stays a disclosed
//! marker because the wheel's baked calculators carry no
//! overload operands. CPU / powergrid / calibration gauges
//! and the 4-channel resist bars read the existing fitting
//! calculators, never recomputed math. The ship name is a
//! header above the wheel, never under a ring band.
//!
//! A hull with no usable slot data (Capsule) renders muted
//! empty ring ticks with no slots and no division by zero.

use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};

use egui::{Color32, Pos2, Rect, Sense, Stroke, Vec2};

use crate::dogma::CapState;
use crate::esi::models::CharacterFitting;
use crate::fitting::calibration::{rig_calibration, CalibrationOutcome};
use crate::fitting::dogma_pipeline::ModuleState;
use crate::fitting::live::FitNumbers;
use crate::fitting::resources::{
    fitting_resources_with_skills, FittingResources, ResourceSkillLevels,
};
use crate::fitting::ship_cap_stability::{
    fitting_cap_stability_with_module_bonuses, CapStabilityOutcome,
};
use crate::fitting::ship_resistances::{
    ship_resistances_with_module_bonuses, BonusedShipResistancesOutcome, ResistLayer,
};
use crate::fitting::slot_layout::{slot_layout, SlotLayout, SlotLayoutOutcome};
use crate::fitting::variants::{Comparison, Metric};
use crate::names::fitting_types::FittingTypes;
use crate::names::resolver::NameResolver;
use crate::ui::tokens::TOKENS;

/// Wheel rings, outermost first. Radii are derived by
/// ring position in [`ring_radii`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelRing {
    High,
    Medium,
    Low,
    Rig,
    Subsystem,
}

impl WheelRing {
    pub const ALL: [WheelRing; 5] = [
        WheelRing::High,
        WheelRing::Medium,
        WheelRing::Low,
        WheelRing::Rig,
        WheelRing::Subsystem,
    ];

    /// ESI flag prefix for this ring.
    pub fn flag_prefix(self) -> &'static str {
        match self {
            WheelRing::High => "HiSlot",
            WheelRing::Medium => "MedSlot",
            WheelRing::Low => "LoSlot",
            WheelRing::Rig => "RigSlot",
            WheelRing::Subsystem => "SubSystemSlot",
        }
    }

    /// AccessKit label word ("High Slot 1").
    pub fn slot_word(self) -> &'static str {
        match self {
            WheelRing::High => "High Slot",
            WheelRing::Medium => "Medium Slot",
            WheelRing::Low => "Low Slot",
            WheelRing::Rig => "Rig Slot",
            WheelRing::Subsystem => "Subsystem Slot",
        }
    }

    fn short(self) -> &'static str {
        match self {
            WheelRing::High => "H",
            WheelRing::Medium => "M",
            WheelRing::Low => "L",
            WheelRing::Rig => "R",
            WheelRing::Subsystem => "S",
        }
    }

    fn band_color(self) -> Color32 {
        match self {
            WheelRing::High => TOKENS.brass_sight,
            WheelRing::Medium => TOKENS.cyan_telemetry,
            WheelRing::Low => TOKENS.positive,
            WheelRing::Rig => TOKENS.warning,
            WheelRing::Subsystem => TOKENS.sec_wh,
        }
    }
}

/// Human label for one module state (AccessKit suffix).
pub fn module_state_label(state: ModuleState) -> &'static str {
    match state {
        ModuleState::Offline => "Offline",
        ModuleState::Online => "Online",
        ModuleState::Active => "Active",
        ModuleState::Overheated => "Overheated",
    }
}

/// The click cycle: Online -> Active -> Overheated ->
/// Offline -> Online (up the EVE state ladder, then off).
pub fn next_module_state(state: ModuleState) -> ModuleState {
    match state {
        ModuleState::Online => ModuleState::Active,
        ModuleState::Active => ModuleState::Overheated,
        ModuleState::Overheated => ModuleState::Offline,
        ModuleState::Offline => ModuleState::Online,
    }
}

fn state_accent(state: ModuleState) -> Color32 {
    match state {
        ModuleState::Offline => TOKENS.text_disabled,
        ModuleState::Online => TOKENS.cyan_telemetry,
        ModuleState::Active => TOKENS.positive,
        ModuleState::Overheated => TOKENS.warning,
    }
}

fn state_fill(state: ModuleState) -> Color32 {
    match state {
        ModuleState::Offline => TOKENS.bg_input,
        ModuleState::Online => TOKENS.bg_card_elevated,
        ModuleState::Active => TOKENS.accent_fill,
        ModuleState::Overheated => TOKENS.warning_bg,
    }
}

/// One ring position on the wheel.
#[derive(Debug, Clone, PartialEq)]
pub struct WheelSlot {
    /// Fitting flag for occupied slots (click target key).
    pub flag: Option<String>,
    /// Full accessible label, e.g.
    /// "High Slot 1: Heavy Missile Launcher II (Online)".
    pub label: String,
    /// Compact visual label inside the 32px slot ("H1").
    pub short: String,
    pub state: Option<ModuleState>,
}

/// One ring of the wheel.
#[derive(Debug, Clone, PartialEq)]
pub struct WheelRingModel {
    pub ring: WheelRing,
    pub slots: Vec<WheelSlot>,
}

/// One resource gauge (CPU, powergrid, calibration).
#[derive(Debug, Clone, PartialEq)]
pub struct GaugeModel {
    pub label: &'static str,
    /// Used / output; may exceed 1.0 when over budget.
    pub fraction: f32,
    pub over: bool,
    pub text: String,
}

/// One tank layer's 4-channel resist percentages.
#[derive(Debug, Clone, PartialEq)]
pub struct ResistModel {
    pub layer: &'static str,
    /// EM, Thermal, Kinetic, Explosive percentages.
    pub channels: [Option<f64>; 4],
}

/// Everything the wheel draws, precomputed by
/// [`build_wheel_model`] from the fitting domain.
#[derive(Debug, Clone, PartialEq)]
pub struct WheelModel {
    pub ship_name: String,
    pub rings: Vec<WheelRingModel>,
    pub gauges: Vec<GaugeModel>,
    pub resists: Vec<ResistModel>,
    pub capacitor: CapStabilityOutcome,
    pub capacitor_disclosure: String,
    /// Variant mode presents capacity and speed from the comparison,
    /// never the separate continuous-cycle estimate.
    pub variant_readouts: Option<[String; 2]>,
    /// Tech-3 hull: base layout comes from subsystems.
    pub subsystem_layout: bool,
    /// No usable slot layout at all (Capsule / unknown hull).
    pub layout_unavailable: bool,
}

fn flag_index(flag: &str, prefix: &str) -> Option<usize> {
    flag.strip_prefix(prefix)?.parse::<usize>().ok()
}

fn capacity_for(layout: Option<&SlotLayout>, ring: WheelRing) -> Option<usize> {
    let budget = match ring {
        WheelRing::High => layout?.high,
        WheelRing::Medium => layout?.medium,
        WheelRing::Low => layout?.low,
        WheelRing::Rig => layout?.rig,
        WheelRing::Subsystem => layout?.subsystem,
    };
    budget.map(|b| b.capacity)
}

/// The fitting the wheel's calculators see: items whose
/// wheel state is Offline are withheld, so they contribute
/// no resistance/output bonuses and no CPU/powergrid need
/// — the `dogma_pipeline` rule that offline modifiers
/// never apply, applied at the one surface the wheel owns.
/// Online/Active/Overheated (and unstated, i.e. Online)
/// items pass through unchanged; the saved fitting itself
/// is never mutated.
fn fitting_without_offline(
    fitting: &CharacterFitting,
    states: &HashMap<(i64, String), ModuleState>,
) -> CharacterFitting {
    let mut effective = fitting.clone();
    effective.items.retain(|item| {
        states
            .get(&(fitting.fitting_id, item.flag.clone()))
            .copied()
            .unwrap_or(ModuleState::Online)
            != ModuleState::Offline
    });
    effective
}

/// Build the wheel model for one fitting. Calculator calls
/// mirror the text panels beside the wheel, so both agree
/// whenever every module is online; offline wheel states
/// withhold their modules here (see
/// [`fitting_without_offline`]).
pub fn build_wheel_model(
    fitting: &CharacterFitting,
    catalogue: Option<&FittingTypes>,
    resolver: &NameResolver,
    states: &HashMap<(i64, String), ModuleState>,
    levels: Option<ResourceSkillLevels>,
) -> WheelModel {
    wheel_model(fitting, catalogue, resolver, states, levels, None)
}

pub fn variant_wheel(
    fitting: &CharacterFitting,
    types: &FittingTypes,
    resolver: &NameResolver,
    states: &HashMap<(i64, String), ModuleState>,
    comparison: &Comparison,
) -> WheelModel {
    wheel_model(
        fitting,
        Some(types),
        resolver,
        states,
        None,
        Some(comparison),
    )
}

fn wheel_model(
    fitting: &CharacterFitting,
    catalogue: Option<&FittingTypes>,
    resolver: &NameResolver,
    states: &HashMap<(i64, String), ModuleState>,
    levels: Option<ResourceSkillLevels>,
    variant: Option<&Comparison>,
) -> WheelModel {
    let layout_outcome = catalogue.map(|cat| slot_layout(fitting, cat));
    let (layout, subsystem_layout, layout_unavailable) = match &layout_outcome {
        Some(SlotLayoutOutcome::Available(layout)) => {
            (Some(*layout), layout.subsystem_layout, false)
        }
        _ => (None, false, true),
    };

    let mut rings = Vec::with_capacity(WheelRing::ALL.len());
    for ring in WheelRing::ALL {
        // The subsystem ring exists only on tech-3 hulls
        // (layout from subsystems). Every other hull — and
        // the Capsule — gets four rings and the hub room
        // that buys, never a dashed phantom fifth ring.
        if ring == WheelRing::Subsystem && !subsystem_layout {
            continue;
        }
        let prefix = ring.flag_prefix();
        // Occupied flags in fitting order, first row wins
        // (the slot_layout occupancy precedent).
        let mut occupied: Vec<(String, i64)> = Vec::new();
        for item in &fitting.items {
            if item.type_id <= 0 || item.quantity <= 0 || !item.flag.starts_with(prefix) {
                continue;
            }
            if occupied.iter().any(|(flag, _)| flag == &item.flag) {
                continue;
            }
            occupied.push((item.flag.clone(), item.type_id));
        }
        let capacity = capacity_for(layout.as_ref(), ring);
        let slot_count = capacity.unwrap_or(0).max(occupied.len());
        let mut by_index: HashMap<usize, (String, i64)> = HashMap::new();
        let mut unindexed: Vec<(String, i64)> = Vec::new();
        for entry in occupied {
            match flag_index(&entry.0, prefix) {
                Some(index) if index < slot_count && !by_index.contains_key(&index) => {
                    by_index.insert(index, entry);
                }
                _ => unindexed.push(entry),
            }
        }
        let mut next_free = 0usize;
        for entry in unindexed {
            while by_index.contains_key(&next_free) {
                next_free += 1;
            }
            by_index.insert(next_free, entry);
            next_free += 1;
        }
        let slot_count = slot_count.max(by_index.keys().max().map_or(0, |m| m + 1));
        let mut slots = Vec::with_capacity(slot_count);
        for index in 0..slot_count {
            let short = format!("{}{}", ring.short(), index + 1);
            match by_index.get(&index) {
                Some((flag, type_id)) => {
                    let name = resolver.name(*type_id);
                    let state = states
                        .get(&(fitting.fitting_id, flag.clone()))
                        .copied()
                        .unwrap_or(ModuleState::Online);
                    slots.push(WheelSlot {
                        flag: Some(flag.clone()),
                        label: format!(
                            "{} {}: {} ({})",
                            ring.slot_word(),
                            index + 1,
                            name,
                            module_state_label(state)
                        ),
                        short,
                        state: Some(state),
                    });
                }
                None => slots.push(WheelSlot {
                    flag: None,
                    label: format!("{} {}: Empty", ring.slot_word(), index + 1),
                    short,
                    state: None,
                }),
            }
        }
        rings.push(WheelRingModel { ring, slots });
    }

    if let Some(diff) = variant {
        use Metric::*;
        let mut gauges = Vec::new();
        for (label, used, output, unit) in [
            ("CPU", CpuUsed, CpuOutput, "tf"),
            ("Powergrid", PowerUsed, PowerOutput, "MW"),
        ] {
            if let Some((load, max)) = diff[used]
                .value
                .zip(diff[output].value)
                .filter(|(_, max)| *max > 0.0)
            {
                gauges.push(GaugeModel {
                    label,
                    fraction: (load / max) as f32,
                    over: load > max,
                    text: format!("{label} {load:.1}/{max:.1} {unit}"),
                });
            }
        }
        let readouts = [Velocity, Capacitor].map(|key| {
            let (label, unit) = key.label();
            diff[key].value.map_or_else(
                || format!("{label} —"),
                |x| format!("{label} {x:.1} {unit}"),
            )
        });
        return WheelModel {
            ship_name: resolver.name(fitting.ship_type_id),
            rings,
            gauges,
            resists: vec![ResistModel {
                layer: "Shield",
                channels: [Em, Thermal, Kinetic, Explosive].map(|k| diff[k].value),
            }],
            capacitor: CapStabilityOutcome::Unavailable,
            capacitor_disclosure: String::new(),
            variant_readouts: Some(readouts),
            subsystem_layout,
            layout_unavailable,
        };
    }
    // Offline modules contribute nothing to the numbers
    // below (bonuses or needs); overheated modules are
    // counted at their online values because these baked
    // calculators carry no overload operands — disclosed
    // in the wheel provenance popover, never invented.
    let effective = fitting_without_offline(fitting, states);
    let mut gauges = Vec::new();
    if let Some(cat) = catalogue {
        if let FittingResources::Available { cpu, power } =
            fitting_resources_with_skills(&effective, cat, levels)
        {
            for (label, budget, unit) in [("CPU", cpu, "tf"), ("Powergrid", power, "MW")] {
                if budget.output > 0.0 {
                    gauges.push(GaugeModel {
                        label,
                        fraction: (budget.used / budget.output) as f32,
                        over: budget.used > budget.output,
                        text: format!("{label} {:.1}/{:.1} {unit}", budget.used, budget.output),
                    });
                }
            }
        }
        if let CalibrationOutcome::Available(budget) = rig_calibration(&effective, cat) {
            if budget.capacity > 0.0 {
                gauges.push(GaugeModel {
                    label: "Calibration",
                    fraction: (budget.used / budget.capacity) as f32,
                    over: budget.used > budget.capacity,
                    text: format!("Calibration {:.0}/{:.0}", budget.used, budget.capacity),
                });
            }
        }
    }

    let mut resists = Vec::new();
    if let Some(cat) = catalogue {
        if let BonusedShipResistancesOutcome::Available(bonused) =
            ship_resistances_with_module_bonuses(&effective, cat)
        {
            let layer = |l: &ResistLayer| [l.em, l.thermal, l.kinetic, l.explosive];
            resists = vec![
                ResistModel {
                    layer: "Shield",
                    channels: layer(&bonused.resistances.shield),
                },
                ResistModel {
                    layer: "Armor",
                    channels: layer(&bonused.resistances.armor),
                },
                ResistModel {
                    layer: "Hull",
                    channels: layer(&bonused.resistances.hull),
                },
            ];
        }
    }

    let cap = catalogue.map(|cat| fitting_cap_stability_with_module_bonuses(&effective, cat));
    let capacitor = cap.map_or(CapStabilityOutcome::Unavailable, |value| value.outcome);
    let capacitor_disclosure = cap.map_or_else(
        || "Capacitor data unavailable.".to_owned(),
        |value| format!("Continuous cycling estimate with fitted module bonuses; offline modules excluded. Ship bonuses, skills, implants, boosters and external effects are not modelled. {} modules have unknown capacitor use; {} modules have unknown bonuses; {} capacity and {} recharge bonuses could not be applied.", value.excluded_modules, value.bonus_excluded_modules, value.capacitor_capacity_unapplied_modules, value.capacitor_recharge_unapplied_modules),
    );
    tracing::debug!("[FITTING] built radial instrument model with offline modules excluded");
    WheelModel {
        ship_name: resolver.name(fitting.ship_type_id).to_string(),
        rings,
        gauges,
        resists,
        capacitor,
        capacitor_disclosure,
        variant_readouts: None,
        subsystem_layout,
        layout_unavailable,
    }
}

impl WheelModel {
    /// Show the ship engine's gauges, resistances and capacitor in place of
    /// the skill-free ones.
    pub fn apply_numbers(&mut self, numbers: &FitNumbers) {
        let ship = &numbers.stats.ship;
        self.gauges = [
            ("CPU", ship.cpu_used, ship.cpu_output, "tf"),
            ("Powergrid", ship.power_used, ship.power_output, "MW"),
            (
                "Calibration",
                ship.calibration_used,
                ship.calibration_output,
                "",
            ),
        ]
        .into_iter()
        .filter(|(_, _, output, _)| *output > 0.0)
        .map(|(label, used, output, unit)| GaugeModel {
            label,
            fraction: (used / output) as f32,
            over: used > output + 1e-6,
            text: if unit.is_empty() {
                format!("{label} {used:.0}/{output:.0}")
            } else {
                format!("{label} {used:.1}/{output:.1} {unit}")
            },
        })
        .collect();
        self.resists = ["Shield", "Armor", "Hull"]
            .into_iter()
            .zip(ship.resonance)
            .map(|(layer, resonance)| ResistModel {
                layer,
                channels: resonance.map(|r| Some((1.0 - r) * 100.0)),
            })
            .collect();
        self.capacitor = match ship.capacitor_state {
            CapState::Stable(percent) => CapStabilityOutcome::Stable { percent },
            CapState::Lasts(seconds) => CapStabilityOutcome::Depletes { seconds },
        };
        self.capacitor_disclosure = "Every running module cycles continuously, with skills, implants and capacitor boosters counted. Effects from other ships are not.".to_owned();
    }
}

/// Sample a `kurbo` arc into polyline points (egui coords,
/// y down). Used for ring bands and gauge arcs alike.
fn arc_points(center: Pos2, radius: f32, start_rad: f32, sweep_rad: f32) -> Vec<Pos2> {
    use kurbo::ParamCurve as _;
    use kurbo::Shape as _;
    let arc = kurbo::Arc::new(
        kurbo::Point::new(f64::from(center.x), f64::from(center.y)),
        kurbo::Vec2::new(f64::from(radius), f64::from(radius)),
        f64::from(start_rad),
        f64::from(sweep_rad),
        0.0,
    );
    let mut points = Vec::new();
    for segment in arc.to_path(0.25).segments() {
        let steps = 12;
        for step in 0..=steps {
            let t = f64::from(step as u32) / f64::from(steps as u32);
            let point = match segment {
                kurbo::PathSeg::Line(line) => line.eval(t),
                kurbo::PathSeg::Quad(quad) => quad.eval(t),
                kurbo::PathSeg::Cubic(cubic) => cubic.eval(t),
            };
            let pos = Pos2::new(point.x as f32, point.y as f32);
            if points.last().copied() != Some(pos) {
                points.push(pos);
            }
        }
    }
    points
}

/// Tessellate one annulus band (`kurbo` geometry -> `lyon`
/// fill -> `epaint::Mesh`). Falls back to a stroked circle
/// if tessellation ever refuses the path.
fn paint_ring_band(painter: &egui::Painter, center: Pos2, radius: f32, band: f32, color: Color32) {
    let outer = arc_points(center, radius + band, 0.0, TAU);
    let inner = arc_points(center, (radius - band).max(1.0), 0.0, TAU);
    let mesh = tessellate_annulus(&outer, &inner, color);
    match mesh {
        Some(mesh) => {
            painter.add(egui::Shape::mesh(mesh));
        }
        None => {
            painter.circle_stroke(
                center,
                radius,
                Stroke::new(TOKENS.radial_ring_stroke, color),
            );
        }
    }
}

fn tessellate_annulus(outer: &[Pos2], inner: &[Pos2], color: Color32) -> Option<egui::Mesh> {
    use lyon::tessellation::{
        BuffersBuilder, FillOptions, FillRule, FillTessellator, FillVertex, VertexBuffers,
    };
    if outer.len() < 3 || inner.len() < 3 {
        return None;
    }
    let mut builder = lyon::path::Path::builder();
    builder.begin(lyon::math::point(outer[0].x, outer[0].y));
    for point in &outer[1..] {
        builder.line_to(lyon::math::point(point.x, point.y));
    }
    builder.close();
    builder.begin(lyon::math::point(inner[0].x, inner[0].y));
    for point in inner[1..].iter().rev() {
        builder.line_to(lyon::math::point(point.x, point.y));
    }
    builder.close();
    let path = builder.build();
    let mut buffers: VertexBuffers<lyon::math::Point, u32> = VertexBuffers::new();
    let mut tessellator = FillTessellator::new();
    tessellator
        .tessellate_path(
            &path,
            &FillOptions::tolerance(0.25).with_fill_rule(FillRule::EvenOdd),
            &mut BuffersBuilder::new(&mut buffers, |vertex: FillVertex| vertex.position()),
        )
        .ok()?;
    Some(egui::Mesh {
        vertices: buffers
            .vertices
            .iter()
            .map(|point| egui::epaint::Vertex {
                pos: Pos2::new(point.x, point.y),
                uv: egui::epaint::WHITE_UV,
                color,
            })
            .collect(),
        indices: buffers.indices,
        ..Default::default()
    })
}

fn polar_pos(center: Pos2, radius: f32, angle_rad: f32) -> Pos2 {
    Pos2::new(
        center.x + radius * angle_rad.cos(),
        center.y + radius * angle_rad.sin(),
    )
}

/// Center-to-center spacing between adjacent rings: one
/// full slot plus the token gap, so slot rects on
/// neighboring rings can never stack (repair geometry;
/// the shipped fraction table put rings ~25px apart under
/// 32px slots and every busy hull overlapped).
pub fn ring_spacing() -> f32 {
    TOKENS.radial_slot_size + TOKENS.radial_ring_gap
}

/// The square wheel size at which every ring keeps full
/// [`ring_spacing`] and the hub inside the innermost ring
/// keeps the token hub radius: outer radius = hub +
/// slot/2 + (rings - 1) * spacing, size = 2 * outer +
/// slot. Pure, so unit tests lay hulls out exactly as
/// production does.
pub fn required_wheel_size(ring_count: usize) -> f32 {
    let rings = ring_count.max(1) as f32;
    let outer =
        TOKENS.radial_hub_radius + TOKENS.radial_slot_size / 2.0 + (rings - 1.0) * ring_spacing();
    2.0 * outer + TOKENS.radial_slot_size
}

/// Ring radii for a wheel whose outermost ring center sits
/// at `outer_radius`, outermost first, each stepped inward
/// by [`ring_spacing`].
pub fn ring_radii(outer_radius: f32, ring_count: usize) -> Vec<f32> {
    (0..ring_count)
        .map(|index| outer_radius - index as f32 * ring_spacing())
        .collect()
}

/// Bearing of slot `index` of `count` on ring position
/// `ring_position` (0 = outermost): top-start, staggered
/// per ring so adjacent rings never share a bearing.
fn slot_angle(ring_position: usize, index: usize, count: usize) -> f32 {
    let ring_offset = (ring_position as f32) * TOKENS.radial_ring_stagger_deg.to_radians();
    -FRAC_PI_2 + ring_offset + TAU * (index as f32) / (count.max(1) as f32)
}

/// Every slot hit rect for rings with `slot_counts` slots
/// (outermost first) around `center`. Pure layout shared
/// by the painter and the pairwise no-overlap test.
pub fn wheel_slot_rects(center: Pos2, slot_counts: &[usize], radii: &[f32]) -> Vec<Rect> {
    let mut rects = Vec::new();
    for (position, (count, radius)) in slot_counts.iter().zip(radii.iter()).enumerate() {
        for index in 0..*count {
            let slot_center = polar_pos(center, *radius, slot_angle(position, index, *count));
            rects.push(Rect::from_center_size(
                slot_center,
                Vec2::splat(TOKENS.radial_slot_size),
            ));
        }
    }
    rects
}

/// One gauge's arc + legend color (CPU cyan, powergrid
/// brass, calibration emerald; over-budget is danger on
/// both the arc and its legend line).
fn gauge_color(index: usize, over: bool) -> Color32 {
    if over {
        TOKENS.danger
    } else {
        match index {
            0 => TOKENS.cyan_telemetry,
            1 => TOKENS.brass_sight,
            _ => TOKENS.positive,
        }
    }
}

/// Draw the wheel plus its gauge/resist legend. Returns the
/// flag of the occupied slot clicked this frame, if any;
/// the caller cycles that module's state in `AppState`.
/// `salt` must be stable per mounted canvas: it salts slot
/// widget ids (never on-screen positions, which change on
/// scroll and drop keyboard focus). The ship name renders
/// as a header above the wheel so no ring band can ever
/// cover it. The wheel takes its required size for the
/// ring count, shrinking only when the pane is narrower.
pub fn show_radial_wheel(ui: &mut egui::Ui, model: &WheelModel, salt: &str) -> Option<String> {
    ui.colored_label(TOKENS.text_primary, model.ship_name.as_str());
    let required = required_wheel_size(model.rings.len());
    let available = ui.available_width();
    let size = if available > 0.0 {
        required.min(available)
    } else {
        required
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let clicked = paint_wheel(ui, model, salt, rect);

    show_wheel_legend(ui, model);
    clicked
}

fn paint_wheel(ui: &mut egui::Ui, model: &WheelModel, salt: &str, rect: Rect) -> Option<String> {
    let mut clicked = None;
    let size = rect.width();
    let scale = size / required_wheel_size(model.rings.len());
    let slot_size = TOKENS.radial_slot_size * scale;
    let center = rect.center();
    let wheel_radius = ((size - slot_size) / 2.0).max(1.0);
    let radii: Vec<f32> = (0..model.rings.len())
        .map(|index| wheel_radius - index as f32 * ring_spacing() * scale)
        .collect();
    let hub_radius = radii
        .last()
        .map_or(TOKENS.radial_hub_radius, |inner| inner - slot_size / 2.0)
        .max(1.0);
    let painter = ui.painter().clone();

    // Gauges first (under rings): three concentric 270° arcs
    // with the gap at the bottom.
    let gauge_start = FRAC_PI_2 + (TAU - TOKENS.radial_gauge_sweep_deg.to_radians()) / 2.0;
    for (index, gauge) in model.gauges.iter().take(3).enumerate() {
        let radius = hub_radius * TOKENS.radial_gauge_radius_fracs[index];
        let sweep = TOKENS.radial_gauge_sweep_deg.to_radians();
        let background = arc_points(center, radius, gauge_start, sweep);
        painter.add(egui::Shape::line(
            background,
            Stroke::new(TOKENS.radial_gauge_stroke * scale, TOKENS.stroke_hairline),
        ));
        let color = gauge_color(index, gauge.over);
        let value_sweep = sweep * gauge.fraction.clamp(0.0, 1.0);
        if value_sweep > 0.0 {
            let foreground = arc_points(center, radius, gauge_start, value_sweep);
            painter.add(egui::Shape::line(
                foreground,
                Stroke::new(TOKENS.radial_gauge_stroke * scale, color),
            ));
        }
    }
    painter.circle_filled(
        center,
        hub_radius * TOKENS.radial_center_frac,
        TOKENS.bg_card_elevated,
    );
    // A stylized hull silhouette gives the instrument a visual center.
    let glyph = hub_radius * TOKENS.radial_center_frac * 0.7;
    painter.add(egui::Shape::convex_polygon(
        vec![
            center + Vec2::new(0.0, -glyph),
            center + Vec2::new(glyph * 0.5, glyph * 0.55),
            center + Vec2::new(0.0, glyph * 0.3),
            center + Vec2::new(-glyph * 0.5, glyph * 0.55),
        ],
        TOKENS.brass_sight,
        Stroke::new(1.0, TOKENS.text_primary),
    ));
    let painter = &painter;
    // No ship-name text inside the hub: the header above
    // the wheel carries it, so bands and slots can never
    // cover it at any ring count.

    // Ring bands and empty-slot chrome first (painter only),
    // then exact-rect interactive slots on top. Neither
    // painter shapes nor `Ui::interact` advance the parent
    // layout, so the legend stays below the wheel (a
    // layout-placed Button per slot would pull it up).
    let mut occupied_slots: Vec<(Rect, &WheelSlot)> = Vec::new();
    let mut empty_slots: Vec<(Rect, &WheelSlot)> = Vec::new();
    for (position, ring_model) in model.rings.iter().enumerate() {
        let radius = radii[position];
        let band = wheel_radius * TOKENS.radial_ring_band_frac;
        if ring_model.slots.is_empty() {
            // Muted empty-ring ticks (zero-slot hulls): short
            // arc dashes so the ring reads as present-but-empty.
            let points = arc_points(center, radius, 0.0, TAU);
            let stroke = Stroke::new(TOKENS.radial_ring_stroke, TOKENS.text_disabled);
            for pair in points.windows(2).step_by(6) {
                painter.line_segment([pair[0], pair[1]], stroke);
            }
            continue;
        }
        paint_ring_band(painter, center, radius, band, TOKENS.bg_card);
        painter.circle_stroke(
            center,
            radius,
            Stroke::new(TOKENS.radial_ring_stroke, ring_model.ring.band_color()),
        );
        let count = ring_model.slots.len();
        for (index, slot) in ring_model.slots.iter().enumerate() {
            let angle = slot_angle(position, index, count);
            let slot_center = polar_pos(center, radius, angle);
            let slot_rect = Rect::from_center_size(slot_center, Vec2::splat(slot_size));
            match (slot.flag.as_ref(), slot.state) {
                (Some(_flag), Some(_state)) => {
                    occupied_slots.push((slot_rect, slot));
                }
                _ => {
                    empty_slots.push((slot_rect, slot));
                }
            }
        }
    }

    // Empty slots: labeled, non-interactive AccessKit
    // nodes so screen-reader and kittest walks see the
    // full layout ("High Slot 3: Empty") without pretending
    // an empty slot is a button.
    for (slot_rect, slot) in empty_slots {
        painter.circle_filled(slot_rect.center(), slot_size / 2.0, TOKENS.bg_card);
        painter.circle_stroke(
            slot_rect.center(),
            slot_size / 2.0,
            Stroke::new(TOKENS.radial_ring_stroke, TOKENS.stroke_hairline),
        );
        painter.text(
            slot_rect.center(),
            egui::Align2::CENTER_CENTER,
            slot.short.as_str(),
            TOKENS.typography.mono_font(),
            TOKENS.text_muted,
        );
        let id = ui.make_persistent_id(("radial_empty_slot", salt, slot.label.as_str()));
        let response = ui.interact(slot_rect, id, Sense::hover());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Label, false, slot.label.clone())
        });
    }

    // Interactive 32px slots: exact-rect interaction (a
    // justified-layout Button would shrink below the slot
    // size) with painter chrome and an explicit AccessKit
    // button label. Space/Enter activates a focused slot.
    for (slot_rect, slot) in occupied_slots {
        let (Some(flag), Some(state)) = (slot.flag.as_ref(), slot.state) else {
            continue;
        };
        let id = ui.make_persistent_id(("radial_slot", salt, flag.as_str()));
        let response = ui.interact(slot_rect, id, Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, slot.label.clone())
        });
        let fill = if response.hovered() {
            TOKENS.bg_hover
        } else {
            state_fill(state)
        };
        let stroke_color = if response.has_focus() {
            TOKENS.brass_sight
        } else {
            state_accent(state)
        };
        painter.rect(
            slot_rect,
            TOKENS.radius_control,
            fill,
            Stroke::new(TOKENS.radial_ring_stroke, stroke_color),
            egui::StrokeKind::Inside,
        );
        let text_color = if state == ModuleState::Offline {
            TOKENS.text_disabled
        } else {
            TOKENS.text_primary
        };
        painter.text(
            slot_rect.center(),
            egui::Align2::CENTER_CENTER,
            slot.short.as_str(),
            TOKENS.typography.mono_font(),
            text_color,
        );
        let response =
            response.on_hover_text(format!("{}. Click to cycle module state.", slot.label));
        let key_activated = response.has_focus()
            && ui.ctx().input(|input| {
                input.key_pressed(egui::Key::Space) || input.key_pressed(egui::Key::Enter)
            });
        if response.clicked() || key_activated {
            tracing::debug!("[FITTING] radial slot clicked label={}", slot.label);
            clicked = Some(flag.clone());
        }
    }

    clicked
}

fn show_wheel_legend(ui: &mut egui::Ui, model: &WheelModel) {
    // Legend: ring colors, gauge readouts, resist bars.
    ui.horizontal_wrapped(|ui| {
        for ring_model in &model.rings {
            if !ring_model.slots.is_empty() {
                let occupied = ring_model.slots.iter().filter(|s| s.flag.is_some()).count();
                ui.colored_label(
                    ring_model.ring.band_color(),
                    format!(
                        "{} {occupied}/{}",
                        ring_model.ring.slot_word().replace(" Slot", ""),
                        ring_model.slots.len()
                    ),
                );
            }
        }
    });
    // Gauge legend lines are keyed in their arc colors so
    // a pilot can tell CPU from powergrid at a glance.
    for (index, gauge) in model.gauges.iter().enumerate() {
        ui.colored_label(gauge_color(index, gauge.over), gauge.text.as_str());
    }
    if model.subsystem_layout {
        ui.label("Slot counts come from fitted subsystems on this hull.");
    }
    if model.layout_unavailable && model.rings.iter().all(|r| r.slots.is_empty()) {
        ui.label("This hull has no fitted slots to draw.");
    }
    let channel_colors = [
        TOKENS.dmg_em,
        TOKENS.dmg_thermal,
        TOKENS.dmg_kinetic,
        TOKENS.dmg_explosive,
    ];
    let channel_names = ["EM", "Thermal", "Kinetic", "Explosive"];
    for layer in &model.resists {
        ui.horizontal_wrapped(|ui| {
            ui.label(layer.layer);
            for (channel, (name, color)) in layer
                .channels
                .iter()
                .zip(channel_names.iter().zip(channel_colors.iter()))
            {
                let (bar_rect, _) = ui.allocate_exact_size(
                    Vec2::new(TOKENS.radial_bar_width / 2.0, TOKENS.radial_bar_height),
                    Sense::hover(),
                );
                let painter = ui.painter();
                painter.rect_filled(bar_rect, 0.0, TOKENS.bg_input);
                if let Some(percent) = channel {
                    let filled = Rect::from_min_size(
                        bar_rect.min,
                        Vec2::new(
                            bar_rect.width() * ((*percent as f32) / 100.0).clamp(0.0, 1.0),
                            bar_rect.height(),
                        ),
                    );
                    painter.rect_filled(filled, 0.0, *color);
                    ui.colored_label(*color, format!("{name} {percent:.0}%"));
                } else {
                    ui.colored_label(*color, format!("{name} -"));
                }
            }
        });
    }
}

/// Compact fitting instrument within the supplied total height, including readouts.
pub fn show_radial_instrument(
    ui: &mut egui::Ui,
    model: &WheelModel,
    salt: &str,
    height: f32,
    resistance_layer: &str,
) -> Option<String> {
    let width = ui.available_width().max(0.0);
    let height = height.max(0.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let readout_height = 96.0_f32.min(height);
    let wheel_space = (height - readout_height).max(0.0);
    let size = width
        .min(wheel_space)
        .min(required_wheel_size(model.rings.len()));
    let wheel_rect = Rect::from_center_size(
        Pos2::new(rect.center().x, rect.top() + wheel_space / 2.0),
        Vec2::splat(size),
    );
    let clicked = if size > 0.0 {
        paint_wheel(ui, model, salt, wheel_rect)
    } else {
        None
    };
    let painter = ui.painter();
    let y = rect.top() + wheel_space;
    let names = ["EM", "Therm", "Kin", "Exp"];
    let full_names = ["Electromagnetic", "Thermal", "Kinetic", "Explosive"];
    let colors = [
        TOKENS.dmg_em,
        TOKENS.dmg_thermal,
        TOKENS.dmg_kinetic,
        TOKENS.dmg_explosive,
    ];
    let layer = model
        .resists
        .iter()
        .find(|layer| layer.layer == resistance_layer);
    for index in 0..4 {
        let top = y + index as f32 * 14.0;
        let value = layer.and_then(|layer| layer.channels[index]);
        let value_text = value.map_or_else(|| "—".to_owned(), |v| format!("{v:.0}%"));
        painter.text(
            Pos2::new(rect.left(), top),
            egui::Align2::LEFT_TOP,
            names[index],
            TOKENS.typography.small_font(),
            TOKENS.text_muted,
        );
        painter.text(
            Pos2::new(rect.right(), top),
            egui::Align2::RIGHT_TOP,
            &value_text,
            TOKENS.typography.mono_font(),
            TOKENS.text_primary,
        );
        let bar = Rect::from_min_max(
            Pos2::new(rect.left() + 48.0_f32.min(width * 0.3), top + 4.0),
            Pos2::new(
                (rect.right() - 42.0_f32.min(width * 0.3))
                    .max(rect.left() + 48.0_f32.min(width * 0.3)),
                top + 10.0,
            ),
        );
        painter.rect_filled(bar, 0.0, TOKENS.bg_input);
        if let Some(percent) = value {
            painter.rect_filled(
                Rect::from_min_size(
                    bar.min,
                    Vec2::new(
                        bar.width() * (percent as f32 / 100.0).clamp(0.0, 1.0),
                        bar.height(),
                    ),
                ),
                0.0,
                colors[index],
            );
        }
        let label = format!(
            "{resistance_layer} {} resistance: {}",
            full_names[index], value_text
        );
        let response = ui.interact(
            Rect::from_min_size(Pos2::new(rect.left(), top), Vec2::new(width, 14.0)),
            ui.make_persistent_id((salt, "resist", index)),
            Sense::hover(),
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, false, &label));
        response.on_hover_text(label);
    }
    let cap = match model.capacitor {
        CapStabilityOutcome::Stable { percent } => format!("Cap stable {:.0}%", percent),
        CapStabilityOutcome::Depletes { seconds } => format!("Cap {:.0} s", seconds),
        CapStabilityOutcome::Unavailable => "Cap —".to_owned(),
    };
    for (index, name) in ["CPU", "Powergrid", "Calibration", "Capacitor"]
        .iter()
        .enumerate()
    {
        let gauge = model.gauges.iter().find(|g| g.label == *name);
        let short = match *name {
            "Powergrid" => "PG",
            "Calibration" => "Calib",
            other => other,
        };
        let variant_text = model
            .variant_readouts
            .as_ref()
            .and_then(|pair| index.checked_sub(2).map(|i| pair[i].clone()));
        let text = if let Some(readout) = &variant_text {
            readout.clone()
        } else if index == 3 {
            cap.clone()
        } else {
            gauge.map_or_else(
                || format!("{short} —"),
                |g| {
                    if g.label == "Calibration" {
                        g.text.replacen("Calibration", "Calib", 1)
                    } else {
                        format!("{short} {:.0}%", g.fraction * 100.0)
                    }
                },
            )
        };
        let full = if let Some(readout) = variant_text {
            readout
        } else if index == 3 {
            format!("{text}. {}", model.capacitor_disclosure)
        } else {
            gauge.map_or_else(|| format!("{name} unavailable"), |g| g.text.clone())
        };
        let cell = Rect::from_min_size(
            Pos2::new(
                rect.left() + (index % 2) as f32 * width / 2.0,
                y + 58.0 + (index / 2) as f32 * 18.0,
            ),
            Vec2::new(width / 2.0, 18.0),
        );
        painter.text(
            cell.left_center(),
            egui::Align2::LEFT_CENTER,
            text,
            TOKENS.typography.mono_font(),
            gauge.map_or(TOKENS.text_primary, |g| gauge_color(index, g.over)),
        );
        let response = ui.interact(
            cell,
            ui.make_persistent_id((salt, "resource", index)),
            Sense::hover(),
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, false, &full));
        response.on_hover_text(full);
    }
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::FittingItem;

    fn fixture_catalogue() -> FittingTypes {
        FittingTypes::from_json(
            r#"{"types":[
                {"typeId":587,"typeName":"Fixture Frigate","categoryId":6,"slotEffects":[],"hiSlots":3.0,"medSlots":3.0,"lowSlots":4.0,"rigSlots":3.0,"cpuOutput":150.0,"powerOutput":45.0},
                {"typeId":670,"typeName":"Capsule","categoryId":6,"slotEffects":[]},
                {"typeId":700,"typeName":"Fixture Turret","categoryId":7,"slotEffects":[12],"cpu":5.0,"power":6.0},
                {"typeId":701,"typeName":"Fixture Propulsion","categoryId":7,"slotEffects":[13],"cpu":15.0,"power":10.0}
            ]}"#,
        )
        .expect("fixture catalogue")
    }

    fn fixture_resolver() -> NameResolver {
        let mut resolver = NameResolver::new();
        resolver.insert(587, "Fixture Frigate".to_string());
        resolver.insert(670, "Capsule".to_string());
        resolver.insert(700, "Fixture Turret".to_string());
        resolver.insert(701, "Fixture Propulsion".to_string());
        resolver
    }

    fn fitting(ship_type_id: i64, items: Vec<FittingItem>) -> CharacterFitting {
        CharacterFitting {
            fitting_id: 42,
            name: "Fixture".to_string(),
            description: None,
            ship_type_id,
            items,
        }
    }

    fn item(flag: &str, type_id: i64) -> FittingItem {
        FittingItem {
            flag: flag.to_string(),
            quantity: 1,
            type_id,
        }
    }

    #[test]
    fn module_state_cycle_walks_the_ladder_then_off() {
        assert_eq!(next_module_state(ModuleState::Online), ModuleState::Active);
        assert_eq!(
            next_module_state(ModuleState::Active),
            ModuleState::Overheated
        );
        assert_eq!(
            next_module_state(ModuleState::Overheated),
            ModuleState::Offline
        );
        assert_eq!(next_module_state(ModuleState::Offline), ModuleState::Online);
    }

    #[test]
    fn capsule_wheel_model_is_zero_slot_safe() {
        let catalogue = fixture_catalogue();
        let resolver = fixture_resolver();
        let model = build_wheel_model(
            &fitting(670, Vec::new()),
            Some(&catalogue),
            &resolver,
            &HashMap::new(),
            None,
        );
        // Non-tech-3 hulls (Capsule included) get 4 rings:
        // no phantom subsystem ring.
        assert_eq!(model.rings.len(), 4);
        assert!(model.rings.iter().all(|ring| ring.slots.is_empty()));
        assert!(model.layout_unavailable);
        assert!(model.gauges.is_empty());
    }

    #[test]
    fn wheel_model_places_modules_by_flag_with_state_labels() {
        let catalogue = fixture_catalogue();
        let resolver = fixture_resolver();
        let mut states = HashMap::new();
        states.insert((42, "HiSlot1".to_string()), ModuleState::Overheated);
        let fit = fitting(
            587,
            vec![
                item("HiSlot0", 700),
                item("HiSlot1", 700),
                item("MedSlot0", 701),
                item("SubSystemSlot0", 701),
            ],
        );
        let model = build_wheel_model(&fit, Some(&catalogue), &resolver, &states, None);
        let high = &model.rings[0];
        assert_eq!(high.slots.len(), 3);
        assert_eq!(high.slots[0].label, "High Slot 1: Fixture Turret (Online)");
        assert_eq!(
            high.slots[1].label,
            "High Slot 2: Fixture Turret (Overheated)"
        );
        assert_eq!(high.slots[2].label, "High Slot 3: Empty");
        assert_eq!(high.slots[2].flag, None);
        // This hull is not tech-3, so the wheel has no
        // subsystem ring (the bogus SubSystemSlot0 row is
        // still visible in the text slot-layout panel).
        assert_eq!(model.rings.len(), 4);
        assert!(model
            .rings
            .iter()
            .all(|ring| ring.ring != WheelRing::Subsystem));
        // CPU/PG gauges present from the resources calculator.
        assert_eq!(model.gauges.len(), 2);
        assert!(model.gauges[0].text.starts_with("CPU "));
    }

    /// Pairwise no-overlap at production geometry for the
    /// review hull set (task counts plus the bundled
    /// catalogue's Raven/Megathron counts), laid out through
    /// the same `required_wheel_size`/`ring_radii`/
    /// `wheel_slot_rects` production uses.
    #[test]
    fn slot_rects_never_overlap_for_real_hull_layouts() {
        let hulls: [(&str, &[usize]); 7] = [
            ("Rifter 3/3/4/3", &[3, 3, 4, 3]),
            ("Raven 8/6/4/3", &[8, 6, 4, 3]),
            ("Megathron 8/4/7/3", &[8, 4, 7, 3]),
            ("Raven bundled 7/7/5/3", &[7, 7, 5, 3]),
            ("Megathron bundled 7/4/8/3", &[7, 4, 8, 3]),
            ("Loki 7/5/5/3/4 (T3C)", &[7, 5, 5, 3, 4]),
            ("Capsule", &[]),
        ];
        assert!((ring_spacing() - (TOKENS.radial_slot_size + TOKENS.radial_ring_gap)).abs() < 1e-6);
        for (name, counts) in hulls {
            let ring_count = counts.len().max(4);
            let size = required_wheel_size(ring_count);
            let center = Pos2::new(size / 2.0, size / 2.0);
            let outer = (size - TOKENS.radial_slot_size) / 2.0;
            let radii = ring_radii(outer, ring_count);
            for pair in radii.windows(2) {
                assert!(
                    (pair[0] - pair[1] - ring_spacing()).abs() < 1e-4,
                    "{name}: ring spacing must be slot + gap"
                );
            }
            let hub = radii.last().copied().unwrap_or(0.0) - TOKENS.radial_slot_size / 2.0;
            assert!(
                hub >= TOKENS.radial_hub_radius - 1e-4,
                "{name}: hub {hub} below token hub radius"
            );
            let rects = wheel_slot_rects(center, counts, &radii);
            for (i, a) in rects.iter().enumerate() {
                assert!(
                    (a.width() - TOKENS.radial_slot_size).abs() < 0.01,
                    "{name}: hit target {}",
                    a.width()
                );
                for b in &rects[i + 1..] {
                    assert!(
                        !a.intersect(*b).is_positive(),
                        "{name}: slot rects overlap: {a:?} vs {b:?}"
                    );
                }
            }
        }
    }

    /// Offline bites, overheated is disclosed-no-data
    /// (#640 repair): exact bundled values for a Rifter
    /// with Damage Control II (2048: shield resonance
    /// x0.875, armor x0.85, hull x0.6; CPU 30, PG 1).
    #[test]
    fn offline_module_drops_resist_and_resource_bonuses() {
        let catalogue = FittingTypes::load_bundled().expect("bundled catalogue");
        let resolver = fixture_resolver();
        let fit = CharacterFitting {
            fitting_id: 7,
            name: "State probe".to_string(),
            description: None,
            ship_type_id: 587,
            items: vec![item("LoSlot0", 2048)],
        };
        let model_for = |state: Option<ModuleState>| {
            let mut states = HashMap::new();
            if let Some(state) = state {
                states.insert((7, "LoSlot0".to_string()), state);
            }
            build_wheel_model(&fit, Some(&catalogue), &resolver, &states, None)
        };
        let online = model_for(None);
        let shield_em = |m: &WheelModel| m.resists[0].channels[0].expect("shield EM");
        let armor_em = |m: &WheelModel| m.resists[1].channels[0].expect("armor EM");
        let hull_em = |m: &WheelModel| m.resists[2].channels[0].expect("hull EM");
        // Rifter base resonances: shield EM 1.0, armor EM
        // 0.4, hull EM 0.67. Online: (1-1.0*0.875)=12.5%,
        // (1-0.4*0.85)=66%, (1-0.67*0.6)=59.8%.
        assert!(
            (shield_em(&online) - 12.5).abs() < 1e-9,
            "{}",
            shield_em(&online)
        );
        assert!(
            (armor_em(&online) - 66.0).abs() < 1e-9,
            "{}",
            armor_em(&online)
        );
        assert!(
            (hull_em(&online) - 59.8).abs() < 1e-9,
            "{}",
            hull_em(&online)
        );
        assert!(
            online.gauges[0].text.starts_with("CPU 30.0/"),
            "{}",
            online.gauges[0].text
        );

        let offline = model_for(Some(ModuleState::Offline));
        // Offline: bare-hull resists, zero CPU/PG need.
        assert!(
            (shield_em(&offline) - 0.0).abs() < 1e-9,
            "{}",
            shield_em(&offline)
        );
        assert!(
            (armor_em(&offline) - 60.0).abs() < 1e-9,
            "{}",
            armor_em(&offline)
        );
        assert!(
            (hull_em(&offline) - 33.0).abs() < 1e-9,
            "{}",
            hull_em(&offline)
        );
        assert!(
            offline.gauges[0].text.starts_with("CPU 0.0/"),
            "{}",
            offline.gauges[0].text
        );
        assert!(
            offline.gauges[1].text.starts_with("Powergrid 0.0/"),
            "{}",
            offline.gauges[1].text
        );

        // Overheated: the wheel's baked calculators carry
        // no overload operands, so the value honestly stays
        // at the online figure (the popover discloses this;
        // fabricating an overheat bonus would be worse).
        let hot = model_for(Some(ModuleState::Overheated));
        assert!((shield_em(&hot) - shield_em(&online)).abs() < 1e-9);
        assert_eq!(hot.gauges[0].text, online.gauges[0].text);
        // Active behaves like Online for these calculators.
        let active = model_for(Some(ModuleState::Active));
        assert!((shield_em(&active) - shield_em(&online)).abs() < 1e-9);
    }

    #[test]
    fn capacitor_uses_the_same_offline_filtered_fitting() {
        let catalogue = FittingTypes::load_bundled().expect("bundled catalogue");
        let fit = fitting(587, vec![item("LoSlot0", 2048)]);
        let states = HashMap::from([((42, "LoSlot0".to_owned()), ModuleState::Offline)]);
        let model = build_wheel_model(&fit, Some(&catalogue), &fixture_resolver(), &states, None);
        let filtered = fitting_without_offline(&fit, &states);
        assert_eq!(
            model.capacitor,
            fitting_cap_stability_with_module_bonuses(&filtered, &catalogue).outcome
        );
        assert!(model
            .capacitor_disclosure
            .contains("offline modules excluded"));
    }

    #[test]
    fn arc_points_stay_finite_and_on_radius() {
        let center = Pos2::new(100.0, 100.0);
        let points = arc_points(center, 50.0, 0.0, std::f32::consts::TAU);
        assert!(points.len() > 24);
        for point in &points {
            assert!(point.x.is_finite() && point.y.is_finite());
            let distance = ((point.x - center.x).powi(2) + (point.y - center.y).powi(2)).sqrt();
            assert!((distance - 50.0).abs() < 0.5, "{distance}");
        }
        // Degenerate radius never produces NaN.
        assert!(arc_points(center, 0.0, 0.0, 1.0)
            .iter()
            .all(|p| p.x.is_finite() && p.y.is_finite()));
    }

    #[test]
    fn annulus_tessellation_produces_a_mesh() {
        let center = Pos2::new(100.0, 100.0);
        let outer = arc_points(center, 55.0, 0.0, std::f32::consts::TAU);
        let inner = arc_points(center, 45.0, 0.0, std::f32::consts::TAU);
        let mesh =
            tessellate_annulus(&outer, &inner, TOKENS.bg_faint).expect("annulus must tessellate");
        assert!(!mesh.vertices.is_empty());
        assert!(!mesh.indices.is_empty());
        assert_eq!(mesh.indices.len() % 3, 0);
        for &index in &mesh.indices {
            assert!((index as usize) < mesh.vertices.len());
        }
    }
}
