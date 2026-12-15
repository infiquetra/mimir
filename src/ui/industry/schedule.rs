//! Order schedule panel for the Industry view (#693).
//!
//! Shows whether the order can be delivered by a deadline: when
//! each job starts and ends, on which pilot's slot and which
//! physical blueprint, what each job waited for, and which single
//! delay controls the finish. The scheduler runs in the shell
//! pass; this module only reads its report and sets options.

use std::collections::BTreeSet;

use crate::app::slot_scheduler::{
    parse_bonus, parse_deadline, Doubt, Report, Status, StockUse, LEAD_HOURS,
};
use crate::app::state::AppState;
use crate::industry_dag::slot_scheduler::{
    Alternative, Block, Blocked, Control, Critical, Job, Occupant, SlotKind, Supply, Wait,
};
use crate::production_chain::parse_quantity;
use crate::ui::{theme, tokens::TOKENS, widgets};

pub const HEADING: &str = "Order schedule";
pub const OPEN_LABEL: &str = "Schedule this order";
pub const ASSUMPTIONS_TITLE: &str = "Schedule assumptions";
pub const CHOOSE_GUIDANCE: &str = "Choose a product and quantity above to schedule it.";
pub const DEADLINE_HINT: &str = "Enter a UTC time like 2026-12-18 18:00.";
pub const BONUS_HINT: &str = "Enter a percent of at least 0 and below 100.";
pub const JOB_RENDER_MAX: usize = 24;

const ASSUMPTIONS: [&str; 6] = [
    "One schedule that can be run, not the fastest possible. Runs are spread across usable blueprints to finish soonest; differences in material efficiency are not optimised.",
    "Job times use each blueprint's time efficiency and the facility bonus entered. Skill and implant time bonuses are not applied, so real jobs can finish sooner.",
    "Blueprints, materials and products are assumed to be at one facility. Moving them between pilots or stations is not timed, apart from the purchase delay entered.",
    "A limited-run copy inside a running job is left out until that job is delivered. A stack of packaged originals is scheduled as one blueprint.",
    "Invention, copying and research are not scheduled, and a job's required skills come from the bundled industry data.",
    "Buy-instead cost uses the basket's asks at its station, without job fees.",
];

pub fn clock(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|time| time.format("%d %b %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown time".to_owned())
}

/// A length of time in the two largest units that matter.
pub fn span(seconds: i64) -> String {
    let minutes = (seconds.max(0) + 59) / 60;
    let (days, hours, minutes) = (minutes / 1_440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (0, 0, minutes) => format!("{minutes} m"),
        (0, hours, 0) => format!("{hours} h"),
        (0, hours, minutes) => format!("{hours} h {minutes} m"),
        (days, 0, _) => format!("{days} d"),
        (days, hours, _) => format!("{days} d {hours} h"),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub fn status_label(status: Status) -> &'static str {
    match status {
        Status::Blocked => "Blocked",
        Status::Unverified => "Unverified",
        Status::Late { .. } => "Deadline missed",
        Status::OnTime { .. } => "On time",
        Status::Finishes => "No deadline",
    }
}

fn status_colors(status: Status) -> (egui::Color32, egui::Color32) {
    match status {
        Status::Blocked | Status::Late { .. } => (theme::NEGATIVE_BG, theme::NEGATIVE),
        Status::Unverified => (theme::WARNING_BG, theme::WARNING),
        Status::OnTime { .. } => (theme::POSITIVE_BG, theme::POSITIVE),
        Status::Finishes => (theme::BG_FAINT, theme::ACCENT_CYAN),
    }
}

/// The one-line answer. A blocked order never shows a finish time.
pub fn headline(report: &Report) -> String {
    let status = report.status();
    let Some(finish) = report.schedule.finish else {
        return match report.schedule.blocked.len() {
            0 => "Blocked \u{00b7} nothing to schedule \u{00b7} no finish time".to_owned(),
            count => format!(
                "Blocked \u{00b7} {} cannot run \u{00b7} no finish time",
                plural(count, "stage", "stages")
            ),
        };
    };
    match status {
        Status::Blocked | Status::Unverified => format!(
            "Finishes {} if the evidence below still holds",
            clock(finish)
        ),
        Status::Late { by } => format!(
            "Finishes {} \u{00b7} {} after the deadline",
            clock(finish),
            span(by)
        ),
        Status::OnTime { spare } => format!(
            "Finishes {} \u{00b7} {} before the deadline",
            clock(finish),
            span(spare)
        ),
        Status::Finishes => format!(
            "Finishes {} \u{00b7} {} from now",
            clock(finish),
            span(finish - report.now)
        ),
    }
}

/// Names the panel needs: items by type, pilots by character.
pub struct Names<'a> {
    pub item: &'a dyn Fn(i64) -> String,
    pub pilot: &'a dyn Fn(i64) -> String,
}

