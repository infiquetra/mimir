//! Dashboard session planner. The offline example lives in its own state and
//! cannot dispatch actions to the shell.
use super::{
    corporation::{line_exposes_raw_id, sanitize_eve_text},
    tokens::TOKENS,
    widgets,
};
use crate::{
    app::{
        basket::HUBS,
        coverage::denied,
        deadlines::{name, Cause},
        session::{self, Action, Basis, Candidate, Planner, Report, Step},
        state::{AppState, StepUpRequest, View},
    },
    fitting::DogmaCatalogue,
    names::{sde::Sde, FittingTypes, NameResolver},
    storage::coverage::Source,
};

fn item(types: &FittingTypes, kind: i64) -> String {
    types
        .lookup_by_id(kind)
        .map(|t| sanitize_eve_text(&t.name))
        .filter(|s| !s.is_empty() && !line_exposes_raw_id(s))
        .unwrap_or_else(|| "Unknown item".into())
}
/// What a colony review step looks at. An extractor expiry keeps
/// its own name; a forecast visit names the stall it is for.
fn review_subject(cause: Option<Cause>) -> &'static str {
    match cause {
        None | Some(Cause::Expiry) => "extractor",
        Some(Cause::Starvation) => "colony (factory starves)",
        Some(Cause::Overflow) => "colony (storage overflows)",
    }
}

fn stamp(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|d| d.format("%d %b %H:%M UTC").to_string())
        .unwrap_or_else(|| "Undated".into())
}

pub fn show(
    ui: &mut egui::Ui,
    app: &mut AppState,
    sde: &Sde,
    resolver: &NameResolver,
    catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
) {
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "What can I finish tonight?");
        if ui.button("Back to dashboard").clicked() {
            app.session.open = false;
            app.session.example = None;
            tracing::debug!("[UI] closed session planner");
        }
    });
    let Some((types, dogma)) = catalogues else {
        ui.colored_label(
            TOKENS.warning,
            "Waiting for local fitting data · no personal estimate",
        );
        return;
    };
    if let Some(fictional) = &mut app.session.example {
        let mut leave = false;
        ui.horizontal_wrapped(|ui| {
            widgets::badge(
                ui,
                "Fictional example · offline",
                TOKENS.bg_brass_tint,
                TOKENS.brass_sight,
            );
            ui.checkbox(&mut fictional.session.hide_quotes, "Remove market page");
            leave = ui.button("Return to my fit").clicked();
        });
        panel(
            ui,
            fictional,
            sde,
            &NameResolver::default(),
            types,
            dogma,
            true,
        );
        if leave {
            app.session.example = None
        }
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Try fictional example").clicked() {
            app.session.example = session::example(types, sde, dogma).map(Box::new);
            if app.session.example.is_none() {
                app.session.notice = Some("Example unavailable · check local fitting data")
            }
            tracing::debug!("[UI] opened offline session example");
        }
        ui.colored_label(
            TOKENS.text_muted,
            "Offline preview · nothing saved automatically",
        );
    });
    if !app.demo && app.active_character_id.is_some() {
        library(ui, app, types);
    }
    let p = &mut app.session;
    if p.goal.parts.is_empty() {
        widgets::card(ui, |ui| {
            let label = ui.label("Paste a fit · EFT or Ship DNA");
            let response = ui
                .add(
                    egui::TextEdit::multiline(&mut p.paste)
                        .id_salt(("session_fit", app.demo, app.active_character_generation))
                        // Leave a sentinel byte so oversized pastes fail instead
                        // of accepting the first 64 KiB as a complete fit.
                        .char_limit(65537)
                        .desired_width(f32::INFINITY)
                        .desired_rows(4)
                        .hint_text("[Rifter, Scout]\nDamage Control II"),
                )
                .labelled_by(label.id);
            app.text_input_focused |= response.has_focus();
            if ui.button("Check requirements offline").clicked() {
                p.notice = p.import(types).err();
            }
        });
    } else if ui.button("Paste another fit").clicked() {
        p.goal = Default::default();
        p.current = None;
        p.reset_inputs();
    }
    if let Some(note) = p.notice {
        ui.colored_label(TOKENS.warning, note);
    }
    if !p.goal.parts.is_empty() {
        panel(ui, app, sde, resolver, types, dogma, false)
    }
}

