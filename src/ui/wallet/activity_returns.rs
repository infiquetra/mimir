//! Activity returns (#701): the active pilot's runs compared by realized
//! ISK per hour, each figure opening onto the runs behind it. The card only
//! queues explicit actions; the shell stores them and rebuilds the events
//! a run could count. Unsold loot stays an estimate, never realized money.

use std::collections::BTreeSet;

use super::{cents_isk, moment, muted};
use crate::app::activity_returns::{
    self as ar, Action, Activity, Candidate, Fit, Kind, Line, RunDraft, RunReturn, Summary,
};
use crate::app::state::AppState;
use crate::combat_aar::parser_and_correlation::encounter_spans;
use crate::mining::ledger::CyclePart;
use crate::names::resolver::NameResolver;
use crate::ui::{tokens::TOKENS, widgets};

/// Candidate rows on one page; the pilot pages through the rest.
const SHOWN_CANDIDATES: usize = 10;

fn span(secs: i64) -> String {
    let minutes = secs / 60;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m:02} min"),
    }
}

fn hourly(cents: Option<i64>) -> String {
    cents.map_or_else(
        || "No hourly figure".to_owned(),
        |c| format!("{}/hr", cents_isk(c, true)),
    )
}

fn units(n: i64) -> String {
    format!(
        "{} {}",
        widgets::format_count(n),
        if n == 1 { "unit" } else { "units" }
    )
}

fn item_name(resolver: &NameResolver, type_id: i64, name: &str) -> String {
    if type_id > 0 {
        resolver.name(type_id)
    } else if name.is_empty() {
        "Unknown Item".to_owned()
    } else {
        name.to_owned()
    }
}

fn part_label(part: Option<CyclePart>) -> &'static str {
    part.map_or("", CyclePart::label)
}

/// Run count, unrated runs, and whether the median is a sample rather
/// than a trend (fewer than [`ar::TREND_RUNS`] rated runs).
fn sample_label(summary: &Summary) -> String {
    let rated = summary.per_hour.map_or(0, |s| s.runs);
    let mut text = summary.runs.len().to_string();
    if !summary.unrated.is_empty() {
        text.push_str(&format!(" · {} unrated", summary.unrated.len()));
    }
    if rated < ar::TREND_RUNS {
        text.push_str(" · sample");
    }
    text
}

/// Compact ISK for the comparison table only: `+20.00M`, `-3.50M`,
/// `60.0k`. Every run behind a figure shows it to the hundredth.
pub(super) fn short_isk(cents: i64, signed: bool) -> String {
    let isk = cents as f64 / 100.0;
    let sign = match cents {
        c if c < 0 => "-",
        c if c > 0 && signed => "+",
        _ => "",
    };
    let abs = isk.abs();
    let body = if abs >= 1e9 {
        format!("{:.2}B", abs / 1e9)
    } else if abs >= 1e6 {
        format!("{:.2}M", abs / 1e6)
    } else if abs >= 1e3 {
        format!("{:.1}k", abs / 1e3)
    } else {
        format!("{abs:.0}")
    };
    format!("{sign}{body}")
}

pub fn show_activity_returns(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    let Some(pilot) = state.active_character_id else {
        return;
    };
    let now = state.now_utc().timestamp();
    let comparison = ar::compare(&state.activity.ledger, &BTreeSet::from([pilot]));
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Activity returns");
            let realized = comparison
                .runs
                .iter()
                .fold(0i64, |sum, r| sum.saturating_add(r.realized));
            let (bg, ink) = if realized < 0 {
                (TOKENS.negative_bg, TOKENS.negative)
            } else {
                (TOKENS.positive_bg, TOKENS.positive)
            };
            widgets::badge(
                ui,
                &format!("Realized {}", cents_isk(realized, true)),
                bg,
                ink,
            );
            let mut open = state.activity.open;
            if ui.toggle_value(&mut open, "Activity details").changed() {
                state.activity.open = open;
                tracing::debug!(open, "[UI] activity details toggled");
            }
        });
        muted(
            ui,
            "Realized ISK per hour, prep and travel included · unsold loot stays an estimate until a sale replaces it",
        );
        if !state.activity.open {
            return;
        }
        if let Some(notice) = state.activity.notice {
            ui.colored_label(TOKENS.warning, notice);
        }
        if comparison.runs.is_empty() {
            muted(ui, "No runs yet · add one below");
        } else {
            summary_table(ui, state, &comparison.activities);
            drill_down(ui, state, &comparison);
        }
        ui.separator();
        run_form(ui, state, pilot);
        let selected = state
            .activity
            .selected
            .and_then(|id| comparison.runs.iter().find(|r| r.run == id))
            .cloned();
        if let Some(run) = selected {
            ui.separator();
            run_detail(ui, state, resolver, &run, now);
        }
    });
}

