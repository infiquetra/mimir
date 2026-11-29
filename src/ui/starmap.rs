//! Star Map view (#645): the 2D/3D New Eden astrometric
//! map, system inspector, capital jump planner, and the
//! guarded autopilot waypoint actions. The canvas is
//! `canvases::star_map_wgpu` (instanced `wgpu` with a
//! CPU fallback); all math is `crate::starmap`. Renders
//! resolved system names only — system ids are state
//! keys, never text. Demo mode is fully offline: the
//! bundled universe, no waypoint writes, no step-ups.

use std::sync::Arc;

use super::canvases::star_map_wgpu::{self, StarMapFrame};
use super::tokens::TOKENS;
use super::widgets;
use crate::app::state::{AppState, StarMapCacheKey, StepUpRequest, View};
use crate::config::EveConfig;
use crate::starmap::graph::{HeatmapMode, UniverseGraph};
use crate::starmap::jump_planner::{self, JumpPreset, JumpShip};
use crate::starmap::picking::StarPicker;
use crate::starmap::waypoint_guard::{self, WaypointAction};

/// Data the shell lends the view for one frame: the
/// shared universe graph + picker (built once), the
/// frame's wgpu formats (`None` in headless kittest,
/// which selects the CPU fallback painter), and the
/// live-location link state derived from the active
/// character's stored token scopes (#645 repair, P2-5).
pub struct StarMapData<'a> {
    pub graph: &'a UniverseGraph,
    pub picker: &'a StarPicker,
    pub gpu_formats: Option<super::canvases::GpuFormats>,
    pub location_link: waypoint_guard::LocationLink,
}

fn current_ship(state: &AppState) -> JumpShip {
    let preset = JumpPreset::ALL
        .get(state.starmap.preset_index)
        .copied()
        .unwrap_or(JumpPreset::ALL[0]);
    JumpShip {
        base_range_ly: preset.base_range_ly,
        base_fuel_per_ly: state.starmap.fuel_per_ly.max(0.0),
        ship_fuel_bonus: (state.starmap.fuel_bonus_percent / 100.0).clamp(0.0, 0.99),
        fatigue_factor: preset.fatigue_factor,
        jdc_level: state.starmap.jdc_level.min(5),
        jfc_level: state.starmap.jfc_level.min(5),
    }
}

fn node_index(graph: &UniverseGraph, system_id: Option<i64>) -> Option<u32> {
    system_id.and_then(|id| graph.index_of(id))
}

fn system_name(graph: &UniverseGraph, system_id: Option<i64>) -> String {
    node_index(graph, system_id)
        .and_then(|index| graph.node(index))
        .map(|node| node.name.clone())
        .unwrap_or_else(|| "Not chosen".to_string())
}

/// Minutes as a compact EVE-style clock (`6m`, `1h 24m`).
fn format_minutes(minutes: f64) -> String {
    if !minutes.is_finite() || minutes <= 0.0 {
        return "0m".to_string();
    }
    let total = minutes.ceil() as i64;
    let (hours, mins) = (total / 60, total % 60);
    if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else {
        format!("{mins}m")
    }
}

