//! Trip risk panel: three routes, their odds, and where the
//! danger sits along the chosen one.

use super::tokens::TOKENS;
use crate::app::state::AppState;
use crate::app::trip_risk::{as_route, Choice};
use crate::starmap::trip_risk::{one_in, Hull, Plan, TripRisk};
use crate::starmap::UniverseGraph;

const STRIP_HEIGHT: f32 = 56.0;
/// Bar heights run on a log scale between these chances.
const FLOOR: f64 = 1e-6;
const CEILING: f64 = 0.1;

const ABOUT: &str = "Fitted on public loss records and jump counts. It counts ships killed by other \
players at stargates. It leaves out losses at stations, in fights the pilot joined, and in declared \
wars. Which hulls pass each gate is not public, so the odds for one hull carry a range. A camp that \
opened this week may not show yet, so the cautious end is wider on safe-looking trips.";

fn severity(chance: f64) -> egui::Color32 {
    if chance >= 1.0 / 300.0 {
        TOKENS.danger
    } else if chance >= 1.0 / 3_000.0 {
        TOKENS.warning
    } else {
        TOKENS.positive
    }
}

fn jumps(plan: &Plan) -> String {
    match plan.legs.len() {
        1 => "1 jump".to_string(),
        n => format!("{n} jumps"),
    }
}

fn same_path(a: &Plan, b: &Plan) -> bool {
    a.legs
        .iter()
        .map(|leg| leg.system_id)
        .eq(b.legs.iter().map(|leg| leg.system_id))
}

pub(super) fn show(ui: &mut egui::Ui, state: &mut AppState, graph: &UniverseGraph) {
    let from = graph.resolve_system(&state.exploration_route_origin);
    let to = graph.resolve_system(&state.exploration_route_destination);
    let (Some(from), Some(to)) = (from, to) else {
        return;
    };
    let Some(table) = TripRisk::shared().filter(|_| from != to) else {
        return;
    };
    let now = state.now_utc().timestamp();
    // Only capitals are barred from some gates. For any other hull no plan
    // means no gate path, and the route finder above already says so.
    if state.trip_risk.hull != Hull::Capital
        && state.trip_risk.plans(graph, from, to, now).is_none()
    {
        return;
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            TOKENS.brass_sight,
            egui::RichText::new("Trip risk").strong(),
        )
        .on_hover_text(ABOUT);
        let source = if state.trip_risk.counts_apply(now) {
            "History and recent public counts".to_string()
        } else if state.trip_risk.in_flight {
            "Getting public counts…".to_string()
        } else {
            format!("History to {}", table.trained_to)
        };
        ui.colored_label(TOKENS.text_muted, source);
    });
    inputs(ui, state);
    state.trip_risk.wanted = true;
    let Some(plans) = state.trip_risk.plans(graph, from, to, now) else {
        ui.colored_label(
            TOKENS.warning,
            "No gate route outside high security for a capital ship",
        );
        return;
    };
    let only_one = same_path(&plans.fastest, &plans.best) && same_path(&plans.best, &plans.safest);
    if only_one {
        let plan = &plans.best;
        ui.label(format!(
            "Fastest route is also the safest: {}, {}, {:.0} min",
            one_in(plan.odds.mid),
            jumps(plan),
            plan.minutes
        ));
    }
    ui.horizontal_wrapped(|ui| {
        for choice in Choice::ALL.into_iter().filter(|_| !only_one) {
            let plan = choice.of(&plans);
            let text = format!(
                "{}\n{}\n{} · {:.0} min",
                choice.label(),
                one_in(plan.odds.mid),
                jumps(plan),
                plan.minutes
            );
            let picked = state.trip_risk.choice == choice;
            if ui
                .add(
                    egui::Button::selectable(
                        picked,
                        egui::RichText::new(text).monospace().color(if picked {
                            TOKENS.text_primary
                        } else {
                            TOKENS.text_muted
                        }),
                    )
                    .min_size(egui::vec2(150.0, 58.0)),
                )
                .clicked()
            {
                state.trip_risk.choice = choice;
                tracing::debug!("[STARMAP] trip risk choice {}", choice.label());
            }
        }
    });
    let plan = state.trip_risk.choice.of(&plans);
    strip(ui, plan, graph);
    ui.horizontal_wrapped(|ui| {
        if let Some(worst) = plan.worst() {
            if let Some(name) = graph.system_name(worst.system_id) {
                ui.label(format!("Highest at {name}, {}", one_in(worst.odds.mid)));
            }
        }
        ui.colored_label(
            TOKENS.text_muted,
            format!(
                "Trip range {} to {}",
                one_in(plan.odds.high),
                one_in(plan.odds.low)
            ),
        )
        .on_hover_text(ABOUT);
        if ui.button("Use this route").clicked() {
            let route = as_route(plan);
            state.invalidate_gate_route();
            state.exploration_route_result = Some(route);
            tracing::info!("[STARMAP] trip risk route used jumps={}", plan.legs.len());
        }
    });
}