fn summary_table(ui: &mut egui::Ui, state: &mut AppState, activities: &[Summary]) {
    egui::Grid::new("activity_comparison")
        .striped(true)
        .num_columns(8)
        .spacing([TOKENS.typography.body, 4.0])
        .show(ui, |ui| {
            for title in [
                "Activity",
                "Runs",
                "Median ISK/hr",
                "Range ISK/hr",
                "Middle half ISK/hr",
                "Hull and pod",
                "Consumables",
                "Unpriced loot",
            ] {
                ui.label(
                    egui::RichText::new(title)
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            }
            ui.end_row();
            for s in activities {
                let open = state.activity.expanded == Some(s.activity);
                let label = format!("{} runs", s.activity.label());
                if ui.selectable_label(open, &label).clicked() {
                    state.activity.expanded = (!open).then_some(s.activity);
                    tracing::debug!(activity = s.activity.key(), "[UI] activity runs toggled");
                }
                ui.label(widgets::numeric_text(sample_label(s)));
                match s.per_hour {
                    Some(spread) => {
                        ui.label(
                            widgets::numeric_text(short_isk(spread.median, true))
                                .color(TOKENS.brass_sight),
                        );
                        ui.label(widgets::numeric_text(format!(
                            "{} to {}",
                            short_isk(spread.min, true),
                            short_isk(spread.max, true)
                        )));
                        ui.label(widgets::numeric_text(spread.quartiles.map_or_else(
                            || "Needs 4 rated".to_owned(),
                            |(low, high)| {
                                format!("{} to {}", short_isk(low, true), short_isk(high, true))
                            },
                        )));
                    }
                    None => {
                        ui.label("No rated run");
                        ui.label("");
                        ui.label("");
                    }
                }
                ui.label(widgets::numeric_text(if s.loss_runs == 0 {
                    "None".to_owned()
                } else {
                    format!(
                        "{} · {} {}",
                        short_isk(-s.hull_loss, true),
                        s.loss_runs,
                        if s.loss_runs == 1 { "run" } else { "runs" }
                    )
                }));
                ui.label(widgets::numeric_text(short_isk(-s.spent, true)));
                ui.label(widgets::numeric_text(match s.unpriced_share() {
                    Some((0, _)) | None => "None".to_owned(),
                    Some((unpriced, all)) => format!("{unpriced} of {all} drops"),
                }));
                ui.end_row();
            }
        });
    muted(
        ui,
        "Sample · fewer than 3 rated runs, not a trend · unrated runs are still open or have no length · open an activity for its runs",
    );
}

fn run_line(r: &RunReturn, run: &ar::Run) -> String {
    let length = match r.elapsed {
        ar::Elapsed::Open => "still running".to_owned(),
        ar::Elapsed::Zero => "no length".to_owned(),
        ar::Elapsed::Secs(s) => span(s),
    };
    let mut text = format!(
        "{} · {} · {} · realized {} · {}",
        r.activity.label(),
        moment(run.started_at),
        length,
        cents_isk(r.realized, true),
        hourly(r.per_hour)
    );
    if r.unsold > 0 {
        text.push_str(&format!(
            " · unsold estimate {}",
            cents_isk(r.unsold, false)
        ));
    }
    if r.unpriced_lines > 0 {
        text.push_str(&format!(" · {} unpriced", r.unpriced_lines));
    }
    if r.lost {
        text.push_str(" · ship lost");
    }
    if !run.note.is_empty() {
        text.push_str(&format!(" · {}", run.note));
    }
    text
}

/// The runs behind the open activity's figures, best hourly first.
fn drill_down(ui: &mut egui::Ui, state: &mut AppState, comparison: &ar::Comparison) {
    let Some(activity) = state.activity.expanded else {
        return;
    };
    let Some(summary) = comparison
        .activities
        .iter()
        .find(|s| s.activity == activity)
    else {
        return;
    };
    let mut rows: Vec<&RunReturn> = comparison
        .runs
        .iter()
        .filter(|r| summary.runs.contains(&r.run))
        .collect();
    rows.sort_by_key(|r| (std::cmp::Reverse(r.per_hour), r.run));
    for r in rows {
        let Some(run) = state.activity.ledger.run(r.run).cloned() else {
            continue;
        };
        let selected = state.activity.selected == Some(run.id);
        let ink = if r.lost {
            TOKENS.negative
        } else {
            TOKENS.text_primary
        };
        let text = egui::RichText::new(run_line(r, &run)).color(ink);
        if ui.selectable_label(selected, text).clicked() {
            select(state, &run);
        }
    }
}

fn select(state: &mut AppState, run: &ar::Run) {
    let a = &mut state.activity;
    a.select(Some(run.id));
    a.draft = RunDraft::of(run);
    a.line = ar::LineDraft::default();
    a.observed_for = None;
    a.notice = None;
    tracing::debug!(activity = run.activity.key(), "[UI] activity run selected");
}

fn field(
    ui: &mut egui::Ui,
    state: &mut AppState,
    caption: &str,
    width: f32,
    pick: fn(&mut RunDraft) -> &mut String,
) {
    let label = ui.label(
        egui::RichText::new(caption)
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
    );
    let response = ui
        .add(egui::TextEdit::singleline(pick(&mut state.activity.draft)).desired_width(width))
        .labelled_by(label.id);
    state.text_input_focused |= response.has_focus();
}

fn run_form(ui: &mut egui::Ui, state: &mut AppState, pilot: i64) {
    let editing = state.activity.draft.editing;
    ui.label(
        egui::RichText::new(if editing.is_some() {
            "Edit run"
        } else {
            "New run"
        })
        .font(TOKENS.typography.body_font())
        .color(TOKENS.text_primary),
    );
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("activity_run_kind")
            .selected_text(state.activity.draft.activity.label())
            .show_ui(ui, |ui| {
                for activity in Activity::ALL {
                    ui.selectable_value(
                        &mut state.activity.draft.activity,
                        activity,
                        activity.label(),
                    );
                }
            })
            .response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Run activity"));
        let wide = TOKENS.typography.body * 10.5;
        let narrow = TOKENS.typography.body * 3.5;
        field(ui, state, "Start, EVE time", wide, |d| &mut d.start);
        field(ui, state, "End, blank while running", wide, |d| &mut d.end);
        field(ui, state, "Prep minutes", narrow, |d| &mut d.prep);
        field(ui, state, "Travel minutes", narrow, |d| &mut d.travel);
        field(ui, state, "Note", wide, |d| &mut d.note);
    });
    ui.horizontal_wrapped(|ui| {
        if ui.button("Start now").clicked() {
            state.activity.draft.start = ar::format_eve_time(state.now_utc().timestamp());
        }
        if ui.button("End now").clicked() {
            state.activity.draft.end = ar::format_eve_time(state.now_utc().timestamp());
        }
        if matches!(
            state.activity.draft.activity,
            Activity::CombatDed | Activity::Abyssal
        ) && ui
            .button("Times from last fight")
            .on_hover_text("Start and end of this pilot's newest fight in the combat log")
            .clicked()
        {
            fight_times(state, pilot);
        }
        if ui.button("Save run").clicked() {
            match state.activity.draft.run(pilot) {
                Ok(run) => state.activity.action = Some(Action::SaveRun(run)),
                Err(why) => state.activity.notice = Some(why),
            }
        }
        if let Some(id) = editing {
            if ui.button("New run").clicked() {
                let a = &mut state.activity;
                a.draft = RunDraft::default();
                a.select(None);
                a.notice = None;
            }
            if ui
                .button("Delete run")
                .on_hover_text("Removes the run and every line counted in it")
                .clicked()
            {
                state.activity.action = Some(Action::DeleteRun(id));
            }
        }
    });
}

