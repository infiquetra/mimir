//! Today's plan on the Command Deck: a short list of steps to take in the
//! game, best first, with what each should earn and why. Advice only; the
//! pilot places every order and installs every job.
use super::{
    corporation::{line_exposes_raw_id, sanitize_eve_text},
    tokens::TOKENS,
    widgets,
};
use crate::{
    app::{
        basket::HUBS,
        daily_plan::{Ready, FRESH_SECS},
        state::AppState,
    },
    daily_plan::{Limit, Line, Step},
    names::{FittingTypes, NameResolver},
};

/// What the tests on past market days say about these numbers.
const HONEST: &str = "Expected profit is what similar choices really earned when replayed \
on real Jita order books from January and March 2025, not today's paper margin. A single \
order can still sell slowly or lose money. Ganks and other players reacting to you are not \
counted. Builds assume a station next to the market and cash that can move between your \
pilots. Standings and structure bonuses are not counted, so your fees may be lower.";

fn item(id: i64, types: Option<&FittingTypes>, resolver: &NameResolver) -> String {
    types
        .and_then(|t| t.lookup_by_id(id))
        .map(|t| sanitize_eve_text(&t.name))
        .or_else(|| resolver.cached(id).map(sanitize_eve_text))
        .filter(|s| !s.is_empty() && !line_exposes_raw_id(s))
        .unwrap_or_else(|| "Unknown Item".into())
}

fn verb(step: &Step) -> (&'static str, &'static str) {
    match step {
        Step::Cancel { .. } => ("Cancel", "Take this order down"),
        Step::Reprice { .. } => ("Change price", "Modify the open order"),
        Step::List { .. } => ("List", "Post a sell order for what is in the hangar"),
        Step::Bid { .. } => ("Buy", "Post a buy order"),
        Step::Build { .. } => ("Build", "Buy the materials and install the job"),
        Step::Haul {
            homeward: false, ..
        } => ("Haul out", "Buy here now, list at the other hub"),
        Step::Haul { homeward: true, .. } => ("Haul home", "Buy at the other hub, list here"),
    }
}

/// Prices as the game wants them typed.
fn price(value: f64) -> String {
    let whole = value.trunc() as i64;
    let cents = ((value - whole as f64) * 100.0).round() as i64;
    if cents == 0 {
        widgets::format_count(whole)
    } else {
        format!("{}.{cents:02}", widgets::format_count(whole))
    }
}

/// How many and at what price.
fn amount(line: &Line) -> String {
    let each = |units: i64, at: f64| format!("{} at {}", widgets::format_count(units), price(at));
    match &line.step {
        Step::Cancel { .. } => String::new(),
        Step::Reprice { price: at, .. } => format!("to {}", price(*at)),
        Step::List { price, units } | Step::Bid { price, units } => each(*units, *price),
        Step::Haul { units, price, .. } => each(*units, *price),
        Step::Build { runs, units, .. } => {
            let runs_label = if *runs == 1 { "run" } else { "runs" };
            if runs == units {
                format!("{} {runs_label}", widgets::format_count(*runs))
            } else {
                format!(
                    "{} {runs_label}, {} units",
                    widgets::format_count(*runs),
                    widgets::format_count(*units)
                )
            }
        }
    }
}

/// Whole ISK: cents would claim more than an estimate knows.
fn whole(value: f64) -> String {
    widgets::format_count(value.round() as i64)
}

fn count(value: f64) -> String {
    if value >= 10.0 {
        widgets::format_count(value.round() as i64)
    } else {
        format!("{value:.1}")
    }
}

/// The reason in a few words.
fn why(line: &Line) -> String {
    let r = &line.reason;
    let rivals = match r.competitors {
        0 => "no rivals".to_owned(),
        1 => "1 rival".to_owned(),
        n => format!("{n} rivals"),
    };
    let sells = format!("sells {}/day", count(r.sells_per_day));
    match &line.step {
        Step::Cancel { .. } if r.margin <= 0.0 => "no longer pays".into(),
        Step::Cancel { .. } => "better uses for the money".into(),
        Step::Reprice { .. } => format!("beaten on price · {rivals}"),
        Step::List { .. } => format!("{sells} · {rivals}"),
        _ => format!(
            "{:.0}% · {sells} · {rivals} · {:.0} days",
            r.margin * 100.0,
            r.days.max(1.0)
        ),
    }
}