pub fn job_title(job: &Job, names: &Names) -> String {
    format!(
        "{} \u{00d7} {}",
        (names.item)(job.product),
        plural(job.runs as usize, "run", "runs")
    )
}

pub fn job_place(job: &Job, names: &Names) -> String {
    format!(
        "{} \u{00b7} slot {} \u{00b7} {}",
        (names.pilot)(job.pilot),
        job.slot + 1,
        if job.original { "original" } else { "copy" }
    )
}

/// What set the job's start time, in the pilot's words.
pub fn wait_text(wait: Wait, names: &Names) -> String {
    match wait {
        Wait::None => "starts now".to_owned(),
        Wait::Material {
            type_id, source, ..
        } => match source {
            Supply::Job(_) => format!("after {} is built", (names.item)(type_id)),
            Supply::Purchase => format!("after {} is bought", (names.item)(type_id)),
            Supply::Running => {
                format!("after a running job delivers {}", (names.item)(type_id))
            }
            Supply::Stock => "starts now".to_owned(),
        },
        Wait::Blueprint {
            by: Occupant::Job(_),
            ..
        } => "after the blueprint's previous job".to_owned(),
        Wait::Blueprint {
            by: Occupant::Running,
            until,
        } => format!("blueprint in a running job until {}", clock(until)),
        Wait::Slot {
            by: Occupant::Job(_),
            ..
        } => "after the slot's previous job".to_owned(),
        Wait::Slot {
            by: Occupant::Running,
            until,
        } => format!("slot busy until {}", clock(until)),
    }
}

pub fn block_text(stage: &Blocked, report: &Report, names: &Names) -> String {
    let product = (names.item)(stage.product);
    let why = match stage.reason {
        Block::NoRecipe => "no usable recipe in the industry data".to_owned(),
        Block::NoBlueprint if report.schedule.copies_in_use > 0 => {
            "the only blueprint is a copy inside a running job".to_owned()
        }
        Block::NoBlueprint => "no scheduled pilot has a usable blueprint".to_owned(),
        Block::RunsShort { have, need } => format!("copies hold {have} of {need} runs"),
        Block::SkillShort {
            pilot,
            skill,
            need,
            have,
        } => format!(
            "{} needs {} {need} and has {have}",
            (names.pilot)(pilot),
            report
                .skill_names
                .get(&skill)
                .map_or("Unknown Skill", String::as_str)
        ),
        Block::BlueprintHeld => "every blueprint is inside a paused job".to_owned(),
        Block::SlotsHeld { pilot } => {
            format!("paused jobs hold every slot of {}", (names.pilot)(pilot))
        }
        Block::NoJobTime => "no job time in the industry data".to_owned(),
        Block::Upstream { product } => {
            format!("waits on blocked {}", (names.item)(product))
        }
        Block::Quantity => "quantity out of range".to_owned(),
    };
    format!("{product} \u{00b7} {why}")
}