fn fight_times(state: &mut AppState, pilot: i64) {
    let Some(name) = state
        .characters
        .iter()
        .find(|c| c.character_id == pilot)
        .map(|c| c.name.clone())
    else {
        return;
    };
    match encounter_spans(&state.recent_log_events, &name).first() {
        Some(&(first, last, _)) => {
            let d = &mut state.activity.draft;
            // To the second: the first and last hit, nothing either side.
            d.start = ar::format_eve_time(first);
            d.end = ar::format_eve_time(last);
            state.activity.notice = None;
        }
        None => state.activity.notice = Some("No fight in this pilot's combat log"),
    }
}

fn line_text(resolver: &NameResolver, line: &Line) -> String {
    let item = || item_name(resolver, line.type_id, &line.name);
    let mut text = match line.kind {
        Kind::Income => format!("Income {}", cents_isk(line.cents, true)),
        Kind::Spent => format!("Consumables and costs {}", cents_isk(-line.cents, true)),
        Kind::HullLoss => format!("Ship or pod lost {}", cents_isk(-line.cents, true)),
        Kind::Sale => format!(
            "Sold {} {} for {}",
            units(line.units),
            item(),
            cents_isk(line.cents, false)
        ),
        Kind::Loot => match line.estimate {
            Some(each) => format!(
                "{} {} · estimate {} each",
                units(line.units),
                item(),
                cents_isk(each, false)
            ),
            None => format!("{} {} · unpriced", units(line.units), item()),
        },
        Kind::Residue => format!("{} {} lost as residue", units(line.units), item()),
    };
    if line.part.is_some() && line.kind != Kind::Residue {
        text.push_str(&format!(" · {}", part_label(line.part)));
    }
    text.push_str(&format!(" · {}", moment(line.at)));
    if line.event.is_none() {
        text.push_str(" · typed in");
    }
    text
}