fn select_and_center(state: &mut AppState, graph: &UniverseGraph, index: u32) {
    let Some(node) = graph.node(index) else {
        return;
    };
    tracing::info!("[STARMAP] selected system {}", node.name);
    state.starmap.selected_system_id = Some(node.system_id);
    state.starmap.camera.set_goal_target(node.position_ly());
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState, data: Option<StarMapData<'_>>) {
    ui.heading("Star Map");
    let Some(data) = data else {
        widgets::loading_panel(ui, "Loading universe data...");
        return;
    };
    let graph = data.graph;
    // A route planned under older inputs must not
    // reach the canvas either (cleared here, before
    // route legs/spheres derive from it).
    state.starmap.invalidate_route_if_stale();

    // Seed the camera framed on known space once
    // (#645 repair, P1-1: the whole-universe centroid
    // sits in empty space between New Eden and the
    // wormhole cluster, so the map opened blank).
    if !state.starmap.camera_seeded {
        state.starmap.camera = crate::starmap::picking::default_camera(graph);
        state.starmap.camera_seeded = true;
        tracing::info!(
            "[STARMAP] camera seeded systems={} gates={}",
            graph.nodes().len(),
            graph.gates().len()
        );
    }

    ui.label(
        egui::RichText::new(format!(
            "{} systems · {} stargates · bundled SDE extract (SDE sync refreshes it when available)",
            graph.nodes().len(),
            graph.gates().len()
        ))
        .font(TOKENS.typography.small_font())
        .color(TOKENS.text_muted),
    );

    waypoint_reauthorize_panel(ui, state);
    toolbar(ui, state, graph, data.location_link);

    // --- Search (map find / select) ---
    ui.horizontal(|ui| {
        ui.label("Find system:");
        let grab = state.focus_search && state.view == View::StarMap;
        if grab {
            state.focus_search = false;
        }
        let focused = widgets::search_box(ui, &mut state.starmap.search, "System name", grab);
        state.text_input_focused |= focused;
    });
    if !state.starmap.search.trim().is_empty() {
        let hits = graph.search_by_name(&state.starmap.search, 8);
        // Log once per query change, never per frame
        // (#645 repair, P3).
        if state.starmap.last_logged_search != state.starmap.search {
            tracing::debug!(
                "[STARMAP] name search query_len={} matches_shown={}",
                state.starmap.search.trim().len(),
                hits.len()
            );
            state.starmap.last_logged_search = state.starmap.search.clone();
        }
        if hits.is_empty() {
            ui.label("No systems match that name.");
        } else {
            ui.horizontal_wrapped(|ui| {
                for index in hits {
                    let Some(node) = graph.node(index) else {
                        continue;
                    };
                    if ui.button(node.name.as_str()).clicked() {
                        select_and_center(state, graph, index);
                        state.starmap.search.clear();
                    }
                }
            });
        }
    }

    // --- Canvas ---
    let ship = current_ship(state);
    let range_ly = ship.max_range_ly();
    let route_legs: Vec<(u32, u32)> = state
        .starmap
        .route
        .as_ref()
        .map(|route| {
            route
                .legs
                .iter()
                .map(|leg| (leg.from, leg.to))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let sphere_origin = node_index(graph, state.starmap.origin_system_id)
        .or_else(|| node_index(graph, state.starmap.selected_system_id));
    let mut sphere_nodes: Vec<(u32, f32)> = Vec::new();
    if state.starmap.show_range_sphere {
        if let Some(route) = &state.starmap.route {
            for leg in &route.legs {
                sphere_nodes.push((leg.from, range_ly as f32));
            }
        } else if let Some(origin) = sphere_origin {
            sphere_nodes.push((origin, range_ly as f32));
        }
    }

    // Intel threat layer (#647): decayed scores from the
    // fused chat feed, keyed by intel generation plus a
    // 15-second decay bucket so pulses fade without a
    // per-frame instance rebuild.
    let now_unix = state.now_utc().timestamp();
    let threats = state.intel.threat_map(now_unix);
    let intel_stamp =
        state
            .intel
            .generation
            .wrapping_mul(1_000_000)
            .wrapping_add(if threats.is_empty() {
                0
            } else {
                (now_unix / 15).rem_euclid(1_000_000) as u64
            });
    let key = StarMapCacheKey {
        node_count: graph.nodes().len(),
        heatmap: state.starmap.heatmap,
        selected_system_id: state.starmap.selected_system_id,
        origin_system_id: state.starmap.origin_system_id,
        sphere_range_milli_ly: (range_ly * 1000.0) as i64,
        route_legs: route_legs.clone(),
        show_range_sphere: state.starmap.show_range_sphere,
        intel_stamp,
        campaigns_stamp: state
            .campaigns
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.fetched_at_unix)
            .unwrap_or(0),
    };
    if state.starmap.cache_key.as_ref() != Some(&key) {
        let selected = node_index(graph, state.starmap.selected_system_id);
        let highlighted: Vec<u32> = {
            let mut nodes: Vec<u32> = route_legs.iter().map(|leg| leg.1).collect();
            if let Some(origin) = route_legs.first().map(|leg| leg.0) {
                nodes.push(origin);
            }
            nodes.sort_unstable();
            nodes.dedup();
            nodes
        };
        let contested_weights = state
            .campaigns
            .snapshot
            .as_ref()
            .map(|s| s.contested_weights());
        let contested_weights_ref = contested_weights.as_ref();
        state.starmap.cached_stars = Arc::new(star_map_wgpu::build_star_instances_weighted(
            graph,
            state.starmap.heatmap,
            selected,
            if highlighted.is_empty() {
                None
            } else {
                Some(highlighted.as_slice())
            },
            if threats.is_empty() {
                None
            } else {
                Some(&threats)
            },
            contested_weights_ref,
        ));
        state.starmap.cached_gates = Arc::new(star_map_wgpu::build_gate_instances(graph));
        state.starmap.cached_route =
            Arc::new(star_map_wgpu::build_route_instances(graph, &route_legs));
        let spheres: Vec<(glam::Vec3, f32)> = sphere_nodes
            .iter()
            .filter_map(|&(index, radius)| {
                graph.node(index).map(|node| (node.position_ly(), radius))
            })
            .collect();
        state.starmap.cached_spheres = Arc::new(star_map_wgpu::build_sphere_instances(&spheres));
        state.starmap.instance_stamp = state.starmap.instance_stamp.wrapping_add(1);
        state.starmap.cache_key = Some(key);
        tracing::debug!(
            "[STARMAP] instance layers rebuilt stamp={}",
            state.starmap.instance_stamp
        );
    }

    let available = ui.available_size();
    let canvas_height = (available.y * TOKENS.starmap_canvas_height_frac).clamp(
        TOKENS.starmap_canvas_min_height,
        TOKENS.starmap_canvas_max_height,
    );
    let canvas_rect = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(
            available.x.max(TOKENS.starmap_canvas_min_width),
            canvas_height,
        ),
    );
    let outcome = star_map_wgpu::show_star_map(
        ui,
        canvas_rect,
        StarMapFrame {
            graph,
            camera: &mut state.starmap.camera,
            selected: node_index(graph, state.starmap.selected_system_id),
            stars: Arc::clone(&state.starmap.cached_stars),
            gates: Arc::clone(&state.starmap.cached_gates),
            route: Arc::clone(&state.starmap.cached_route),
            spheres: Arc::clone(&state.starmap.cached_spheres),
            stamp: state.starmap.instance_stamp,
            gpu_formats: data.gpu_formats,
            mode: state.starmap.heatmap,
            picker: Some(data.picker),
            route_legs: &route_legs,
            sphere_nodes: &sphere_nodes,
        },
    );
    state.starmap.hovered_system_id = outcome
        .hovered
        .and_then(|index| graph.node(index))
        .map(|node| node.system_id);
    if let Some(index) = outcome.clicked {
        if let Some(node) = graph.node(index) {
            tracing::info!("[STARMAP] canvas click selected {}", node.name);
            state.starmap.selected_system_id = Some(node.system_id);
        }
    }
    if let Some(index) = outcome.double_clicked {
        select_and_center(state, graph, index);
    }

    // Hover readout + interaction hints.
    ui.horizontal_wrapped(|ui| {
        let hover_text = match node_index(graph, state.starmap.hovered_system_id)
            .and_then(|index| graph.node(index))
        {
            Some(node) => format!(
                "{} · {} · sec {:.3}",
                node.name,
                node.security_band(),
                node.security
            ),
            None => "Hover a system · drag to orbit · right-drag to pan · scroll to zoom · double-click to center".to_string(),
        };
        ui.label(
            egui::RichText::new(hover_text)
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
    });

    egui::ScrollArea::vertical()
        .id_salt("starmap_lower_scroll")
        .show(ui, |ui| {
            selected_card(ui, state, graph);
            planner_card(ui, state, graph, data.picker, &ship, range_ly);
        });
}

/// Heatmap selector, 2D/3D blend toggle, and the
/// non-blocking live-location pill.
fn toolbar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    location_link: waypoint_guard::LocationLink,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Layer:");
        for mode in HeatmapMode::ALL {
            if ui
                .selectable_label(state.starmap.heatmap == mode, mode.label())
                .clicked()
            {
                tracing::info!("[STARMAP] heatmap layer {}", mode.label());
                state.starmap.heatmap = mode;
            }
        }
        let awaiting = (state.starmap.heatmap == HeatmapMode::Contested
            && state.campaigns.snapshot.is_none())
            || !state.starmap.heatmap.data_available();
        if awaiting {
            widgets::badge(ui, "Awaiting data", TOKENS.warning_bg, TOKENS.warning);
        }
        ui.separator();
        let flattened = state.starmap.camera.goal_flatten() > 0.5;
        if ui.selectable_label(!flattened, "3D orbit").clicked() {
            state.starmap.camera.set_flatten_goal(0.0);
        }
        if ui.selectable_label(flattened, "2D chart").clicked() {
            state.starmap.camera.set_flatten_goal(1.0);
        }
        if ui.button("Reset view").clicked() {
            state.starmap.camera = crate::starmap::picking::default_camera(graph);
            if flattened {
                state.starmap.camera.set_flatten_goal(1.0);
            }
        }
    });
    // Dedicated second row (#650 repair): with five
    // heatmap layers the wrapped row above can leave the
    // location pill and intel badge a sliver of width at
    // 1280x800 (the badge wrapped to one letter per line
    // and pushed the canvas below the fold). Their own
    // row can never squeeze.
    ui.horizontal(|ui| {
        location_pill(ui, state, graph, location_link);
        // Intel pulse legend (#647): the coral rings on the
        // canvas are decayed threats from the Intel feed.
        let threat_count = state.intel.threat_map(state.now_utc().timestamp()).len();
        if threat_count > 0 {
            widgets::badge(
                ui,
                &format!("Intel pulses · {threat_count} threatened"),
                TOKENS.negative_bg,
                TOKENS.negative,
            );
        }
    });
}

