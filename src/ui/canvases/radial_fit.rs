//! Concentric radial ship fitting wheel (#640).
//!
//! Five rings (High, Medium, Low, Rig, Subsystem) are built
//! from the selected fitting's real slot layout
//! ([`slot_layout`]): ring capacity is the hull's base slot
//! count, occupied slots come from distinct fitting flags,
//! and a fitted module is never hidden when occupancy
//! exceeds a suppressed or unknown capacity. Ring bands are
//! `kurbo` arcs tessellated through `lyon` into one
//! `epaint::Mesh` per ring; interactive 32px slot buttons
//! sit at polar coordinates with full AccessKit labels
//! ("High Slot 1: <resolved name> (<state>)"). Clicking an
//! occupied slot cycles its module state; the state itself
//! lives in `AppState` beside the other fitting-editor
//! fields and is applied by the caller — this canvas holds
//! no parallel state. CPU / powergrid / calibration gauges
//! and the 4-channel resist bars read the existing fitting
//! calculators, never recomputed math.
//!
//! A hull with no usable slot data (Capsule) renders muted
//! empty ring ticks with no slots and no division by zero.

use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};

use egui::{Color32, Pos2, Rect, Sense, Stroke, Vec2};

use crate::esi::models::CharacterFitting;
use crate::fitting::calibration::{rig_calibration, CalibrationOutcome};
use crate::fitting::dogma_pipeline::ModuleState;
use crate::fitting::resources::{
    fitting_resources_with_skills, FittingResources, ResourceSkillLevels,
};
use crate::fitting::ship_resistances::{
    ship_resistances_with_module_bonuses, BonusedShipResistancesOutcome, ResistLayer,
};
use crate::fitting::slot_layout::{slot_layout, SlotLayout, SlotLayoutOutcome};
use crate::names::fitting_types::FittingTypes;
use crate::names::resolver::NameResolver;
use crate::ui::tokens::TOKENS;