fn run_detail(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    r: &RunReturn,
    now: i64,
) {
    widgets::section_title(ui, &format!("{} run", r.activity.label()));
    ui.label(widgets::numeric_text(format!(
        "Income {} · Consumables {} · Losses {} · Sales {} · Realized {} · {}",
        cents_isk(r.income, true),
        cents_isk(-r.spent, true),
        cents_isk(-r.hull_loss, true),
        cents_isk(r.sales, true),
        cents_isk(r.realized, true),
        hourly(r.per_hour)
    )));
    muted(ui, &unsold_text(r));
    if r.unpriced_lines > 0 {
        ui.colored_label(
            TOKENS.warning,
            format!(
                "{} unpriced {} · counted, never valued at 0 ISK",
                r.unpriced_lines,
                if r.unpriced_lines == 1 {
                    "drop"
                } else {
                    "drops"
                }
            ),
        );
    }
    if r.sold_beyond_loot > 0 {
        ui.colored_label(
            TOKENS.warning,
            format!(
                "Sold {} more than this run's loot · those earn nothing here",
                units(r.sold_beyond_loot)
            ),
        );
    }
    let m = r.mining;
    if r.activity == Activity::Mining || m.base + m.critical + m.residue > 0 {
        ui.label(widgets::numeric_text(format!(
            "Base yield {} · Critical bonus {} from {} {} · Residue {} lost",
            units(m.base),
            units(m.critical),
            m.criticals,
            if m.criticals == 1 { "crit" } else { "crits" },
            units(m.residue)
        )));
    }
    let lines: Vec<Line> = state.activity.ledger.lines_of(r.run).cloned().collect();
    for line in &lines {
        ui.horizontal_wrapped(|ui| {
            ui.label(widgets::numeric_text(line_text(resolver, line)));
            if ui
                .small_button("Remove")
                .on_hover_text("Take this line out of the run")
                .clicked()
            {
                state.activity.action = Some(Action::RemoveLine(line.id));
            }
        });
    }
    candidates(ui, state, resolver, r.run, now);
    line_form(ui, state, r.run);
}

/// What the run's unsold loot is worth, never `0.00 ISK` for loot nobody
/// priced: all-unpriced loot is not quoted, and a mix is a priced subtotal.
fn unsold_text(r: &RunReturn) -> String {
    let priced = r.loot_lines - r.unpriced_lines;
    let mut text = if r.loot_lines == 0 {
        "No unsold loot".to_owned()
    } else if priced == 0 {
        "Unsold loot not quoted · value unavailable".to_owned()
    } else if r.unpriced_lines > 0 {
        format!(
            "Unsold estimate {} for priced loot only · {} unpriced left out",
            cents_isk(r.unsold, false),
            r.unpriced_lines
        )
    } else {
        format!("Unsold estimate {}", cents_isk(r.unsold, false))
    };
    if r.retired > 0 {
        text.push_str(&format!(
            " · {} of estimate replaced by sales",
            cents_isk(r.retired, false)
        ));
    }
    text
}