/// Which live-location pill renders (#645 repair,
/// P2-5). Pure so the first-open behavior is testable
/// without a harness: the scope verdict comes from the
/// stored token scopes, the details bundle only
/// refines it with a live position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationPill {
    Demo,
    NoCharacter,
    /// Details carry a live system id to center on.
    Live(i64),
    /// Token plainly lacks the location scope: offer
    /// the step-up even before Characters ever loaded.
    NeedsPermission,
    /// Scope granted; position arrives with details.
    LinkedAwaitingDetails,
}

pub fn location_pill_kind(
    demo: bool,
    has_character: bool,
    link: waypoint_guard::LocationLink,
    live_system_id: Option<i64>,
) -> LocationPill {
    if demo {
        return LocationPill::Demo;
    }
    if !has_character {
        return LocationPill::NoCharacter;
    }
    if let Some(system_id) = live_system_id {
        return LocationPill::Live(system_id);
    }
    match link {
        waypoint_guard::LocationLink::NeedsScope => LocationPill::NeedsPermission,
        waypoint_guard::LocationLink::Linked | waypoint_guard::LocationLink::Demo => {
            LocationPill::LinkedAwaitingDetails
        }
    }
}

/// Live-location pill: driven by the active character's
/// stored token scopes (through
/// `waypoint_guard::location_link`, computed by the
/// shell), with the character-details bundle refining
/// it to a live position when loaded. Correct on the
/// first Star Map open, before Characters is visited.
/// The map never blocks on it.
fn location_pill(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    link: waypoint_guard::LocationLink,
) {
    let live_system_id = state
        .character_details
        .as_ready()
        .and_then(|details| details.location.as_ref().ok())
        .map(|location| location.solar_system_id)
        .filter(|id| *id > 0)
        .filter(|id| graph.index_of(*id).is_some());
    match location_pill_kind(
        state.demo,
        state.active_character_id.is_some(),
        link,
        live_system_id,
    ) {
        LocationPill::Demo => {
            widgets::badge(
                ui,
                "Demo · live location off",
                TOKENS.bg_card_elevated,
                TOKENS.text_muted,
            );
            return;
        }
        LocationPill::NoCharacter => {
            widgets::badge(
                ui,
                "No character · manual origin",
                TOKENS.bg_card_elevated,
                TOKENS.text_muted,
            );
            return;
        }
        LocationPill::Live(system_id) => {
            if let Some(index) = graph.index_of(system_id) {
                let name = graph
                    .node(index)
                    .map(|node| node.name.clone())
                    .unwrap_or_else(|| "Unknown Location".to_string());
                widgets::badge(
                    ui,
                    &format!("Live location · {name}"),
                    TOKENS.positive_bg,
                    TOKENS.positive,
                );
                if ui.button("Center on me").clicked() {
                    select_and_center(state, graph, index);
                    state.starmap.origin_system_id = Some(system_id);
                }
            }
            return;
        }
        LocationPill::LinkedAwaitingDetails => {
            widgets::badge(
                ui,
                "Live location linked · loads with character details",
                TOKENS.bg_card_elevated,
                TOKENS.text_muted,
            );
            return;
        }
        LocationPill::NeedsPermission => {}
    }
    let Some(active_id) = state.active_character_id else {
        return;
    };
    {
        widgets::badge(
            ui,
            "Live location needs permission",
            TOKENS.warning_bg,
            TOKENS.warning,
        );
        if ui
            .add_enabled(
                !state.auth.is_busy(),
                egui::Button::new("Link live location"),
            )
            .clicked()
        {
            tracing::info!(
                "[STARMAP] live location step-up requested character_id={}",
                active_id
            );
            state.stepup_requested = Some(StepUpRequest::new(
                active_id,
                &[waypoint_guard::LOCATION_SCOPE],
            ));
            state.status_message =
                "EVE SSO requested: your browser should open to login.eveonline.com.".to_string();
        }
    }
}

