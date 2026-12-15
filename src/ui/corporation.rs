//! Corporation workspace (card #649): ten independently gated
//! panels over the grant-fenced domain in `crate::corporation`.
//!
//! Each panel renders only what ITS OWN grant unlocks for the
//! active character: a panel without a grant shows its own
//! step-up empty state and never borrows another character's
//! token or cache (corporation-module.md §1.1, §5.3). Widgets
//! contain no permission, fuel, or accounting formulas — every
//! number here comes from `corporation::authority` or
//! `corporation::fuel_clocks`. Colors and type sizes resolve
//! only through `TOKENS`; labels use resolved names only, so
//! no raw structure/division/corporation id can reach the UI.

use egui::{Pos2, Rect, RichText, Vec2};

use crate::app::doctrine_check::Action as DoctrineAction;
use crate::app::state::{AppState, LoadState, StepUpRequest};
use crate::corporation::authority::{
    check_access_due, check_access_seconds_remaining, AccessDecision,
};
use crate::corporation::fuel_clocks::{
    is_metenox, is_skyhook_type_name, metenox_endurance, observed_fuel_bay, skyhook_clock,
    structure_fuel_view, structure_sort_key, FuelBay, FuelSeverity,
};
use crate::corporation::{
    format_countdown, format_isk_minor, format_observed_at, wallet_total, CorpCapability,
    CorpPanelState, PanelPayload,
};
use crate::fitting::doctrine::{ReadinessTier, RoleSeats};
use crate::names::resolver::NameResolver;

use super::tokens::TOKENS;

/// Rows shown before an "and N more" fold, per panel.
const ROW_LIMIT: usize = 24;

/// Fraction of the widest bar a signed balance fills, by
/// absolute value (1.0 for the largest, 0.0 when all zero).
/// Pure and exact: `i128` inputs, one final `f64` for paint.
pub fn division_bar_fraction(balance_minor: i128, max_abs_minor: i128) -> f64 {
    if max_abs_minor <= 0 {
        return 0.0;
    }
    let fraction = balance_minor.unsigned_abs() as f64 / max_abs_minor.unsigned_abs() as f64;
    fraction.clamp(0.0, 1.0)
}

/// Short human label for each access decision. The locked
/// copy distinguishes missing scope, server denial, unresolved
/// membership, and an expired lease (spec §6.6).
pub fn access_badge_text(
    decision: &AccessDecision,
    from_cache: bool,
    has_payload: bool,
) -> &'static str {
    match decision {
        AccessDecision::NoCharacter => "No character selected",
        AccessDecision::ResolvingCorporation => "Resolving corporation",
        AccessDecision::MissingScope => "Authorization required",
        AccessDecision::Denied => "Access denied",
        AccessDecision::AuthorizationExpired => "Authorization expired — sign in again",
        AccessDecision::LeaseExpired => "Connect to verify corporation access",
        AccessDecision::Allowed { .. } => {
            // "Verified data" is claimed only when a payload is
            // actually present (review P3-2).
            if !has_payload {
                "Verified — no data yet"
            } else if from_cache {
                "Stored data (access lease valid)"
            } else {
                "Verified data"
            }
        }
    }
}

/// Severity paint color, always paired with severity text so
/// color is never the only signal.
fn severity_color(severity: FuelSeverity) -> egui::Color32 {
    match severity {
        FuelSeverity::ReportedExpiryPassed | FuelSeverity::Critical => TOKENS.negative,
        FuelSeverity::Low => TOKENS.warning,
        FuelSeverity::Normal => TOKENS.positive,
        FuelSeverity::Unknown => TOKENS.text_disabled,
    }
}

/// Deterministic human label for one ESI role word
/// (`Personnel_Manager` -> `Personnel manager`). Unknown role
/// strings stay visible as text but grant nothing locally.
pub fn humanize_role(role: &str) -> String {
    role.trim().replace('_', " ")
}