pub fn control_text(path: &Critical, names: &Names) -> String {
    let cause = match path.control {
        Control::Work => {
            return "Controlling delay \u{00b7} none \u{00b7} the chain's own job time sets the finish"
                .to_owned()
        }
        Control::SlotBusy { pilot, kind, until } => format!(
            "{} has no free {} slot until {}",
            (names.pilot)(pilot),
            kind.label().to_lowercase(),
            clock(until)
        ),
        Control::BlueprintBusy { type_id, until, .. } => format!(
            "{} is in a running job until {}",
            (names.item)(type_id),
            clock(until)
        ),
        Control::Purchase { type_id, at } => {
            format!("{} is bought and arrives {}", (names.item)(type_id), clock(at))
        }
        Control::Arrival { type_id, at } => format!(
            "a running job delivers {} at {}",
            (names.item)(type_id),
            clock(at)
        ),
    };
    format!(
        "Controlling delay \u{00b7} {cause} \u{00b7} {} idle on the critical path",
        span(path.idle)
    )
}

/// One buy-instead comparison: hours saved and extra ISK.
pub fn alternative_text(alternative: &Alternative, extra: Option<f64>, names: &Names) -> String {
    let time = match (alternative.saved, alternative.finish) {
        (Some(saved), _) if saved > 0 => format!("finishes {} sooner", span(saved)),
        (Some(0), _) => "saves no time".to_owned(),
        (Some(lost), _) => format!("finishes {} later", span(-lost)),
        (None, Some(finish)) => format!("unblocks the order \u{00b7} finishes {}", clock(finish)),
        (None, None) => "still blocked".to_owned(),
    };
    let cost = match extra {
        Some(extra) if extra >= 0.0 => format!("costs {} more", widgets::format_isk(extra)),
        Some(extra) => format!("costs {} less", widgets::format_isk(-extra)),
        None => "Quote needed \u{00b7} price the basket".to_owned(),
    };
    format!(
        "Buy {} \u{00d7} {} \u{00b7} {time} \u{00b7} {cost}",
        widgets::format_count(alternative.quantity),
        (names.item)(alternative.buy)
    )
}

pub fn doubt_text(doubt: Doubt, names: &Names) -> String {
    match doubt {
        Doubt::Offline => "Offline \u{00b7} evidence not refreshed".to_owned(),
        Doubt::StaleIndustry { pilot } => format!(
            "{} \u{00b7} jobs and blueprints read over 1 h ago \u{00b7} reopen that pilot's Industry view",
            (names.pilot)(pilot)
        ),
        Doubt::StaleSkills { pilot } => {
            format!("{} \u{00b7} skills not current", (names.pilot)(pilot))
        }
    }
}

fn kind_colors(kind: SlotKind) -> (egui::Color32, egui::Color32) {
    match kind {
        SlotKind::Manufacturing => (theme::BG_FAINT, theme::ACCENT_CYAN),
        SlotKind::Reaction => (TOKENS.bg_brass_tint, theme::ACCENT_BRASS),
    }
}

fn small(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .size(TOKENS.typography.small)
        .color(theme::TEXT_SECONDARY)
}

fn warn(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .size(TOKENS.typography.small)
        .color(theme::WARNING)
}

