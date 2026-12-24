//! Shared route evidence and the per-connection mass worksheet. Both
//! workspaces use this panel. No map records enter the local notebook.
use super::tokens::TOKENS;
use crate::{
    app::{chain::Status, state::AppState},
    daemon::fsevents_logs::JumpVerdict,
    exploration::{
        rolling::Draft,
        router::{RouteVia, RouterEdge},
        wanderer::{
            transport::{valid_map, Error},
            Exclusion, Snapshot,
        },
    },
    starmap::UniverseGraph,
};

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, secret: bool) -> bool {
    let caption = ui.label(label);
    let mut output = egui::TextEdit::singleline(value)
        .password(secret)
        .char_limit(if secret { 2048 } else { 36 })
        .desired_width(TOKENS.typography.body * 16.0)
        .show(ui);
    // A password mask alone still leaves undo history in the egui context.
    output.state.clear_undoer();
    output.state.store(ui.ctx(), output.response.id);
    output.response.response.labelled_by(caption.id).has_focus()
}

fn controls(ui: &mut egui::Ui, state: &mut AppState) {
    let chain = &mut state.chain;
    let (caption, ink) = match chain.status {
        Status::Ready => ("Wanderer · Read only", TOKENS.cyan_telemetry),
        Status::Connecting => ("Checking shared map", TOKENS.brass_sight),
        Status::Disconnected => ("Wanderer · Disconnected", TOKENS.text_muted),
        Status::Forgotten => ("Key removed from keyring", TOKENS.text_muted),
        Status::KeyUnavailable => ("Keyring unavailable or key missing", TOKENS.warning),
        Status::Failed(Error::Revoked) => {
            ("Access revoked · Shared routes cleared", TOKENS.warning)
        }
        Status::Failed(Error::Throttled) => {
            ("Wanderer rate limited · Try again later", TOKENS.warning)
        }
        Status::Failed(Error::Unsupported) => (
            "Incomplete or unsupported map · Shared routes cleared",
            TOKENS.warning,
        ),
        Status::Failed(_) => ("Wanderer offline · Shared routes cleared", TOKENS.warning),
    };
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(ink, egui::RichText::new(caption).strong());
        let map = &state.chain.map;
        if state.chain.pending.is_some() && valid_map(map) {
            ui.colored_label(
                TOKENS.text_muted,
                format!("Map {}…{}", &map[..4], &map[32..]),
            );
        }
        if state.chain.pending.is_some() && ui.button("Disconnect").clicked() {
            state.withdraw_chain(Status::Disconnected);
        }
    });
    if state.chain.pending.is_none() {
        if state.active_character().is_none() {
            ui.label("Select a pilot to authorize a shared map.");
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let chain = &mut state.chain;
            state.text_input_focused |= field(ui, "Map UUID", &mut chain.map, false);
            state.text_input_focused |= field(ui, "Map key", &mut chain.key, true);
            ui.add_enabled_ui(valid_map(&chain.map), |ui| {
                if ui.button("Connect read only").clicked() {
                    chain.connect = true;
                }
                if ui.button("Forget key").clicked() {
                    chain.forget = true;
                }
            });
        });
        let note = if cfg!(target_os = "macos") {
            "wanderer.ltd · Apple Keychain only. Leave the key blank to reuse this pilot’s saved key."
        } else {
            "wanderer.ltd · System keychain only. Leave the key blank to reuse this pilot’s saved key."
        };
        ui.colored_label(TOKENS.text_muted, note);
    }
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState, graph: &UniverseGraph) {
    if state.demo && state.active_chain_edges().is_empty() && state.exploration_snapshot.is_none() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        let label = if state.demo {
            "Chain evidence & rolling mass"
        } else {
            "Wanderer & rolling mass"
        };
        ui.toggle_value(&mut state.chain.open, label);
        if !state.demo && !state.chain.open {
            match state.chain.status {
                Status::Ready => {
                    ui.colored_label(TOKENS.cyan_telemetry, "Shared map active");
                }
                Status::Failed(_) => {
                    ui.colored_label(TOKENS.warning, "Shared map unavailable");
                }
                _ => {}
            }
        }
    });
    if !state.chain.open {
        return;
    }
    if !state.demo {
        controls(ui, state);
        let note = match state.chain.verdict {
            JumpVerdict::Direct => "Single jump corroborated · No automatic links",
            JumpVerdict::Blocked => "Ambiguous transit blocked · No automatic links",
            JumpVerdict::Unconfirmed => "Transit unconfirmed · No automatic links",
        };
        ui.colored_label(TOKENS.text_muted, note);
    }
    let now = state.now_utc().timestamp();
    let snapshot = state.shared_snapshot(now).cloned();
    evidence(ui, state, graph, snapshot.as_ref(), now);
}

