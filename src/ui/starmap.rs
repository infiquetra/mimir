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

const DEMO_JUMP_ORIGIN: i64 = 30_002_086; // Turnur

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
    tracing::debug!("[STARMAP] centered on selected system");
    state.starmap.selected_system_id = Some(node.system_id);
    state.starmap.camera.set_goal_target(node.position_ly());
}

// The shader runs at 0.45 cycles/s, so 20 seconds is exactly nine cycles.
// Reduce before converting to f32 to preserve subsecond precision.
fn demo_pulse_seconds(state: &AppState) -> Option<f32> {
    state
        .demo
        .then(|| state.now_utc().timestamp_millis().rem_euclid(20_000) as f32 / 1000.0)
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState, data: Option<StarMapData<'_>>) {
    // The haul plan (#695) takes the pane while it is open. The map is
    // not drawn behind it.
    if state.hauling.open {
        show_haul_plan(ui, state);
        return;
    }
    let Some(data) = data else {
        ui.heading("Star Map");
        widgets::loading_panel(ui, "Loading universe data...");
        return;
    };
    let graph = data.graph;
    let mut pane_height = ui.available_height().min(ui.clip_rect().height());
    // Seed the camera framed on known space once
    // (#645 repair, P1-1: the whole-universe centroid
    // sits in empty space between New Eden and the
    // wormhole cluster, so the map opened blank).
    if !state.starmap.camera_seeded {
        state.starmap.camera = star_map_wgpu::workspace_camera(graph);
        state.starmap.camera_seeded = true;
        tracing::debug!(
            "[STARMAP] initial camera target {:?}",
            state.starmap.camera.target
        );
        tracing::info!(
            "[STARMAP] camera seeded systems={} gates={}",
            graph.nodes().len(),
            graph.gates().len()
        );
    }

    let fixed_pulse_seconds = demo_pulse_seconds(state);
    let now_unix = state.now_utc().timestamp();
    let threats = state.intel.threat_map(now_unix);
    toolbar(ui, state, graph, data.location_link, threats.len());
    if state.show_gate_route {
        let top = ui.cursor().top();
        super::exploration::gate_route(ui, state, graph);
        pane_height -= ui.cursor().top() - top;
    }
    state.starmap.invalidate_route_if_stale();

    // --- Canvas ---
    let ship = current_ship(state);
    let range_ly = ship.max_range_ly();
    let route_legs: Vec<(u32, u32)> = if state.show_gate_route {
        state
            .exploration_route_result
            .as_ref()
            .and_then(|route| {
                route
                    .system_ids
                    .windows(2)
                    .map(|pair| Some((graph.index_of(pair[0])?, graph.index_of(pair[1])?)))
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default()
    } else {
        state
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
            .unwrap_or_default()
    };
    // Preview a real origin in demo without putting it into the live planner draft.
    let sphere_origin = node_index(graph, state.starmap.origin_system_id)
        .or_else(|| node_index(graph, state.starmap.selected_system_id))
        .or_else(|| {
            state
                .demo
                .then(|| graph.index_of(DEMO_JUMP_ORIGIN))
                .flatten()
        });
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
        origin_system_id: sphere_origin
            .and_then(|index| graph.node(index))
            .map(|node| node.system_id),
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
            "[STARMAP] instance layers rebuilt stamp={} fixed_pulse_seconds={fixed_pulse_seconds:?}",
            state.starmap.instance_stamp
        );
    }

    // Leave room for the hop cards and jump controls on shorter windows.
    let canvas_height = (pane_height * 0.70)
        .min(pane_height - TOKENS.strip_height - 78.0)
        .max(TOKENS.strip_height);
    let canvas_rect = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), canvas_height),
    );
    let outcome = star_map_wgpu::show_star_map(
        ui,
        canvas_rect,
        StarMapFrame {
            graph,
            fixed_pulse_seconds,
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
            tracing::debug!("[STARMAP] selected system on canvas");
            state.starmap.selected_system_id = Some(node.system_id);
        }
    }
    if let Some(index) = outcome.double_clicked {
        select_and_center(state, graph, index);
    }

    widgets::card(ui, |ui| wormhole_strip(ui, state));
    widgets::card(ui, |ui| {
        planner_card(ui, state, graph, data.picker, sphere_origin)
    });
    waypoint_reauthorize_panel(ui, state);
    if state.starmap.selected_system_id.is_some() {
        selected_card(ui, state, graph);
    }
}