fn inputs(ui: &mut egui::Ui, state: &mut AppState) {
    ui.horizontal_wrapped(|ui| {
        let mut hull = state.trip_risk.hull;
        let caption = ui.label("Ship");
        egui::ComboBox::from_id_salt("trip-risk-ship")
            .selected_text(hull.label())
            .show_ui(ui, |ui| {
                for option in Hull::ALL {
                    ui.selectable_value(&mut hull, option, option.label());
                }
            })
            .response
            .labelled_by(caption.id);
        state.trip_risk.set_hull(hull);
        for (label, value) in [
            ("Cargo", &mut state.trip_risk.cargo_m),
            ("Ship value", &mut state.trip_risk.ship_m),
            ("An hour is worth", &mut state.trip_risk.hour_m),
        ] {
            let caption = ui.label(label);
            let input = ui
                .add(
                    egui::DragValue::new(value)
                        .range(0.0..=1_000_000.0)
                        .speed(5.0)
                        .max_decimals(0)
                        .suffix(" M ISK"),
                )
                .labelled_by(caption.id);
            state.text_input_focused |= input.has_focus();
        }
        let hour = &mut state.trip_risk.depart_hour;
        let text = |h: Option<u32>| match h {
            None => "Now".to_string(),
            Some(h) => format!("{h:02}:00 EVE"),
        };
        let caption = ui.label("Leave");
        egui::ComboBox::from_id_salt("trip-risk-leave")
            .selected_text(text(*hour))
            .show_ui(ui, |ui| {
                ui.selectable_value(hour, None, text(None));
                for h in 0..24 {
                    ui.selectable_value(hour, Some(h), text(Some(h)));
                }
            })
            .response
            .labelled_by(caption.id);
    });
}