fn library(ui: &mut egui::Ui, app: &mut AppState, types: &FittingTypes) {
    let mut selected = None;
    let p = &mut app.session;
    ui.horizontal_wrapped(|ui| {
        if ui.button("Reload goals").clicked() {
            p.action = Some(Action::List)
        }
        for saved in &p.saved {
            let goal = &saved.prior.goal;
            let h = session::hub(goal.station).map_or("Unknown station", |h| h.system);
            ui.push_id(saved.id, |ui| {
                let title = format!(
                    "{} · {h} · {}",
                    item(types, goal.hull),
                    stamp(saved.prior.at)
                );
                if ui
                    .selectable_label(p.current == Some(saved.id), title)
                    .clicked()
                {
                    selected = Some(saved.id)
                }
            });
        }
    });
    if let Some(id) = selected {
        p.reopen(id)
    }
    if let Some(id) = p.current {
        ui.horizontal_wrapped(|ui| {
            ui.label("Saved comparison · recheck positions and pilots");
            ui.menu_button("Delete goal", |ui| {
                if ui
                    .button("Delete goal and release its local claim")
                    .clicked()
                {
                    p.action = Some(Action::Delete(id));
                    ui.close();
                }
            });
        });
    }
}

fn minutes(ui: &mut egui::Ui, label: &str, n: &mut u16) {
    let l = ui.label(label);
    ui.add(egui::DragValue::new(n).range(0..=1440).suffix(" min"))
        .labelled_by(l.id);
}

fn assumptions(ui: &mut egui::Ui, app: &mut AppState, p: &mut Planner, fixture: bool) {
    let g = &mut p.goal;
    ui.horizontal_wrapped(|ui| {
        let old = g.station;
        egui::ComboBox::from_id_salt("session_station")
            .selected_text(session::hub(old).map_or("Choose destination", |h| h.name))
            .show_ui(ui, |ui| {
                for h in HUBS {
                    ui.selectable_value(&mut g.station, h.destination.station, h.name);
                }
            });
        if g.station != old {
            p.detail = None;
            p.quotes = None;
            p.pending = None;
            p.confirmed.clear();
        }
        minutes(ui, "Window", &mut g.budget);
        minutes(ui, "Buy, dock and prepare", &mut g.preparation);
        let mut limit = g.ceiling.is_some();
        if ui.checkbox(&mut limit, "Cost ceiling").changed() {
            g.ceiling = limit.then_some(0)
        }
        if let Some(max) = &mut g.ceiling {
            ui.add(
                egui::DragValue::new(max)
                    .range(0..=1_000_000_000_000_000u64)
                    .suffix(" ISK"),
            )
            .on_hover_text("Maximum station purchase cost");
        }
    });
    let pilots: Vec<_> = app.characters.iter().map(|c| c.character_id).collect();
    for id in pilots {
        let label = name(app, id);
        ui.push_id(id, |ui| {
            ui.horizontal_wrapped(|ui| {
                let mut selected = g.pilots.contains_key(&id);
                if ui.checkbox(&mut selected, &label).changed() {
                    if selected {
                        g.pilots.insert(id, Default::default());
                    } else {
                        g.pilots.remove(&id);
                    }
                    p.pending = None;
                    p.queues.remove(&id);
                    p.confirmed.remove(&id);
                    p.detail = None;
                }
                let Some(choice) = g.pilots.get_mut(&id) else {
                    return;
                };
                let prior = choice.origin;
                let origin = prior
                    .and_then(session::hub)
                    .map_or("Depart from…", |h| h.system);
                egui::ComboBox::from_id_salt("departure")
                    .selected_text(origin)
                    .show_ui(ui, |ui| {
                        for h in HUBS {
                            ui.selectable_value(
                                &mut choice.origin,
                                Some(h.destination.station),
                                h.name,
                            );
                        }
                    });
                if choice.origin != prior {
                    p.confirmed.remove(&id);
                }
                let mut confirmed = p.confirmed.contains(&id);
                let confirm = egui::Checkbox::new(&mut confirmed, "Clone and departure confirmed");
                let explanation = "I verified the departure station and clone eligibility.";
                if ui
                    .add_enabled(choice.origin.is_some(), confirm)
                    .on_hover_text(explanation)
                    .changed()
                {
                    if confirmed {
                        p.confirmed.insert(id);
                    } else {
                        p.confirmed.remove(&id);
                    }
                }
                ui.checkbox(&mut choice.deferred, "Defer pilot");
                if !fixture && !app.demo && !choice.deferred {
                    for (source, title) in [(Source::Skills, "skills"), (Source::Assets, "assets")]
                    {
                        if denied(app.coverage_status(id, source))
                            && ui.button(format!("Allow {title} read · {label}")).clicked()
                        {
                            app.coverage.action = Some((id, source));
                        }
                    }
                    if p.queue_denied.contains(&id)
                        && ui.button(format!("Allow queue read · {label}")).clicked()
                    {
                        app.stepup_requested =
                            Some(StepUpRequest::new(id, &[session::QUEUE_SCOPE]));
                    }
                }
            });
        });
    }
    ui.horizontal_wrapped(|ui| {
        if g.pilots
            .values()
            .any(|p| p.origin.is_some_and(|o| o != g.station))
        {
            minutes(ui, "Per gate", &mut g.per_gate);
        }
        if !fixture {
            minutes(ui, "Review extractor", &mut g.extractor);
            if g.extractor > 0 {
                ui.checkbox(&mut g.fit_first, "Prioritize fitting");
                ui.label("Only subscribed expiries in this window");
            } else {
                ui.colored_label(TOKENS.text_muted, "Zero defers extractor reviews");
            }
        }
        if !fixture
            && !app.demo
            && ui
                .add_enabled(
                    g.valid() && p.pending.is_none(),
                    egui::Button::new("Check pilots"),
                )
                .on_hover_text("Read selected pilots’ skills, queues, attributes and assets")
                .clicked()
        {
            p.action = Some(Action::Check)
        }
    });
}