/// One lane per pilot slot in use, one bar per job, the deadline
/// as a brass line. Jobs on the critical path are drawn solid and
/// the rest dimmed.
fn timeline(ui: &mut egui::Ui, report: &Report, names: &Names) {
    let schedule = &report.schedule;
    let lanes: Vec<(i64, SlotKind, usize)> = schedule
        .jobs
        .iter()
        .map(|job| (job.pilot, job.kind, job.slot))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if lanes.is_empty() {
        return;
    }
    let end = schedule
        .jobs
        .iter()
        .map(|job| job.finish)
        .chain(schedule.finish)
        .chain(report.deadline)
        .max()
        .unwrap_or(report.now);
    // A deadline already past, or a zero-length order, must still
    // give a positive span.
    let total = end.saturating_sub(report.now).max(60);
    let lane_height = 14.0;
    let gutter = 168.0;
    let width = ui.available_width().max(gutter + 120.0);
    let height = lanes.len() as f32 * (lane_height + 3.0) + 18.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let summary = format!(
        "Schedule timeline \u{00b7} {} on {} \u{00b7} now to +{}",
        plural(schedule.jobs.len(), "job", "jobs"),
        plural(lanes.len(), "slot", "slots"),
        span(total)
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, summary.clone()));
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter_at(rect);
    let left = rect.left() + gutter;
    let track_width = (rect.right() - left).max(1.0);
    let x = |at: i64| {
        let offset = at.saturating_sub(report.now).clamp(0, total);
        left + track_width * offset as f32 / total as f32
    };
    let critical: BTreeSet<usize> = schedule
        .critical
        .iter()
        .flat_map(|path| path.jobs.iter().copied())
        .collect();
    let font = egui::FontId::proportional(TOKENS.typography.small);
    for (row, &(pilot, kind, slot)) in lanes.iter().enumerate() {
        let top = rect.top() + row as f32 * (lane_height + 3.0);
        let track = egui::Rect::from_min_max(
            egui::pos2(left, top),
            egui::pos2(rect.right(), top + lane_height),
        );
        painter.rect_filled(track, 2.0, theme::BG_FAINT);
        let initial = match kind {
            SlotKind::Manufacturing => "M",
            SlotKind::Reaction => "R",
        };
        painter.text(
            egui::pos2(left - 6.0, track.center().y),
            egui::Align2::RIGHT_CENTER,
            format!("{} {initial}{}", (names.pilot)(pilot), slot + 1),
            font.clone(),
            theme::TEXT_SECONDARY,
        );
        for (at, job) in schedule.jobs.iter().enumerate() {
            if (job.pilot, job.kind, job.slot) != (pilot, kind, slot) {
                continue;
            }
            let (_, color) = kind_colors(job.kind);
            let bar = egui::Rect::from_min_max(
                egui::pos2(x(job.start), track.top() + 1.0),
                egui::pos2(x(job.finish).max(x(job.start) + 2.0), track.bottom() - 1.0),
            );
            painter.rect_filled(
                bar,
                2.0,
                if critical.contains(&at) {
                    color
                } else {
                    color.gamma_multiply(0.45)
                },
            );
        }
    }
    let bottom = rect.top() + lanes.len() as f32 * (lane_height + 3.0);
    if let Some(deadline) = report.deadline {
        let at = x(deadline);
        painter.line_segment(
            [egui::pos2(at, rect.top()), egui::pos2(at, bottom)],
            egui::Stroke::new(1.5_f32, theme::ACCENT_BRASS),
        );
        // Named where it falls, unless that would sit on an end label.
        if at - left > 48.0 && rect.right() - at > 120.0 {
            painter.text(
                egui::pos2(at, rect.bottom()),
                egui::Align2::CENTER_BOTTOM,
                "deadline",
                font.clone(),
                theme::ACCENT_BRASS,
            );
        }
    }
    painter.text(
        egui::pos2(left, rect.bottom()),
        egui::Align2::LEFT_BOTTOM,
        "now",
        font.clone(),
        theme::TEXT_SECONDARY,
    );
    painter.text(
        egui::pos2(rect.right(), rect.bottom()),
        egui::Align2::RIGHT_BOTTOM,
        format!("+{}", span(total)),
        font,
        theme::TEXT_SECONDARY,
    );
}

enum Act {
    Open(bool),
    AddLine(i64, i64),
    RemoveLine(usize),
    Lead(i64),
    Stock(bool),
    Buy(i64),
    Build(i64),
    Pilot(i64, bool),
}