/// Rows left out of the candidates because their time cannot be read.
fn unreadable_text(u: ar::Unreadable) -> Option<String> {
    if u.total() == 0 {
        return None;
    }
    let mut parts = Vec::new();
    for (n, one, many) in [
        (u.journal, "journal row", "journal rows"),
        (u.transactions, "transaction", "transactions"),
        (u.mining, "mining line", "mining lines"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {}", if n == 1 { one } else { many }));
        }
    }
    Some(format!(
        "Not offered, no readable time: {} · left unassigned",
        parts.join(" · ")
    ))
}

fn candidate_text(resolver: &NameResolver, c: &Candidate) -> String {
    let e = &c.event;
    let what = match e.kind {
        Kind::Income => format!("{} {}", e.what, cents_isk(e.cents, true)),
        Kind::Spent => format!("{} {}", e.what, cents_isk(-e.cents, true)),
        Kind::Sale => format!(
            "Sold {} {} for {}",
            units(e.units),
            item_name(resolver, e.type_id, &e.name),
            cents_isk(e.cents, false)
        ),
        Kind::Loot | Kind::Residue | Kind::HullLoss => format!(
            "{} {} · {}",
            units(e.units),
            item_name(resolver, e.type_id, &e.name),
            if e.part.is_some() {
                part_label(e.part)
            } else {
                e.kind.label()
            }
        ),
    };
    format!("{what} · {}", moment(e.at))
}

fn candidates(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    run: i64,
    now: i64,
) {
    let found = ar::candidates(&state.activity.ledger, &state.activity.observed, run, now);
    widgets::section_title(ui, "Events to count");
    if state.activity.wallet_elsewhere {
        muted(
            ui,
            "Wallet not loaded for this pilot · only their log lines are offered",
        );
    }
    if let Some(text) = unreadable_text(state.activity.unreadable) {
        ui.colored_label(TOKENS.warning, text);
    }
    if found.is_empty() {
        muted(ui, "Nothing uncounted inside this run's window");
        return;
    }
    let suggested: Vec<&Candidate> = found.iter().filter(|c| c.fit == Fit::Suggested).collect();
    if suggested.len() > 1 {
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(format!("Count all {} suggested", suggested.len()))
                .on_hover_text(
                    "Events that fit this run alone, inside its window. Events that fit several runs and late sales wait for a choice.",
                )
                .clicked()
            {
                state.activity.action = Some(Action::Assign {
                    run,
                    keys: suggested.iter().map(|c| c.event.key).collect(),
                });
            }
            let mut preview = state.activity.preview;
            if ui
                .toggle_value(&mut preview, "Show what it counts")
                .changed()
            {
                state.activity.preview = preview;
            }
        });
        if state.activity.preview {
            egui::ScrollArea::vertical()
                .id_salt("activity_bulk_preview")
                .max_height(TOKENS.typography.body * 12.0)
                .show(ui, |ui| {
                    for c in &suggested {
                        muted(ui, &candidate_text(resolver, c));
                    }
                });
        }
    }
    let pages = found.len().div_ceil(SHOWN_CANDIDATES);
    let page = state.activity.page.min(pages - 1);
    let first = page * SHOWN_CANDIDATES;
    for c in found.iter().skip(first).take(SHOWN_CANDIDATES) {
        ui.horizontal_wrapped(|ui| {
            ui.label(widgets::numeric_text(candidate_text(resolver, c)));
            let action = match &c.fit {
                Fit::Suggested => ui.small_button("Count").clicked().then(|| Action::Assign {
                    run,
                    keys: vec![c.event.key],
                }),
                Fit::Ambiguous(runs) => {
                    ui.colored_label(
                        TOKENS.warning,
                        format!(
                            "Fits {} of this pilot's runs · not counted until chosen",
                            runs.len()
                        ),
                    );
                    ui.small_button("Count in this run")
                        .clicked()
                        .then(|| Action::Assign {
                            run,
                            keys: vec![c.event.key],
                        })
                }
                Fit::LateSale(_) => {
                    ui.colored_label(
                        TOKENS.warning,
                        "Sold after this run ended · never counted in bulk",
                    );
                    ui.small_button("Confirm late sale")
                        .on_hover_text("Count this sale against this run's loot")
                        .clicked()
                        .then_some(Action::ConfirmLateSale {
                            run,
                            key: c.event.key,
                        })
                }
            };
            if action.is_some() {
                state.activity.action = action;
            }
        });
    }
    if pages > 1 {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(page > 0, egui::Button::new("Earlier events"))
                .clicked()
            {
                state.activity.page = page - 1;
            }
            muted(
                ui,
                &format!(
                    "Events {} to {} of {}",
                    first + 1,
                    (first + SHOWN_CANDIDATES).min(found.len()),
                    found.len()
                ),
            );
            if ui
                .add_enabled(page + 1 < pages, egui::Button::new("Later events"))
                .clicked()
            {
                state.activity.page = page + 1;
            }
        });
    }
}