/// Heatmap selector, 2D/3D blend toggle, and the
/// non-blocking live-location pill.
fn toolbar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    location_link: waypoint_guard::LocationLink,
    threat_count: usize,
) {
    let compact_pane = ui.available_width() < TOKENS.typography.small * 48.0;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = TOKENS.typography.small * 0.4;
        ui.spacing_mut().button_padding.x = TOKENS.typography.small * 0.5;
        for mode in HeatmapMode::ALL {
            let caption = match mode {
                HeatmapMode::Security => "Security",
                HeatmapMode::Activity => "Activity",
                HeatmapMode::Sovereignty => "Sov",
                HeatmapMode::CostIndex => "Costs",
                HeatmapMode::Contested => "Frontlines",
            };
            let pill = ui
                .selectable_label(
                    state.starmap.heatmap == mode,
                    egui::RichText::new(caption).font(TOKENS.typography.small_font()),
                )
                .on_hover_text(mode.label());
            let _ = ui
                .ctx()
                .accesskit_node_builder(pill.id, |builder| builder.set_label(mode.label()));
            if pill.clicked() {
                tracing::info!("[STARMAP] heatmap layer {}", mode.label());
                state.starmap.heatmap = mode;
            }
        }
        let awaiting = (state.starmap.heatmap == HeatmapMode::Contested
            && state.campaigns.snapshot.is_none())
            || !state.starmap.heatmap.data_available();
        ui.separator();
        let flattened = state.starmap.camera.goal_flatten() > 0.5;
        if ui
            .selectable_label(!flattened, "3D")
            .on_hover_text("3D orbit")
            .clicked()
        {
            state.starmap.camera.set_flatten_goal(0.0);
        }
        if ui
            .selectable_label(flattened, "2D")
            .on_hover_text("2D chart")
            .clicked()
        {
            state.starmap.camera.set_flatten_goal(1.0);
        }
        if ui.button("Reset").on_hover_text("Reset view").clicked() {
            tracing::debug!("[STARMAP] camera reset");
            state.starmap.camera = star_map_wgpu::workspace_camera(graph);
            if flattened {
                state.starmap.camera.set_flatten_goal(1.0);
            }
        }
        ui.separator();
        map_find(ui, state, graph, compact_pane);
        let caption = if graph.release().is_some() {
            "Gate route · Synced"
        } else {
            "Gate route · Bundled"
        };
        let button = ui
            .toggle_value(
                &mut state.show_gate_route,
                egui::RichText::new(caption).font(TOKENS.typography.small_font()),
            )
            .on_hover_text(graph.source_label());
        let _ = ui
            .ctx()
            .accesskit_node_builder(button.id, |node| node.set_label("Gate route"));
        let location = location_status(state, graph, location_link);
        let (status, color) = match location {
            LocationPill::Demo => ("Demo", TOKENS.text_muted),
            LocationPill::NoCharacter => ("Manual origin", TOKENS.text_primary),
            LocationPill::Live(_) => ("Live location", TOKENS.positive),
            LocationPill::LinkedAwaitingDetails => ("Location linked", TOKENS.text_primary),
            LocationPill::NeedsPermission => ("Link location", TOKENS.warning),
        };
        let caption = if awaiting {
            format!("{status} · No data")
        } else {
            status.to_string()
        };
        ui.menu_button(
            egui::RichText::new(caption)
                .font(TOKENS.typography.small_font())
                .color(color),
            |ui| {
                ui.label(format!(
                    "{} systems · {} stargates",
                    graph.nodes().len(),
                    graph.gates().len()
                ));
                location_pill(ui, state, graph, location);
                if awaiting {
                    ui.colored_label(TOKENS.warning, "Awaiting data");
                }
                if threat_count > 0 {
                    ui.colored_label(
                        TOKENS.negative,
                        format!("Intel pulses · {threat_count} threatened"),
                    );
                }
                ui.label("Drag to orbit · right-drag to pan");
                ui.label("Scroll to zoom · double-click a star to center");
                if ui
                    .button("Plan a haul")
                    .on_hover_text("Trips, time and fuel for cargo or a courier package")
                    .clicked()
                {
                    state.hauling.open = true;
                    tracing::debug!("[STARMAP] haul plan opened from the map");
                    ui.close();
                }
            },
        );
    });
}

fn map_find(ui: &mut egui::Ui, state: &mut AppState, graph: &UniverseGraph, compact_pane: bool) {
    let grab = state.focus_search && state.view == View::StarMap;
    if grab {
        state.focus_search = false;
    }
    if compact_pane {
        let button = ui.button("Find system").on_hover_text("Find system (/)");
        let focus = grab || button.clicked();
        let mut popup = egui::Popup::menu(&button)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        if grab {
            popup = popup.open_memory(egui::SetOpenCommand::Bool(true));
        }
        popup.show(|ui| {
            state.text_input_focused |=
                widgets::search_box(ui, &mut state.starmap.search, "System name", focus);
            map_find_matches(ui, state, graph);
        });
        return;
    }

    let field = ui.add(
        egui::TextEdit::singleline(&mut state.starmap.search)
            .hint_text("Find system")
            .font(TOKENS.typography.small_font())
            .desired_width(TOKENS.typography.small * 8.0),
    );
    let _ = ui
        .ctx()
        .accesskit_node_builder(field.id, |builder| builder.set_label("Find system"));
    if grab {
        field.request_focus();
    }
    state.text_input_focused |= field.has_focus();
    let update_popup = (grab || field.gained_focus() || field.changed())
        .then(|| egui::SetOpenCommand::Bool(!state.starmap.search.trim().is_empty()));
    egui::Popup::from_response(&field)
        .open_memory(update_popup)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| map_find_matches(ui, state, graph));
}

fn map_find_matches(ui: &mut egui::Ui, state: &mut AppState, graph: &UniverseGraph) {
    if state.starmap.search.trim().is_empty() {
        return;
    }
    let hits = graph.search_by_name(&state.starmap.search, 8);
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
    }
    for index in hits {
        if let Some(node) = graph.node(index) {
            if ui.button(node.name.as_str()).clicked() {
                select_and_center(state, graph, index);
                state.starmap.search.clear();
                ui.close();
            }
        }
    }
}