/// One bar per entered system in travel order. Height is the
/// chance on a log scale, so a quiet system still shows.
fn strip(ui: &mut egui::Ui, plan: &Plan, graph: &UniverseGraph) {
    if plan.legs.is_empty() {
        return;
    }
    let width = ui.available_width().min(760.0);
    let (area, response) =
        ui.allocate_exact_size(egui::vec2(width, STRIP_HEIGHT), egui::Sense::hover());
    let summary = format!(
        "Chance of loss along {}, highest {}",
        jumps(plan),
        plan.worst()
            .map_or_else(String::new, |w| one_in(w.odds.mid))
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &summary));
    let painter = ui.painter_at(area);
    painter.hline(
        area.x_range(),
        area.bottom() - 0.5,
        egui::Stroke::new(1.0, TOKENS.stroke_hairline),
    );
    let pitch = area.width() / plan.legs.len() as f32;
    let gap = if pitch > 6.0 { 2.0 } else { 0.5 };
    let hovered = response
        .hover_pos()
        .map(|p| ((p.x - area.left()) / pitch) as usize);
    for (i, leg) in plan.legs.iter().enumerate() {
        let level = (leg.odds.mid.max(FLOOR) / FLOOR).ln() / (CEILING / FLOOR).ln();
        let top = area.bottom() - (level.clamp(0.04, 1.0) as f32) * (area.height() - 4.0);
        let left = area.left() + pitch * i as f32;
        let bar = egui::Rect::from_min_max(
            egui::pos2(left + gap / 2.0, top),
            egui::pos2(left + pitch - gap / 2.0, area.bottom() - 1.0),
        );
        let ink = severity(leg.odds.mid);
        let ink = if hovered == Some(i) {
            ink
        } else {
            ink.gamma_multiply(0.75)
        };
        painter.rect_filled(bar, 1.0, ink);
    }
    if let Some(leg) = hovered.and_then(|i| plan.legs.get(i)) {
        if let Some(name) = graph.system_name(leg.system_id) {
            response.on_hover_text(format!("{name} · {}", one_in(leg.odds.mid)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets;
    use egui_kittest::{kittest::Queryable, Harness};

    fn harness<'a>(state: AppState, graph: &'a UniverseGraph) -> Harness<'a, AppState> {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .build_ui_state(
                move |ui, state| {
                    crate::ui::theme::apply(ui.ctx());
                    widgets::card(ui, |ui| show(ui, state, graph));
                },
                state,
            );
        harness.run_steps(2);
        harness
    }

    fn trip(from: &str, to: &str) -> AppState {
        let mut state = AppState::new(true);
        state.exploration_route_origin = from.to_string();
        state.exploration_route_destination = to.to_string();
        state
    }

    #[test]
    fn three_routes_show_odds_and_the_worst_system() {
        let graph = UniverseGraph::bundled().unwrap();
        let mut h = harness(trip("Jita", "Amarr"), &graph);
        for choice in Choice::ALL {
            h.get_by_label_contains(choice.label());
        }
        h.get_by_label_contains("Highest at ");
        h.get_by_label_contains("Trip range 1 in ");
        h.get_by_label_contains("History to ");
        h.get_by_label_contains("Fastest").click();
        h.run_steps(2);
        assert_eq!(h.state().trip_risk.choice, Choice::Fastest);
        h.get_by_label("Use this route").click();
        h.run_steps(2);
        let route = h.state().exploration_route_result.as_ref().unwrap();
        assert_eq!(route.system_ids.first(), Some(&30_000_142));
        assert_eq!(route.system_ids.last(), Some(&30_002_187));
    }

    #[test]
    fn one_route_is_not_offered_three_times() {
        let graph = UniverseGraph::bundled().unwrap();
        let mut h = harness(trip("Jita", "Perimeter"), &graph);
        h.get_by_label_contains("Fastest route is also the safest: 1 in ");
        assert!(h.query_by_label_contains("Best trade").is_none());
        h.get_by_label("Use this route").click();
        h.run_steps(2);
        let route = h.state().exploration_route_result.as_ref().unwrap();
        assert_eq!(route.system_ids.len(), 2);
    }

    #[test]
    fn no_gate_path_hides_the_panel_but_a_barred_capital_can_be_swapped() {
        let graph = UniverseGraph::bundled().unwrap();
        let h = harness(trip("Jita", "Sentinel MZ"), &graph);
        assert!(h.query_by_label("Trip risk").is_none());
        assert!(!h.state().trip_risk.wanted);
        let mut state = trip("Jita", "Amarr");
        state.trip_risk.set_hull(Hull::Capital);
        let h = harness(state, &graph);
        h.get_by_label("No gate route outside high security for a capital ship");
        h.get_by_label("Ship");
        assert!(h.query_by_label("Use this route").is_none());
    }

    #[test]
    fn nothing_shows_until_both_ends_are_known() {
        let graph = UniverseGraph::bundled().unwrap();
        for (from, to) in [("Jita", ""), ("Jita", "Jita"), ("nowhere", "Amarr")] {
            let h = harness(trip(from, to), &graph);
            assert!(h.query_by_label_contains("Best trade").is_none());
            assert!(!h.state().trip_risk.wanted);
        }
    }
}
