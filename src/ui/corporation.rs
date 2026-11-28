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

use crate::app::state::{AppState, LoadState, StepUpRequest};
use crate::corporation::authority::AccessDecision;
use crate::corporation::fuel_clocks::{
    is_metenox, metenox_endurance, observed_fuel_bay, structure_fuel_view, structure_sort_key,
    FuelBay, FuelSeverity,
};
use crate::corporation::{
    format_countdown, format_isk_minor, wallet_total, CorpCapability, CorpPanelState, PanelPayload,
};
use crate::names::resolver::NameResolver;

use super::tokens::TOKENS;

/// Gauge bar height in points (layout constant, not a palette
/// or type-size decision).
const BAR_HEIGHT: f32 = 14.0;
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
pub fn access_badge_text(decision: &AccessDecision, from_cache: bool) -> &'static str {
    match decision {
        AccessDecision::NoCharacter => "No character selected",
        AccessDecision::ResolvingCorporation => "Resolving corporation",
        AccessDecision::MissingScope => "Authorization required",
        AccessDecision::Denied => "Access denied",
        AccessDecision::LeaseExpired => "Connect to verify corporation access",
        AccessDecision::Allowed { .. } => {
            if from_cache {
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
        let available = ui.available_width().max(120.0);
        let bar_width = (available * 0.55).clamp(80.0, 320.0);
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(bar_width, BAR_HEIGHT), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, TOKENS.radius_control, TOKENS.bg_input);
        painter.rect_stroke(
            rect,
            TOKENS.radius_control,
            egui::Stroke::new(1.0, TOKENS.stroke_hairline),
            egui::StrokeKind::Inside,
        );
        let fill_width = rect.width() * fraction.clamp(0.0, 1.0) as f32;
        if fill_width > 0.5 {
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
                RichText::new(access_badge_text(&panel.access, panel.from_cache))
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
/// Metenox/Skyhook-style dual gauges from exact seconds.
fn show_structures(
    ui: &mut egui::Ui,
    resolver: &NameResolver,
    data: &crate::corporation::CorpWorkspaceData,
    structures: &[crate::esi::models::CorpStructure],
    now: i64,
) {
    if structures.is_empty() {
        ui.label("No owned structures reported.");
        return;
    }
    let assets_panel = data.panel(CorpCapability::CorpAssets);
    let (asset_items, assets_at): (&[crate::esi::models::AssetItem], i64) =
        match assets_panel.and_then(|panel| panel.payload.as_ref()) {
            Some(PanelPayload::CorpAssets(items)) => (
                items.as_slice(),
                assets_panel.map(|panel| panel.fetched_at).unwrap_or(0),
            ),
            _ => (&[], 0),
        };
    let is_gas = |type_id: i64| resolver.name(type_id) == "Magmatic Gas";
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
            let bay: FuelBay =
                observed_fuel_bay(asset_items, structure.structure_id, assets_at, is_gas);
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
        match (
            view.observed_bay.fuel_blocks,
            view.observed_bay.magmatic_gas,
        ) {
            (
                crate::corporation::fuel_clocks::BayStock::Observed(blocks),
                crate::corporation::fuel_clocks::BayStock::Observed(gas),
            ) => {
                muted_label(
                    ui,
                    &format!("Observed fuel bay: {blocks} fuel blocks, {gas} Magmatic Gas"),
                );
            }
            (crate::corporation::fuel_clocks::BayStock::Observed(blocks), _) => {
                muted_label(ui, &format!("Observed fuel bay: {blocks} fuel blocks"));
            }
            _ => {
                muted_label(ui, "Observed fuel bay: unavailable");
            }
        }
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
                    "Modeled endurance (dated stock estimate): bottleneck {}",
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
            access_badge_text(&AccessDecision::MissingScope, false),
            "Authorization required"
        );
        assert_eq!(
            access_badge_text(&AccessDecision::Denied, false),
            "Access denied"
        );
        assert_eq!(
            access_badge_text(&AccessDecision::LeaseExpired, false),
            "Connect to verify corporation access"
        );
        assert_eq!(
            access_badge_text(
                &AccessDecision::Allowed {
                    lease_expires_at: 9
                },
                true
            ),
            "Stored data (access lease valid)"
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
