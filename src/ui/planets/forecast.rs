//! Colony forecast panel (#694): when the selected colony first
//! stalls and what one visit should fix. The panel only reads the
//! forecast the shell keeps current and records the pilot's
//! horizon, next-login and preview choices; it never simulates.
//! Every rendered name is resolved; pin and planet ids stay hidden.

use crate::app::colony_forecast::{
    Basis, Entry, Forecast, Group, IssueKind, Preview, RouteStatus, StallKind, Window,
    HORIZON_DAYS, TRUSTED_OBSERVATION_SECS, VISIT_INTERVAL_HOURS,
};
use crate::app::state::AppState;
use crate::names::resolver::NameResolver;
use crate::ui::{theme, tokens::TOKENS, widgets};

pub const HEADING: &str = "Colony forecast";
pub const ASSUMPTIONS_TITLE: &str = "Forecast assumptions";
pub const STALE_OBSERVATION: &str = "Observation older than 72 h \u{00b7} reminders paused";
pub const NO_FORECAST: &str =
    "No forecast: this colony has no dated update or bundled schematics are unavailable.";
pub const ROW_RENDER_MAX: usize = 24;

/// UTC wall clock used by every time in the panel.
pub fn clock(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|t| t.format("%d %b %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown time".to_owned())
}

/// A stall time as text. A range keeps both bounds; a range with no
/// latest bound says so instead of inventing one.
pub fn window_label(window: Window, now: i64) -> String {
    match window {
        Window::Exact(at) if at <= now => format!("since {}", clock(at)),
        Window::Exact(at) => clock(at),
        Window::Between {
            earliest,
            latest: Some(latest),
        } => format!("{} to {}", clock(earliest), clock(latest)),
        Window::Between {
            earliest,
            latest: None,
        } => format!("{} or later", clock(earliest)),
    }
}

pub fn eta_label(window: Window, now: i64) -> String {
    let earliest = window.earliest();
    if earliest <= now {
        return match now - earliest {
            0 => "now".to_owned(),
            elapsed => format!("{} ago", widgets::format_countdown(elapsed)),
        };
    }
    let first = widgets::format_countdown(earliest - now);
    match window.latest() {
        Some(latest) if latest != earliest => {
            format!("in {first} to {}", widgets::format_countdown(latest - now))
        }
        _ => format!("in {first}"),
    }
}

fn kind_colors(kind: StallKind) -> (egui::Color32, egui::Color32) {
    match kind {
        StallKind::ExtractorExpiry => (theme::BG_FAINT, theme::ACCENT_CYAN),
        StallKind::InputStarvation => (theme::NEGATIVE_BG, theme::NEGATIVE),
        StallKind::OutputOverflow => (theme::WARNING_BG, theme::WARNING),
    }
}

fn commodity_name(resolver: &NameResolver, commodity: i64) -> String {
    if commodity > 0 {
        resolver.name(commodity)
    } else {
        "an input".to_owned()
    }
}

fn pin_label(resolver: &NameResolver, pin_type_id: i64, count: usize) -> String {
    let name = resolver.name(pin_type_id);
    if count > 1 {
        format!("{name} \u{00d7} {count}")
    } else {
        name
    }
}

/// One rendered warning row: what to move and which way, where, and
/// when. Strings only, so tests pin the copy without a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub kind: StallKind,
    pub when: String,
    pub eta: String,
    /// Transfer direction and commodity, e.g. `Import Water`.
    pub action: String,
    pub place: String,
    pub detail: Option<String>,
    pub modeled: bool,
    /// Accessible name of the row's preview button, when a storage
    /// pin can take the transfer.
    pub preview: Option<String>,
}

pub fn row(group: &Group, resolver: &NameResolver, now: i64) -> Row {
    let warning = &group.warning;
    let commodity = commodity_name(resolver, warning.commodity);
    let pin = pin_label(resolver, warning.pin_type_id, group.count);
    let transfer = warning.kind.transfer().label();
    let (action, place, detail, preview) = match warning.kind {
        StallKind::ExtractorExpiry => (format!("{transfer} \u{00b7} {commodity}"), pin, None, None),
        StallKind::InputStarvation => {
            let cycles = warning.cycles.map(|(low, high)| {
                if low == high {
                    format!("{low} cycles left")
                } else {
                    format!("{low} to {high} cycles left")
                }
            });
            let schematic = warning.schematic.clone().unwrap_or_default();
            let place = match warning.target {
                Some(target) => format!(
                    "{pin} \u{00b7} {schematic} \u{00b7} fed from {}",
                    resolver.name(target.pin_type_id)
                ),
                None => format!("{pin} \u{00b7} {schematic}"),
            };
            let preview = warning.target.map(|target| {
                format!(
                    "Preview import of {commodity} into {}",
                    resolver.name(target.pin_type_id)
                )
            });
            (format!("{transfer} {commodity}"), place, cycles, preview)
        }
        StallKind::OutputOverflow => (
            format!("{transfer} {commodity}"),
            format!("{pin} has no room left"),
            None,
            Some(format!("Preview pickup of {commodity} from {pin}")),
        ),
    };
    Row {
        kind: warning.kind,
        when: window_label(warning.window, now),
        eta: eta_label(warning.window, now),
        action,
        place,
        detail,
        modeled: warning.basis == Basis::Modeled,
        preview,
    }
}