fn wormhole_strip(ui: &mut egui::Ui, state: &AppState) {
    use super::exploration::SecurityBand;

    let chain = state.exploration.as_ready().map(|data| {
        let now = state.now_utc().timestamp();
        let reference = &data.reference;
        let in_reference = |edge: &&crate::exploration::router::RouterEdge| {
            edge.verified
                && reference.system_by_id(edge.from_id).is_some()
                && reference.system_by_id(edge.to_id).is_some()
        };
        // An unresolved endpoint must not make its neighbors look connected.
        let public: Vec<_> = state
            .public_edges(now)
            .iter()
            .filter(in_reference)
            .cloned()
            .collect();
        let local: Vec<_> = state
            .charted_edges(now, &public)
            .iter()
            .filter(in_reference)
            .cloned()
            .collect();
        super::exploration::ordered_chain(&local, &public, reference, now)
    });
    let Some((nodes, connectors)) = chain.filter(|(nodes, _)| !nodes.is_empty()) else {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Wormhole subway");
            ui.colored_label(TOKENS.text_muted, "No charted chain");
        });
        return;
    };
    ui.horizontal(|ui| {
        widgets::section_title(ui, "Wormhole subway");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                widgets::numeric_text(
                    if state.scout.enabled
                        && nodes
                            .iter()
                            .any(|node| node.mass == super::exploration::MassState::NotReported)
                    {
                        format!("{} hops · Confirm in game", connectors.len())
                    } else {
                        format!("{} verified hops", connectors.len())
                    },
                )
                .color(TOKENS.text_muted),
            );
        });
    });
    let connector_width = TOKENS.typography.small;
    let connector_gap = TOKENS.strip_connector_width;
    let card_margin = egui::Margin::symmetric(6, 6);
    let card_stroke = egui::Stroke::new(TOKENS.starmap_border_stroke, TOKENS.stroke_hairline);
    let join_width = connector_width + 2.0 * connector_gap;
    let labels: Vec<_> = nodes
        .iter()
        .map(|node| {
            let band = match node.band {
                SecurityBand::High => TOKENS.sec_high,
                SecurityBand::Low => TOKENS.sec_low,
                SecurityBand::Null => TOKENS.sec_null,
                SecurityBand::Wormhole => TOKENS.sec_wh,
            };
            let class = if node.class_label == node.system_name {
                "Hub"
            } else {
                &node.class_label
            };
            let (detail, detail_color) = if node.eol {
                ("Under 4h", TOKENS.warning)
            } else {
                (node.effect_label.as_str(), TOKENS.text_muted)
            };
            [
                egui::RichText::new(&node.system_name).strong(),
                egui::RichText::new(class)
                    .font(TOKENS.typography.small_font())
                    .color(band),
                egui::RichText::new(detail)
                    .font(TOKENS.typography.small_font())
                    .color(detail_color),
            ]
            .map(|text| {
                egui::WidgetText::from(text).into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                )
            })
        })
        .collect();
    // Keep every text row on one line and let overflow scroll as a single chain.
    let min_card_width = labels
        .iter()
        .flatten()
        .map(|label| label.size().x)
        .fold(TOKENS.typography.small * 5.0, f32::max)
        .ceil();
    let frame_width = card_margin.sum().x + 2.0 * card_stroke.width;
    let width_with_connector = ui.available_width() + join_width;
    let cards_that_fit =
        (width_with_connector / (min_card_width + frame_width + join_width)) as usize;
    let visible_cards = nodes.len().min(cards_that_fit.clamp(1, 5));
    let card_width = (width_with_connector / visible_cards as f32 - join_width - frame_width)
        .max(min_card_width);
    egui::ScrollArea::horizontal()
        .id_salt("starmap_subway")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = connector_gap;
                for (index, (node, labels)) in nodes.iter().zip(labels).enumerate() {
                    if index > 0 {
                        let expiring = connectors.get(index - 1).is_some_and(|leg| leg.eol);
                        let (line, response) = ui.allocate_exact_size(
                            egui::vec2(connector_width, connector_gap),
                            egui::Sense::hover(),
                        );
                        let x = |fraction: f32| {
                            egui::pos2(line.left() + fraction * line.width(), line.center().y)
                        };
                        if expiring {
                            let stroke =
                                egui::Stroke::new(TOKENS.strip_connector_width, TOKENS.warning);
                            ui.painter().line_segment([x(0.0), x(0.35)], stroke);
                            ui.painter().line_segment([x(0.65), x(1.0)], stroke);
                            response.on_hover_text("Less than four hours remaining");
                        } else {
                            ui.painter().line_segment(
                                [x(0.0), x(1.0)],
                                egui::Stroke::new(
                                    TOKENS.strip_connector_width,
                                    TOKENS.cyan_telemetry,
                                ),
                            );
                            response.on_hover_text("Verified wormhole connection");
                        }
                    }
                    egui::Frame::new()
                        .fill(TOKENS.bg_deck)
                        .stroke(card_stroke)
                        .corner_radius(TOKENS.radius_control)
                        .inner_margin(card_margin)
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_width(card_width);
                                for label in labels {
                                    ui.label(label);
                                }
                            })
                        })
                        .response
                        .on_hover_text(format!(
                            "{} · {}\nJump mass: {}",
                            node.class_label,
                            node.effect_label,
                            node.mass.label()
                        ));
                }
            });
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
fn location_status(
    state: &AppState,
    graph: &UniverseGraph,
    link: waypoint_guard::LocationLink,
) -> LocationPill {
    let live_system_id = state
        .character_details
        .as_ready()
        .and_then(|details| details.location.as_ref().ok())
        .map(|location| location.solar_system_id)
        .filter(|id| *id > 0)
        .filter(|id| graph.index_of(*id).is_some());
    location_pill_kind(
        state.demo,
        state.active_character_id.is_some(),
        link,
        live_system_id,
    )
}