/// Waypoint step-up panel (mirrors the fittings write
/// panel): renders only after a confirmed send was
/// refused for the missing write scope.
fn waypoint_reauthorize_panel(ui: &mut egui::Ui, state: &mut AppState) {
    if state.demo
        || state.active_character_id.is_none()
        || !state.starmap_waypoint_needs_reauthorize
    {
        return;
    }
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Autopilot waypoints need one more EVE permission");
        ui.label(format!(
            "Alidade cannot send autopilot waypoints for this character until this EVE SSO scope is granted: {}. The map and jump planner are unaffected.",
            EveConfig::WAYPOINT_SCOPES.join(" ")
        ));
        let active_id = state.active_character_id;
        let enabled = !state.demo && !state.auth.is_busy() && active_id.is_some();
        if state.auth.is_busy() {
            ui.spinner();
            ui.label(state.auth.label());
        }
        if ui
            .add_enabled(enabled, egui::Button::new("Re-authorize with EVE SSO"))
            .clicked()
        {
            if let Some(active_id) = active_id {
                tracing::info!(
                    "[STARMAP] waypoint step-up re-authorize requested character_id={}",
                    active_id
                );
                state.stepup_requested =
                    Some(StepUpRequest::new(active_id, EveConfig::WAYPOINT_SCOPES));
                state.status_message =
                    "EVE SSO requested: your browser should open to login.eveonline.com."
                        .to_string();
            }
        }
    });
}

