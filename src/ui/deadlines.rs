//! The same in-app digest is available in Settings and the Dashboard.
use super::{tokens::TOKENS, widgets};
use crate::app::{
    deadlines::{self, notify::Outcome, Action, Kind, Phase},
    state::AppState,
};
use chrono::{DateTime, Local};

pub fn toggle(ui: &mut egui::Ui, app: &mut AppState) {
    let count = app.deadlines.inbox_count();
    let text = if count > 0 {
        format!("Pilot reminders · {count} to review")
    } else {
        "Pilot reminders".into()
    };
    if ui.toggle_value(&mut app.deadlines.open, text).changed() {
        tracing::debug!("[UI] changed reminder panel visibility");
    }
}

fn clock(at: i64, local: bool) -> String {
    let Some(t) = DateTime::from_timestamp(at, 0) else {
        return "Unknown deadline".into();
    };
    if local {
        t.with_timezone(&Local)
            .format("%d %b %H:%M %:z")
            .to_string()
    } else {
        t.format("%d %b %H:%M UTC").to_string()
    }
}

fn status(phase: Phase) -> (&'static str, egui::Color32) {
    match phase {
        Phase::Pending => ("Scheduled", TOKENS.cyan_telemetry),
        Phase::Snoozed(_) => ("Snoozed", TOKENS.brass_sight),
        Phase::Inbox => ("In-app digest", TOKENS.brass_sight),
        Phase::Acknowledged => ("Acknowledged", TOKENS.text_muted),
        Phase::Accepted => ("Accepted by system", TOKENS.positive),
        Phase::Denied => ("Permission refused · in-app only", TOKENS.warning),
        Phase::Unavailable => ("System unavailable · in-app only", TOKENS.warning),
    }
}