/// Render the panel. `item` resolves a type to its display name.
pub fn show(ui: &mut egui::Ui, state: &mut AppState, item: &dyn Fn(i64) -> String) {
    let report = state.slot_scheduler.report.clone();
    let roster: Vec<(i64, String)> = state
        .characters
        .iter()
        .map(|character| (character.character_id, character.name.clone()))
        .collect();
    let pilot = |id: i64| -> String {
        roster
            .iter()
            .find(|(known, _)| *known == id)
            .map_or_else(|| "Unknown pilot".to_owned(), |(_, name)| name.clone())
    };
    let names = Names {
        item,
        pilot: &pilot,
    };
    let selection = state
        .industry_chain_selected_type_id
        .zip(parse_quantity(&state.industry_chain_quantity));
    let mut act = None;

    if std::mem::take(&mut state.slot_scheduler.reveal) {
        ui.scroll_to_cursor(Some(egui::Align::TOP));
    }
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, HEADING);
        if let Some(report) = &report {
            let status = report.status();
            let (bg, fg) = status_colors(status);
            widgets::badge(ui, status_label(status), bg, fg);
        }
        ui.label(small(format!("{} assumptions", ASSUMPTIONS.len())));
        widgets::provenance_popover(ui, ASSUMPTIONS_TITLE, &ASSUMPTIONS.join("\n"));
        if ui.small_button("Hide schedule").clicked() {
            act = Some(Act::Open(false));
        }
    });

    match &report {
        None => {
            ui.label(small(CHOOSE_GUIDANCE));
        }
        Some(report) => body(ui, report, &names, &mut act),
    }
    controls(ui, state, report.as_deref(), selection, &names, &mut act);

    let scheduler = &mut state.slot_scheduler;
    match act {
        None => return,
        Some(Act::Open(open)) => {
            tracing::debug!("[UI] order schedule open={open}");
            scheduler.open = open;
        }
        Some(Act::AddLine(product, quantity)) => {
            let added = scheduler.add_line(product, quantity);
            tracing::debug!(
                "[UI] order schedule line added={added} lines={}",
                scheduler.lines.len()
            );
        }
        Some(Act::RemoveLine(at)) => {
            if at < scheduler.lines.len() {
                scheduler.lines.remove(at);
            }
            tracing::debug!(
                "[UI] order schedule line removed lines={}",
                scheduler.lines.len()
            );
        }
        Some(Act::Lead(hours)) => {
            tracing::debug!("[UI] order schedule purchase_lead_hours={hours}");
            scheduler.lead_hours = hours;
        }
        Some(Act::Stock(on)) => {
            tracing::debug!("[UI] order schedule use_stock={on}");
            scheduler.use_stock = on;
        }
        Some(Act::Buy(_)) | Some(Act::Build(_)) => {
            let buying = matches!(act, Some(Act::Buy(_)));
            if let Some(Act::Buy(product)) | Some(Act::Build(product)) = act {
                if buying {
                    scheduler.buy.insert(product);
                } else {
                    scheduler.buy.remove(&product);
                }
            }
            tracing::debug!(
                "[UI] order schedule buy_instead={buying} bought_types={}",
                scheduler.buy.len()
            );
        }
        Some(Act::Pilot(id, included)) => {
            if included {
                scheduler.left_out.remove(&id);
            } else {
                scheduler.left_out.insert(id);
            }
            tracing::debug!(
                "[UI] order schedule pilot included={included} left_out={}",
                scheduler.left_out.len()
            );
        }
    }
    scheduler.touch();
}