/// Materials to buy for one build, for the hover text.
fn shopping(line: &Line, types: Option<&FittingTypes>, resolver: &NameResolver) -> Option<String> {
    let Step::Build {
        materials,
        fee,
        days,
        ..
    } = &line.step
    else {
        return None;
    };
    let mut out = String::from("Buy from sell orders:\n");
    for (id, units, cost) in materials {
        out.push_str(&format!(
            "{} {} · {}\n",
            widgets::format_count(*units),
            item(*id, types, resolver),
            widgets::format_isk(*cost)
        ));
    }
    out.push_str(&format!(
        "Job fee {} · {days:.0} days",
        widgets::format_isk(*fee)
    ));
    Some(out)
}

pub fn show(
    ui: &mut egui::Ui,
    app: &mut AppState,
    types: Option<&FittingTypes>,
    resolver: &NameResolver,
) {
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Today's plan");
        widgets::provenance_popover(ui, "Today's plan", HONEST);
        if app.demo {
            widgets::badge(
                ui,
                "Demo · March 2025 prices",
                TOKENS.bg_brass_tint,
                TOKENS.brass_sight,
            );
        }
        if ui.button("Back to dashboard").clicked() {
            app.daily_plan.open = false;
            tracing::debug!("[UI] closed today's plan");
        }
    });
    controls(ui, app);
    if app.daily_plan.loading() {
        ui.add(egui::ProgressBar::new(app.daily_plan.progress()).text(
            "Reading your pilots and the market · the first plan of the day takes a few minutes",
        ));
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(250));
    }
    if let Some(notice) = app.daily_plan.notice {
        ui.colored_label(TOKENS.warning, notice);
    }
    let now = app.now_utc().timestamp();
    let demo = app.demo;
    let Some(ready) = &mut app.daily_plan.ready else {
        if !app.daily_plan.loading() {
            ui.colored_label(
                TOKENS.text_muted,
                "What to buy, build, haul and list today, for all your pilots together.",
            );
        }
        return;
    };
    if !demo && now - ready.at > FRESH_SECS {
        ui.colored_label(
            TOKENS.warning,
            "Prices are over an hour old · make a new plan",
        );
    }
    summary(ui, ready);
    for gap in &ready.gaps {
        ui.colored_label(TOKENS.warning, sanitize_eve_text(gap));
    }
    if ready.missing > 0 {
        ui.colored_label(
            TOKENS.text_muted,
            format!("{} market lookups did not answer", ready.missing),
        );
    }
    if ready.plan.lines.is_empty() {
        ui.label("Nothing here earns enough today. Your open orders can stay as they are.");
        return;
    }
    steps(ui, ready, types, resolver);
}

fn controls(ui: &mut egui::Ui, app: &mut AppState) {
    let waiting = app.daily_plan.loading();
    let p = &mut app.daily_plan;
    let mut focused = false;
    ui.horizontal_wrapped(|ui| {
        let label = ui.label("Minutes");
        focused |= ui
            .add(
                egui::DragValue::new(&mut p.minutes)
                    .range(5.0..=480.0)
                    .speed(1.0)
                    .max_decimals(0),
            )
            .labelled_by(label.id)
            .on_hover_text("How long you want to play today")
            .has_focus();
        let label = ui.label("Home market");
        egui::ComboBox::from_id_salt("daily_plan_hub")
            .selected_text(p.hub.system)
            .show_ui(ui, |ui| {
                for hub in HUBS {
                    ui.selectable_value(&mut p.hub, hub, hub.system);
                }
            })
            .response
            .labelled_by(label.id);
        let label = ui.label("Trip to");
        egui::ComboBox::from_id_salt("daily_plan_trip")
            .selected_text(p.trip.map_or("No trip", |hub| hub.system))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut p.trip, None, "No trip");
                for hub in HUBS.into_iter().filter(|hub| *hub != p.hub) {
                    ui.selectable_value(&mut p.trip, Some(hub), hub.system);
                }
            })
            .response
            .labelled_by(label.id)
            .on_hover_text("One round trip today, only used when the load pays for the time");
        let label = ui.label("Cargo m³");
        focused |= ui
            .add(
                egui::DragValue::new(&mut p.hold_m3)
                    .range(100.0..=1_200_000.0)
                    .speed(100.0)
                    .max_decimals(0),
            )
            .labelled_by(label.id)
            .on_hover_text("Room in the ship you haul with")
            .has_focus();
        if ui
            .add_enabled(!waiting, egui::Button::new("Make today's plan"))
            .clicked()
        {
            p.requested = true;
            tracing::debug!("[UI] today's plan requested");
        }
    });
    app.text_input_focused |= focused;
}

