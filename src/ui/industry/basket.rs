//! Controls and drill-down for a single Industry snapshot.
use super::{widgets, AppState, ChainNode, DagGraph, Report, TOKENS};
use crate::app::basket::{Selection, HUBS};
use crate::trade_calculator::sales_tax_rate;

fn stamp(time: i64) -> String {
    chrono::DateTime::from_timestamp(time, 0)
        .map(|v| v.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "Time unknown".into())
}

pub(super) fn controls(
    ui: &mut egui::Ui,
    state: &mut AppState,
    tree: &ChainNode,
    graph: &DagGraph,
) {
    let mut hub = state.basket.hub;
    if state.basket.open {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Build basket");
            let station = ui.label("Station");
            if state.demo {
                ui.label(hub.name);
            } else {
                egui::ComboBox::from_id_salt("quote_station")
                    .selected_text(hub.name)
                    .show_ui(ui, |ui| {
                        for choice in HUBS {
                            ui.selectable_value(&mut hub, choice, choice.name);
                        }
                    })
                    .response
                    .labelled_by(station.id);
            }
            if let Some(region) = crate::app::state::market_region_name(hub.destination.region) {
                ui.label(region);
            }
        });
    }
    if !state.demo
        && state.basket.selection.as_ref().is_none_or(|s| {
            s.hub != hub
                || s.product != tree.type_id
                || s.quantity != tree.quantity_required
                || s.release != state.sde_release
        })
    {
        state.basket.select(Selection {
            hub,
            product: tree.type_id,
            quantity: tree.quantity_required,
            release: state.sde_release.clone(),
            types: graph.node_weights().map(|n| n.type_id).collect(),
        });
    }
    if !state.basket.open {
        return;
    }
    let now = state.now_utc().timestamp();
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        if state.demo {
            ui.label("Demo · bundled quotes only");
        } else {
            let label = if state.basket.loading() {
                "Refreshing basket…"
            } else {
                "Refresh basket"
            };
            if ui
                .add_enabled(!state.basket.loading(), egui::Button::new(label))
                .clicked()
            {
                state.basket.refresh();
                ui.ctx().request_repaint();
            }
            ui.label(format!("{} types", graph.node_count()));
        }
        changed |= ui
            .checkbox(&mut state.basket.use_stock, "Use my free station stock")
            .changed();
        if let Some(message) = state.basket.error {
            ui.colored_label(TOKENS.warning, message);
        }
    });
    if state.basket.use_stock {
        if let Some(at) = state
            .active_character_id
            .and_then(|id| state.pantry.as_ready()?.observed.get(&id))
        {
            ui.label(format!(
                "Stock observed {} · excludes fitted, protected and reserved units",
                stamp(*at)
            ));
        }
    }
    egui::CollapsingHeader::new("Fees and assumptions").show(ui, |ui| {
        changed |= assumption_controls(ui, state);
    });
    if changed {
        state.basket.assumptions_at = Some(now);
        tracing::debug!("[INDUSTRY] basket assumptions changed");
    }
    let fees = state.basket_fees();
    let source = if state.basket.override_skills {
        "Manual skills"
    } else if state.skills.is_ready() {
        "Pilot skills"
    } else {
        ui.colored_label(
            TOKENS.warning,
            "Skills unavailable · enter skill levels under Fees and assumptions",
        );
        return;
    };
    ui.label(egui::RichText::new(format!(
        "{source} · Accounting {} · Tax {:.3}% · Broker {:.2}% + SCC {:.2}% · Advanced Broker Relations {} · {} relists",
        fees.accounting_level,sales_tax_rate(fees.accounting_level)*100.,fees.broker_percent,fees.scc_percent,fees.advanced_broker_relations,fees.relists))
        .font(TOKENS.typography.small_font()).color(TOKENS.text_muted));
}