fn body(ui: &mut egui::Ui, report: &Report, names: &Names, act: &mut Option<Act>) {
    let schedule = &report.schedule;
    let status = report.status();
    ui.label(
        egui::RichText::new(headline(report))
            .size(TOKENS.typography.body)
            .strong()
            .color(match status {
                Status::Blocked | Status::Late { .. } => theme::NEGATIVE,
                Status::OnTime { .. } => theme::POSITIVE,
                Status::Unverified => theme::WARNING,
                Status::Finishes => theme::TEXT_PRIMARY,
            }),
    );
    for &doubt in &report.doubts {
        ui.label(warn(doubt_text(doubt, names)));
    }
    if let StockUse::Unverified(why) = report.stock {
        ui.label(warn(format!("Stock not used \u{00b7} {why}")));
    }
    if schedule.output_withheld > 0 {
        ui.label(warn(format!(
            "{} may already be in stock \u{00b7} its output is not counted twice",
            plural(schedule.output_withheld, "finished job", "finished jobs")
        )));
    }
    for (&pilot, &count) in &schedule.deliver_first {
        ui.label(warn(format!(
            "{} must deliver {} to free a slot",
            (names.pilot)(pilot),
            plural(count, "finished job", "finished jobs")
        )));
    }
    if report.unlisted_skills > 0 {
        ui.label(warn(format!(
            "Skill needs unchecked for {}",
            plural(report.unlisted_skills, "blueprint type", "blueprint types")
        )));
    }
    timeline(ui, report, names);

    for stage in &schedule.blocked {
        ui.horizontal_wrapped(|ui| {
            widgets::badge(ui, "Blocked", theme::NEGATIVE_BG, theme::NEGATIVE);
            ui.label(block_text(stage, report, names));
        });
    }
    if let Some(path) = &schedule.critical {
        ui.label(egui::RichText::new(control_text(path, names)).strong());
    }
    for (alternative, extra) in schedule.alternatives.iter().zip(&report.extra_isk) {
        ui.horizontal_wrapped(|ui| {
            widgets::badge(ui, "What if", TOKENS.bg_brass_tint, theme::ACCENT_BRASS);
            ui.label(alternative_text(alternative, *extra, names));
            let name = (names.item)(alternative.buy);
            let button = ui.small_button("Buy instead");
            button.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    true,
                    format!("Buy {name} instead of building it"),
                )
            });
            if button.clicked() {
                *act = Some(Act::Buy(alternative.buy));
            }
        });
    }

    if schedule.jobs.len() > JOB_RENDER_MAX {
        ui.label(small(format!(
            "Showing {JOB_RENDER_MAX} of {} jobs.",
            schedule.jobs.len()
        )));
    }
    let mut order: Vec<usize> = (0..schedule.jobs.len()).collect();
    order.sort_by_key(|&at| (schedule.jobs[at].start, schedule.jobs[at].finish, at));
    for at in order.into_iter().take(JOB_RENDER_MAX) {
        let job = &schedule.jobs[at];
        ui.horizontal_wrapped(|ui| {
            ui.label(
                widgets::numeric_text(format!("{} to {}", clock(job.start), clock(job.finish)))
                    .color(theme::ACCENT_CYAN),
            );
            let (bg, fg) = kind_colors(job.kind);
            widgets::badge(ui, job.kind.label(), bg, fg);
            ui.label(egui::RichText::new(job_title(job, names)).strong());
            ui.label(job_place(job, names));
            ui.label(small(wait_text(job.wait, names)));
        });
    }
    if !schedule.purchases.is_empty() {
        let arrive = if schedule.purchase_at <= report.now {
            "no arrival delay set".to_owned()
        } else {
            format!("arriving {}", clock(schedule.purchase_at))
        };
        ui.label(small(format!(
            "{} to buy \u{00b7} {arrive}",
            plural(schedule.purchases.len(), "material", "materials")
        )));
    }
    let used = schedule.from_stock.len() + schedule.from_running.len();
    if used > 0 {
        ui.label(small(format!(
            "{} from free stock \u{00b7} {} from running jobs",
            plural(schedule.from_stock.len(), "type", "types"),
            plural(schedule.from_running.len(), "type", "types")
        )));
    }
}