/// Selected-system inspector: identity, security,
/// stargate neighbors, planner shortcuts, and the
/// two-step guarded waypoint actions.
fn selected_card(ui: &mut egui::Ui, state: &mut AppState, graph: &UniverseGraph) {
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Selected system");
        let Some(index) = node_index(graph, state.starmap.selected_system_id) else {
            ui.label("Click a star or search by name to inspect a system.");
            return;
        };
        let Some(node) = graph.node(index) else {
            ui.label("Click a star or search by name to inspect a system.");
            return;
        };
        let node_name = node.name.clone();
        let node_system_id = node.system_id;
        ui.label(
            egui::RichText::new(node_name.as_str())
                .font(TOKENS.typography.heading_font())
                .color(TOKENS.text_primary),
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("{} · true security", node.security_band()));
            ui.label(widgets::numeric_text(format!("{:.3}", node.security)));
            ui.label(format!("· {} stargates", graph.gate_neighbors(index).len()));
            match jump_planner::cyno_refusal(node) {
                None => {
                    widgets::badge(ui, "Cyno legal", TOKENS.positive_bg, TOKENS.positive);
                }
                Some(refusal) => {
                    widgets::badge(ui, refusal.label(), TOKENS.warning_bg, TOKENS.warning);
                }
            }
        });
        if let Some(origin_index) = node_index(graph, state.starmap.origin_system_id) {
            if let Some(origin) = graph.node(origin_index) {
                let d = jump_planner::distance_ly(origin.position_m, node.position_m);
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("From origin {}:", origin.name));
                    ui.label(widgets::numeric_text(format!("{d:.2} ly")));
                });
            }
        }
        let neighbors = graph.gate_neighbors(index).to_vec();
        if !neighbors.is_empty() {
            ui.label(
                egui::RichText::new("Stargate neighbors")
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
            ui.horizontal_wrapped(|ui| {
                for neighbor in neighbors.iter().take(10) {
                    let Some(neighbor_node) = graph.node(*neighbor) else {
                        continue;
                    };
                    if ui.button(neighbor_node.name.as_str()).clicked() {
                        select_and_center(state, graph, *neighbor);
                    }
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("Set as jump origin").clicked() {
                tracing::info!("[STARMAP] jump origin set to {node_name}");
                state.starmap.origin_system_id = Some(node_system_id);
            }
            if ui.button("Set as destination").clicked() {
                tracing::info!("[STARMAP] jump destination set to {node_name}");
                state.starmap.destination_system_id = Some(node_system_id);
            }
            if ui.button("Center camera").clicked() {
                select_and_center(state, graph, index);
            }
        });
        waypoint_actions(ui, state, &node_name, node_system_id);
    });
}