fn assumption_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    let loaded = state.basket_fees();
    ui.horizontal_wrapped(|ui| {
        for (label, hint, draft) in [
            (
                "Facility tax (%)",
                "Charged on the job value. Every NPC station charges 0.25%. A structure's owner sets their own rate.",
                &mut state.basket.facility_percent,
            ),
            (
                "Structure job cost bonus (%)",
                "Reduces the cost index only. Raitaru 3%, Azbel 4%, Sotiyo 5%, NPC station 0%.",
                &mut state.basket.structure_bonus_percent,
            ),
        ] {
            let label = ui.label(label).on_hover_text(hint);
            let response = ui
                .add(
                    egui::TextEdit::singleline(draft)
                        .desired_width(TOKENS.typography.body * 4.),
                )
                .labelled_by(label.id);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
        }
        if ui
            .checkbox(&mut state.basket.override_skills, "Override skill levels")
            .changed()
        {
            state.basket.fees = loaded;
            changed = true;
        }
    });
    ui.horizontal_wrapped(|ui| {
        let mut broker = loaded.broker_percent;
        for (label, rate) in [
            ("Broker (%)", &mut broker),
            ("SCC (%)", &mut state.basket.fees.scc_percent),
        ] {
            let label = ui.label(label);
            changed |= ui
                .add(egui::DragValue::new(rate).range(0.0..=100.0).speed(0.05))
                .labelled_by(label.id)
                .changed();
        }
        if broker != loaded.broker_percent {
            state.basket.fees.broker_percent = broker;
            state.basket.broker_entered = true;
            tracing::debug!("[INDUSTRY] broker rate entered by hand");
        }
        let fees = &mut state.basket.fees;
        let label = ui.label("Relists");
        changed |= ui
            .add(egui::DragValue::new(&mut fees.relists).range(0..=20))
            .labelled_by(label.id)
            .changed();
        if state.basket.override_skills {
            for (label, level) in [
                ("Accounting", &mut fees.accounting_level),
                (
                    "Advanced Broker Relations",
                    &mut fees.advanced_broker_relations,
                ),
            ] {
                let label = ui.label(label);
                changed |= ui
                    .add(egui::DragValue::new(level).range(0..=5))
                    .labelled_by(label.id)
                    .changed();
            }
        }
    });
    ui.label("Job fee = job value × (cost index less the structure bonus + facility tax + 4% Secure Commerce Commission (SCC) surcharge). The job value is an estimate: replacement asks for the materials an unresearched blueprint needs, where EVE uses its own adjusted prices. Alpha clones pay 0.25% more.");
    ui.label("Broker and SCC here are for market orders. Station defaults are 3% broker less 0.3% per Broker Relations level, and 0% SCC. Standings can lower the broker rate further, so enter your own if it differs.");
    ui.label("Each relist assumes the entire unsold batch at the same price. Each listing or change costs at least 100 ISK. Stock costs the proceeds forgone by selling it now.");
    ui.label("Quantities use the best loaded blueprint efficiency or unresearched defaults.");
    if let Some(at) = state.basket.pilot_data_at {
        ui.label(format!("Pilot data loaded {}", stamp(at)));
    }
    if let Some(at) = state.basket.assumptions_at {
        ui.label(format!("Inputs edited {}", stamp(at)));
    }
    ui.label(format!("Catalogue · {}", state.sde_release));
    changed
}