/// Strip EVE rich-text markup to safe plain text: anything
/// inside `<...>` (tags and `showinfo` ids) is dropped, never
/// rendered as a label (spec R7).
pub fn sanitize_eve_text(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag && !ch.is_control() => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

/// Whether a rendered line could expose a raw numeric EVE id:
/// a `#` followed by five or more digits, or a bare run of
/// seven or more digits. Division numbers (1-7), quantities,
/// and formatted ISK (grouped with commas) stay legitimate.
pub fn line_exposes_raw_id(line: &str) -> bool {
    let mut digit_run = 0usize;
    let mut after_hash = false;
    for ch in line.chars() {
        if ch == '#' {
            after_hash = true;
            digit_run = 0;
            continue;
        }
        if ch.is_ascii_digit() {
            digit_run += 1;
            if (after_hash && digit_run >= 5) || digit_run >= 7 {
                return true;
            }
        } else {
            digit_run = 0;
            after_hash = false;
        }
    }
    false
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    ui.heading(
        RichText::new("Corporation")
            .size(TOKENS.typography.heading)
            .color(TOKENS.text_primary),
    );
    let now = state.now_utc().timestamp();
    let active = state.active_character().cloned();
    ui.horizontal(|ui| {
        match &active {
            Some(character) => {
                let corporation = resolver.name(character.corporation_id);
                ui.label(
                    RichText::new(format!(
                        "{} - {}",
                        character.name,
                        if corporation.is_empty() {
                            "Unknown corporation".to_string()
                        } else {
                            corporation
                        }
                    ))
                    .size(TOKENS.typography.body)
                    .color(TOKENS.text_muted),
                );
            }
            None => {
                ui.label(
                    RichText::new(
                        "No character selected. Select a character to view their corporation.",
                    )
                    .size(TOKENS.typography.body)
                    .color(TOKENS.text_muted),
                );
            }
        }
        let can_refresh = active.is_some() && !state.demo;
        if ui
            .add_enabled(can_refresh, egui::Button::new("Refresh corporation data"))
            .clicked()
        {
            tracing::debug!("[CORP] corporation refresh requested from view");
            state.corporation_fetch_requested = true;
            state.status_message = "Corporation refresh requested.".to_string();
        }
    });
    if state.demo {
        ui.label(
            RichText::new(
                "Demo mode: invented sample corporation data (no network, no disk writes).",
            )
            .size(TOKENS.typography.small)
            .color(TOKENS.text_muted),
        );
    }
    match &state.corporation {
        LoadState::Loading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading corporation data...");
            });
        }
        LoadState::Empty => {
            ui.label("No corporation data yet. Refresh after signing in to load the panels your active character can see.");
        }
        LoadState::Error(message) => {
            ui.colored_label(
                TOKENS.negative,
                format!("Corporation data failed: {message}"),
            );
        }
        LoadState::Ready(data) => {
            if let Some(expiry) = data.earliest_lease_expiry() {
                let remaining = expiry - now;
                ui.label(
                    RichText::new(format!(
                        "Offline access lease: {} remaining",
                        format_countdown(remaining)
                    ))
                    .size(TOKENS.typography.small)
                    .color(TOKENS.text_muted),
                );
            }
            // Clone so step-up buttons can mutate `state` while
            // the panels render from owned data.
            let data = data.clone();
            // Fuel clocks and division wallets are the headline
            // gauges: render them first so they are above the
            // fold in the tab pane; the rest keep grant order.
            let headline = [
                crate::corporation::CorpCapability::CorpStructures,
                crate::corporation::CorpCapability::CorpWallets,
            ];
            for panel in data
                .panels
                .iter()
                .filter(|p| headline.contains(&p.capability))
                .chain(
                    data.panels
                        .iter()
                        .filter(|p| !headline.contains(&p.capability)),
                )
            {
                show_panel(ui, state, resolver, &data, panel, now);
            }
        }
    }
    show_doctrine_tally(ui, state);
}

/// One seat strip: ready, then preparing, then vacant, out of the seats
/// the plan requires. Colors come from `TOKENS` only.
fn seat_strip(ui: &mut egui::Ui, seats: &RoleSeats) {
    let width = TOKENS.bar_min_width * 2.0;
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(width, TOKENS.bar_height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, TOKENS.radius_control, TOKENS.bg_input);
    painter.rect_stroke(
        rect,
        TOKENS.radius_control,
        egui::Stroke::new(TOKENS.bar_stroke, TOKENS.stroke_hairline),
        egui::StrokeKind::Inside,
    );
    let total = seats.required.max(1) as f32;
    let ready = seats.ready.min(seats.required) as f32;
    let preparing = seats
        .preparing
        .min(seats.required - seats.ready.min(seats.required)) as f32;
    let mut left = rect.min.x;
    for (share, color) in [
        (ready / total, TOKENS.positive),
        (preparing / total, TOKENS.cyan_telemetry),
    ] {
        let right = left + rect.width() * share;
        if right - left > TOKENS.bar_fill_min {
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(left, rect.min.y), Pos2::new(right, rect.max.y)),
                TOKENS.radius_control,
                color,
            );
        }
        left = right;
    }
}