/// One line per distinct route problem, names resolved.
pub fn issue_lines(forecast: &Forecast, resolver: &NameResolver) -> Vec<String> {
    forecast
        .issues
        .iter()
        .map(|issue| {
            let mut line = issue.kind.label().to_owned();
            if issue.kind == IssueKind::IncompleteDetail {
                line.push_str(&format!(
                    " \u{00b7} {} of {} pins returned",
                    forecast.pins_returned,
                    forecast.pins_expected.max(0)
                ));
            }
            if issue.pin_type_id > 0 {
                line.push_str(&format!(" \u{00b7} {}", resolver.name(issue.pin_type_id)));
            }
            if issue.commodity > 0 {
                line.push_str(&format!(" \u{00b7} {}", resolver.name(issue.commodity)));
            }
            line
        })
        .collect()
}

/// The single visit line above the rows. It reads the same visits
/// reminders and the session planner use, so the three never
/// disagree; a colony whose visits cannot be dated says why.
pub fn visit_line(entry: &Entry, now: i64, interval_hours: u16, days: u16) -> String {
    let visits = match entry.visits(now, interval_hours) {
        Ok(visits) => visits,
        Err(why) => return why.label().to_owned(),
    };
    let Some(visit) = visits.first() else {
        return format!("No stall inside {days} days");
    };
    let when = if visit.overdue {
        "Visit now".to_owned()
    } else {
        format!("Visit by {}", clock(visit.at()))
    };
    format!(
        "{when} \u{00b7} {} due within {interval_hours} h \u{00b7} {} later",
        visit.due,
        entry.forecast.warnings.len().saturating_sub(visit.due)
    )
}

/// How a preview moves the previewed warning.
pub fn preview_line(entry: &Entry, resolver: &NameResolver, now: i64) -> Option<String> {
    let preview = entry.preview.as_ref()?;
    let (kind, pin_id) = preview.request.subject;
    let find = |forecast: &Forecast| {
        forecast
            .warnings
            .iter()
            .find(|w| w.kind == kind && w.pin_id == pin_id)
            .map(|w| w.window)
    };
    let commodity = commodity_name(resolver, preview.request.target.commodity);
    let pin = resolver.name(preview.request.target.pin_type_id);
    let moved = widgets::format_count(preview.moved.abs());
    let transfer = if preview.request.units >= 0 {
        format!("Import {moved} \u{00d7} {commodity} into {pin}")
    } else {
        format!("Pick up {moved} \u{00d7} {commodity} from {pin}")
    };
    let before = find(&entry.forecast).map(|w| window_label(w, now));
    let effect = match (before, find(&preview.forecast)) {
        (Some(before), Some(after)) => format!("{before} moves to {}", window_label(after, now)),
        (Some(before), None) => format!("{before} moves past the horizon"),
        (None, _) => "that stall is no longer forecast".to_owned(),
    };
    Some(format!("{transfer} \u{00b7} {effect}"))
}

fn default_units(group: &Group, interval_hours: u16) -> i64 {
    match (group.warning.kind, group.warning.demand) {
        // Enough of the missing input to run one visit interval.
        (StallKind::InputStarvation, Some((per_cycle, cycle))) if cycle > 0 => {
            let cycles = (i64::from(interval_hours) * 3600 + cycle - 1) / cycle;
            per_cycle
                .saturating_mul(cycles)
                .saturating_mul(group.count as i64)
        }
        // A pickup takes everything the pin holds.
        (StallKind::OutputOverflow, _) => i64::MIN,
        _ => 0,
    }
}