fn location_pill(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    location: LocationPill,
) {
    match location {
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
            tracing::info!("[STARMAP] live location step-up requested");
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
            "Vardis cannot send autopilot waypoints for this character until this EVE SSO scope is granted: {}. The map and jump planner are unaffected.",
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
                tracing::info!("[STARMAP] waypoint step-up re-authorize requested");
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
    let current = if destination {
        state.starmap.destination_system_id
    } else {
        state.starmap.origin_system_id
    };
    let caption = current
        .map(|_| format!("{label} · {}", system_name(graph, current)))
        .unwrap_or_else(|| format!("Choose {}", label.to_ascii_lowercase()));
    let button = ui.button(caption);
    egui::Popup::menu(&button)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            let (system_id, search) = if destination {
                (
                    &mut state.starmap.destination_system_id,
                    &mut state.starmap.destination_search,
                )
            } else {
                (
                    &mut state.starmap.origin_system_id,
                    &mut state.starmap.origin_search,
                )
            };
            state.text_input_focused |=
                widgets::search_box(ui, search, &format!("{label} name"), button.clicked());
            let hits = graph.search_by_name(search, 6);
            if hits.is_empty() && !search.trim().is_empty() {
                ui.label("No systems match that name.");
            }
            let preview_origin = (!destination && state.demo && search.trim().is_empty())
                .then(|| graph.index_of(DEMO_JUMP_ORIGIN))
                .flatten();
            for index in hits.into_iter().chain(preview_origin) {
                if let Some(node) = graph.node(index) {
                    if ui.button(node.name.as_str()).clicked() {
                        *system_id = Some(node.system_id);
                        search.clear();
                        tracing::debug!("[STARMAP] planner {label} set to {}", node.name);
                        ui.close();
                    }
                }
            }
        });
}

/// Capital jump planner: hull preset, skills, fuel
/// drafts, A* route over cyno-legal midpoints, and the
/// fatigue-chained leg table.
fn planner_card(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    picker: &StarPicker,
    sphere_origin: Option<u32>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.strong("Jump planner");
        endpoint_search(ui, state, graph, "Origin", false);
        endpoint_search(ui, state, graph, "Destination", true);
        let settings = ui.button("Jump settings");
        egui::Popup::from_toggle_button_response(&settings)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| planner_settings(ui, state));

        let ship = current_ship(state);
        let range_ly = ship.max_range_ly();
        let range_label = if state.starmap.show_range_sphere {
            sphere_origin
                .and_then(|index| graph.node(index))
                .map(|node| format!("{} · {range_ly:.2} ly", node.name))
                .unwrap_or_else(|| format!("{range_ly:.2} ly"))
        } else {
            format!("{range_ly:.2} ly")
        };
        ui.label(widgets::numeric_text(range_label))
            .on_hover_text("Maximum jump range in light-years");
        let can_plan = state.starmap.origin_system_id.is_some()
            && state.starmap.destination_system_id.is_some();
        state.starmap.invalidate_route_if_stale();
        if ui
            .add_enabled(can_plan, egui::Button::new("Plan route"))
            .on_disabled_hover_text("Choose an origin and a destination to plan.")
            .clicked()
        {
            run_plan(state, graph, picker, &ship);
        }
    });
    if let Some(message) = &state.starmap.route_message {
        ui.colored_label(TOKENS.warning, message.as_str());
    }
    if let Some(route) = &state.starmap.route {
        route_table(ui, state, graph, route);
    }
}

fn planner_settings(ui: &mut egui::Ui, state: &mut AppState) {
    egui::ScrollArea::vertical()
        .max_height(TOKENS.starmap_canvas_min_height)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Hull");
                for (index, preset) in JumpPreset::ALL.iter().enumerate() {
                    ui.selectable_value(&mut state.starmap.preset_index, index, preset.label);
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
            });
            ui.horizontal_wrapped(|ui| {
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
            });
            ui.horizontal_wrapped(|ui| {
                let bonus_label = ui.label("Ship fuel bonus %");
                let bonus_response = ui
                    .add(
                        egui::DragValue::new(&mut state.starmap.fuel_bonus_percent)
                            .speed(0.5)
                            .range(0.0..=99.0),
                    )
                    .labelled_by(bonus_label.id);
                state.text_input_focused |= bonus_response.has_focus();
            });
            ui.checkbox(&mut state.starmap.show_range_sphere, "Show range spheres");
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

// ---- Haul plan (#695) ----

/// Thousands-grouped number with at most two decimals, for the haul
/// plan's inputs. A bare eight-digit mass would read like an identifier.
fn haul_number(value: f64) -> String {
    let whole = widgets::format_count(value.trunc() as i64);
    let cents = ((value - value.trunc()).abs() * 100.0).round() as i64;
    match cents {
        0 => whole,
        c if c % 10 == 0 => format!("{whole}.{}", c / 10),
        c => format!("{whole}.{c:02}"),
    }
}

/// One labelled number input on a single row.
fn haul_field(
    ui: &mut egui::Ui,
    focused: &mut bool,
    label: &str,
    value: &mut f64,
    suffix: &str,
    hint: &str,
) -> bool {
    let mut edited = false;
    ui.horizontal(|ui| {
        let caption = ui.label(
            egui::RichText::new(label)
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let speed = (*value * 0.02).max(1.0);
            let mut response = ui
                .add(
                    egui::DragValue::new(value)
                        .range(0.0..=1.0e15)
                        .speed(speed)
                        .suffix(suffix)
                        .custom_formatter(|v, _| haul_number(v))
                        .custom_parser(|text| text.replace([',', ' '], "").parse().ok()),
                )
                .labelled_by(caption.id);
            if !hint.is_empty() {
                response = response.on_hover_text(hint);
            }
            *focused |= response.has_focus();
            edited = response.changed();
        });
    });
    edited
}