/// Wheel rings, outermost first (index into
/// `TOKENS.radial_ring_radius_fracs`).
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

    fn index(self) -> usize {
        match self {
            WheelRing::High => 0,
            WheelRing::Medium => 1,
            WheelRing::Low => 2,
            WheelRing::Rig => 3,
            WheelRing::Subsystem => 4,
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

/// Build the wheel model for one fitting. Calculator calls
/// mirror the text panels beside the wheel, so both agree.
pub fn build_wheel_model(
    fitting: &CharacterFitting,
    catalogue: Option<&FittingTypes>,
    resolver: &NameResolver,
    states: &HashMap<(i64, String), ModuleState>,
    levels: Option<ResourceSkillLevels>,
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

    let mut gauges = Vec::new();
    if let Some(cat) = catalogue {
        if let FittingResources::Available { cpu, power } =
            fitting_resources_with_skills(fitting, cat, levels)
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
        if let CalibrationOutcome::Available(budget) = rig_calibration(fitting, cat) {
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
            ship_resistances_with_module_bonuses(fitting, cat)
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

    WheelModel {
        ship_name: resolver.name(fitting.ship_type_id).to_string(),
        rings,
        gauges,
        resists,
        subsystem_layout,
        layout_unavailable,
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

/// Draw the wheel plus its gauge/resist legend. Returns the
/// flag of the occupied slot clicked this frame, if any;
/// the caller cycles that module's state in `AppState`.
pub fn show_radial_wheel(ui: &mut egui::Ui, model: &WheelModel) -> Option<String> {
    let mut clicked: Option<String> = None;
    let size = TOKENS.radial_wheel_size.min(ui.available_width());
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let center = rect.center();
    let wheel_radius = ((size - TOKENS.radial_slot_size) / 2.0).max(1.0);
    let painter = ui.painter().clone();

    // Gauges first (under rings): three concentric 270° arcs
    // with the gap at the bottom.
    let gauge_start = FRAC_PI_2 + (TAU - TOKENS.radial_gauge_sweep_deg.to_radians()) / 2.0;
    for (index, gauge) in model.gauges.iter().take(3).enumerate() {
        let radius = wheel_radius * TOKENS.radial_gauge_radius_fracs[index];
        let sweep = TOKENS.radial_gauge_sweep_deg.to_radians();
        let background = arc_points(center, radius, gauge_start, sweep);
        painter.add(egui::Shape::line(
            background,
            Stroke::new(TOKENS.radial_gauge_stroke, TOKENS.stroke_hairline),
        ));
        let color = if gauge.over {
            TOKENS.danger
        } else {
            match index {
                0 => TOKENS.cyan_telemetry,
                1 => TOKENS.brass_sight,
                _ => TOKENS.positive,
            }
        };
        let value_sweep = sweep * gauge.fraction.clamp(0.0, 1.0);
        if value_sweep > 0.0 {
            let foreground = arc_points(center, radius, gauge_start, value_sweep);
            painter.add(egui::Shape::line(
                foreground,
                Stroke::new(TOKENS.radial_gauge_stroke, color),
            ));
        }
    }
    painter.circle_filled(
        center,
        wheel_radius * TOKENS.radial_center_frac,
        TOKENS.bg_card_elevated,
    );
    let painter = &painter;
    // Ship name sits in the gauges' bottom gap, between the
    // outermost gauge arc and the subsystem ring.
    painter.text(
        Pos2::new(
            center.x,
            center.y + wheel_radius * TOKENS.radial_name_offset_frac,
        ),
        egui::Align2::CENTER_CENTER,
        model.ship_name.as_str(),
        TOKENS.typography.small_font(),
        TOKENS.text_primary,
    );

    // Ring bands and empty-slot chrome first (painter only),
    // then exact-rect interactive slots on top. Neither
    // painter shapes nor `Ui::interact` advance the parent
    // layout, so the legend stays below the wheel (a
    // layout-placed Button per slot would pull it up).
    let mut occupied_slots: Vec<(Rect, &WheelSlot)> = Vec::new();
    for ring_model in &model.rings {
        let radius = wheel_radius * TOKENS.radial_ring_radius_fracs[ring_model.ring.index()];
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
        // Stagger each ring by 22.5 degrees so 32px slots on
        // adjacent rings (about 25px apart radially) never
        // stack on the same bearing.
        let ring_offset =
            (ring_model.ring.index() as f32) * TOKENS.radial_ring_stagger_deg.to_radians();
        for (index, slot) in ring_model.slots.iter().enumerate() {
            let angle = -FRAC_PI_2 + ring_offset + TAU * (index as f32) / (count.max(1) as f32);
            let slot_center = polar_pos(center, radius, angle);
            let slot_rect =
                Rect::from_center_size(slot_center, Vec2::splat(TOKENS.radial_slot_size));
            match (slot.flag.as_ref(), slot.state) {
                (Some(_flag), Some(_state)) => {
                    occupied_slots.push((slot_rect, slot));
                }
                _ => {
                    painter.circle_stroke(
                        slot_center,
                        TOKENS.radial_slot_size / 2.0,
                        Stroke::new(TOKENS.radial_ring_stroke, TOKENS.stroke_hairline),
                    );
                    painter.text(
                        slot_center,
                        egui::Align2::CENTER_CENTER,
                        slot.short.as_str(),
                        TOKENS.typography.mono_font(),
                        TOKENS.text_disabled,
                    );
                }
            }
        }
    }

    // Interactive 32px slots: exact-rect interaction (a
    // justified-layout Button would shrink below the slot
    // size) with painter chrome and an explicit AccessKit
    // button label. Space/Enter activates a focused slot.
    for (slot_rect, slot) in occupied_slots {
        let (Some(flag), Some(state)) = (slot.flag.as_ref(), slot.state) else {
            continue;
        };
        let id = ui.make_persistent_id((
            "radial_slot",
            flag.as_str(),
            slot_rect.min.x.to_bits(),
            slot_rect.min.y.to_bits(),
        ));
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
    for gauge in &model.gauges {
        let color = if gauge.over {
            TOKENS.danger
        } else {
            TOKENS.text_muted
        };
        ui.colored_label(color, gauge.text.as_str());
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
        assert_eq!(model.rings.len(), 5);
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
        // Subsystem occupancy renders even with no base
        // subsystem capacity on this hull (never hidden).
        let subsystem = &model.rings[4];
        assert_eq!(subsystem.slots.len(), 1);
        assert!(subsystem.slots[0]
            .label
            .starts_with("Subsystem Slot 1: Fixture Propulsion"));
        // CPU/PG gauges present from the resources calculator.
        assert_eq!(model.gauges.len(), 2);
        assert!(model.gauges[0].text.starts_with("CPU "));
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