/// Organizer role tally (#696). Self-reported replies and checks of the
/// organizer's own linked pilots are drawn as two separate blocks and are
/// never added together.
pub fn show_doctrine_tally(ui: &mut egui::Ui, state: &mut AppState) {
    let now = state.now_utc().timestamp();
    let demo = state.demo;
    // Counts from a check are shown only while that check is still current:
    // a closed panel must not leave Ready counts behind once a read expires
    // or a reservation changes.
    let local: Option<Vec<(usize, usize)>> = state.doctrine_current().and_then(|(pack, audit)| {
        let pinned = state.doctrine.organizer.tally.plan()?;
        (pinned.revision == pack.revision).then(|| {
            (0..pack.roles.len())
                .map(|role| {
                    let ready = audit
                        .pilots
                        .iter()
                        .filter_map(|&pilot| audit.cell(role, pilot))
                        .filter(|cell| cell.chosen().tier() == Some(ReadinessTier::Ready))
                        .count();
                    (ready, audit.pilots.len())
                })
                .collect()
        })
    });
    let busy = state.doctrine.busy();
    let doctrine = &mut state.doctrine;
    let organizer = &mut doctrine.organizer;
    super::widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            super::widgets::section_title(ui, "Fleet doctrine readiness");
            ui.label(
                RichText::new("Local plan · nothing is sent")
                    .size(TOKENS.typography.small)
                    .color(TOKENS.text_muted),
            );
        });
        if let Some(note) = &organizer.notice {
            ui.colored_label(TOKENS.warning, note);
        }
        let Some(plan) = organizer.tally.shared_plan() else {
            let title = ui.label("Doctrine pack to pin");
            ui.add(
                egui::TextEdit::multiline(&mut organizer.paste)
                    .hint_text("Paste a doctrine pack with # Role lines and seat counts")
                    .desired_rows(4)
                    .desired_width(f32::INFINITY)
                    .font(TOKENS.typography.mono_font()),
            )
            .labelled_by(title.id);
            ui.horizontal_wrapped(|ui| {
                let ready = !organizer.paste.trim().is_empty() && !busy;
                if ui
                    .add_enabled(ready, egui::Button::new("Pin doctrine revision"))
                    .clicked()
                {
                    doctrine.action = Some(DoctrineAction::Pin);
                }
                if ui.button("Use example doctrine").clicked() {
                    organizer.paste = crate::app::doctrine_check::EXAMPLE_PACK.into();
                }
            });
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&plan.name).strong());
            ui.label(
                RichText::new(format!("Revision {}", plan.revision))
                    .font(TOKENS.typography.mono_font())
                    .color(TOKENS.text_muted),
            );
            if let Some(at) = plan.form_up {
                ui.label(
                    RichText::new(format!("Form-up {}", format_observed_at(at)))
                        .size(TOKENS.typography.small)
                        .color(TOKENS.text_muted),
                );
            }
            if ui.button("Copy plan file").clicked() {
                ui.ctx().copy_text(plan.plan_text());
                organizer.notice = Some("Plan file copied".into());
            }
            if ui
                .add_enabled(!demo && !busy, egui::Button::new("Save plan file"))
                .on_disabled_hover_text("Demo mode does not write files")
                .clicked()
            {
                doctrine.action = Some(DoctrineAction::SavePlan);
            }
            if ui.button("Unpin plan").clicked() {
                organizer.tally.unpin();
                organizer.notice = None;
                tracing::debug!("[CORP] doctrine plan unpinned");
            }
        });
        if organizer.tally.plan().is_none() {
            return;
        }
        let seats = organizer.tally.seats(now);
        ui.add_space(4.0);
        ui.label(
            RichText::new("Self-reported replies · not verified")
                .size(TOKENS.typography.body)
                .strong()
                .color(TOKENS.warning),
        );
        egui::Grid::new("doctrine_seats")
            .min_row_height(28.0)
            .spacing([16.0, 4.0])
            .show(ui, |ui| {
                for row in &seats {
                    ui.label(RichText::new(&row.role).strong());
                    seat_strip(ui, row);
                    let mut text = format!(
                        "{} ready · {} preparing · {} vacant of {}",
                        row.ready, row.preparing, row.vacant, row.required
                    );
                    if row.spare > 0 {
                        text.push_str(&format!(" · {} spare", row.spare));
                    }
                    ui.label(
                        RichText::new(text)
                            .font(TOKENS.typography.mono_font())
                            .color(if row.vacant == 0 {
                                TOKENS.positive
                            } else {
                                TOKENS.text_primary
                            }),
                    );
                    ui.end_row();
                }
            });
        let (expired, withdrawn) = (organizer.tally.expired(now), organizer.tally.withdrawn(now));
        if expired + withdrawn > 0 {
            ui.label(
                RichText::new(format!(
                    "{expired} expired and {withdrawn} withdrawn replies are not counted"
                ))
                .size(TOKENS.typography.small)
                .color(TOKENS.text_muted),
            );
        }
        ui.horizontal_wrapped(|ui| {
            let title = ui.label("Reply token");
            ui.add(
                egui::TextEdit::singleline(&mut organizer.reply)
                    .hint_text("Paste one readiness reply")
                    .desired_width(TOKENS.bar_max_width)
                    .font(TOKENS.typography.mono_font()),
            )
            .labelled_by(title.id);
            if ui
                .add_enabled(
                    !organizer.reply.trim().is_empty(),
                    egui::Button::new("Add reply"),
                )
                .clicked()
            {
                organizer.add_reply(now);
            }
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new("Checked on this machine · your linked pilots")
                .size(TOKENS.typography.body)
                .strong()
                .color(TOKENS.positive),
        );
        match &local {
            Some(rows) => {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(30));
                for (role, (ready, pilots)) in plan.roles.iter().zip(rows) {
                    ui.label(
                        RichText::new(format!(
                            "{} · {ready} of {pilots} linked pilots ready to undock",
                            role.name
                        ))
                        .size(TOKENS.typography.small)
                        .color(TOKENS.text_primary),
                    );
                }
            }
            None => {
                ui.label(
                    RichText::new("Run the doctrine self-check in Fittings for this revision")
                        .size(TOKENS.typography.small)
                        .color(TOKENS.text_muted),
                );
            }
        }
        ui.add_space(4.0);
        let summary = plan.summary(Some(&seats));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Discord summary preview").strong());
            if ui.button("Copy Discord summary").clicked() {
                ui.ctx().copy_text(summary.clone());
                organizer.notice = Some("Summary copied".into());
            }
        });
        egui::Frame::new()
            .fill(TOKENS.bg_input)
            .stroke(egui::Stroke::new(TOKENS.bar_stroke, TOKENS.stroke_hairline))
            .corner_radius(egui::CornerRadius::same(TOKENS.radius_control))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(summary.trim_end())
                        .font(TOKENS.typography.mono_font())
                        .color(TOKENS.text_primary),
                );
            });
    });
}