pub fn show(ui: &mut egui::Ui, app: &mut AppState) {
    let now = app.now_utc().timestamp();
    let pilots: Vec<_> = app
        .characters
        .iter()
        .map(|c| (c.character_id, deadlines::name(app, c.character_id)))
        .collect();
    let d = &mut app.deadlines;
    let mut evidence = None;
    let mut opts = d.options;
    let inbox = d.inbox();
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Deadline digest");
            widgets::badge(
                ui,
                &format!("{} to review", inbox.len()),
                TOKENS.bg_brass_tint,
                TOKENS.brass_sight,
            );
            if app.demo {
                widgets::badge(ui, "Demo · in-app only", TOKENS.bg_faint, TOKENS.text_muted);
            }
            if !inbox.is_empty() {
                if ui.button("Snooze 15 min").clicked() {
                    d.action = Some(Action::Snooze(inbox.clone()));
                }
                if ui.button("Acknowledge digest").clicked() {
                    d.action = Some(Action::Acknowledge(inbox.clone()));
                }
            }
        });
        ui.weak("Vardis groups due reminders while it runs, including in the menu bar. After sleep, it checks again on wake.");
        let mut rows = Vec::new();
        for (id, name) in &pilots {
            if let Some(p) = d.pilots.get(id) {
                for deadline in p.entries.values().filter(|e| !e.cancelled) {
                    rows.push((deadline, name, *id));
                }
            }
        }
        rows.sort_by_key(|(e, _, _)| (!e.phase.in_app(), e.at));
        if rows.is_empty() {
            ui.weak("No dated reminders. Select a pilot and check the source for missing times.");
        }
        egui::ScrollArea::vertical()
            .id_salt("reminder_rows")
            .max_height(TOKENS.typography.body * 14.0)
            .show(ui, |ui| {
                for (e, name, id) in rows {
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            widgets::numeric_text(clock(e.at, opts.local))
                                .color(TOKENS.cyan_telemetry),
                        );
                        ui.strong(name);
                        ui.label(e.kind.label());
                        let (text, color) = status(e.phase);
                        ui.colored_label(color, text);
                        if let Some(at) = e.due(&opts) {
                            let when = opts.next_allowed(at.max(now));
                            ui.weak(format!("Reminder {}", clock(when, opts.local)));
                        }
                        if ui.link(format!("Open {}", e.kind.view().label())).clicked() {
                            evidence = Some((id, e.kind.view()));
                        }
                    });
                    let mut reason = e.kind.reason().to_owned();
                    if let Some(at) = e.observed {
                        reason.push_str(&format!(" Observed {}.", clock(at, opts.local)));
                    }
                    ui.weak(reason);
                }
            });
    });
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Subscriptions");
        if pilots.is_empty() {
            ui.weak("Add a pilot to select reminders.");
        }
        for (id, name) in &pilots {
            ui.push_id(id, |ui| {
                let p = d.pilots.get(id);
                ui.horizontal_wrapped(|ui| {
                    ui.strong(name);
                    for k in Kind::ALL {
                        let mut on = p.is_some_and(|p| p.enabled.contains(&k));
                        if ui.checkbox(&mut on, k.toggle_label()).changed() {
                            d.action = Some(Action::Toggle(*id, k, on));
                        }
                    }
                });
                if let Some(p) = p {
                    for (k, why) in &p.problems {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(
                                TOKENS.warning,
                                format!("{} · {why}", k.toggle_label()),
                            );
                            if ui.link(format!("Open {}", k.view().label())).clicked() {
                                evidence = Some((*id, k.view()));
                            }
                        });
                    }
                }
            });
        }
        ui.weak("Uses the last authorized observations. Open each colony in Planets to record its extractors. Stale fuel estimates are excluded.");
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("Remind me");
            ui.add(
                egui::DragValue::new(&mut opts.lead_minutes)
                    .range(0..=1440)
                    .suffix(" min before"),
            );
            ui.label("Quiet hours");
            ui.add(
                egui::DragValue::new(&mut opts.quiet_start)
                    .range(0..=23)
                    .suffix(":00"),
            );
            ui.label("to");
            ui.add(
                egui::DragValue::new(&mut opts.quiet_end)
                    .range(0..=23)
                    .suffix(":00"),
            );
            ui.selectable_value(&mut opts.local, true, "Device time");
            ui.selectable_value(&mut opts.local, false, "UTC");
            ui.weak("Equal hours turn quiet time off.");
        });
        ui.horizontal_wrapped(|ui| {
            if opts.system {
                if ui.button("Turn off system alerts").clicked() {
                    opts.system = false;
                    d.private_alert = false;
                    d.permission = None;
                }
            } else if ui
                .add_enabled(
                    !app.demo && !d.busy(),
                    egui::Button::new("Enable system alerts"),
                )
                .clicked()
            {
                d.action = Some(Action::Permit);
            }
            ui.add_enabled(
                !app.demo && opts.system && !d.busy(),
                egui::Checkbox::new(
                    &mut d.private_alert,
                    "Show pilot names in alerts this session",
                ),
            );
            if d.busy() {
                ui.weak("Checking system alerts…");
            }
            match d.permission {
                Some(Outcome::Denied) => {
                    ui.colored_label(TOKENS.warning, "Permission refused · use the in-app digest");
                }
                Some(Outcome::Unavailable) => {
                    ui.colored_label(TOKENS.warning, "System unavailable · use the in-app digest");
                }
                _ => {}
            }
        });
        if opts != d.options {
            d.action = Some(Action::Options(opts));
        }
    });
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Calendar snapshot");
            if ui
                .checkbox(
                    &mut d.private_calendar,
                    "Include pilot names in this export",
                )
                .changed()
            {
                d.preview = None;
            }
            if ui.button("Preview .ics").clicked() {
                d.action = Some(Action::Preview);
            }
        });
        ui.weak("Static UTC events work while Vardis is closed. Import a new file after changes. Removed deadlines are marked cancelled. Check imported copies manually after access loss or pilot removal.");
        if let Some((_, content)) = &d.preview {
            egui::ScrollArea::both()
                .id_salt("deadline_ics")
                .max_height(TOKENS.typography.body * 12.0)
                .show(ui, |ui| {
                    ui.monospace(content);
                });
            ui.horizontal_wrapped(|ui| {
                ui.label("New .ics file");
                let edit = ui.add_enabled(
                    !app.demo,
                    egui::TextEdit::singleline(&mut d.path)
                        .hint_text("Absolute path to a new .ics file"),
                );
                app.text_input_focused |= edit.has_focus();
                if ui
                    .add_enabled(
                        !app.demo && !d.path.is_empty(),
                        egui::Button::new("Save preview"),
                    )
                    .clicked()
                {
                    d.action = Some(Action::Export);
                }
            });
        }
        if let Some(msg) = d.message {
            ui.label(msg);
        }
    });
    if d.action.is_some() {
        ui.ctx().request_repaint();
    }
    if let Some((owner, view)) = evidence {
        d.open = false;
        app.set_active_character(owner);
        app.switch_view(view);
    }
}