fn panel(
    ui: &mut egui::Ui,
    app: &mut AppState,
    sde: &Sde,
    resolver: &NameResolver,
    types: &FittingTypes,
    dogma: &DogmaCatalogue,
    fixture: bool,
) {
    let mut p = std::mem::take(&mut app.session);
    let personal = !fixture && !app.demo && app.active_character_id.is_some();
    let title = format!("Prepare one {}", item(types, p.goal.hull));
    widgets::card(ui, |ui| {
        widgets::section_title(ui, &title);
        if personal || fixture {
            assumptions(ui, app, &mut p, fixture)
        }
        if app.demo && !fixture {
            ui.label("Demo · try the fictional example to compare pilots");
        }
    });
    let names = session::station_names(app, types, &p.goal, resolver);
    let report = session::evaluate(app, &p, sde, dogma, &names);
    if !p.goal.valid() && personal {
        ui.colored_label(
            TOKENS.warning,
            "Choose a station and pilots, then enter a positive window and preparation time.",
        );
    }
    if !report.pilots.is_empty() {
        results(ui, app, &mut p, &report, types);
        if p.goal.extractor > 0 && report.pilots.values().all(|c| c.extractor.is_none()) {
            ui.label("No confirmed extractor expiry in this window · check Pilot reminders");
        }
        if personal {
            let explanation =
                "Save fit quantities, pilots, assumptions and the dated comparison on this device";
            let reservable = match report.next {
                Some(Step::Prepare(id)) => report.pilots[&id]
                    .station
                    .as_ref()
                    .is_some_and(|s| !s.reservation.claims.is_empty()),
                _ => false,
            };
            ui.horizontal_wrapped(|ui| {
                if p.loading() {
                    ui.label("Checking requested evidence…");
                }
                if !report.shortages().is_empty()
                    && ui
                        .add_enabled(!p.loading(), egui::Button::new("Refresh station quotes"))
                        .clicked()
                {
                    p.action = Some(Action::Prices);
                }
                if p.previous().is_some_and(|s| s.claim.is_some()) {
                    ui.label(
                        "Local stock reserved · release in Pantry before saving a new comparison",
                    );
                    return;
                }
                let label = if p.current.is_some() {
                    "Save new comparison"
                } else {
                    "Save goal locally"
                };
                if ui
                    .add_enabled(!p.loading(), egui::Button::new(label))
                    .on_hover_text(explanation)
                    .clicked()
                {
                    p.action = Some(Action::Save { reserve: false });
                }
                if p.current.is_none()
                    && reservable
                    && ui
                        .add_enabled(
                            !p.loading(),
                            egui::Button::new("Save and reserve local parts"),
                        )
                        .clicked()
                {
                    p.action = Some(Action::Save { reserve: true });
                }
            });
        }
    }
    egui::CollapsingHeader::new(format!(
        "Requirements · {} parts · {} skills",
        p.goal.parts.len(),
        report.skills.entries.len()
    ))
    .default_open(true)
    .show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (&kind, &n) in &p.goal.parts {
                widgets::badge(
                    ui,
                    &format!("{} × {}", item(types, kind), widgets::format_count(n)),
                    TOKENS.bg_card,
                    TOKENS.text_primary,
                );
            }
        });
        ui.horizontal_wrapped(|ui| {
            for entry in &report.skills.entries {
                let skill = sde.skill_name_quiet(entry.skill_id);
                let label = if line_exposes_raw_id(&skill) {
                    "Unknown skill"
                } else {
                    &skill
                };
                ui.label(format!("{label} · {}", entry.target_level));
            }
        });
        for gap in &report.skills.gaps {
            ui.colored_label(TOKENS.warning, gap);
        }
    });
    if !fixture && !app.demo && app.characters.is_empty() {
        if ui
            .add_enabled(
                !app.auth.is_busy(),
                egui::Button::new("Link a pilot for a personal answer"),
            )
            .clicked()
        {
            p.action = Some(Action::SignIn);
        }
        ui.label("Read only · skills, queue and assets");
    }
    app.session = p;
}