fn haul_caption(ui: &mut egui::Ui, text: &str) {
    ui.add_space(TOKENS.spacing_item_y);
    ui.label(
        egui::RichText::new(text)
            .font(TOKENS.typography.body_font())
            .strong()
            .color(TOKENS.text_primary),
    );
}

/// A pick list of places. Returns the place chosen this frame.
fn haul_place(ui: &mut egui::Ui, state: &AppState, label: &str, current: i64) -> Option<i64> {
    let caption = ui.label(
        egui::RichText::new(label)
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
    );
    let places = &state.hauling.places;
    let shown = places
        .iter()
        .find(|place| place.station == current)
        .map_or("Choose a place", |place| place.name.as_str());
    let mut chosen = None;
    egui::ComboBox::from_id_salt(("haul_place", label))
        .selected_text(shown)
        .width(ui.available_width())
        .truncate()
        .show_ui(ui, |ui| {
            for place in places {
                let text = if place.open {
                    place.name.clone()
                } else {
                    format!("{} · access not verified", place.name)
                };
                if ui
                    .selectable_label(place.station == current, text)
                    .clicked()
                {
                    chosen = Some(place.station);
                }
            }
        })
        .response
        .labelled_by(caption.id);
    chosen
}

fn haul_inputs(ui: &mut egui::Ui, state: &mut AppState, sheet: Option<&HaulSheet>) {
    use crate::app::hauling::{Action, Source, Travel};
    use crate::exploration::hauling::HoldKind;
    use crate::exploration::router::RouteMode;

    let mut focused = false;
    let now = state.now_utc().timestamp();
    ui.horizontal(|ui| {
        ui.selectable_value(&mut state.hauling.source, Source::Goods, "Goods");
        ui.selectable_value(
            &mut state.hauling.source,
            Source::Courier,
            "Courier package",
        );
    });
    if let Some(place) = haul_place(ui, state, "Deliver to", state.hauling.destination) {
        state.hauling.destination = place;
    }
    match state.hauling.source {
        Source::Goods => {
            for (what, detail) in sheet.map(|s| s.cargo.as_slice()).unwrap_or_default() {
                ui.label(widgets::numeric_text(what).color(TOKENS.text_primary));
                ui.label(widgets::numeric_text(detail).color(TOKENS.text_muted));
            }
            // Offered only when something in the plan sits assembled.
            // Until it is ticked those units keep their assembled size.
            if sheet.is_some_and(|s| s.repackable)
                && ui
                    .checkbox(
                        &mut state.hauling.repackage,
                        "Repackage assembled items first",
                    )
                    .on_hover_text(
                        "Plan assembled items at their packaged size. The plan then holds only if you repackage them before loading.",
                    )
                    .changed()
            {
                tracing::debug!("[STARMAP] haul plan repackaging choice changed");
            }
            if state.hauling.goods.is_empty() {
                ui.label(
                    egui::RichText::new("Tick moves in a Pantry station plan, then Plan haul.")
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            }
            ui.checkbox(&mut state.hauling.owned, "Stock I already own");
            if !state.hauling.owned {
                haul_field(
                    ui,
                    &mut focused,
                    "Cost at the pickup",
                    &mut state.hauling.pickup_price,
                    " ISK",
                    "What all of the goods cost where you collect them",
                );
            }
            haul_field(
                ui,
                &mut focused,
                "Local price",
                &mut state.hauling.local_price,
                " ISK",
                                "What all of the goods cost at this destination. Used only when no fresh market read covers them. Cleared when the destination changes.",
            );
        }
        Source::Courier => {
            if let Some(place) = haul_place(ui, state, "Collect from", state.hauling.courier.pickup)
            {
                state.hauling.courier.pickup = place;
            }
            let terms = &mut state.hauling.courier;
            haul_field(
                ui,
                &mut focused,
                "Package volume",
                &mut terms.volume_m3,
                " m³",
                "",
            );
            haul_field(
                ui,
                &mut focused,
                "Collateral",
                &mut terms.collateral,
                " ISK",
                "",
            );
            haul_field(ui, &mut focused, "Reward", &mut terms.reward, " ISK", "");
            if haul_field(
                ui,
                &mut focused,
                "Hours to deliver",
                &mut terms.hours,
                " h",
                "Time left on the contract as you read it now. The due time is fixed when you type it and counts down from then. Zero checks no deadline.",
            ) {
                // Any edit fixes the due time afresh from this moment.
                terms.anchored = None;
            }
            if let Some((_, due)) = terms.anchored {
                let left = due - now;
                ui.label(
                    widgets::numeric_text(if left >= 0 {
                        format!(
                            "Due in {} · fixed when typed",
                            crate::app::hauling::format_spare(left)
                        )
                    } else {
                        format!(
                            "Due {} ago · fixed when typed",
                            crate::app::hauling::format_span(-left)
                        )
                    })
                    .color(if left >= 0 {
                        TOKENS.text_muted
                    } else {
                        TOKENS.negative
                    }),
                );
            }
        }
    }

    haul_caption(ui, "Hauler");
    let hull = state
        .hauling
        .hull
        .and_then(|kind| state.hauling.hulls.iter().find(|h| h.kind == kind))
        .map_or("Custom hull", |h| h.name.as_str())
        .to_string();
    let caption = ui.label(
        egui::RichText::new("Hull")
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
    );
    let mut picked = None;
    egui::ComboBox::from_id_salt("haul_hull")
        .selected_text(hull)
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            for hull in &state.hauling.hulls {
                if ui
                    .selectable_label(state.hauling.hull == Some(hull.kind), &hull.name)
                    .clicked()
                {
                    picked = Some(hull.kind);
                }
            }
        })
        .response
        .labelled_by(caption.id);
    if let Some(kind) = picked {
        state.hauling.action = Some(Action::Hull(kind));
    }
    haul_field(
        ui,
        &mut focused,
        "Cargo hold",
        &mut state.hauling.cargo_m3,
        " m³",
        "The hold size your fit shows in game. Skills, rigs and expanders are not applied here.",
    );
    ui.collapsing("Specialized holds", |ui| {
        for (kind, value) in HoldKind::SPECIAL
            .into_iter()
            .zip(state.hauling.special_m3.iter_mut())
        {
            haul_field(ui, &mut focused, kind.label(), value, " m³", "");
        }
    });

    haul_caption(ui, "Route");
    ui.horizontal(|ui| {
        for travel in Travel::ALL {
            ui.selectable_value(&mut state.hauling.travel, travel, travel.label());
        }
    });
    match state.hauling.travel {
        Travel::Gates => {
            ui.horizontal(|ui| {
                for mode in [
                    RouteMode::Shortest,
                    RouteMode::Safest,
                    RouteMode::LessSecure,
                ] {
                    ui.selectable_value(&mut state.hauling.mode, mode, mode.label());
                }
            });
            let mut mass = state.hauling.mass_kg as f64;
            haul_field(
                ui,
                &mut focused,
                "Hull mass",
                &mut mass,
                " kg",
                "Checked against each wormhole's jump mass limit",
            );
            state.hauling.mass_kg = mass as i64;
        }
        Travel::JumpDrive => {
            ui.label(
                egui::RichText::new("Uses the ship set in the Star Map jump planner.")
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
            haul_field(
                ui,
                &mut focused,
                "Fuel price",
                &mut state.hauling.fuel_price,
                " ISK",
                "Price of one unit of jump fuel",
            );
        }
    }
    let mut seconds = state.hauling.jump_secs as f64;
    haul_field(ui, &mut focused, "Seconds a jump", &mut seconds, " s", "");
    state.hauling.jump_secs = (seconds as i64).clamp(1, 3_600);
    let mut minutes = state.hauling.stop_mins as f64;
    haul_field(ui, &mut focused, "Minutes a stop", &mut minutes, " min", "");
    state.hauling.stop_mins = (minutes as i64).clamp(0, 600);
    haul_field(
        ui,
        &mut focused,
        "Value of an hour",
        &mut state.hauling.hour_value,
        " ISK",
        "What an hour of your time is worth to you. Zero leaves time out of the comparison.",
    );
    ui.checkbox(
        &mut state.hauling.from_destination,
        "Start at the destination",
    );
    ui.horizontal(|ui| {
        let caption = ui.label(
            egui::RichText::new("Avoid")
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
        let entry = ui
            .add(
                egui::TextEdit::singleline(&mut state.hauling.avoid_entry)
                    .hint_text("System name")
                    .desired_width(TOKENS.typography.small * 11.0),
            )
            .labelled_by(caption.id);
        focused |= entry.has_focus();
        let entered = entry.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ui
            .button("Add")
            .on_hover_text("Never route through this system")
            .clicked()
            || entered
        {
            state.hauling.action = Some(Action::Avoid);
        }
    });
    let mut dropped = None;
    ui.horizontal_wrapped(|ui| {
        for (system, name) in &state.hauling.avoided {
            if ui
                .small_button(format!("{name} ×"))
                .on_hover_text(format!("Stop avoiding {name}"))
                .clicked()
            {
                dropped = Some(*system);
            }
        }
    });
    if let Some(system) = dropped {
        state.hauling.avoid.remove(&system);
    }
    state.text_input_focused |= focused;
}

type HaulSheet = crate::app::hauling::Sheet;

fn haul_ledger(ui: &mut egui::Ui, title: &str, ledger: &crate::app::hauling::Ledger) {
    widgets::card(ui, |ui| {
        ui.label(
            egui::RichText::new(title)
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
        let color = match ledger.good {
            Some(true) => TOKENS.positive,
            Some(false) => TOKENS.warning,
            None => TOKENS.text_primary,
        };
        ui.label(
            egui::RichText::new(&ledger.headline)
                .font(TOKENS.typography.body_font())
                .strong()
                .color(color),
        );
        egui::Grid::new(("haul_ledger", title))
            .num_columns(2)
            .spacing([TOKENS.typography.small * 2.0, TOKENS.spacing_item_y])
            .show(ui, |ui| {
                for (label, value) in &ledger.rows {
                    ui.label(
                        egui::RichText::new(label)
                            .font(TOKENS.typography.small_font())
                            .color(TOKENS.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(widgets::numeric_text(value).color(TOKENS.text_primary));
                    });
                    ui.end_row();
                }
            });
        for caveat in &ledger.caveats {
            ui.label(
                egui::RichText::new(caveat)
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
        }
    });
}

fn haul_trip(ui: &mut egui::Ui, trip: &crate::app::hauling::TripSheet) {
    widgets::card(ui, |ui| {
        ui.label(
            widgets::numeric_text(&trip.title)
                .strong()
                .color(TOKENS.text_primary),
        );
        // How full the holds are on this trip.
        let (bar, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), TOKENS.bar_height),
            egui::Sense::hover(),
        );
        let radius = egui::CornerRadius::same(TOKENS.radius_control);
        ui.painter().rect_filled(bar, radius, TOKENS.bg_input);
        let mut filled = bar;
        filled.set_width(bar.width() * trip.fill.clamp(0.0, 1.0));
        ui.painter()
            .rect_filled(filled, radius, TOKENS.cyan_telemetry);
        for load in &trip.loads {
            ui.horizontal(|ui| {
                ui.label(widgets::numeric_text(&load.what).color(TOKENS.text_primary));
                ui.label(widgets::numeric_text(&load.volume).color(TOKENS.brass_sight));
                ui.label(
                    egui::RichText::new(format!("{} · from {}", load.hold, load.from))
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            });
        }
        for (step, leg) in trip.legs.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{}. {}", step + 1, leg.what))
                        .font(TOKENS.typography.body_font())
                        .color(TOKENS.text_primary),
                );
                if leg.shortcut {
                    widgets::badge(ui, "Wormhole", TOKENS.warning_bg, TOKENS.warning);
                }
            });
            ui.label(
                widgets::numeric_text(format!(
                    "{} · {} · {} · {} · {}",
                    leg.route, leg.jumps, leg.time, leg.aboard, leg.fuel
                ))
                .color(TOKENS.text_muted),
            );
        }
    });
}