/// Two-step waypoint send: the first click only *arms*
/// (renders the confirmation block); the confirmed
/// send sets the shell-drained request flag. Demo and
/// no-character states render an honest disabled note.
fn waypoint_actions(ui: &mut egui::Ui, state: &mut AppState, node_name: &str, system_id: i64) {
    if state.demo {
        ui.label(
            egui::RichText::new("Demo mode never sends autopilot waypoints to the game.")
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
        return;
    }
    let Some(active_id) = state.active_character_id else {
        ui.label(
            egui::RichText::new("Add a character to send autopilot waypoints.")
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
        return;
    };
    if state.starmap_waypoint_in_flight.is_some() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Sending waypoint to the game...");
        });
        return;
    }
    match state.starmap.armed_waypoint {
        Some((action, armed_system)) if armed_system == system_id => {
            ui.label(format!(
                "{} to {node_name}? This changes the autopilot route in the EVE client.",
                action.label()
            ));
            ui.horizontal(|ui| {
                if ui.button("Confirm send").clicked() {
                    tracing::info!(
                        "[STARMAP] waypoint {} confirmed for {node_name}",
                        action.label()
                    );
                    // The state helper is the only path
                    // that emits a shell request, and only
                    // for the armed system (P2-4).
                    state.starmap_waypoint_requested =
                        state.starmap.confirm_waypoint(active_id, system_id);
                }
                if ui.button("Cancel").clicked() {
                    tracing::debug!("[STARMAP] waypoint arm cancelled for {node_name}");
                    state.starmap.armed_waypoint = None;
                }
            });
        }
        _ => {
            ui.horizontal_wrapped(|ui| {
                for action in [WaypointAction::Set, WaypointAction::Add] {
                    if ui.button(action.label()).clicked() {
                        // Arm only. Sending requires the
                        // explicit Confirm above plus the
                        // shell's scope verification.
                        tracing::debug!(
                            "[STARMAP] waypoint {} armed for {node_name} (not sent)",
                            action.label()
                        );
                        state.starmap.arm_waypoint(action, system_id);
                    }
                }
            });
        }
    }
}

/// Search field + result chips that assign one planner
/// endpoint. Returns nothing; writes the chosen id.
fn endpoint_search(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    label: &str,
    destination: bool,
) {
    ui.horizontal(|ui| {
        ui.label(format!("{label}:"));
        ui.label(
            egui::RichText::new(system_name(
                graph,
                if destination {
                    state.starmap.destination_system_id
                } else {
                    state.starmap.origin_system_id
                },
            ))
            .font(TOKENS.typography.body_font())
            .color(TOKENS.brass_sight),
        );
    });
    let (hint, focused) = {
        let search = if destination {
            &mut state.starmap.destination_search
        } else {
            &mut state.starmap.origin_search
        };
        let hint = if destination {
            "Destination name"
        } else {
            "Origin name"
        };
        let focused = widgets::search_box(ui, search, hint, false);
        (search.clone(), focused)
    };
    state.text_input_focused |= focused;
    if !hint.trim().is_empty() {
        ui.horizontal_wrapped(|ui| {
            for index in graph.search_by_name(&hint, 6) {
                let Some(node) = graph.node(index) else {
                    continue;
                };
                if ui.button(node.name.as_str()).clicked() {
                    if destination {
                        state.starmap.destination_system_id = Some(node.system_id);
                        state.starmap.destination_search.clear();
                    } else {
                        state.starmap.origin_system_id = Some(node.system_id);
                        state.starmap.origin_search.clear();
                    }
                    tracing::info!("[STARMAP] planner {label} set to {}", node.name);
                }
            }
        });
    }
}