/// One horizontal gauge bar with a right-aligned value label.
/// Paint colors come from `TOKENS` only.
fn gauge_bar(
    ui: &mut egui::Ui,
    label: &str,
    fraction: f64,
    value_text: &str,
    color: egui::Color32,
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .size(TOKENS.typography.small)
                .color(TOKENS.text_muted),
        );
        let available = ui.available_width().max(TOKENS.bar_available_min);
        let bar_width = (available * TOKENS.bar_width_fraction)
            .clamp(TOKENS.bar_min_width, TOKENS.bar_max_width);
        let (rect, _) = ui.allocate_exact_size(
            Vec2::new(bar_width, TOKENS.bar_height),
            egui::Sense::hover(),
        );
        let painter = ui.painter();
        painter.rect_filled(rect, TOKENS.radius_control, TOKENS.bg_input);
        painter.rect_stroke(
            rect,
            TOKENS.radius_control,
            egui::Stroke::new(TOKENS.bar_stroke, TOKENS.stroke_hairline),
            egui::StrokeKind::Inside,
        );
        let fill_width = rect.width() * fraction.clamp(0.0, 1.0) as f32;
        if fill_width > TOKENS.bar_fill_min {
            let fill = Rect::from_min_max(rect.min, Pos2::new(rect.min.x + fill_width, rect.max.y));
            painter.rect_filled(fill, TOKENS.radius_control, color);
        }
        ui.label(
            RichText::new(value_text)
                .font(TOKENS.typography.mono_font())
                .color(TOKENS.text_primary),
        );
    });
}

/// Render one panel: access badge, locked empty state (with
/// its own step-up button), or the granted body.
fn show_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    data: &crate::corporation::CorpWorkspaceData,
    panel: &CorpPanelState,
    now: i64,
) {
    super::widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            super::widgets::section_title(ui, panel.capability.label());
            ui.label(
                RichText::new(access_badge_text(
                    &panel.access,
                    panel.from_cache,
                    panel.payload.is_some(),
                ))
                .size(TOKENS.typography.small)
                .color(if panel.access.is_allowed() {
                    TOKENS.positive
                } else {
                    TOKENS.warning
                }),
            );
        });
        if let Some(error) = &panel.error {
            ui.colored_label(TOKENS.negative, format!("Refresh failed: {error}"));
        }
        match (&panel.access, &panel.payload) {
            (AccessDecision::Allowed { .. }, Some(payload)) => {
                show_payload_body(ui, resolver, data, panel, payload, now);
            }
            (AccessDecision::MissingScope, _) => {
                locked_body(
                    ui,
                    state,
                    panel.capability,
                    "This panel needs its own EVE authorization for the active character.",
                );
            }
            (AccessDecision::Denied, _) => {
                ui.label(
                    "ESI did not authorize this character for this data. Access for this panel is revoked until a new authorization grant.",
                );
                denied_recovery_body(ui, state, panel.capability, now);
            }
            (AccessDecision::AuthorizationExpired, _) => {
                ui.label(
                    "Authorization expired — sign in again. Stored rows stay hidden until this character signs in again; nothing was deleted.",
                );
                sign_in_again_body(ui, state, panel.capability);
            }
            (AccessDecision::ResolvingCorporation, _) => {
                ui.label("Resolving corporation. Private corporation panels open once membership is confirmed.");
            }
            (AccessDecision::LeaseExpired, _) => {
                ui.label("Connect to verify corporation access. Stored rows stay hidden until this panel re-verifies online.");
            }
            (AccessDecision::NoCharacter, _) => {
                ui.label("Select a character to view their corporation.");
            }
            (AccessDecision::Allowed { .. }, None) => {
                ui.label("No cached data for this panel yet. Refresh to load it.");
            }
        }
    });
}

/// The step-up empty state for one panel. The button requests
/// exactly this panel's single scope for the ACTIVE character;
/// no other character's token is ever substituted.
fn locked_body(ui: &mut egui::Ui, state: &mut AppState, capability: CorpCapability, text: &str) {
    ui.label(text);
    let Some(character_id) = state.active_character_id else {
        return;
    };
    let enabled = !state.auth.is_busy() && !state.demo;
    if ui
        .add_enabled(
            enabled,
            egui::Button::new(format!("Authorize {}", capability.label().to_lowercase())),
        )
        .clicked()
    {
        tracing::debug!(
            "[CORP] step-up requested capability={}",
            capability.storage_key()
        );
        state.stepup_requested = Some(StepUpRequest::new(character_id, capability.stepup_scopes()));
        state.status_message =
            "EVE SSO requested: your browser should open to login.eveonline.com.".to_string();
    }
}

/// Recovery for a Denied panel (review P1-1): an explicit
/// Check access probe at most once per hour (spec sections
/// 4.2/5.2; the guard reads `now_utc()` through the caller),
/// plus sign-in again for a fresh grant. Neither action
/// widens access locally — the server answer decides.
fn denied_recovery_body(
    ui: &mut egui::Ui,
    state: &mut AppState,
    capability: CorpCapability,
    now: i64,
) {
    let due = check_access_due(state.corp_last_access_check_at, now);
    let enabled = due && !state.auth.is_busy() && !state.demo;
    if ui
        .add_enabled(enabled, egui::Button::new("Check access"))
        .clicked()
    {
        tracing::debug!(
            "[CORP] check access requested capability={}",
            capability.storage_key()
        );
        state.corp_last_access_check_at = Some(now);
        if !state.corp_access_check_requested.contains(&capability) {
            state.corp_access_check_requested.push(capability);
        }
        state.corporation_fetch_requested = true;
        state.status_message = "Checking corporation access...".to_string();
    }
    if let Some(remaining) = check_access_seconds_remaining(state.corp_last_access_check_at, now) {
        muted_label(
            ui,
            &format!(
                "Next access check available in {}",
                format_countdown(remaining)
            ),
        );
    }
    sign_in_again_body(ui, state, capability);
}