fn haul_result(ui: &mut egui::Ui, state: &mut AppState, sheet: Option<&HaulSheet>) {
    let Some(sheet) = sheet else {
        widgets::empty_panel(ui, "Working out the plan...");
        return;
    };
    for block in &sheet.blocks {
        egui::Frame::new()
            .fill(TOKENS.negative_bg)
            .corner_radius(egui::CornerRadius::same(TOKENS.radius_control))
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    egui::RichText::new(block)
                        .font(TOKENS.typography.body_font())
                        .color(TOKENS.negative),
                );
            });
    }
    for doubt in &sheet.doubts {
        ui.label(
            egui::RichText::new(doubt)
                .font(TOKENS.typography.body_font())
                .color(TOKENS.warning),
        );
    }
    for (station, name, said) in &sheet.docking {
        let mut ticked = *said;
        if ui
            .checkbox(&mut ticked, format!("I can dock at {name}"))
            .on_hover_text("Your own confirmation. Vardis does not check it.")
            .changed()
        {
            if ticked {
                state.hauling.docking.insert(*station);
            } else {
                state.hauling.docking.remove(station);
            }
            tracing::debug!("[STARMAP] haul plan docking confirmation changed");
        }
    }
    // What the pilot must do for the plan to hold. Never muted.
    for condition in &sheet.conditions {
        ui.label(
            egui::RichText::new(condition)
                .font(TOKENS.typography.body_font())
                .color(TOKENS.warning),
        );
    }
    for note in &sheet.notes {
        ui.label(
            egui::RichText::new(note)
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
    }
    if !sheet.tiles.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for (label, value) in &sheet.tiles {
                widgets::metric_tile(ui, label, value, TOKENS.brass_sight);
            }
        });
    }
    if let Some(ledger) = &sheet.comparison {
        haul_ledger(ui, "Haul or buy locally", ledger);
    }
    if let Some(ledger) = &sheet.courier {
        haul_ledger(ui, "Courier contract", ledger);
    }
    for trip in &sheet.trips {
        haul_trip(ui, trip);
    }
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !sheet.itinerary.is_empty(),
                egui::Button::new("Copy itinerary"),
            )
            .on_hover_text(
                "The verdict, every restriction, and each trip, load and leg as plain text",
            )
            .clicked()
        {
            ui.ctx().copy_text(sheet.itinerary.clone());
            tracing::debug!("[STARMAP] haul itinerary copied");
        }
        if !sheet.multibuy.is_empty()
            && ui
                .button("Copy Multibuy list")
                .on_hover_text("The same goods as a list to buy at the destination instead")
                .clicked()
        {
            ui.ctx().copy_text(sheet.multibuy.clone());
            tracing::debug!("[STARMAP] haul fallback list copied");
        }
        if sheet.unlisted > 0 {
            ui.label(
                egui::RichText::new(format!(
                    "{} lines without a name left out of the list",
                    sheet.unlisted
                ))
                .font(TOKENS.typography.small_font())
                .color(TOKENS.warning),
            );
        }
    });
}