fn line_form(ui: &mut egui::Ui, state: &mut AppState, run: i64) {
    widgets::section_title(ui, "Add a line by hand");
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("activity_line_kind")
            .selected_text(state.activity.line.kind.label())
            .show_ui(ui, |ui| {
                for kind in Kind::MANUAL {
                    ui.selectable_value(&mut state.activity.line.kind, kind, kind.label());
                }
            })
            .response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Line kind"));
        let kind = state.activity.line.kind;
        let small = TOKENS.typography.body * 6.0;
        let mut text = |ui: &mut egui::Ui,
                        caption: &str,
                        width: f32,
                        value: fn(&mut ar::LineDraft) -> &mut String| {
            let label = ui.label(
                egui::RichText::new(caption)
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
            let response = ui
                .add(
                    egui::TextEdit::singleline(value(&mut state.activity.line))
                        .desired_width(width),
                )
                .labelled_by(label.id);
            state.text_input_focused |= response.has_focus();
        };
        if matches!(kind, Kind::Loot | Kind::Sale) {
            text(ui, "Exact item name", small * 2.0, |l| &mut l.item);
            text(ui, "Units", small, |l| &mut l.units);
        }
        if kind == Kind::Loot {
            text(ui, "Estimate each, ISK, blank if unpriced", small, |l| {
                &mut l.estimate
            });
            text(
                ui,
                "Acquired, EVE time, blank for run end",
                small * 2.0,
                |l| &mut l.at,
            );
        } else {
            text(ui, "Amount, ISK", small, |l| &mut l.amount);
            text(ui, "When, EVE time, blank for now", small * 2.0, |l| {
                &mut l.at
            });
        }
        if ui.button("Add line").clicked() {
            state.activity.action = None;
            match line_action(&state.activity.line, run) {
                Ok(action) => state.activity.action = Some(action),
                Err(why) => state.activity.notice = Some(why),
            }
        }
    });
}