fn age(at: Option<i64>, now: i64) -> String {
    at.filter(|t| *t <= now).map_or_else(
        || "Age unknown".into(),
        |t| format!("{} min ago", now.saturating_sub(t) / 60),
    )
}

fn endpoints(graph: &UniverseGraph, from: i64, to: i64) -> String {
    format!(
        "{} / {}",
        graph.system_name(from).unwrap_or("Unknown system"),
        graph.system_name(to).unwrap_or("Unknown system")
    )
}

fn draft(state: &AppState, edge: &RouterEdge) -> Draft {
    let kind = state.exploration.as_ready().and_then(|data| {
        let code = edge
            .paired_forward_code
            .as_ref()
            .or(edge.wormhole_code.as_ref())?;
        let [index] = data.reference.variants_for_code(code)? else {
            return None;
        };
        data.reference.types.get(*index)
    });
    Draft::new(
        kind.and_then(|k| k.raw_total_mass_kg),
        edge.effective_max_jump_mass_kg()
            .or_else(|| kind?.raw_jump_mass_kg.map(|n| n as i64)),
    )
}

fn line(
    ui: &mut egui::Ui,
    graph: &UniverseGraph,
    edge: &RouterEdge,
    now: i64,
    selected: &mut Option<RouterEdge>,
) {
    let (source, color) = if edge.shared_limit.is_some() {
        ("Wanderer", TOKENS.brass_sight)
    } else if edge.public_key.is_some() {
        ("EVE-Scout", TOKENS.cyan_telemetry)
    } else {
        ("Notebook", TOKENS.text_primary)
    };
    let names = endpoints(graph, edge.from_id, edge.to_id);
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(color, format!("{source} · {}", age(edge.observed_at, now)));
        if let (Some(limit),Some(deadline)) = (edge.shared_limit,edge.eligible_until) {
            ui.colored_label(TOKENS.text_muted,
                format!("{} or smaller · {} min left",limit.label(),(deadline-now+59)/60))
                .on_hover_text("Largest supported route class and remaining report lifetime. Confirm mass and lifetime in game.");
        }
        if ui
            .selectable_label(selected.as_ref() == Some(edge), format!("Roll · {names}"))
            .clicked()
        {
            *selected = if selected.as_ref() == Some(edge) {
                None
            } else {
                Some(edge.clone())
            };
        }
    });
}