/// Sign in again for the ACTIVE character through the existing
/// step-up flow (this panel's single scope). A successful
/// sign-in advances the grant generation on landing, which is
/// what clears Denied / AuthorizationExpired for good.
fn sign_in_again_body(ui: &mut egui::Ui, state: &mut AppState, capability: CorpCapability) {
    let Some(character_id) = state.active_character_id else {
        return;
    };
    let enabled = !state.auth.is_busy() && !state.demo;
    if ui
        .add_enabled(enabled, egui::Button::new("Sign in again"))
        .clicked()
    {
        tracing::debug!(
            "[CORP] sign in again requested capability={}",
            capability.storage_key()
        );
        state.stepup_requested = Some(StepUpRequest::new(character_id, capability.stepup_scopes()));
        state.status_message =
            "EVE SSO requested: your browser should open to login.eveonline.com.".to_string();
    }
}

fn mono_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(TOKENS.typography.mono_font())
            .color(TOKENS.text_primary),
    );
}

fn muted_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(TOKENS.typography.small)
            .color(TOKENS.text_muted),
    );
}

fn show_payload_body(
    ui: &mut egui::Ui,
    resolver: &NameResolver,
    data: &crate::corporation::CorpWorkspaceData,
    panel: &CorpPanelState,
    payload: &PanelPayload,
    now: i64,
) {
    match payload {
        PanelPayload::OwnRoles(roles) => {
            for (label, set) in [
                ("General", &roles.roles),
                ("At headquarters", &roles.roles_at_hq),
                ("At base", &roles.roles_at_base),
                ("At other locations", &roles.roles_at_other),
            ] {
                let rendered = if set.is_empty() {
                    "None reported".to_string()
                } else {
                    set.iter()
                        .map(|role| humanize_role(role))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                ui.label(format!("{label}: {rendered}"));
            }
            muted_label(ui, "Reported roles describe role evidence, not a verified inventory grant or structure access list.");
        }
        PanelPayload::OwnTitles(own) => {
            let definitions = data
                .panel(CorpCapability::CorpTitles)
                .and_then(|titles_panel| titles_panel.payload.as_ref());
            let name_of = |title_id: i64| -> Option<String> {
                if let Some(PanelPayload::CorpTitles(defs)) = definitions {
                    defs.iter()
                        .find(|def| def.title_id == title_id)
                        .map(|def| sanitize_eve_text(&def.name))
                } else {
                    None
                }
            };
            if own.is_empty() {
                ui.label("No title assignments reported.");
            }
            for title in own.iter().take(ROW_LIMIT) {
                match name_of(title.title_id) {
                    Some(name) if !name.is_empty() => {
                        ui.label(name);
                    }
                    _ => {
                        muted_label(ui, "Title name unavailable");
                    }
                }
            }
            if own.len() > ROW_LIMIT {
                muted_label(ui, &format!("and {} more", own.len() - ROW_LIMIT));
            }
            if definitions.is_none() && !own.is_empty() {
                muted_label(ui, "Title names need the corporation titles authorization.");
            }
        }
        PanelPayload::Standings(standings) => {
            if standings.is_empty() {
                ui.label("No NPC standings reported.");
            }
            for standing in standings.iter().take(ROW_LIMIT) {
                ui.horizontal(|ui| {
                    ui.label(resolver.name(standing.from_id));
                    mono_label(ui, &format!("{:+.2}", standing.standing));
                });
            }
            if standings.len() > ROW_LIMIT {
                muted_label(ui, &format!("and {} more", standings.len() - ROW_LIMIT));
            }
            muted_label(
                ui,
                "Personal NPC standings only; these are not corporation standings.",
            );
        }
        PanelPayload::Membership(members) => {
            ui.label(format!("Roster: {} returned members", members.len()));
            for member_id in members.iter().take(ROW_LIMIT) {
                ui.label(resolver.name(*member_id));
            }
            if members.len() > ROW_LIMIT {
                muted_label(ui, &format!("and {} more", members.len() - ROW_LIMIT));
            }
        }
        PanelPayload::Tracking(rows) => {
            let week = 7 * 86_400;
            let mut recent = 0usize;
            let mut unreported = 0usize;
            for row in rows {
                match row
                    .logon_date
                    .as_deref()
                    .and_then(crate::corporation::parse_esi_instant)
                {
                    Some(logon) if now - logon <= week && logon <= now => recent += 1,
                    Some(_) => {}
                    None => unreported += 1,
                }
            }
            ui.label(format!(
                "{} tracked members; {} with a login reported in the last 7 days; {} not reported",
                rows.len(),
                recent,
                unreported
            ));
            muted_label(
                ui,
                "Reported login history only; it does not show who is online now.",
            );
        }
        PanelPayload::CorpTitles(definitions) => {
            if definitions.is_empty() {
                ui.label("No corporation titles defined.");
            }
            for definition in definitions.iter().take(ROW_LIMIT) {
                let name = sanitize_eve_text(&definition.name);
                ui.label(if name.is_empty() {
                    "Title name unavailable".to_string()
                } else {
                    name
                });
            }
            if definitions.len() > ROW_LIMIT {
                muted_label(ui, &format!("and {} more", definitions.len() - ROW_LIMIT));
            }
            muted_label(
                ui,
                "Title names describe labels only; they never grant panels by themselves.",
            );
        }
        PanelPayload::Divisions(divisions) => {
            if divisions.hangar.is_empty() && divisions.wallet.is_empty() {
                ui.label("No custom division names reported. Divisions keep their Division 1 to 7 labels.");
            }
            for row in &divisions.wallet {
                ui.label(format!(
                    "Wallet division {}: {}",
                    row.division,
                    sanitize_eve_text(&row.name)
                ));
            }
            for row in &divisions.hangar {
                ui.label(format!(
                    "Hangar division {}: {}",
                    row.division,
                    sanitize_eve_text(&row.name)
                ));
            }
        }
        PanelPayload::CorpAssets(items) => {
            ui.label(format!(
                "{} reported asset rows in this snapshot.",
                items.len()
            ));
            muted_label(ui, "Asset locations from this snapshot also supply the observed fuel bays on the structures panel.");
        }
        PanelPayload::CorpStructures(structures) => {
            show_structures(ui, resolver, data, structures, now);
        }
        PanelPayload::CorpWallets(balances) => {
            show_wallets(ui, data, balances, panel);
        }
    }
}

/// The observed-bay provenance line. Pure so every branch is
/// unit-pinned: an observed gas count stays visible even when
/// blocks are unobserved (review P2-4), and nothing observed
/// reads "unavailable", never zero.
pub fn observed_bay_line(bay: &FuelBay) -> String {
    use crate::corporation::fuel_clocks::BayStock;
    match (bay.fuel_blocks, bay.magmatic_gas) {
        (BayStock::Observed(blocks), BayStock::Observed(gas)) => {
            format!("Observed fuel bay: {blocks} fuel blocks, {gas} Magmatic Gas")
        }
        (BayStock::Observed(blocks), _) => {
            format!("Observed fuel bay: {blocks} fuel blocks")
        }
        (_, BayStock::Observed(gas)) => {
            format!("Observed fuel bay: {gas} Magmatic Gas (fuel blocks unavailable)")
        }
        _ => "Observed fuel bay: unavailable".to_string(),
    }
}

/// Wallet division bars in exact minor units. Missing
/// divisions render as Unknown (never a zero bar), and the
/// total is labeled complete only with all seven (R24).
fn show_wallets(
    ui: &mut egui::Ui,
    data: &crate::corporation::CorpWorkspaceData,
    balances: &[crate::corporation::CorpWalletDivisionBalance],
    panel: &CorpPanelState,
) {
    let wallet_names: Vec<(i64, String)> = match data
        .panel(CorpCapability::Divisions)
        .and_then(|divisions| divisions.payload.as_ref())
    {
        Some(PanelPayload::Divisions(divisions)) => divisions
            .wallet
            .iter()
            .map(|row| (row.division, sanitize_eve_text(&row.name)))
            .collect(),
        _ => Vec::new(),
    };
    let label_of = |division: u8| -> String {
        wallet_names
            .iter()
            .find(|(number, _)| *number == i64::from(division))
            .map(|(_, name)| name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("Division {division}"))
    };
    let max_abs = balances
        .iter()
        .map(|row| row.balance_minor)
        .max_by_key(|minor| minor.unsigned_abs())
        .unwrap_or(0);
    for division in 1..=7u8 {
        let label = label_of(division);
        match balances.iter().find(|row| row.division == division) {
            Some(row) => {
                let fraction = division_bar_fraction(row.balance_minor, max_abs);
                let color = if row.balance_minor < 0 {
                    TOKENS.negative
                } else {
                    TOKENS.brass_sight
                };
                gauge_bar(
                    ui,
                    &label,
                    fraction,
                    &format_isk_minor(row.balance_minor),
                    color,
                );
            }
            None => {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(label)
                            .size(TOKENS.typography.small)
                            .color(TOKENS.text_muted),
                    );
                    muted_label(ui, "Unknown balance");
                });
            }
        }
    }
    let total = wallet_total(balances);
    let total_line = if total.complete {
        format!("All divisions: {}", format_isk_minor(total.minor))
    } else {
        format!(
            "Known balances subtotal ({} of 7 divisions): {}",
            total.known_divisions,
            format_isk_minor(total.minor)
        )
    };
    mono_label(ui, &total_line);
    if panel.from_cache {
        muted_label(
            ui,
            "Showing stored balances inside their one-hour access lease.",
        );
    }
}