pub(super) fn details(
    ui: &mut egui::Ui,
    state: &mut AppState,
    report: &Report,
    name_for: &dyn Fn(i64) -> String,
) {
    let now = state.now_utc().timestamp();
    ui.horizontal_wrapped(|ui| {
        if let Some(winner) = report.winner {
            ui.colored_label(TOKENS.brass_sight, format!("Lower cost · {winner}"));
        } else {
            ui.colored_label(TOKENS.warning, "Comparison incomplete");
        }
        for cause in &report.exclusions {
            ui.colored_label(TOKENS.warning, *cause);
        }
    });
    if report.relist_risk {
        ui.colored_label(TOKENS.danger, "One relist erases the margin");
    }
    ui.horizontal_wrapped(|ui| {
        for (label, value) in [
            ("Cash now", report.cash),
            ("Stock opportunity cost", report.opportunity),
            ("Job fees", report.job_fees),
            ("Build", report.build),
            ("Buy finished", report.buy_finished),
            ("Sell now", report.immediate.map(|p| p.net)),
            ("Listed net", report.listed.map(|p| p.net)),
        ] {
            if let Some(value) = value {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(label)
                            .font(TOKENS.typography.small_font())
                            .color(TOKENS.text_muted),
                    );
                    ui.label(widgets::numeric_text(widgets::format_isk(value)));
                    ui.add_space(TOKENS.spacing_item_x);
                });
            }
        }
    });
    if let Some(p) = report.listed {
        ui.label(format!(
            "Listing scenario at bid value · tax {} · broker {} · SCC {} · relists {}",
            widgets::format_isk(p.tax),
            widgets::format_isk(p.broker),
            widgets::format_isk(p.scc),
            widgets::format_isk(p.relist)
        ));
    }
    let snapshot = state.basket.snapshot.as_deref();
    let selected = state
        .basket
        .drill
        .filter(|id| report.lines.iter().any(|l| l.kind == *id))
        .or_else(|| {
            report
                .lines
                .iter()
                .find(|l| l.issue.is_none())
                .or(report.lines.first())
                .map(|l| l.kind)
        });
    let mut drill = selected;
    egui::ScrollArea::vertical()
        .id_salt("basket_lines")
        .max_height(TOKENS.typography.body * 12.)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for line in &report.lines {
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut drill, Some(line.kind), name_for(line.kind));
                    let unit = if line.units == 1 { "unit" } else { "units" };
                    ui.label(widgets::numeric_text(format!("{} {unit}", line.units)));
                    if line.owned > 0 || line.bought > 0 {
                        ui.label(format!("Owned {} · Buy {}", line.owned, line.bought));
                    } else if line.bid.wanted > 0 {
                        ui.label("Output");
                    } else {
                        ui.label("Build alternative");
                    }
                    if let Some(reason) = line.issue {
                        ui.colored_label(TOKENS.warning, reason);
                    }
                    if line.ask.filled > 0 {
                        ui.label(widgets::numeric_text(format!(
                            "{} at {} {} · {}",
                            line.ask.filled,
                            line.ask.levels_consumed,
                            if line.ask.levels_consumed == 1 {
                                "level"
                            } else {
                                "levels"
                            },
                            widgets::format_isk(line.ask.total_cost)
                        )));
                    }
                    if line.missing > 0
                        && matches!(
                            line.issue,
                            Some("Ask shortfall" | "Bid shortfall" | "Job value lacks depth")
                        )
                    {
                        ui.colored_label(TOKENS.danger, format!("{} unfilled", line.missing));
                    }
                    if let Some(book) = snapshot
                        .and_then(|s| s.books.get(&line.kind))
                        .filter(|b| b.observed_at > 0)
                    {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} · {}/{} pages",
                                stamp(book.observed_at),
                                book.pages,
                                book.expected
                            ))
                            .font(TOKENS.typography.small_font())
                            .color(TOKENS.text_muted),
                        );
                    }
                });
            }
        });
    state.basket.drill = drill;
    if let Some(line) = report.lines.iter().find(|l| Some(l.kind) == drill) {
        let dest = state.basket.hub.destination;
        if let Some(book) = snapshot.and_then(|s| s.book(dest, line.kind, now).ok()) {
            let quantity = if line.bought > 0 {
                line.bought
            } else {
                line.units
            };
            crate::ui::bookmap::show(
                ui,
                &name_for(line.kind),
                &book.orders,
                dest.station,
                line.kind,
                quantity,
            );
            ui.label(format!(
                "Order depth valid until {}",
                stamp(book.expires_at)
            ));
        }
    }
}