fn results(
    ui: &mut egui::Ui,
    app: &mut AppState,
    p: &mut Planner,
    r: &Report,
    types: &FittingTypes,
) {
    let g = &p.goal;
    let station = session::hub(g.station).expect("validated station");
    let step = r.next;
    if p.detail != step {
        p.detail = None
    }
    let title = match step {
        Some(Step::Prepare(id)) => format!(
            "{} · Prepare at {} · {} min",
            name(app, id),
            station.system,
            r.pilots[&id].minutes.unwrap_or_default()
        ),
        Some(Step::ReviewExtractor(id, at)) => format!(
            "{} · Review {} before {} · {} min",
            name(app, id),
            review_subject(r.pilots.get(&id).and_then(|c| c.cause)),
            stamp(at),
            g.extractor
        ),
        None => "No verified step in this window".into(),
    };
    let mut detail = p.detail;
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            let color = if step.is_some() {
                TOKENS.positive
            } else {
                TOKENS.warning
            };
            ui.label(
                egui::RichText::new(title)
                    .font(TOKENS.typography.heading_font())
                    .color(color),
            );
            if step.is_some() && ui.button("Open plan").clicked() {
                detail = step;
            }
        });
        ui.colored_label(
            TOKENS.text_muted,
            "Shortest feasible time, then lowest cost · personal stock only · no transfers",
        );
        for (&id, c) in &r.pilots {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.strong(name(app, id));
                if let Some(m) = c.minutes {
                    let color = if c.reasons.is_empty() {
                        TOKENS.cyan_telemetry
                    } else {
                        TOKENS.warning
                    };
                    ui.add(
                        egui::ProgressBar::new((m as f32 / f32::from(g.budget)).min(1.0))
                            .desired_width(168.0)
                            .desired_height(6.0)
                            .fill(color),
                    );
                    ui.label(widgets::numeric_text(format!("{m} / {} min", g.budget)));
                }
                if let Some(t) = c.basis.training {
                    let label = if t == 0 {
                        "Trained".to_string()
                    } else {
                        format!("{} min training", (t + 59) / 60)
                    };
                    ui.label(label);
                    if c.appended {
                        ui.label("Assumes training starts after queue");
                    }
                }
                if let Some(n) = c.basis.gates {
                    if n == 0 {
                        ui.label("At station");
                    } else {
                        ui.label(format!(
                            "{n} gates × {} min · {}",
                            g.per_gate,
                            c.route_source.as_deref().unwrap_or("Unknown graph")
                        ));
                    }
                }
                if let Some(at) = c.extractor {
                    ui.label(format!(
                        "{} {}",
                        c.cause.unwrap_or(Cause::Expiry).label(),
                        stamp(at)
                    ));
                    if at - r.at < i64::from(g.extractor) * 60 {
                        ui.colored_label(TOKENS.warning, "Too late for review");
                    }
                }
            });
            if let Some(missing) = &c.basis.missing {
                ui.horizontal_wrapped(|ui| {
                    if missing.is_empty() {
                        ui.label("All parts local");
                    }
                    for (&kind, &n) in missing {
                        ui.label(format!(
                            "Missing {} × {}",
                            item(types, kind),
                            widgets::format_count(n)
                        ));
                        if c.station
                            .as_ref()
                            .is_some_and(|s| s.lines[&kind].movable > 0)
                        {
                            ui.label("Stock elsewhere excluded");
                        }
                    }
                    if let Some(q) = c.quote {
                        let cost = if q.low == q.total {
                            widgets::format_isk(q.total)
                        } else {
                            format!(
                                "{} best · {} at depth",
                                widgets::format_isk(q.low),
                                widgets::format_isk(q.total)
                            )
                        };
                        ui.colored_label(TOKENS.brass_sight, cost);
                        if let Some(limit) = g.ceiling.filter(|&max| q.total <= max as f64) {
                            ui.label(format!(
                                "Within {} ceiling",
                                widgets::format_isk(limit as f64)
                            ));
                        }
                    }
                });
            }
            for why in &c.reasons {
                ui.colored_label(TOKENS.warning, why);
            }
            if let Some(prior) = p.previous() {
                if let Some(old) = prior.prior.basis.get(&id) {
                    delta(ui, old, c, prior.prior.goal.station == g.station, types);
                }
            }
        }
    });
    p.detail = detail;
    let mut leave = false;
    if let Some(s) = p.detail {
        let pilot = s.pilot();
        let c = &r.pilots[&pilot];
        widgets::card(ui, |ui| {
            widgets::section_title(ui, &format!("Plan for {}", name(app, pilot)));
            match s {
                Step::ReviewExtractor(_, at) => {
                    ui.label(format!(
                        "Review the subscribed {} by {} · allow {} min",
                        review_subject(c.cause),
                        stamp(at),
                        g.extractor
                    ));
                    if ui.button("Open pilot reminders").clicked() {
                        app.deadlines.open = true;
                        leave = true;
                    }
                }
                Step::Prepare(id) => {
                    ui.label(format!(
                        "{} · {} min for purchases, docking and preparation",
                        station.name, g.preparation
                    ));
                    if let Some(report) = &c.station {
                        for (&kind, line) in &report.lines {
                            ui.label(format!(
                                "{} · {} needed · {} free · {} reserved · {} to buy",
                                item(types, kind),
                                widgets::format_count(line.required),
                                widgets::format_count(line.free),
                                widgets::format_count(line.reserved),
                                widgets::format_count(line.missing)
                            ));
                        }
                    }
                    if app.active_character_id == Some(id)
                        && ui.button("Review in Pantry").clicked()
                    {
                        app.station.open(p.draft(app, id).plan);
                        app.switch_view(View::Pantry);
                    }
                }
            }
        });
    }
    if leave {
        p.open = false;
    }
    ui.collapsing("Evidence dates and assumptions", |ui| {
        ui.label(
            "Training, travel and preparation run in sequence. Queue checks last five minutes.",
        );
        ui.label(format!("Plan checked {}", stamp(r.at)));
        for (&id, c) in &r.pilots {
            let b = &c.basis;
            ui.label(format!("{} · {}", name(app, id), dates(b)));
            if let Some(old) = p.previous().and_then(|s| s.prior.basis.get(&id)) {
                ui.label(format!("Saved · {}", dates(old)));
            }
        }
    });
}

fn dates(b: &Basis) -> String {
    let time = |v: Option<i64>| v.map(stamp).unwrap_or_else(|| "unverified".into());
    let mut text = format!(
        "Training {} · Stock {}",
        time(b.training_at),
        time(b.stock_at)
    );
    if let Some(t) = b.price_at {
        text += &format!(" · Prices {}", stamp(t));
    }
    text
}

fn delta(ui: &mut egui::Ui, old: &Basis, c: &Candidate, same_station: bool, types: &FittingTypes) {
    for note in old.changes(&c.basis, same_station, |kind| item(types, kind)) {
        ui.colored_label(TOKENS.cyan_telemetry, note);
    }
}