/// Structure cards sorted by reported-expiry severity, with
/// the three fuel fields kept visibly distinct (R20-R22) and
/// Metenox dual gauges from exact seconds. Orbital Skyhooks
/// never appear in this fueled list: they render on their
/// dedicated reagent/vulnerability card below (review P1-2).
fn show_structures(
    ui: &mut egui::Ui,
    resolver: &NameResolver,
    data: &crate::corporation::CorpWorkspaceData,
    structures: &[crate::esi::models::CorpStructure],
    now: i64,
) {
    // Partition Skyhooks out of the fueled list: a structure
    // is a Skyhook when an observation names it or its resolved
    // catalogue type name is Orbital Skyhook. The player-chosen
    // structure name is never the signal.
    let is_skyhook = |structure: &crate::esi::models::CorpStructure| {
        data.skyhooks
            .iter()
            .any(|observation| observation.structure_id == structure.structure_id)
            || is_skyhook_type_name(&resolver.name(structure.type_id))
    };
    let skyhook_structures: Vec<&crate::esi::models::CorpStructure> =
        structures.iter().filter(|s| is_skyhook(s)).collect();
    let fueled: Vec<&crate::esi::models::CorpStructure> =
        structures.iter().filter(|s| !is_skyhook(s)).collect();
    if fueled.is_empty() && skyhook_structures.is_empty() && data.skyhooks.is_empty() {
        ui.label("No owned structures reported.");
        return;
    }
    let structures: Vec<crate::esi::models::CorpStructure> = fueled.into_iter().cloned().collect();
    let assets_panel = data.panel(CorpCapability::CorpAssets);
    let (asset_items, assets_at): (&[crate::esi::models::AssetItem], i64) =
        match assets_panel.and_then(|panel| panel.payload.as_ref()) {
            Some(PanelPayload::CorpAssets(items)) => (
                items.as_slice(),
                assets_panel.map(|panel| panel.fetched_at).unwrap_or(0),
            ),
            _ => (&[], 0),
        };
    let mut views: Vec<(
        &crate::esi::models::CorpStructure,
        crate::corporation::fuel_clocks::StructureFuelView,
        String,
    )> = structures
        .iter()
        .map(|structure| {
            let display_name = structure
                .reported_name()
                .map(sanitize_eve_text)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Structure name unavailable".to_string());
            // Gas matched by SDE type id inside the domain;
            // no resolved name is load-bearing (review P2-4).
            let bay: FuelBay = observed_fuel_bay(asset_items, structure.structure_id, assets_at);
            let modeled = if is_metenox(structure) {
                Some(metenox_endurance(&bay))
            } else {
                None
            };
            let view = structure_fuel_view(structure, bay, modeled, now);
            (structure, view, display_name)
        })
        .collect();
    views.sort_by(|(_, a, a_name), (_, b, b_name)| {
        structure_sort_key(a, a_name).cmp(&structure_sort_key(b, b_name))
    });
    for (structure, view, display_name) in &views {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(view.severity.label())
                    .size(TOKENS.typography.small)
                    .color(severity_color(view.severity)),
            );
            ui.label(display_name.clone());
            muted_label(ui, &resolver.name(structure.system_id));
        });
        ui.horizontal(|ui| {
            muted_label(ui, &format!("State: {}", humanize_role(&structure.state)));
            if is_metenox(structure) {
                muted_label(ui, "Metenox Moon Drill");
            }
            match view.reported_remaining_seconds {
                Some(remaining) => {
                    mono_label(
                        ui,
                        &format!(
                            "ESI-reported fuel expiry in {}",
                            format_countdown(remaining)
                        ),
                    );
                }
                None => muted_label(ui, "Fuel data unavailable"),
            }
        });
        muted_label(ui, &observed_bay_line(&view.observed_bay));
        if let Some(modeled) = &view.modeled {
            let horizon = modeled
                .fuel_blocks_seconds
                .into_iter()
                .chain(modeled.magmatic_gas_seconds)
                .max()
                .unwrap_or(0)
                .max(1);
            if let Some(seconds) = modeled.fuel_blocks_seconds {
                gauge_bar(
                    ui,
                    "Fuel blocks",
                    seconds as f64 / horizon as f64,
                    &format_countdown(seconds),
                    TOKENS.cyan_telemetry,
                );
            }
            if let Some(seconds) = modeled.magmatic_gas_seconds {
                gauge_bar(
                    ui,
                    "Magmatic gas",
                    seconds as f64 / horizon as f64,
                    &format_countdown(seconds),
                    TOKENS.brass_sight,
                );
            }
            muted_label(
                ui,
                &format!(
                    "Modeled endurance (dated stock estimate, observed {}): bottleneck {}",
                    format_observed_at(modeled.observed_at),
                    modeled.bottleneck.label()
                ),
            );
        }
        if let Some(services) = &structure.services {
            if services.is_empty() {
                muted_label(ui, "Services: none reported online or offline");
            } else {
                let rendered = services
                    .iter()
                    .map(|service| format!("{} ({})", service.name, humanize_role(&service.state)))
                    .collect::<Vec<_>>()
                    .join(", ");
                muted_label(ui, &format!("Services: {rendered}"));
            }
        }
        ui.separator();
    }
    show_skyhook_card(ui, resolver, data, &skyhook_structures, now);
}