fn controls(
    ui: &mut egui::Ui,
    state: &mut AppState,
    report: Option<&Report>,
    selection: Option<(i64, i64)>,
    names: &Names,
    act: &mut Option<Act>,
) {
    let hub = state.basket.hub.name;
    let typing = &mut state.text_input_focused;
    let scheduler = &mut state.slot_scheduler;
    ui.horizontal_wrapped(|ui| {
        ui.label(small("Order"));
        if scheduler.lines.is_empty() {
            ui.label(match selection {
                Some((product, quantity)) => format!(
                    "{} \u{00d7} {} \u{00b7} the product chosen above",
                    widgets::format_count(quantity),
                    (names.item)(product)
                ),
                None => "No product chosen".to_owned(),
            });
        }
        for (at, line) in scheduler.lines.iter().enumerate() {
            let name = (names.item)(line.product);
            ui.label(format!(
                "{} \u{00d7} {name}",
                widgets::format_count(line.quantity)
            ));
            let button = ui.small_button("Remove");
            button.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    true,
                    format!("Remove {name} from the order"),
                )
            });
            if button.clicked() {
                *act = Some(Act::RemoveLine(at));
            }
        }
        if let Some((product, quantity)) = selection {
            let name = (names.item)(product);
            let button = ui.small_button("Add line");
            button.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    true,
                    format!("Add {name} to the order"),
                )
            });
            if button.clicked() {
                *act = Some(Act::AddLine(product, quantity));
            }
        }
    });
    for &product in &scheduler.buy {
        ui.horizontal_wrapped(|ui| {
            let name = (names.item)(product);
            widgets::badge(ui, "What if", TOKENS.bg_brass_tint, theme::ACCENT_BRASS);
            ui.label(format!("Buying {name} instead of building it"));
            let button = ui.small_button("Build again");
            button.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Build {name} again"))
            });
            if button.clicked() {
                *act = Some(Act::Build(product));
            }
        });
    }
    // Each label stays on one line with its own control.
    ui.horizontal_wrapped(|ui| {
        let mut changed = false;
        let mut focused = false;
        ui.horizontal(|ui| {
            ui.label(small("Deliver by (UTC)"));
            let field = ui.add(
                egui::TextEdit::singleline(&mut scheduler.deadline)
                    .hint_text("2026-12-18 18:00")
                    .desired_width(132.0),
            );
            field.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Deliver by (UTC)")
            });
            changed |= field.changed();
            focused |= field.has_focus();
        });
        ui.horizontal(|ui| {
            ui.label(small("Purchases arrive after"));
            for choice in LEAD_HOURS {
                if ui
                    .selectable_label(scheduler.lead_hours == choice, format!("{choice} h"))
                    .clicked()
                {
                    *act = Some(Act::Lead(choice));
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label(small("Facility time bonus (%)"));
            let field = ui.add(
                egui::TextEdit::singleline(&mut scheduler.time_bonus_percent).desired_width(44.0),
            );
            field.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Facility time bonus (%)")
            });
            changed |= field.changed();
            focused |= field.has_focus();
        });
        *typing |= focused;
        let mut stock = scheduler.use_stock;
        let label = format!("Use free stock and running jobs at {hub}");
        if ui.checkbox(&mut stock, label).changed() {
            *act = Some(Act::Stock(stock));
        }
        if changed {
            scheduler.touch();
        }
    });
    if parse_deadline(&scheduler.deadline).is_err() {
        ui.label(warn(DEADLINE_HINT));
    }
    if parse_bonus(&scheduler.time_bonus_percent).is_none() {
        ui.label(warn(BONUS_HINT));
    }
    let Some(report) = report else {
        return;
    };
    for row in &report.pilots {
        ui.horizontal_wrapped(|ui| {
            let name = (names.pilot)(row.id);
            let mut included = row.included;
            let toggle = ui.checkbox(&mut included, &name);
            toggle.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::Role::CheckBox,
                    true,
                    row.included,
                    format!("Schedule {name}"),
                )
            });
            if toggle.changed() {
                *act = Some(Act::Pilot(row.id, included));
            }
            match row.gap {
                Some(gap) => {
                    ui.label(warn(gap.label()));
                }
                None => {
                    let [manufacturing, reaction] = row.slots;
                    ui.label(widgets::numeric_text(format!(
                        "Manufacturing {} of {} free \u{00b7} Reaction {} of {} free",
                        manufacturing.0, manufacturing.1, reaction.0, reaction.1
                    )));
                    if let Some(at) = row.read_at.filter(|&at| at > 0) {
                        ui.label(small(format!("read {}", clock(at))));
                    }
                }
            }
        });
    }
}