/// Capital jump planner: hull preset, skills, fuel
/// drafts, A* route over cyno-legal midpoints, and the
/// fatigue-chained leg table.
fn planner_card(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    picker: &StarPicker,
    ship: &JumpShip,
    range_ly: f64,
) {
    // Stale routes die before anything renders
    // (#645 repair, P3): legs, spheres, and the table
    // all derive from `route`, so one check here keeps
    // every surface honest after an input edit.
    state.starmap.invalidate_route_if_stale();
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Jump planner");
        endpoint_search(ui, state, graph, "Origin", false);
        endpoint_search(ui, state, graph, "Destination", true);

        ui.horizontal_wrapped(|ui| {
            ui.label("Hull:");
            for (preset_index, preset) in JumpPreset::ALL.iter().enumerate() {
                if ui
                    .selectable_label(state.starmap.preset_index == preset_index, preset.label)
                    .clicked()
                {
                    state.starmap.preset_index = preset_index;
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            let jdc_label = ui.label("Jump Drive Calibration");
            let mut jdc = i32::from(state.starmap.jdc_level);
            let jdc_response = ui
                .add(egui::Slider::new(&mut jdc, 0..=5))
                .labelled_by(jdc_label.id);
            state.text_input_focused |= jdc_response.has_focus();
            if jdc_response.changed() {
                state.starmap.jdc_level = jdc.clamp(0, 5) as u8;
            }
            let jfc_label = ui.label("Jump Fuel Conservation");
            let mut jfc = i32::from(state.starmap.jfc_level);
            let jfc_response = ui
                .add(egui::Slider::new(&mut jfc, 0..=5))
                .labelled_by(jfc_label.id);
            state.text_input_focused |= jfc_response.has_focus();
            if jfc_response.changed() {
                state.starmap.jfc_level = jfc.clamp(0, 5) as u8;
            }
        });
        ui.horizontal_wrapped(|ui| {
            let fuel_label = ui.label("Isotopes per ly (base)");
            let fuel_response = ui
                .add(
                    egui::DragValue::new(&mut state.starmap.fuel_per_ly)
                        .speed(10.0)
                        .range(0.0..=100_000.0),
                )
                .labelled_by(fuel_label.id);
            state.text_input_focused |= fuel_response.has_focus();
            let bonus_label = ui.label("Ship fuel bonus %");
            let bonus_response = ui
                .add(
                    egui::DragValue::new(&mut state.starmap.fuel_bonus_percent)
                        .speed(0.5)
                        .range(0.0..=99.0),
                )
                .labelled_by(bonus_label.id);
            state.text_input_focused |= bonus_response.has_focus();
            ui.checkbox(&mut state.starmap.show_range_sphere, "Show range spheres");
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Route goal:");
            for objective in jump_planner::PlanObjective::ALL {
                if ui
                    .selectable_label(state.starmap.objective == objective, objective.label())
                    .clicked()
                {
                    tracing::info!("[STARMAP] planner objective {}", objective.label());
                    state.starmap.objective = objective;
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Max jump range");
            ui.label(widgets::numeric_text(format!("{range_ly:.2} ly")));
            let can_plan = state.starmap.origin_system_id.is_some()
                && state.starmap.destination_system_id.is_some();
            if ui
                .add_enabled(can_plan, egui::Button::new("Plan route"))
                .clicked()
            {
                run_plan(state, graph, picker, ship);
            }
            if !can_plan {
                ui.label(
                    egui::RichText::new("Choose an origin and a destination to plan.")
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            }
        });

        if let Some(message) = &state.starmap.route_message {
            ui.colored_label(TOKENS.warning, message.as_str());
        }
        if let Some(route) = &state.starmap.route {
            route_table(ui, state, graph, route);
        }
    });
}

fn run_plan(state: &mut AppState, graph: &UniverseGraph, picker: &StarPicker, ship: &JumpShip) {
    let (Some(origin), Some(destination)) = (
        node_index(graph, state.starmap.origin_system_id),
        node_index(graph, state.starmap.destination_system_id),
    ) else {
        state.starmap.route = None;
        state.starmap.route_inputs = None;
        state.starmap.route_message = Some("Origin or destination is not on the map.".to_string());
        return;
    };
    match jump_planner::plan_route_with_objective(
        graph,
        picker,
        origin,
        destination,
        ship,
        state.starmap.objective,
    ) {
        Ok(route) => {
            tracing::info!(
                "[STARMAP] route planned legs={} fuel={}",
                route.legs.len(),
                route.total_fuel
            );
            state.starmap.route = Some(route);
            state.starmap.route_inputs = Some(state.starmap.planner_inputs());
            state.starmap.route_message = None;
            if let Some(node) = graph.node(destination) {
                state.starmap.camera.set_goal_target(node.position_ly());
            }
        }
        Err(error) => {
            tracing::info!("[STARMAP] route refused: {}", error.label());
            state.starmap.route = None;
            state.starmap.route_inputs = None;
            state.starmap.route_message = Some(error.label());
        }
    }
}

fn route_table(
    ui: &mut egui::Ui,
    state: &AppState,
    graph: &UniverseGraph,
    route: &jump_planner::JumpRoute,
) {
    for (step, leg) in route.legs.iter().enumerate() {
        let from = graph
            .node(leg.from)
            .map(|node| node.name.as_str())
            .unwrap_or("Unknown Location");
        let to = graph
            .node(leg.to)
            .map(|node| node.name.as_str())
            .unwrap_or("Unknown Location");
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("{}. {from} → {to}", step + 1));
            ui.label(widgets::numeric_text(format!(
                "{:.2} ly · {} isotopes · blue {} · fatigue {}",
                leg.distance_ly,
                widgets::format_count(leg.fuel),
                format_minutes(leg.blue_min),
                format_minutes(leg.fatigue_after_min)
            )));
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "{} jumps · {} isotopes total · en-route waits {}",
            route.legs.len(),
            widgets::format_count(route.total_fuel),
            format_minutes(route.total_wait_min)
        ));
        ui.label(widgets::numeric_text(format!(
            "{:.2} ly flown",
            route.total_ly
        )));
    });
    if route.total_wait_min > 0.0 {
        // Ready-again clock from the injected app clock
        // (demo anchor in demo mode, real UTC live).
        let ready_at =
            state.now_utc() + chrono::Duration::seconds((route.total_wait_min * 60.0) as i64);
        ui.label(format!(
            "Jumping on every blue expiry, the final jump can fire at {} UTC.",
            ready_at.format("%H:%M")
        ));
    }
    ui.label(
        egui::RichText::new(
            "Midpoints need a friendly cynosural field in low or null security space. Fuel uses your per-ly draft above; confirm it against the hull before undocking.",
        )
        .font(TOKENS.typography.small_font())
        .color(TOKENS.text_muted),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use waypoint_guard::LocationLink;

    #[test]
    fn location_pill_offers_stepup_before_character_details_load() {
        // P2-5: first Star Map open, details never
        // loaded (no live system), token plainly lacks
        // the scope -> the step-up offer renders.
        assert_eq!(
            location_pill_kind(false, true, LocationLink::NeedsScope, None),
            LocationPill::NeedsPermission
        );
        // Scope granted but details not loaded yet.
        assert_eq!(
            location_pill_kind(false, true, LocationLink::Linked, None),
            LocationPill::LinkedAwaitingDetails
        );
        // A live position refines either scope state.
        assert_eq!(
            location_pill_kind(false, true, LocationLink::Linked, Some(30_000_142)),
            LocationPill::Live(30_000_142)
        );
        // Demo and no-character short-circuit everything.
        assert_eq!(
            location_pill_kind(true, true, LocationLink::NeedsScope, Some(30_000_142)),
            LocationPill::Demo
        );
        assert_eq!(
            location_pill_kind(false, false, LocationLink::Linked, Some(30_000_142)),
            LocationPill::NoCharacter
        );
    }
}