/// The same read-only evidence presentation is used by headless fixtures.
pub fn evidence(
    ui: &mut egui::Ui,
    state: &mut AppState,
    graph: &UniverseGraph,
    snapshot: Option<&Snapshot>,
    now: i64,
) {
    let mut existing = state.active_chain_edges().to_vec();
    existing.extend(state.public_edges(now));
    existing.retain(|e| e.verified && !e.is_expired(now));
    let mut links = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut selected = state.chain.roll.take();
    ui.separator();
    ui.colored_label(
        TOKENS.brass_sight,
        egui::RichText::new("Connection evidence").strong(),
    );
    egui::ScrollArea::vertical()
        .id_salt("chain-evidence")
        .max_height(TOKENS.typography.body * 10.0)
        .show(ui, |ui| {
            for edge in &existing {
                let key = (edge.from_id.min(edge.to_id), edge.from_id.max(edge.to_id));
                if seen.insert(key) {
                    line(ui, graph, edge, now, &mut selected);
                    links.push(edge);
                }
            }
            if let Some(snapshot) = snapshot {
                ui.colored_label(
                    TOKENS.text_muted,
                    "Wanderer · Paired signatures only · Confirm in game",
                );
                if snapshot.duplicates > 0 {
                    ui.colored_label(
                        TOKENS.text_muted,
                        format!("Duplicate reports combined · {}", snapshot.duplicates),
                    );
                }
                for report in &snapshot.reports {
                    match report.eligible(graph, &existing, now) {
                        Ok(pair) => {
                            line(ui, graph, &pair[0], now, &mut selected);
                            links.push(&pair[0]);
                            if report.reduced {
                                ui.colored_label(
                                    TOKENS.warning,
                                    "Reduced mass · Account for prior traffic",
                                );
                            }
                        }
                        Err(reason) => {
                            let label = match reason {
                                Exclusion::Duplicate => "Already charted",
                                Exclusion::Conflicting => "Conflicting reports",
                                Exclusion::Unverified => "Unverified link",
                                Exclusion::Restricted => "Restricted link",
                                Exclusion::Expired => "Expired report",
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.colored_label(TOKENS.warning, format!("Wanderer · {label}"));
                                ui.colored_label(
                                    TOKENS.text_muted,
                                    format!(
                                        "{} · {}",
                                        endpoints(graph, report.from, report.to),
                                        age(report.observed, now)
                                    ),
                                );
                            });
                        }
                    }
                }
            }
            if links.is_empty() {
                ui.colored_label(
                    TOKENS.text_muted,
                    "No eligible connections · Gates remain available",
                );
            }
        });
    state.chain.budgets.retain(|(e, _)| links.contains(&e));
    if let Some(edge) = selected.filter(|e| links.contains(&e)) {
        ui.strong(format!(
            "Rolling mass · {}",
            endpoints(graph, edge.from_id, edge.to_id)
        ));
        if !state.chain.budgets.iter().any(|(e, _)| *e == edge) {
            let values = draft(state, &edge);
            state.chain.budgets.push((edge.clone(), values));
        }
        if let Some((_, budget)) = state.chain.budgets.iter_mut().find(|(e, _)| *e == edge) {
            state.text_input_focused |= ui
                .push_id(("rolling", edge.from_id, edge.to_id), |ui| {
                    super::rolling::show(ui, budget)
                })
                .inner;
        }
        state.chain.roll = Some(edge);
    }
}

pub(super) fn comparison(ui: &mut egui::Ui, state: &AppState, graph: &UniverseGraph) {
    let Some(route) = &state.exploration_route_result else {
        return;
    };
    if !route
        .steps
        .iter()
        .any(|s| s.via == Some(RouteVia::SharedWormhole))
    {
        if state.chain.status == Status::Ready {
            ui.label("Same route without Wanderer");
        }
        return;
    }
    let Some(ids) = &route.without_shared else {
        ui.colored_label(TOKENS.warning, "No eligible route without Wanderer");
        return;
    };
    let before = ids.len().saturating_sub(1);
    ui.colored_label(
        TOKENS.brass_sight,
        format!(
            "{} jumps with Wanderer · {before} without · Confirm in game",
            route.jumps()
        ),
    );
    if let Some(names) = ids
        .iter()
        .map(|id| graph.system_name(*id))
        .collect::<Option<Vec<_>>>()
    {
        ui.colored_label(
            TOKENS.text_muted,
            format!("Without Wanderer · {}", names.join(" > ")),
        );
    }
}