/// Dedicated Orbital Skyhook card (Equinox, review P1-2):
/// reagent silo stock (mature/immature) and the theft
/// vulnerability window countdown, with NO fuel expiry line —
/// Skyhooks burn no fuel. Unobserved Skyhooks (a detected
/// Skyhook structure with no sovereignty observation) render
/// "Sovereignty data required" instead of invented stock.
fn show_skyhook_card(
    ui: &mut egui::Ui,
    resolver: &NameResolver,
    data: &crate::corporation::CorpWorkspaceData,
    skyhook_structures: &[&crate::esi::models::CorpStructure],
    now: i64,
) {
    if data.skyhooks.is_empty() && skyhook_structures.is_empty() {
        return;
    }
    super::widgets::section_title(ui, "Orbital Skyhook");
    for observation in &data.skyhooks {
        let clock = skyhook_clock(observation, now);
        let display_name = {
            let cleaned = sanitize_eve_text(&observation.structure_name);
            if cleaned.is_empty() {
                "Orbital Skyhook".to_string()
            } else {
                cleaned
            }
        };
        ui.horizontal(|ui| {
            ui.label(display_name);
            muted_label(ui, "Orbital Skyhook");
        });
        if clock.has_stock() {
            let mature = clock
                .mature_quantity
                .map(|quantity| quantity.to_string())
                .unwrap_or_else(|| "unobserved".to_string());
            let immature = clock
                .immature_quantity
                .map(|quantity| quantity.to_string())
                .unwrap_or_else(|| "unobserved".to_string());
            ui.label(format!(
                "Reagent silo: {} mature {}, {} immature",
                mature,
                clock.reagent.label(),
                immature
            ));
            if let Some(total) = clock.total_quantity {
                muted_label(
                    ui,
                    &format!("Total silo stock: {} {}", total, clock.reagent.label()),
                );
            }
        } else {
            muted_label(ui, "Reagent silo: Sovereignty data required");
        }
        match clock.vulnerability_remaining_seconds {
            Some(remaining) if remaining > 0 => {
                mono_label(
                    ui,
                    &format!(
                        "Theft vulnerability window opens in {}",
                        format_countdown(remaining)
                    ),
                );
            }
            Some(_) => {
                ui.label(
                    RichText::new("Theft vulnerability window open")
                        .size(TOKENS.typography.small)
                        .color(TOKENS.warning),
                );
            }
            None => muted_label(ui, "Vulnerability window: not reported"),
        }
        muted_label(
            ui,
            &format!("Observed {}", format_observed_at(clock.observed_at)),
        );
        ui.separator();
    }
    // Detected Skyhooks without any observation.
    for structure in skyhook_structures {
        if data
            .skyhooks
            .iter()
            .any(|observation| observation.structure_id == structure.structure_id)
        {
            continue;
        }
        let display_name = structure
            .reported_name()
            .map(sanitize_eve_text)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Structure name unavailable".to_string());
        ui.horizontal(|ui| {
            ui.label(display_name);
            muted_label(ui, &resolver.name(structure.system_id));
        });
        muted_label(ui, "Sovereignty data required");
        ui.separator();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_fractions_are_exact_and_clamped() {
        assert_eq!(division_bar_fraction(0, 0), 0.0);
        assert_eq!(division_bar_fraction(50, 100), 0.5);
        assert_eq!(division_bar_fraction(-100, 100), 1.0);
        assert_eq!(division_bar_fraction(1_000, 100), 1.0);
        // Trillion-scale inputs stay proportional without i64 loss.
        assert_eq!(
            division_bar_fraction(500_000_000_000_001, 1_000_000_000_000_002),
            0.5
        );
    }

    #[test]
    fn access_badges_distinguish_every_locked_state() {
        assert_eq!(
            access_badge_text(&AccessDecision::MissingScope, false, false),
            "Authorization required"
        );
        assert_eq!(
            access_badge_text(&AccessDecision::Denied, false, false),
            "Access denied"
        );
        assert_eq!(
            access_badge_text(&AccessDecision::AuthorizationExpired, false, false),
            "Authorization expired — sign in again"
        );
        assert_eq!(
            access_badge_text(&AccessDecision::LeaseExpired, false, false),
            "Connect to verify corporation access"
        );
        assert_eq!(
            access_badge_text(
                &AccessDecision::Allowed {
                    lease_expires_at: 9
                },
                true,
                true
            ),
            "Stored data (access lease valid)"
        );
        // Review P3-2: Allowed without a payload never claims
        // "Verified data".
        assert_eq!(
            access_badge_text(
                &AccessDecision::Allowed {
                    lease_expires_at: 9
                },
                false,
                false
            ),
            "Verified — no data yet"
        );
        assert_eq!(
            access_badge_text(
                &AccessDecision::Allowed {
                    lease_expires_at: 9
                },
                false,
                true
            ),
            "Verified data"
        );
    }

    #[test]
    fn observed_bay_line_covers_every_branch() {
        use crate::corporation::fuel_clocks::BayStock;
        let bay = |blocks: BayStock, gas: BayStock| FuelBay {
            fuel_blocks: blocks,
            magmatic_gas: gas,
            observed_at: 1,
        };
        assert_eq!(
            observed_bay_line(&bay(BayStock::Observed(420), BayStock::Observed(9_000))),
            "Observed fuel bay: 420 fuel blocks, 9000 Magmatic Gas"
        );
        assert_eq!(
            observed_bay_line(&bay(BayStock::Observed(420), BayStock::Unavailable)),
            "Observed fuel bay: 420 fuel blocks"
        );
        // Review P2-4: gas stays visible when blocks are missing.
        assert_eq!(
            observed_bay_line(&bay(BayStock::Unavailable, BayStock::Observed(750))),
            "Observed fuel bay: 750 Magmatic Gas (fuel blocks unavailable)"
        );
        assert_eq!(
            observed_bay_line(&bay(BayStock::Unavailable, BayStock::Unavailable)),
            "Observed fuel bay: unavailable"
        );
    }

    #[test]
    fn eve_text_sanitization_and_raw_id_guard() {
        assert_eq!(
            sanitize_eve_text(r#"<a href="showinfo:5//30000142">Jita</a> HQ"#),
            "Jita HQ"
        );
        assert_eq!(sanitize_eve_text("Plain name"), "Plain name");
        assert!(line_exposes_raw_id("Structure #1042091234567"));
        assert!(line_exposes_raw_id("item 1234567 here"));
        assert!(!line_exposes_raw_id("Division 7: 1,234.05 ISK"));
        assert!(!line_exposes_raw_id("Roster: 42 returned members"));
        assert!(!line_exposes_raw_id("Fuel blocks: 500"));
    }
}