fn line_action(draft: &ar::LineDraft, run: i64) -> Result<Action, &'static str> {
    let item = matches!(draft.kind, Kind::Loot | Kind::Sale);
    let units = if item {
        draft
            .units
            .trim()
            .replace(',', "")
            .parse::<i64>()
            .ok()
            .filter(|u| (1..=ar::MAX_UNITS).contains(u))
            .ok_or(ar::Refusal::Units.label())?
    } else {
        0
    };
    let (cents, estimate) = if draft.kind == Kind::Loot {
        let estimate = ar::parse_isk(&draft.estimate).ok_or("Estimate as ISK, or blank")?;
        if estimate == Some(0) {
            return Err(ar::Refusal::ZeroEstimate.label());
        }
        (0, estimate)
    } else {
        let cents = ar::parse_isk(&draft.amount)
            .flatten()
            .filter(|c| *c > 0)
            .ok_or(ar::Refusal::Amount.label())?;
        (cents, None)
    };
    let at = if draft.at.trim().is_empty() {
        None
    } else {
        Some(ar::parse_eve_time(&draft.at).ok_or("Time as YYYY-MM-DD HH:MM:SS, EVE time")?)
    };
    Ok(Action::AddLine {
        run,
        kind: draft.kind,
        cents,
        item: if item {
            draft.item.trim().to_owned()
        } else {
            String::new()
        },
        units,
        estimate,
        at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_returns_hand_lines_refuse_zero_and_bad_input_before_queueing() {
        let draft = |kind, amount: &str, units: &str, estimate: &str| ar::LineDraft {
            kind,
            amount: amount.into(),
            item: "Tritanium".into(),
            units: units.into(),
            estimate: estimate.into(),
            at: String::new(),
        };
        assert_eq!(
            line_action(&draft(Kind::Income, "1,250.50", "", ""), 7),
            Ok(Action::AddLine {
                run: 7,
                kind: Kind::Income,
                cents: 125_050,
                item: String::new(),
                units: 0,
                estimate: None,
                at: None
            })
        );
        assert_eq!(
            line_action(&draft(Kind::Loot, "", "40", ""), 7),
            Ok(Action::AddLine {
                run: 7,
                kind: Kind::Loot,
                cents: 0,
                item: "Tritanium".into(),
                units: 40,
                estimate: None,
                at: None
            }),
            "blank estimate is unpriced loot"
        );
        // A typed acquisition time is kept to the second; a bad one is refused.
        let mut dated = draft(Kind::Loot, "", "40", "");
        dated.at = "2026-11-28 11:59:59".into();
        assert!(matches!(
            line_action(&dated, 7),
            Ok(Action::AddLine {
                at: Some(1_795_867_199),
                ..
            })
        ));
        dated.at = "yesterday".into();
        assert!(line_action(&dated, 7).is_err());
        for (kind, amount, units, estimate) in [
            (Kind::Income, "0", "", ""),
            (Kind::Spent, "-5", "", ""),
            (Kind::Spent, "", "", ""),
            (Kind::Loot, "", "0", ""),
            (Kind::Loot, "", "40", "0"),
            (Kind::Loot, "", "40", "abc"),
            (Kind::Sale, "100", "lots", ""),
        ] {
            assert!(
                line_action(&draft(kind, amount, units, estimate), 7).is_err(),
                "{kind:?} {amount:?} {units:?} {estimate:?}"
            );
        }
        assert_eq!(span(35 * 60), "35 min");
        assert_eq!(span(3_600 + 5 * 60), "1 h 05 min");
        assert_eq!(hourly(None), "No hourly figure");
        assert_eq!(short_isk(-2_900_000_000, true), "-29.00M");
        assert_eq!(short_isk(6_000_000, true), "+60.0k");
        assert_eq!(short_isk(0, true), "0");
        assert_eq!(short_isk(250_000_000_000, false), "2.50B");
    }

    fn run_return(loot_lines: usize, unpriced_lines: usize, unsold: i64) -> RunReturn {
        RunReturn {
            run: 1,
            pilot: 1,
            activity: Activity::Exploration,
            income: 0,
            spent: 0,
            hull_loss: 0,
            sales: 0,
            realized: 0,
            unsold,
            retired: 0,
            loot_lines,
            unpriced_lines,
            sold_beyond_loot: 0,
            elapsed: ar::Elapsed::Secs(600),
            per_hour: Some(0),
            lost: false,
            mining: ar::MiningUnits::default(),
            lines: loot_lines,
        }
    }

    #[test]
    fn activity_returns_unpriced_loot_is_never_shown_as_a_zero_estimate() {
        assert_eq!(unsold_text(&run_return(0, 0, 0)), "No unsold loot");
        let all = unsold_text(&run_return(2, 2, 0));
        assert_eq!(all, "Unsold loot not quoted · value unavailable");
        assert!(!all.contains("0.00"));
        assert_eq!(
            unsold_text(&run_return(3, 1, 150_000)),
            "Unsold estimate 1,500.00 ISK for priced loot only · 1 unpriced left out"
        );
        assert_eq!(
            unsold_text(&run_return(1, 0, 150_000)),
            "Unsold estimate 1,500.00 ISK"
        );
        assert_eq!(unreadable_text(ar::Unreadable::default()), None);
        assert_eq!(
            unreadable_text(ar::Unreadable {
                journal: 2,
                transactions: 1,
                mining: 0,
            })
            .as_deref(),
            Some("Not offered, no readable time: 2 journal rows · 1 transaction · left unassigned")
        );
    }
}