/// Haul plan panel (#695): how many trips a move or a courier package
/// takes in a given hold, what each leg carries, and whether hauling
/// beats buying at the destination. Every string comes resolved from
/// `crate::app::hauling`: identifiers are state keys here, never text.
/// Drawing it starts no request and touches no storage.
pub fn show_haul_plan(ui: &mut egui::Ui, state: &mut AppState) {
    use crate::app::hauling::Action;
    use crate::exploration::hauling::Verdict;

    let outcome = state.hauling.outcome.clone();
    let sheet = outcome.as_deref().map(|outcome| &outcome.sheet);
    ui.horizontal(|ui| {
        widgets::section_title(ui, "Haul plan");
        if let Some(sheet) = sheet {
            let (bg, fg) = match sheet.verdict {
                Verdict::Feasible => (TOKENS.positive_bg, TOKENS.positive),
                Verdict::Unverified => (TOKENS.warning_bg, TOKENS.warning),
                Verdict::Blocked => (TOKENS.negative_bg, TOKENS.negative),
            };
            widgets::badge(ui, &sheet.headline, bg, fg);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Back to map").clicked() {
                state.hauling.open = false;
                tracing::debug!("[STARMAP] haul plan closed");
            }
            if ui.button("Clear plan").clicked() {
                state.hauling.action = Some(Action::Clear);
            }
            if state.demo && ui.button("Load example").clicked() {
                state.hauling.action = Some(Action::Example);
            }
            if let Some(sheet) = sheet {
                widgets::provenance_popover(ui, "Haul plan assumptions", &sheet.assumptions);
            }
        });
    });
    if let Some(notice) = &state.hauling.notice {
        ui.colored_label(TOKENS.warning, notice);
    }
    ui.separator();
    let rail = (TOKENS.typography.small * 26.0).min(ui.available_width() * 0.4);
    let height = ui.available_height();
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(rail, height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("haul_inputs")
                    .auto_shrink([false, false])
                    .show(ui, |ui| haul_inputs(ui, state, sheet));
            },
        );
        ui.separator();
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("haul_result")
                    .auto_shrink([false, false])
                    .show(ui, |ui| haul_result(ui, state, sheet));
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use waypoint_guard::LocationLink;

    /// #695: an assembled hull is never silently planned at its
    /// packaged size. The panel shows both sizes, offers the choice only
    /// when there is one, and states the requirement once it is taken.
    #[test]
    fn haul_feasibility_panel_shows_assembled_sizes_and_the_repackaging_condition() {
        use crate::app::hauling::{bundled_reference, refresh, GoodsRow, World};
        use crate::names::FittingTypes;
        use egui_kittest::{kittest::Queryable, Harness};
        use std::collections::HashMap;

        const RIFTER: i64 = 587;
        let graph = crate::starmap::UniverseGraph::shared_bundled().unwrap();
        let types = FittingTypes::with_reference(
            &HashMap::new(),
            &HashMap::new(),
            HashMap::from([(RIFTER, 2_500.0)]),
        )
        .unwrap();
        let mut names = crate::names::NameResolver::new();
        for (id, name) in [
            (60_003_760, "Jita IV - Moon 4 - Caldari Navy Assembly Plant"),
            (60_008_494, "Amarr VIII (Oris) - Emperor Family Academy"),
        ] {
            names.insert_with_category(id, name.into(), "station".into());
        }
        let mut state = AppState::new(true);
        state.hauling.open_moves(
            60_003_760,
            [GoodsRow {
                kind: RIFTER,
                units: 3,
                station: 60_008_494,
                assembled: 2,
            }],
        );
        state.hauling.cargo_m3 = 7_500.0;
        state.hauling.mass_kg = 13_000_000;
        let mut h = Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .build_ui_state(
                |ui, state| {
                    crate::ui::theme::apply(ui.ctx());
                    let world = World {
                        graph: &graph,
                        names: &names,
                        types: &types,
                        picker: None,
                        reference: bundled_reference(),
                    };
                    refresh(state, &world);
                    show_haul_plan(ui, state);
                },
                state,
            );
        h.run_steps(2);
        // Two assembled hulls do not fit a hold sized for packaged ones.
        h.get_by_label("Blocked");
        h.get_by_label("2 × Rifter · assembled");
        h.get_by_label("1 × Rifter");
        let shown = |h: &Harness<'_, AppState>, part: &str| {
            h.query_all_by_label_contains(part).next().is_some()
        };
        // Both sizes are on the row, and the note says which is used.
        assert!(shown(&h, " each · 2,500 m³ packaged · at Amarr VIII"));
        assert!(shown(
            &h,
            "2 × Rifter sit assembled in the hangar and are planned at "
        ));
        assert!(h.query_by_label("Feasible · 1 trip").is_none());
        // Only the pilot's own statement plans them packaged, and the
        // requirement then stands on the panel.
        h.get_by_label("Repackage assembled items first").click();
        h.run_steps(3);
        assert!(h.state().hauling.repackage);
        h.get_by_label("Feasible · 1 trip");
        // On the cargo row and on the trip's load, with no "assembled".
        assert_eq!(h.query_all_by_label("3 × Rifter").count(), 2);
        assert!(!shown(&h, "Rifter · assembled"));
        assert!(shown(
            &h,
            "Repackage 2 × Rifter before loading. They are planned at 2,500 m³ each, not the "
        ));
        assert!(!shown(&h, "sit assembled in the hangar"));
    }

    #[test]
    fn demo_pulse_uses_the_fixture_clock_across_frames() {
        let state = AppState::new(true);
        let expected = (state.now_utc().timestamp_millis() % 20_000) as f32 / 1000.0;
        assert_eq!(demo_pulse_seconds(&state), Some(expected));
        assert_eq!(demo_pulse_seconds(&AppState::new(false)), None);
    }

    #[test]
    fn resting_workspace_camera_is_exact_across_frame_intervals() {
        let graph = UniverseGraph::shared_bundled().unwrap();
        let initial = star_map_wgpu::workspace_camera(&graph);
        let mut camera = initial;
        for millis in 1..=100 {
            camera.update(millis as f32 / 1000.0);
            assert_eq!(camera.target, initial.target, "idle drift at {millis} ms");
        }
    }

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