/// Horizontal strip from now to the horizon with one mark per row:
/// a tick for a single time, a band for a range. `reach` is where
/// the first visit's cover ends.
fn timeline(
    ui: &mut egui::Ui,
    forecast: &Forecast,
    groups: &[Group],
    reach: Option<i64>,
    days: u16,
) {
    let width = ui.available_width().max(120.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 34.0), egui::Sense::hover());
    let marks = groups.len();
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Image,
            true,
            format!("Stall timeline \u{00b7} {marks} marks from now to +{days} d"),
        )
    });
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter_at(rect);
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + 4.0),
        egui::pos2(rect.right(), rect.top() + 18.0),
    );
    painter.rect_filled(track, 3.0, theme::BG_FAINT);
    painter.rect_stroke(
        track,
        3.0,
        egui::Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
        egui::StrokeKind::Inside,
    );
    // A horizon at or before the watch time must still give a
    // positive span: `clamp` panics on an inverted range.
    let span = forecast
        .horizon_end
        .saturating_sub(forecast.watch_from)
        .max(1);
    let x = |at: i64| {
        let offset = at.saturating_sub(forecast.watch_from).clamp(0, span);
        track.left() + track.width() * offset as f32 / span as f32
    };
    for group in groups {
        let (_, color) = kind_colors(group.warning.kind);
        let start = x(group.warning.window.earliest());
        if let Window::Between { latest, .. } = group.warning.window {
            let end = x(latest.unwrap_or(forecast.horizon_end));
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(start, track.top() + 2.0),
                    egui::pos2(end.max(start + 2.0), track.bottom() - 2.0),
                ),
                1.0,
                color.gamma_multiply(0.35),
            );
        }
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(start - 1.0, track.top()),
                egui::pos2(start + 1.0, track.bottom()),
            ),
            0.0,
            color,
        );
    }
    if let Some(reach) = reach.map(x) {
        painter.line_segment(
            [
                egui::pos2(reach, track.top() - 3.0),
                egui::pos2(reach, track.bottom() + 3.0),
            ],
            egui::Stroke::new(1.0_f32, theme::ACCENT_BRASS),
        );
    }
    let font = egui::FontId::proportional(TOKENS.typography.small);
    painter.text(
        egui::pos2(track.left(), rect.bottom()),
        egui::Align2::LEFT_BOTTOM,
        "now",
        font.clone(),
        theme::TEXT_SECONDARY,
    );
    painter.text(
        egui::pos2(track.right(), rect.bottom()),
        egui::Align2::RIGHT_BOTTOM,
        format!("+{days} d"),
        font,
        theme::TEXT_SECONDARY,
    );
}

enum Act {
    Horizon(u16),
    Interval(u16),
    Preview(Preview),
    Units(i64),
    Clear,
}

fn small(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .size(TOKENS.typography.small)
        .color(theme::TEXT_SECONDARY)
}