fn summary(ui: &mut egui::Ui, ready: &Ready) {
    let plan = &ready.plan;
    ui.horizontal_wrapped(|ui| {
        let tone = if plan.profit > 0.0 {
            TOKENS.positive
        } else {
            TOKENS.text_primary
        };
        widgets::metric_tile(
            ui,
            "Expected profit",
            &format!("{} ISK", whole(plan.profit)),
            tone,
        );
        widgets::metric_tile(
            ui,
            "Cash to put in",
            &format!("{} ISK", whole(plan.cash.max(0.0))),
            TOKENS.text_primary,
        );
        widgets::metric_tile(
            ui,
            "Your time",
            &format!("{:.0} min", plan.minutes.max(1.0)),
            TOKENS.text_primary,
        );
        let held = match plan.holding_back {
            Limit::None => "Good ideas",
            Limit::Cash => "Cash",
            Limit::Minutes => "Minutes",
            Limit::OrderSlots => "Order slots",
            Limit::JobSlots => "Job slots",
        };
        widgets::metric_tile(ui, "More of this would earn more", held, TOKENS.brass_sight);
    });
}

fn steps(
    ui: &mut egui::Ui,
    ready: &mut Ready,
    types: Option<&FittingTypes>,
    resolver: &NameResolver,
) {
    let many = ready.names.len() > 1;
    let trip = ready.trip.map(|hub| hub.system);
    egui::ScrollArea::both()
        .id_salt("daily_plan_steps")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            egui::Grid::new("daily_plan_grid")
                .striped(true)
                .num_columns(if many { 7 } else { 6 })
                .show(ui, |ui| {
                    ui.label("");
                    for title in ["Do", "Item", "How much", "Profit (ISK)"] {
                        ui.colored_label(TOKENS.text_muted, title);
                    }
                    if many {
                        ui.colored_label(TOKENS.text_muted, "Pilot");
                    }
                    ui.colored_label(TOKENS.text_muted, "Why");
                    ui.end_row();
                    for (index, line) in ready.plan.lines.iter().enumerate() {
                        let name = item(line.type_id, types, resolver);
                        let (verb, hint) = verb(&line.step);
                        let mut done = ready.done.contains(&index);
                        let tick = ui.checkbox(&mut done, "");
                        tick.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::Role::CheckBox,
                                true,
                                done,
                                format!("Done: {verb} {name}"),
                            )
                        });
                        if tick.changed() {
                            if done {
                                ready.done.insert(index);
                            } else {
                                ready.done.remove(&index);
                            }
                        }
                        let ink = if done {
                            TOKENS.text_muted
                        } else {
                            TOKENS.text_primary
                        };
                        let hint = match (&line.step, trip) {
                            (
                                Step::Haul {
                                    homeward: false, ..
                                },
                                Some(to),
                            ) => {
                                format!("Buy here now, list in {to}")
                            }
                            (Step::Haul { homeward: true, .. }, Some(from)) => {
                                format!("Buy in {from}, list here")
                            }
                            _ => hint.to_owned(),
                        };
                        ui.colored_label(ink, verb).on_hover_text(hint);
                        let link = ui
                            .add(
                                egui::Label::new(egui::RichText::new(&name).color(ink))
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_text("Click to copy the name");
                        if link.clicked() {
                            ui.ctx().copy_text(name.clone());
                        }
                        let much = ui.label(widgets::numeric_text(amount(line)).color(ink));
                        if let Some(list) = shopping(line, types, resolver) {
                            much.on_hover_text(list);
                        }
                        // Listing and repricing collect money already counted.
                        let earns = matches!(
                            line.step,
                            Step::Bid { .. } | Step::Build { .. } | Step::Haul { .. }
                        );
                        if earns {
                            ui.label(widgets::numeric_text(whole(line.profit)).color(if done {
                                ink
                            } else {
                                TOKENS.positive
                            }));
                        } else {
                            ui.label("");
                        }
                        if many {
                            let pilot = ready.names.get(&line.pilot).map_or("", String::as_str);
                            ui.colored_label(ink, sanitize_eve_text(pilot));
                        }
                        ui.colored_label(TOKENS.text_muted, why(line));
                        ui.end_row();
                    }
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_plan::Reason;

    #[test]
    fn lines_read_as_plain_steps() {
        let line = Line {
            type_id: 34,
            pilot: 1,
            step: Step::Bid {
                price: 1234.5,
                units: 1000,
            },
            profit: 1.0,
            cash: 1.0,
            minutes: 1.0,
            reason: Reason {
                margin: 0.124,
                sells_per_day: 41.6,
                competitors: 1,
                days: 5.0,
                ..Reason::default()
            },
        };
        assert_eq!(amount(&line), "1,000 at 1,234.50");
        assert_eq!(why(&line), "12% · sells 42/day · 1 rival · 5 days");
        let cancel = Line {
            step: Step::Cancel { order: 7 },
            reason: Reason::default(),
            ..line
        };
        assert_eq!(why(&cancel), "no longer pays");
    }
}