/// Render the panel for the selected colony. `colony` is the
/// resolved colony label shown beside the heading.
pub fn show(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver, colony: &str) {
    let now = state.now_utc().timestamp();
    let forecasts = &state.colony_forecast;
    let days = forecasts.horizon_days;
    let interval_hours = forecasts.visit_interval_hours;
    let mut act = None;
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, HEADING);
        ui.label(small(colony));
    });
    let Some(entry) = forecasts.current(
        state.active_character_id,
        state.planetary_selected_planet_id,
    ) else {
        ui.label(small(NO_FORECAST));
        return;
    };
    let forecast = &entry.forecast;
    let groups = forecast.groups();
    ui.horizontal_wrapped(|ui| {
        let (bg, fg) = match forecast.route_status {
            RouteStatus::Verified => (theme::POSITIVE_BG, theme::POSITIVE),
            RouteStatus::Contended => (theme::WARNING_BG, theme::WARNING),
            RouteStatus::Indeterminate | RouteStatus::Incomplete => {
                (theme::NEGATIVE_BG, theme::NEGATIVE)
            }
        };
        widgets::badge(ui, forecast.route_status.label(), bg, fg);
        if !entry.trusted(now) {
            widgets::badge(ui, STALE_OBSERVATION, theme::WARNING_BG, theme::WARNING);
        }
        ui.label(small(format!("{} assumptions", forecast.assumptions.len())));
        let body = forecast
            .assumptions
            .iter()
            .map(|a| a.text())
            .collect::<Vec<_>>()
            .join("\n");
        widgets::provenance_popover(ui, ASSUMPTIONS_TITLE, &body);
    });
    let headline = visit_line(entry, now, interval_hours, days);
    let first_visit = entry
        .visits(now, interval_hours)
        .ok()
        .and_then(|visits| visits.first().copied());
    let overdue = first_visit.is_some_and(|visit| visit.overdue);
    ui.label(
        egui::RichText::new(headline)
            .size(TOKENS.typography.body)
            .strong()
            .color(if overdue {
                theme::NEGATIVE
            } else if groups.is_empty() && forecast.issues.is_empty() {
                theme::POSITIVE
            } else {
                theme::TEXT_PRIMARY
            }),
    );
    timeline(
        ui,
        forecast,
        &groups,
        first_visit.map(|visit| visit.cutoff),
        days,
    );
    if groups.len() > ROW_RENDER_MAX {
        ui.label(small(format!(
            "Showing {ROW_RENDER_MAX} of {} warnings.",
            groups.len()
        )));
    }
    for group in groups.iter().take(ROW_RENDER_MAX) {
        let row = row(group, resolver, now);
        ui.horizontal_wrapped(|ui| {
            ui.label(widgets::numeric_text(&row.when).color(theme::ACCENT_CYAN));
            let (bg, fg) = kind_colors(row.kind);
            widgets::badge(ui, row.kind.label(), bg, fg);
            ui.label(egui::RichText::new(&row.action).strong());
            ui.label(&row.place);
            ui.label(small(&row.eta));
            if let Some(detail) = &row.detail {
                ui.label(small(detail));
            }
            if row.modeled {
                ui.label(small("modeled yield"));
            }
            if let (Some(name), Some(target)) = (&row.preview, group.warning.target) {
                let button = ui.small_button("Preview").on_hover_text(name);
                button.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, name.clone())
                });
                if button.clicked() {
                    act = Some(Act::Preview(Preview {
                        subject: (group.warning.kind, group.warning.pin_id),
                        target,
                        units: default_units(group, interval_hours),
                    }));
                }
            }
        });
    }
    for line in issue_lines(forecast, resolver) {
        ui.label(
            egui::RichText::new(line)
                .size(TOKENS.typography.small)
                .color(theme::WARNING),
        );
    }
    if let Some(line) = preview_line(entry, resolver, now) {
        ui.horizontal_wrapped(|ui| {
            widgets::badge(ui, "Preview", TOKENS.bg_brass_tint, theme::ACCENT_BRASS);
            ui.label(line);
            if let Some(preview) = &entry.preview {
                let sign = if preview.request.units >= 0 { 1 } else { -1 };
                let mut units = preview.moved.abs();
                let field = ui.add(
                    egui::DragValue::new(&mut units)
                        .range(0..=1_000_000_000_i64)
                        .speed(10.0),
                );
                field.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::SpinButton, true, "Preview units")
                });
                if field.changed() {
                    act = Some(Act::Units(sign * units));
                }
                if preview.request.units >= 0 && preview.moved < preview.request.units {
                    ui.label(small("limited by free space"));
                }
            }
            if ui.small_button("Clear preview").clicked() {
                act = Some(Act::Clear);
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(small(format!(
            "Colony state {} \u{00b7} read {}",
            clock(entry.state_at),
            clock(entry.observed_at)
        )));
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(small("Horizon"));
        for choice in HORIZON_DAYS {
            if ui
                .selectable_label(days == choice, format!("{choice} d"))
                .clicked()
            {
                act = Some(Act::Horizon(choice));
            }
        }
        ui.label(small("One visit covers"));
        for choice in VISIT_INTERVAL_HOURS {
            if ui
                .selectable_label(interval_hours == choice, format!("{choice} h"))
                .clicked()
            {
                act = Some(Act::Interval(choice));
            }
        }
    });
    debug_assert_eq!(TRUSTED_OBSERVATION_SECS, 72 * 3600, "stale copy says 72 h");
    let forecasts = &mut state.colony_forecast;
    match act {
        Some(Act::Horizon(choice)) => {
            tracing::debug!("[UI] colony forecast horizon_days={choice}");
            forecasts.horizon_days = choice;
        }
        Some(Act::Interval(choice)) => {
            tracing::debug!("[UI] colony forecast visit_interval_hours={choice}");
            forecasts.visit_interval_hours = choice;
        }
        Some(Act::Preview(preview)) => {
            tracing::debug!(
                "[UI] colony forecast preview requested import={}",
                preview.units >= 0
            );
            forecasts.preview = Some(preview);
        }
        Some(Act::Units(units)) => {
            if let Some(preview) = &mut forecasts.preview {
                preview.units = units;
            }
        }
        Some(Act::Clear) => {
            tracing::debug!("[UI] colony forecast preview cleared");
            forecasts.preview = None;
        }
        None => {}
    }
}
