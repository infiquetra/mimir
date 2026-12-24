//! Command Deck: training, wallet activity, operations, and the pilot roster.

use std::collections::{HashMap, HashSet};

use chrono::Utc;

use super::portraits::{self, PortraitImageCache};
use super::skills;
use super::theme;
use super::wallet::activity_label;
use super::widgets;
use crate::app::state::{AppState, CharacterSummary, LoadState, SkillsData, View};
use crate::esi::models::SkillQueueItem;
use crate::fitting::{eft::CATEGORY_SHIP, DogmaCatalogue};
use crate::names::fitting_types::FittingTypes;
use crate::names::resolver::NameResolver;
use crate::names::sde::Sde;
use crate::storage::repositories::CharacterRow;

/// Derive the `(training_text, training_muted, finishes_text, finishes_muted)`
/// cells for the Dashboard character table, distinguishing unloaded skill state
/// (`"not loaded"`) from a loaded empty queue (`"idle"` / `"paused"`).
pub fn character_training_cells(
    summary: Option<&CharacterSummary>,
    active_skills: Option<&SkillsData>,
    sde: &Sde,
    now: chrono::DateTime<Utc>,
) -> (String, bool, String, bool) {
    let skills_loaded = summary.and_then(|s| s.queue_len).is_some()
        || summary
            .and_then(|s| s.training_skill_name.as_ref())
            .is_some()
        || active_skills.is_some();
    if !skills_loaded {
        return (
            "not loaded".to_string(),
            true,
            "not loaded".to_string(),
            true,
        );
    }
    let (training, finish) = if let Some(data) = active_skills {
        let item = skills::active_or_first_queue_item(&data.queue, now);
        (
            item.map(|q| sde.skill_name(q.skill_id)),
            item.and_then(|q| q.finish_date.as_deref()),
        )
    } else {
        (
            summary.and_then(|s| s.training_skill_name.clone()),
            summary.and_then(|s| s.training_finish_date.as_deref()),
        )
    };
    let (training_text, training_muted) = match training {
        Some(name) => (name, false),
        None => ("idle".to_string(), true),
    };
    (
        training_text,
        training_muted,
        widgets::countdown_label(finish, now),
        false,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpsTone {
    Primary,
    Accent,
    Positive,
    Warning,
    Secondary,
    Muted,
}

impl OpsTone {
    pub fn color(self) -> egui::Color32 {
        match self {
            OpsTone::Primary => theme::TEXT_PRIMARY,
            OpsTone::Accent => theme::ACCENT_CYAN,
            OpsTone::Positive => theme::POSITIVE,
            OpsTone::Warning => theme::WARNING,
            OpsTone::Secondary => theme::TEXT_SECONDARY,
            OpsTone::Muted => theme::TEXT_SECONDARY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsMetric {
    pub value: String,
    pub detail: Option<String>,
    pub tone: OpsTone,
    meter: Option<(u8, String)>,
}

impl OpsMetric {
    fn plain(value: impl Into<String>, tone: OpsTone) -> Self {
        Self {
            value: value.into(),
            detail: None,
            tone,
            meter: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationsSnapshot {
    pub industry: OpsMetric,
    pub planets: OpsMetric,
    pub assets: OpsMetric,
    pub fittings: OpsMetric,
}

fn format_count_noun(count: i64, singular: &str, plural: &str) -> String {
    let formatted = widgets::format_count(count);
    let noun = if count == 1 { singular } else { plural };
    format!("{formatted} {noun}")
}

/// Summarize already-loaded Industry, Planetary Industry, Assets, and Fittings
/// bundles for the active character without triggering fetches or exposing raw IDs.
pub fn operations_snapshot(state: &AppState, now: chrono::DateTime<Utc>) -> OperationsSnapshot {
    let industry = match &state.industry {
        LoadState::Loading => OpsMetric::plain("Loading...", OpsTone::Muted),
        LoadState::Empty => OpsMetric::plain("Not loaded", OpsTone::Muted),
        LoadState::Error(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
        LoadState::Ready(bundle) => {
            let detail = match &bundle.blueprints {
                Ok(bps) => Some(format_count_noun(
                    bps.blueprints.len() as i64,
                    "blueprint",
                    "blueprints",
                )),
                Err(e) if e.needs_reauthorize => Some("Blueprints need authorization".to_string()),
                Err(_) => None,
            };
            match &bundle.jobs {
                Ok(jobs_data) => {
                    let mut active = 0usize;
                    let mut ready = 0usize;
                    let mut paused = 0usize;
                    for job in &jobs_data.jobs {
                        match job.status.as_str() {
                            "active" => active = active.saturating_add(1),
                            "ready" => ready = ready.saturating_add(1),
                            "paused" => paused = paused.saturating_add(1),
                            _ => {}
                        }
                    }
                    let (value, tone) = if ready > 0 && active > 0 {
                        (format!("{active} active, {ready} ready"), OpsTone::Positive)
                    } else if ready > 0 {
                        (format!("{ready} ready to deliver"), OpsTone::Positive)
                    } else if active > 0 {
                        (
                            format_count_noun(active as i64, "active job", "active jobs"),
                            OpsTone::Accent,
                        )
                    } else if paused > 0 {
                        (
                            format_count_noun(paused as i64, "paused job", "paused jobs"),
                            OpsTone::Warning,
                        )
                    } else if !jobs_data.jobs.is_empty() {
                        (
                            format_count_noun(
                                jobs_data.jobs.len() as i64,
                                "historical job",
                                "historical jobs",
                            ),
                            OpsTone::Secondary,
                        )
                    } else {
                        ("No industry jobs".to_string(), OpsTone::Secondary)
                    };
                    let visible_jobs = active + ready + paused;
                    let meter = status_meter(
                        ready,
                        visible_jobs,
                        format!("{ready} of {visible_jobs} active, ready, or paused jobs are ready to deliver"),
                    );
                    OpsMetric {
                        value,
                        detail,
                        tone,
                        meter,
                    }
                }
                Err(e) if e.needs_reauthorize => {
                    OpsMetric::plain("Needs authorization", OpsTone::Warning)
                }
                Err(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
            }
        }
    };

    let planets = match &state.planetary {
        LoadState::Loading => OpsMetric::plain("Loading...", OpsTone::Muted),
        LoadState::Empty => OpsMetric::plain("Not loaded", OpsTone::Muted),
        LoadState::Error(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
        LoadState::Ready(bundle) => match &bundle.colonies {
            Ok(colonies) => {
                if colonies.is_empty() {
                    OpsMetric::plain("No colonies", OpsTone::Secondary)
                } else {
                    let value = format_count_noun(colonies.len() as i64, "colony", "colonies");
                    let total_pins: i64 = colonies
                        .iter()
                        .fold(0i64, |acc, c| acc.saturating_add(c.num_pins.max(0)));
                    let pins = format_count_noun(total_pins, "pin", "pins");
                    let mut detail = format!("{pins} total");
                    let mut tone = OpsTone::Accent;
                    let mut meter = None;
                    if let Some(selected) = &bundle.detail {
                        if Some(selected.selection.character_id) == state.active_character_id
                            && Some(selected.selection.planet_id)
                                == state.planetary_selected_planet_id
                        {
                            if let Ok(colony) = &selected.result {
                                if super::planets::has_active_extractor(&colony.pins, now) {
                                    detail.push_str(" — extracting");
                                    tone = OpsTone::Positive;
                                    meter = colony.pins.iter()
                                        .filter(|pin| pin.extractor_details.as_ref().and_then(|details| details.product_type_id).is_some_and(|id| id > 0))
                                        .filter_map(|pin| {
                                            let expiry = widgets::parse_esi_date(pin.expiry_time.as_deref()?)?;
                                            let install = widgets::parse_esi_date(&pin.install_time)?;
                                            (expiry > now && expiry > install && install <= now).then_some((pin, expiry))
                                        })
                                        .min_by_key(|(_, expiry)| *expiry)
                                        .map(|(pin, _)| (
                                            (widgets::progress_fraction(Some(&pin.install_time), pin.expiry_time.as_deref(), now) * 100.0).round() as u8,
                                            "Progress of the next extractor program to finish on the selected colony".to_owned(),
                                        ));
                                } else {
                                    detail = format!("{pins} · Selected colony idle");
                                }
                            }
                        }
                    }
                    OpsMetric {
                        value,
                        detail: Some(detail),
                        tone,
                        meter,
                    }
                }
            }
            Err(e) if e.needs_reauthorize => {
                OpsMetric::plain("Needs authorization", OpsTone::Warning)
            }
            Err(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
        },
    };

    let assets = match &state.assets {
        LoadState::Loading => OpsMetric::plain("Loading...", OpsTone::Muted),
        LoadState::Empty => OpsMetric::plain("Not loaded", OpsTone::Muted),
        LoadState::Error(_) if state.assets_needs_reauthorize => {
            OpsMetric::plain("Needs authorization", OpsTone::Warning)
        }
        LoadState::Error(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
        LoadState::Ready(data) => {
            if data.items.is_empty() {
                OpsMetric::plain("No items", OpsTone::Secondary)
            } else {
                let distinct_locations: HashSet<i64> =
                    data.items.iter().map(|item| item.location_id).collect();
                let hangar_stacks = data
                    .items
                    .iter()
                    .filter(|item| item.location_flag == "Hangar")
                    .count();
                let total_stacks = data.items.len();
                OpsMetric {
                    value: format_count_noun(total_stacks as i64, "stack", "stacks"),
                    detail: Some(format!(
                        "Across {}",
                        format_count_noun(distinct_locations.len() as i64, "location", "locations")
                    )),
                    tone: OpsTone::Primary,
                    meter: status_meter(
                        hangar_stacks,
                        total_stacks,
                        format!("{hangar_stacks} of {total_stacks} stacks are directly in hangars"),
                    ),
                }
            }
        }
    };

    let fittings = match &state.fittings {
        LoadState::Loading => OpsMetric::plain("Loading...", OpsTone::Muted),
        LoadState::Empty => OpsMetric::plain("Not loaded", OpsTone::Muted),
        LoadState::Error(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
        LoadState::Ready(bundle) => match &bundle.fittings {
            Ok(list) => {
                if list.is_empty() {
                    OpsMetric::plain("No saved fittings", OpsTone::Secondary)
                } else {
                    let mut metric = OpsMetric::plain(
                        format_count_noun(list.len() as i64, "saved fitting", "saved fittings"),
                        OpsTone::Primary,
                    );
                    let fitted = list
                        .iter()
                        .filter(|fit| {
                            fit.items.iter().any(|item| {
                                use super::fittings::{section_for_flag, FittingSection};
                                item.quantity > 0
                                    && matches!(
                                        section_for_flag(&item.flag),
                                        FittingSection::Low
                                            | FittingSection::Medium
                                            | FittingSection::High
                                            | FittingSection::Rig
                                            | FittingSection::Subsystem
                                    )
                            })
                        })
                        .count();
                    metric.meter = status_meter(
                        fitted,
                        list.len(),
                        format!(
                            "{fitted} of {} saved fittings have slotted equipment",
                            list.len()
                        ),
                    );
                    metric
                }
            }
            Err(e) if e.needs_reauthorize => {
                OpsMetric::plain("Needs authorization", OpsTone::Warning)
            }
            Err(_) => OpsMetric::plain("Unavailable", OpsTone::Muted),
        },
    };

    OperationsSnapshot {
        industry,
        planets,
        assets,
        fittings,
    }
}

fn status_meter(count: usize, total: usize, label: String) -> Option<(u8, String)> {
    (total > 0).then(|| ((count as f64 / total as f64 * 100.0).round() as u8, label))
}

/// Sum wallet balances across the current character roster, falling back to the
/// active character's live wallet balance if its summary is absent.
pub fn combined_wallet_balance(
    characters: &[CharacterRow],
    summaries: &HashMap<i64, CharacterSummary>,
    active_id: Option<i64>,
    active_balance: Option<f64>,
) -> Option<f64> {
    let mut combined: Option<f64> = None;
    for character in characters {
        let balance = character_balance(
            summaries.get(&character.character_id),
            active_id == Some(character.character_id),
            active_balance,
        );
        if let Some(value) = balance {
            combined = Some(combined.unwrap_or(0.0) + value);
        }
    }
    tracing::trace!(
        "[UI] combined_wallet_balance characters={} has_total={}",
        characters.len(),
        combined.is_some()
    );
    combined.filter(|value| value.is_finite())
}

const THREE_CARD_MIN_WIDTH: f32 = 860.0;
const SPLIT_MIN_WIDTH: f32 = 690.0;

/// Show the very same report the headless command serializes. No network
/// requests or recalculation when opening the dashboard or its disclosures.
pub fn show_plan_impact(ui: &mut egui::Ui, report: &crate::sde::impact::Report) {
    use super::tokens::TOKENS;
    use crate::sde::impact::{Replay, Status};
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Saved plan review");
            if let Some(old) = &report.previous {
                ui.label(widgets::numeric_text(format!("{} to", old.release)));
            }
            let revision = &report.revision;
            if let Some(url) = revision.link() {
                ui.hyperlink_to(&revision.release, url)
                    .on_hover_text("Open this release in the official data index");
            } else {
                ui.label(&revision.release);
            }
            let mode = match report.replay {
                Replay::Baseline => "Baseline",
                Replay::Targeted => "Affected plans",
                Replay::Full => "Full replay",
                Replay::Unverified => "Incomplete coverage",
            };
            ui.colored_label(
                TOKENS.text_muted,
                format!("{mode} · {} rerun", report.rerun),
            );
            ui.menu_button("Rule sources", |ui| {
                ui.label(format!("Build {}", revision.build_number));
                ui.label(format!("Fitting · {}", revision.fitting));
                ui.label(format!("Industry · {}", revision.industry));
                ui.label(&report.assumptions);
            });
            if ui
                .button("Copy report")
                .on_hover_text("Copy the local JSON report, including plan names")
                .clicked()
            {
                ui.ctx().copy_text(report.json());
            }
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("impact_plans")
            .max_height(204.)
            .show(ui, |ui| {
                for (i, plan) in report.plans.iter().enumerate() {
                    ui.push_id(i, |ui| {
                        let (word, color) = match plan.status {
                            Status::Valid => ("Valid", TOKENS.positive),
                            Status::Unchanged => ("Unchanged", TOKENS.positive),
                            Status::Broken => ("Broken", TOKENS.danger),
                            Status::Changed => ("Changed", TOKENS.brass_sight),
                            Status::Unverified => ("Unverified", TOKENS.warning),
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.allocate_ui(egui::vec2(88., 24.), |ui| {
                                ui.colored_label(color, word);
                            });
                            ui.allocate_ui(egui::vec2(162., 24.), |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(&plan.name).strong())
                                        .truncate(),
                                )
                                .on_hover_text(&plan.name);
                            });
                            if let Some(reason) = &plan.reason {
                                ui.label(reason);
                            } else if let Some(v) = plan.values.iter().find(|v| v.before != v.after)
                            {
                                ui.colored_label(TOKENS.text_muted, &v.label);
                                ui.label(widgets::numeric_text(format!(
                                    "{} to {} {}",
                                    v.before.as_deref().unwrap_or("—"),
                                    v.after.as_deref().unwrap_or("—"),
                                    v.unit
                                )));
                            }
                            if !plan.values.is_empty() {
                                ui.menu_button("Details", |ui| {
                                    ui.set_max_width(480.);
                                    egui::ScrollArea::vertical()
                                        .max_height(280.)
                                        .show(ui, |ui| {
                                            for v in &plan.values {
                                                ui.label(&v.label);
                                                ui.label(widgets::numeric_text(format!(
                                                    "{} to {} {}",
                                                    v.before.as_deref().unwrap_or("—"),
                                                    v.after.as_deref().unwrap_or("—"),
                                                    v.unit
                                                )));
                                            }
                                        });
                                });
                            }
                        });
                    });
                }
            });
    });
}

fn welcome(ui: &mut egui::Ui, state: &mut AppState) {
    // Seeding clears the roster before it loads the bundle. If it fails,
    // stay offline and offer a retry instead of prompting for credentials.
    let retry = state.demo;
    widgets::card(ui, |ui| {
        ui.scope_builder(
            egui::UiBuilder::new()
                .accessibility_role(egui::Role::Group)
                .accessibility_label("Offline demo"),
            |ui| {
                if retry {
                    widgets::section_title(ui, "Demo data unavailable");
                    ui.label("Retry the bundled data. If it still fails, reinstall Vardis.");
                } else {
                    widgets::section_title(ui, "Check a Rifter fit");
                    ui.label("Select Mission Runner from Saved fittings.");
                    ui.label("Open Fit actions, select Plan in Pantry, then choose Jita.");
                }
                ui.colored_label(theme::TEXT_SECONDARY, "No sign-in or game client needed.");
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let label = if retry {
                        "Retry offline demo"
                    } else {
                        "Try offline demo"
                    };
                    let start = egui::Button::new(
                        egui::RichText::new(label)
                            .strong()
                            .color(theme::ACCENT_CYAN),
                    );
                    let idle = !state.auth.is_busy() && !state.profile_cloner.working();
                    if ui.add_enabled(idle, start).clicked() && state.set_demo_mode(true) {
                        tracing::debug!("[STARTUP] offline demo requested from dashboard");
                        if state.fittings_selected_fitting_id.is_some() {
                            state.switch_view(View::Fittings);
                        }
                    }
                    if !state.demo && ui.button("Add character (EVE SSO)").clicked() {
                        tracing::info!("[AUTH] add-character requested from dashboard");
                        state.login_requested = true;
                        state.switch_view(View::Characters);
                    }
                });
            },
        );
    });
}

pub fn show(
    ui: &mut egui::Ui,
    state: &mut AppState,
    sde: &Sde,
    resolver: &NameResolver,
    cache: &mut PortraitImageCache,
    hull_catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
) {
    ui.spacing_mut().item_spacing.y = 3.0;
    if state.daily_plan.open {
        super::daily_plan::show(ui, state, hull_catalogues.map(|c| c.0), resolver);
        return;
    }
    if state.session.open {
        // The planner and the briefing share the "tonight" surface.
        // The briefing is closed until asked for, so opening the
        // planner looks as it did before.
        ui.horizontal_wrapped(|ui| {
            if ui
                .toggle_value(&mut state.session_briefing.open, "Session briefing")
                .on_hover_text("Rank what is due in the next 20, 60 or 120 minutes.")
                .changed()
            {
                tracing::debug!(
                    "[UI] session briefing panel open={}",
                    state.session_briefing.open
                );
            }
            if state.session_briefing.open && ui.button("Back to dashboard").clicked() {
                state.session.open = false;
                state.session.example = None;
                tracing::debug!("[UI] closed session briefing");
            }
        });
        if !state.session.open {
            return;
        }
        if state.session_briefing.open {
            show_session_briefing(ui, state, sde, resolver, hull_catalogues);
        } else {
            super::session::show(ui, state, sde, resolver, hull_catalogues);
        }
        return;
    }
    if !state.deadlines.pilots.is_empty() || state.deadlines.open {
        super::deadlines::toggle(ui, state);
        if state.deadlines.open {
            super::deadlines::show(ui, state);
        }
    }
    super::coverage::show(ui, state, false);
    if state.offline && !state.demo {
        widgets::mode_notice(ui, state.demo, state.offline);
    }
    if state.characters.is_empty() {
        welcome(ui, state);
        if !state.demo && ui.button("Plan tonight · paste a fit offline").clicked() {
            state.session.open();
        }
        if state.campaigns.snapshot.is_some() || state.campaigns.last_error.is_some() {
            widgets::card(ui, |ui| super::campaigns::show_compact(ui, state, resolver));
        }
        return;
    }

    cache.prune(state);
    let visible_ids: Vec<_> = state.characters.iter().map(|c| c.character_id).collect();
    for id in visible_ids {
        portraits::ensure_portrait_requested(state, id);
    }
    super::combat_aar::rebuild_encounters(state);

    let now = state.now_utc();
    let mut actions = DashboardActions::default();
    if !state.demo {
        if let Some(report) = state.plan_impact.as_ref() {
            show_plan_impact(ui, report);
        }
    }
    let gap = ui.spacing().item_spacing.x;
    let column = (ui.available_width() - 2.0 * gap) / 3.0;
    if ui.available_width() >= THREE_CARD_MIN_WIDTH {
        aligned_cards(
            ui,
            "command_deck_top",
            [column; 3],
            |index, ui| match index {
                0 => show_training(ui, &state.skills, sde, hull_catalogues, now, &mut actions),
                1 => show_wallet(ui, state, now, &mut actions),
                _ => show_operations(ui, state, now, &mut actions),
            },
        );
    } else {
        widgets::card(ui, |ui| {
            show_training(ui, &state.skills, sde, hull_catalogues, now, &mut actions);
        });
        widgets::card(ui, |ui| show_wallet(ui, state, now, &mut actions));
        widgets::card(ui, |ui| show_operations(ui, state, now, &mut actions));
    }

    let mut switch_character = None;
    let mut show_roster = |ui: &mut egui::Ui| {
        // Short, wide panes have room beside the frontlines for the clocks.
        let clocks_beside = ui.available_width() >= 600.0 && ui.available_height() < 500.0;
        if clocks_beside {
            ui.horizontal_top(|ui| {
                let fronts_width = ui.available_width() * 0.65;
                ui.vertical(|ui| {
                    ui.set_width(fronts_width);
                    super::campaigns::show_compact(ui, state, resolver);
                });
                ui.vertical(|ui| show_production_clocks(ui, state, resolver, now));
            });
        } else {
            super::campaigns::show_compact(ui, state, resolver);
        }
        ui.separator();
        switch_character = show_characters(ui, state, sde, resolver, cache, now);
        if !clocks_beside {
            ui.separator();
            show_production_clocks(ui, state, resolver, now);
        }
    };
    if ui.available_width() >= SPLIT_MIN_WIDTH {
        aligned_cards(
            ui,
            "command_deck_bottom",
            [column * 2.0 + gap, column],
            |index, ui| {
                if index == 0 {
                    ui.set_min_height(ui.available_height());
                    show_roster(ui);
                } else {
                    show_recent_activity(ui, state, &mut actions);
                }
            },
        );
    } else {
        widgets::card(ui, show_roster);
        widgets::card(ui, |ui| show_recent_activity(ui, state, &mut actions));
    }

    state.retry_requested |= actions.retry;
    if actions.session {
        state.session.open();
    }
    if actions.daily_plan {
        state.daily_plan.open = true;
        tracing::debug!("[UI] opened today's plan");
    }
    if let Some(id) = switch_character {
        state.set_active_character(id);
    }
    if let Some(view) = actions.open {
        tracing::debug!("[UI] dashboard quick-open view={}", view.label());
        state.switch_view(view);
    }
}

/// "15 Dec 20:31 UTC", or nothing for a time outside the calendar.
fn briefing_clock(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|t| t.format("%d %b %H:%M UTC").to_string())
        .unwrap_or_default()
}

/// "due now" or "in 17 min", rounded up so a clock never reads
/// as later than it is.
fn briefing_countdown(at: i64, now: i64) -> String {
    if at <= now {
        "due now".to_string()
    } else {
        format!("in {} min", (at - now + 59) / 60)
    }
}

fn provenance_colors(
    provenance: crate::ai::session_briefing::Provenance,
) -> (egui::Color32, egui::Color32) {
    use super::tokens::TOKENS;
    use crate::ai::session_briefing::Provenance;
    match provenance {
        Provenance::Confirmed => (TOKENS.positive_bg, TOKENS.positive),
        Provenance::Probable => (TOKENS.bg_brass_tint, TOKENS.brass_sight),
        Provenance::Unavailable => (TOKENS.warning_bg, TOKENS.warning),
    }
}

/// The window as a strip: now at the left edge, the end of the
/// window at the right, one mark per clocked action.
fn briefing_strip(
    ui: &mut egui::Ui,
    digest: &crate::ai::session_briefing::SessionDigest,
    now: i64,
) {
    use super::tokens::TOKENS;
    let span = f32::from(digest.window_minutes) * 60.0;
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::hover());
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.center().y - 3.0),
        egui::pos2(rect.right(), rect.center().y + 3.0),
    );
    let painter = ui.painter();
    painter.rect_filled(track, 3.0, TOKENS.bg_faint);
    painter.rect_stroke(
        track,
        3.0,
        egui::Stroke::new(1.0_f32, TOKENS.stroke_hairline),
        egui::StrokeKind::Inside,
    );
    for action in &digest.actions {
        let Some(at) = action.due_at else { continue };
        let fraction = ((at - now) as f32 / span).clamp(0.0, 1.0);
        let x = track.left() + fraction * track.width();
        let color = if at <= now {
            TOKENS.warning
        } else {
            provenance_colors(action.provenance).1
        };
        painter.line_segment(
            [
                egui::pos2(x, rect.top() + 2.0),
                egui::pos2(x, rect.bottom() - 2.0),
            ],
            egui::Stroke::new(2.0_f32, color),
        );
    }
}

/// One action as a row: key and what it is on the left, its
/// figures in tabular numerals on the right.
fn briefing_row(
    ui: &mut egui::Ui,
    action: &crate::ai::session_briefing::Action,
    now: i64,
    reason: Option<crate::ai::session_briefing::ReasonCode>,
) {
    use super::tokens::TOKENS;
    ui.horizontal(|ui| {
        ui.label(
            widgets::numeric_text(action.key.clone())
                .size(TOKENS.typography.small)
                .color(TOKENS.brass_sight),
        );
        ui.label(egui::RichText::new(action.title()).color(TOKENS.text_primary));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (bg, fg) = provenance_colors(action.provenance);
            widgets::badge(ui, action.provenance.label(), bg, fg);
            if let Some(units) = action.shortage_units.filter(|units| *units > 0) {
                ui.colored_label(
                    TOKENS.warning,
                    widgets::numeric_text(format!("{} units short", widgets::format_count(units))),
                );
            }
            if let Some(isk) = action.isk {
                ui.colored_label(
                    TOKENS.brass_sight,
                    widgets::numeric_text(widgets::format_isk(isk as f64)),
                );
            }
            if let Some(minutes) = action.minutes {
                ui.colored_label(
                    TOKENS.cyan_telemetry,
                    widgets::numeric_text(format!("{minutes} min")),
                );
            }
            if let Some(minutes) = action.training_minutes {
                // A length, not a clock: it has no finish time until
                // the pilot queues the training.
                ui.colored_label(
                    TOKENS.brass_sight,
                    widgets::numeric_text(format!("{minutes} min training if queued")),
                );
            }
            if let Some(at) = action.due_at {
                let color = if at <= now {
                    TOKENS.warning
                } else {
                    TOKENS.cyan_telemetry
                };
                ui.colored_label(
                    color,
                    widgets::numeric_text(format!(
                        "{} \u{00b7} {}",
                        briefing_clock(at),
                        briefing_countdown(at, now)
                    )),
                );
            }
        });
    });
    let mut detail = vec![action.pilot.clone()];
    if !action.local_label.is_empty() {
        // The pilot's own name for it. It is shown here and is not
        // part of what a Generate sends.
        detail.push(format!("Named {} on this device", action.local_label));
    }
    detail.extend(action.notes.iter().cloned());
    caption(ui, detail.join(" \u{00b7} "));
    if let Some(reason) = reason {
        ui.label(egui::RichText::new(reason.text()).color(TOKENS.text_primary));
    }
}

/// The session briefing on the Command Deck (#712): the
/// deterministic digest first, then the optional narrative.
/// Painting this panel compiles the digest from memory and never
/// starts a request; only the Generate button asks for one.
fn show_session_briefing(
    ui: &mut egui::Ui,
    state: &mut AppState,
    sde: &Sde,
    resolver: &NameResolver,
    hull_catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
) {
    use super::tokens::TOKENS;
    use crate::ai::session_briefing as brief;
    crate::app::session::refresh_briefing(state, sde, hull_catalogues, resolver);
    let now = state.now_utc().timestamp();
    let mut window = state.session_briefing.window_minutes;
    ui.horizontal_wrapped(|ui| {
        caption(ui, "Window");
        for minutes in brief::WINDOWS {
            ui.selectable_value(&mut window, minutes, format!("{minutes} min"));
        }
    });
    if window != state.session_briefing.window_minutes {
        tracing::debug!("[UI] session briefing window chosen minutes={window}");
        state.session_briefing.choose_window(window);
        crate::app::session::refresh_briefing(state, sde, hull_catalogues, resolver);
    }
    if state.characters.len() > 1 {
        let covered: std::collections::BTreeSet<i64> = crate::app::session::briefing_pilots(state)
            .into_iter()
            .collect();
        let mut chosen = covered.clone();
        ui.horizontal_wrapped(|ui| {
            caption(ui, "Pilots");
            for id in state
                .characters
                .iter()
                .map(|c| c.character_id)
                .collect::<Vec<_>>()
            {
                let mut on = covered.contains(&id);
                let name = crate::app::deadlines::name(state, id);
                if ui.checkbox(&mut on, name).changed() {
                    if on {
                        chosen.insert(id);
                    } else {
                        chosen.remove(&id);
                    }
                }
            }
        });
        if chosen != covered {
            tracing::debug!("[UI] session briefing pilots chosen count={}", chosen.len());
            state.session_briefing.choose_pilots(chosen);
            crate::app::session::refresh_briefing(state, sde, hull_catalogues, resolver);
        }
    }
    let Some(digest) = state.session_briefing.digest.clone() else {
        return;
    };
    if digest.pilots.is_empty() && !state.session_briefing.pilots_chosen {
        widgets::card(ui, |ui| {
            ui.colored_label(TOKENS.text_muted, "Link a pilot to compile a briefing.");
        });
        return;
    }

    if digest.pilots.is_empty() {
        // The pilot unticked everyone. Nobody is covered, and the
        // active pilot is not quietly put back.
        widgets::card(ui, |ui| {
            ui.colored_label(
                TOKENS.text_muted,
                "No pilot is chosen. Tick at least one pilot to compile a briefing.",
            );
        });
    } else {
        show_session_digest(ui, state, &digest, now);
    }
    show_session_narrative(ui, state, &digest, now);
}

/// The deterministic digest card: computed on this device from
/// state already in memory.
fn show_session_digest(
    ui: &mut egui::Ui,
    state: &mut AppState,
    digest: &crate::ai::session_briefing::SessionDigest,
    now: i64,
) {
    use super::tokens::TOKENS;
    widgets::card(ui, |ui| {
        ui.scope_builder(
            egui::UiBuilder::new()
                .accessibility_role(egui::Role::Group)
                .accessibility_label("Session digest"),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!("Next {} minutes", digest.window_minutes))
                            .strong()
                            .color(TOKENS.text_primary),
                    );
                    caption(ui, "Computed on this device");
                });
                briefing_strip(ui, digest, now);
                for pilot in &digest.pilots {
                    caption(
                        ui,
                        format!(
                            "{} \u{00b7} Skills {} \u{00b7} Assets {} \u{00b7} Industry jobs {}",
                            pilot.pilot, pilot.skills, pilot.assets, pilot.jobs
                        ),
                    );
                }
                ui.separator();
                if digest.actions.is_empty() {
                    ui.colored_label(TOKENS.text_muted, "No action in this window");
                }
                for action in &digest.actions {
                    briefing_row(ui, action, now, None);
                }
                if digest.omitted > 0 {
                    caption(
                        ui,
                        format!("{} lower-ranked actions not shown", digest.omitted),
                    );
                }
                let unsubscribed = crate::app::session::briefing_pilots(state)
                    .iter()
                    .any(|id| {
                        state
                            .deadlines
                            .pilots
                            .get(id)
                            .is_none_or(|ledger| ledger.enabled.is_empty())
                    });
                if unsubscribed {
                    ui.horizontal_wrapped(|ui| {
                        caption(
                            ui,
                            "Clocks come from pilot reminders, which are off for a pilot here.",
                        );
                        if ui.button("Set up pilot reminders").clicked() {
                            state.deadlines.open = true;
                            state.session.open = false;
                            tracing::debug!("[UI] session briefing opened pilot reminders");
                        }
                    });
                }
            },
        );
    });
}

/// The optional narrative card: the Generate action, what has and
/// has not left this device, and the checked answer.
fn show_session_narrative(
    ui: &mut egui::Ui,
    state: &mut AppState,
    digest: &crate::ai::session_briefing::SessionDigest,
    now: i64,
) {
    use super::tokens::TOKENS;
    use crate::ai::session_briefing as brief;
    widgets::card(ui, |ui| {
        ui.scope_builder(
            egui::UiBuilder::new()
                .accessibility_role(egui::Role::Group)
                .accessibility_label("AI briefing"),
            |ui| {
                // The keychain is not read to draw this panel. A key
                // whose status is unknown may be tried; Generate reads
                // it only after the endpoint and size checks pass.
                let configured = state.demo
                    || brief::briefing_configured(
                        state.combat_aar.ai_mode,
                        &state.combat_aar.ai_base_url,
                        &state.combat_aar.ai_model,
                        brief::KeyStatus::from_flags(
                            state.combat_aar.ai_key_checked,
                            state.combat_aar.ai_key_present,
                        ),
                    );
                let b = &mut state.session_briefing;
                ui.horizontal_wrapped(|ui| {
                    if !configured {
                        if ui.button("Configure Local / Keychain AI").clicked() {
                            b.configure_requested = true;
                        }
                        return;
                    }
                    let ready = !digest.actions.is_empty() && !b.in_flight;
                    let button = egui::Button::new(
                        egui::RichText::new("Generate briefing").color(TOKENS.cyan_telemetry),
                    );
                    let hint = if state.demo {
                        "Build an offline briefing from the digest. No model is contacted."
                    } else {
                        "Send the digest's names, clocks and counts to your configured endpoint."
                    };
                    if ui.add_enabled(ready, button).on_hover_text(hint).clicked() {
                        // The click is for the digest on screen. If the
                        // facts move before it is drained, nothing is
                        // sent and the pilot is asked to look again.
                        b.generate_requested = b.digest_sha256.clone();
                        tracing::info!("[UI] session briefing generate clicked");
                    }
                    if b.in_flight {
                        ui.spinner();
                    } else if digest.pilots.is_empty() {
                        caption(ui, "Choose a pilot first");
                    } else if digest.actions.is_empty() {
                        caption(ui, "Nothing to brief in this window");
                    } else {
                        caption(ui, "Optional \u{00b7} the digest above stands on its own");
                    }
                });
                if configured {
                    caption(ui, b.transmission.label());
                }
                if let Some(error) = &b.error {
                    ui.colored_label(TOKENS.warning, error);
                }
                if !b.rejections.is_empty() {
                    widgets::badge(ui, "Briefing withheld", TOKENS.warning_bg, TOKENS.warning);
                    ui.label(format!(
                        "{} claims failed the digest check. The actions above are unchanged.",
                        b.rejections.len()
                    ));
                    for reason in &b.rejections {
                        caption(ui, reason.clone());
                    }
                }
                // A narrative shows only beside the digest it was
                // checked against.
                let current = b.digest_sha256.clone();
                if let Some(briefing) = b
                    .briefing
                    .as_ref()
                    .filter(|briefing| Some(&briefing.digest_sha256) == current.as_ref())
                {
                    ui.horizontal_wrapped(|ui| {
                        widgets::badge(
                            ui,
                            "Ranking verified against the digest",
                            TOKENS.positive_bg,
                            TOKENS.positive,
                        );
                        caption(ui, format!("Model {}", briefing.model_id));
                    });
                    // Nothing a model wrote is drawn. The sentences
                    // are this app's own, picked by codes that were
                    // checked against each action's facts.
                    ui.label(egui::RichText::new(briefing.focus.text()).color(TOKENS.text_primary));
                    for bullet in &briefing.bullets {
                        // A bullet renders only through its digest
                        // action, so every figure on screen is the
                        // digest's own.
                        if let Some(action) = digest.action(&bullet.key) {
                            ui.separator();
                            briefing_row(ui, action, now, Some(bullet.reason));
                        }
                    }
                }
            },
        );
    });
}

#[derive(Default)]
struct DashboardActions {
    session: bool,
    daily_plan: bool,
    open: Option<View>,
    retry: bool,
}

impl DashboardActions {
    fn button(&mut self, ui: &mut egui::Ui, label: &str, view: View) {
        if ui
            .add(
                egui::Button::new(egui::RichText::new(label).color(theme::ACCENT_CYAN))
                    .frame(false),
            )
            .clicked()
        {
            self.open = Some(view);
        }
    }
}

fn aligned_cards<const N: usize>(
    ui: &mut egui::Ui,
    id: &str,
    widths: [f32; N],
    mut render: impl FnMut(usize, &mut egui::Ui),
) {
    let space = ui.available_rect_before_wrap();
    let gap = ui.spacing().item_spacing.x;
    let mut left = space.left();
    let cards: [_; N] = std::array::from_fn(|index| {
        let right = left + widths[index];
        let mut column = ui.new_child(
            egui::UiBuilder::new()
                .id_salt((id, index))
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(left, space.top()),
                    egui::pos2(right, space.bottom()),
                ))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        left = right + gap;
        let mut card = widgets::card_frame().begin(&mut column);
        card.content_ui
            .set_min_width(card.content_ui.available_width());
        render(index, &mut card.content_ui);
        (column, card)
    });
    let bottom = cards
        .iter()
        .map(|(_, card)| card.content_ui.min_rect().bottom())
        .fold(space.top(), f32::max);
    let mut used = egui::Rect::NOTHING;
    for (mut column, mut card) in cards {
        // set_min_height starts at the cursor, which is already below the content.
        card.content_ui.expand_to_include_y(bottom);
        used = used.union(card.end(&mut column).rect);
    }
    ui.advance_cursor_after_rect(used);
}

fn caption(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(
        egui::RichText::new(text)
            .size(super::tokens::TOKENS.typography.small)
            .color(theme::TEXT_SECONDARY),
    );
}

struct ProductionWindow {
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
    type_id: i64,
}

impl ProductionWindow {
    fn show(
        &self,
        ui: &mut egui::Ui,
        label: &str,
        resolver: &NameResolver,
        now: chrono::DateTime<Utc>,
        color: egui::Color32,
    ) {
        let product = resolver
            .cached(self.type_id)
            .unwrap_or(crate::names::resolver::UNKNOWN_ITEM);
        ui.label(format!("{label} · {product}"));
        let detail = if self.end <= now {
            format!("Window ended · {}", self.end.format("%b %d %H:%M UTC"))
        } else {
            format!(
                "Ends in {}",
                widgets::format_countdown((self.end - now).num_seconds())
            )
        };
        caption(ui, detail);
        let elapsed = (now - self.start).as_seconds_f64();
        let duration = (self.end - self.start).as_seconds_f64();
        ui.add(
            egui::ProgressBar::new((elapsed / duration) as f32)
                .desired_width(ui.available_width())
                .desired_height(5.0)
                .fill(color),
        );
    }
}

/// Choose the next scheduled end, or the most recently elapsed window if
/// none are upcoming. A missing or reversed interval cannot drive a clock.
fn nearest_schedule<'a>(
    intervals: impl Iterator<Item = (&'a str, &'a str, i64)>,
    now: chrono::DateTime<Utc>,
) -> Option<ProductionWindow> {
    intervals
        .filter_map(|(start, end, type_id)| {
            let start = widgets::parse_esi_date(start)?;
            let end = widgets::parse_esi_date(end)?;
            (start < end).then_some(ProductionWindow {
                start,
                end,
                type_id,
            })
        })
        .min_by_key(|window| (window.end <= now, (window.end - now).abs()))
}

fn show_production_clocks(
    ui: &mut egui::Ui,
    state: &AppState,
    resolver: &NameResolver,
    now: chrono::DateTime<Utc>,
) {
    let job = state
        .industry
        .as_ready()
        .and_then(|data| data.jobs.as_ref().ok())
        .and_then(|data| {
            nearest_schedule(
                data.jobs
                    .iter()
                    .filter(|job| job.status == "active")
                    .map(|job| {
                        (
                            job.start_date.as_str(),
                            job.end_date.as_str(),
                            job.product_type_id
                                .filter(|id| *id > 0)
                                .unwrap_or(job.blueprint_type_id),
                        )
                    }),
                now,
            )
        });
    let extractor = state
        .planetary
        .as_ready()
        .and_then(|data| data.detail.as_ref())
        .filter(|detail| {
            Some(detail.selection.character_id) == state.active_character_id
                && Some(detail.selection.planet_id) == state.planetary_selected_planet_id
        })
        .and_then(|detail| detail.result.as_ref().ok())
        .and_then(|colony| {
            nearest_schedule(
                colony.pins.iter().filter_map(|pin| {
                    let product = pin
                        .extractor_details
                        .as_ref()?
                        .product_type_id
                        .filter(|id| *id > 0)?;
                    Some((
                        pin.install_time.as_str(),
                        pin.expiry_time.as_deref()?,
                        product,
                    ))
                }),
                now,
            )
        });

    tracing::trace!(
        "[UI] Command Deck production clocks industry={} extractor={}",
        job.is_some(),
        extractor.is_some()
    );
    widgets::section_title(ui, "Production clocks");
    let clocks = [
        ("Industry job", job, theme::ACCENT_BRASS),
        ("Planetary extractor", extractor, theme::ACCENT_CYAN),
    ];
    let columns = if ui.available_width() >= 360.0 { 2 } else { 1 };
    for (index, row) in clocks.chunks(columns).enumerate() {
        if index > 0 {
            ui.add_space(8.0);
        }
        ui.columns(row.len(), |cells| {
            for (ui, (label, clock, color)) in cells.iter_mut().zip(row) {
                egui::Frame::new()
                    .fill(theme::BG_CARD)
                    .corner_radius(super::tokens::TOKENS.radius_control)
                    .inner_margin(8)
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_min_width(ui.available_width());
                            if let Some(clock) = clock {
                                clock.show(ui, label, resolver, now, *color);
                            } else {
                                ui.label(*label);
                                caption(ui, "No schedule available");
                            }
                        });
                    });
            }
        });
    }
}

fn show_training(
    ui: &mut egui::Ui,
    data: &LoadState<SkillsData>,
    sde: &Sde,
    hull_catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
    now: chrono::DateTime<Utc>,
    actions: &mut DashboardActions,
) {
    widgets::section_title(ui, "Skill queue & hull unlocks");
    match data {
        LoadState::Loading => widgets::loading_panel(ui, "Loading training..."),
        LoadState::Empty => widgets::empty_panel(ui, "No skill data yet."),
        LoadState::Error(note) => actions.retry |= widgets::error_panel_with_retry(ui, note),
        LoadState::Ready(data) => {
            let upcoming = skills::upcoming_queue_items(&data.queue, now);
            let completed = data
                .queue
                .iter()
                .filter_map(|item| {
                    Some((item, widgets::parse_esi_date(item.finish_date.as_deref()?)?))
                })
                .filter(|(_, finish)| *finish <= now)
                .max_by_key(|(_, finish)| *finish)
                .map(|(item, _)| item);
            let head = upcoming.first().copied();
            let item = head.or(completed);
            let timing = item.and_then(|item| training_telemetry(item, now));
            let detail = |ui: &mut egui::Ui| {
                if let Some(item) = item {
                    let name = sde.skill_name_quiet(item.skill_id);
                    ui.label(
                        egui::RichText::new(format!("{name} level {}", item.finished_level))
                            .strong(),
                    );
                    let status = match (head, timing) {
                        (None, _) => "Last completed".to_owned(),
                        (Some(_), Some(value)) if value.started => format!(
                            "Training · {}",
                            widgets::countdown_label(item.finish_date.as_deref(), now)
                        ),
                        (Some(_), _) if item.finish_date.is_none() => {
                            "Queued · training paused".to_owned()
                        }
                        (Some(_), _) => "Queued".to_owned(),
                    };
                    caption(ui, status);
                    if let Some(rate) = timing.and_then(|entry| entry.rate) {
                        widgets::badge(
                            ui,
                            &format!("≈{} SP/hr", widgets::format_count(rate)),
                            theme::BG_CARD,
                            theme::ACCENT_CYAN,
                        );
                    } else if head.is_some() {
                        caption(ui, "Training rate unavailable");
                    }
                } else {
                    ui.label("Skill queue is empty.");
                }
            };
            if ui.available_width() >= 185.0 {
                ui.horizontal_top(|ui| {
                    show_training_ring(ui, timing.map(|item| item.progress));
                    ui.vertical(detail);
                });
            } else {
                show_training_ring(ui, timing.map(|item| item.progress));
                detail(ui);
            }
            if let Some(next) = upcoming.get(1) {
                ui.label(format!(
                    "Next · {} level {}",
                    sde.skill_name_quiet(next.skill_id),
                    next.finished_level
                ));
            } else {
                caption(ui, "No further skills queued");
            }
            ui.label(widgets::numeric_text(format!(
                "Total skill points: {}",
                widgets::format_sp(data.skills.total_sp)
            )));
            if let Some(head) = head {
                if let Some((fitting_types, dogma)) = hull_catalogues {
                    show_hull_unlocks(
                        ui,
                        data,
                        head,
                        bundled_hull_requirements(fitting_types, dogma),
                    );
                } else {
                    caption(ui, "Hull requirements unavailable");
                }
            }
        }
    }
    actions.button(ui, "Open Skills (key 3)", View::Skills);
}

struct HullRequirements {
    name: String,
    skills: Vec<(i64, i32)>,
}

fn bundled_hull_requirements(
    fittings: &FittingTypes,
    dogma: &DogmaCatalogue,
) -> &'static [HullRequirements] {
    use std::sync::OnceLock;
    static HULL_REQUIREMENTS: OnceLock<Vec<HullRequirements>> = OnceLock::new();
    HULL_REQUIREMENTS.get_or_init(|| {
        // Skill and level attributes are paired by slot.
        // https://developers.eveonline.com/docs/guides/staticdata/#skill-requirements
        const SKILL_SLOTS: [(i64, i64); 6] = [
            (182, 277),
            (183, 278),
            (184, 279),
            (1285, 1286),
            (1289, 1287),
            (1290, 1288),
        ];
        let mut requirements: Vec<_> = fittings
            .types
            .iter()
            .filter(|hull| hull.category_id == CATEGORY_SHIP)
            .filter_map(|hull| {
                let row = dogma.type_by_id(hull.type_id)?;
                let mut skills = Vec::new();
                for (skill_attr, level_attr) in SKILL_SLOTS {
                    let Some(skill) = row.attribute(skill_attr).filter(|skill| *skill > 0.0) else {
                        continue;
                    };
                    let level = row.attribute(level_attr)?;
                    if skill.fract() != 0.0 || level.fract() != 0.0 || !(1.0..=5.0).contains(&level)
                    {
                        return None;
                    }
                    skills.push((skill as i64, level as i32));
                }
                (!skills.is_empty()).then(|| HullRequirements {
                    name: hull.name.clone(),
                    skills,
                })
            })
            .collect();
        requirements.sort_by(|a, b| a.name.cmp(&b.name));
        tracing::debug!(
            "[SKILLS] Command Deck hull requirements indexed hulls={}",
            requirements.len()
        );
        requirements
    })
}

fn show_hull_unlocks(
    ui: &mut egui::Ui,
    data: &SkillsData,
    item: &SkillQueueItem,
    hulls: &[HullRequirements],
) {
    let current_levels: HashMap<_, _> = data
        .skills
        .skills
        .iter()
        .map(|skill| (skill.skill_id, skill.active_skill_level))
        .collect();
    let mut matches = hulls
        .iter()
        .filter(|hull| hull_unlocked_by(hull, &current_levels, item));
    let first = matches.next();
    if let Some(hull) = first {
        let others = matches.count();
        let more = if others == 0 {
            String::new()
        } else {
            format!(" +{others}")
        };
        caption(
            ui,
            format!("Hull requirements met after training · {}{more}", hull.name),
        );
    } else {
        caption(ui, "No bundled hull requirements completed by this skill");
    }
}

fn hull_unlocked_by(
    hull: &HullRequirements,
    levels: &HashMap<i64, i32>,
    item: &SkillQueueItem,
) -> bool {
    let mut unmet = hull
        .skills
        .iter()
        .filter(|(skill, level)| levels.get(skill).copied().unwrap_or(0) < *level);
    let Some(&(skill, level)) = unmet.next() else {
        return false;
    };
    skill == item.skill_id && level <= item.finished_level && unmet.next().is_none()
}

#[derive(Clone, Copy)]
struct TrainingTelemetry {
    progress: f32,
    rate: Option<i64>,
    started: bool,
}

fn training_telemetry(
    item: &SkillQueueItem,
    now: chrono::DateTime<Utc>,
) -> Option<TrainingTelemetry> {
    let start = widgets::parse_esi_date(item.start_date.as_deref()?)?;
    let end = widgets::parse_esi_date(item.finish_date.as_deref()?)?;
    let seconds = (end - start).num_seconds();
    if seconds <= 0 {
        return None;
    }
    let rate = item
        .training_start_sp
        .zip(item.level_end_sp)
        .and_then(|(start_sp, end_sp)| {
            let trained = end_sp.checked_sub(start_sp)?;
            (start_sp >= 0 && trained > 0)
                .then(|| (trained as f64 / seconds as f64 * 3600.0).round() as i64)
        });
    Some(TrainingTelemetry {
        progress: widgets::progress_fraction(
            item.start_date.as_deref(),
            item.finish_date.as_deref(),
            now,
        ),
        rate,
        started: start <= now,
    })
}

fn show_training_ring(ui: &mut egui::Ui, progress: Option<f32>) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(76.0, 76.0), egui::Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    painter.circle_stroke(center, 33.0, egui::Stroke::new(1.0, theme::BORDER_SUBTLE));
    let label = if let Some(fraction) = progress {
        let segments = (fraction * 64.0).ceil() as usize;
        if segments > 0 {
            let points = (0..=segments)
                .map(|index| {
                    let angle = fraction * std::f32::consts::TAU * index as f32 / segments as f32
                        - std::f32::consts::FRAC_PI_2;
                    center + egui::vec2(angle.cos(), angle.sin()) * 33.0
                })
                .collect();
            painter.add(egui::Shape::line(
                points,
                egui::Stroke::new(3.0, theme::ACCENT_CYAN),
            ));
        }
        format!("{:.0}%", fraction * 100.0)
    } else {
        "—".to_owned()
    };
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        &label,
        egui::FontId::monospace(super::tokens::TOKENS.typography.heading),
        theme::TEXT_PRIMARY,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Label,
            true,
            if progress.is_some() {
                format!("Training progress {label}")
            } else {
                "Training progress unavailable".to_owned()
            },
        )
    });
}

fn recent_date(date: &str, now: chrono::DateTime<Utc>) -> bool {
    widgets::parse_esi_date(date)
        .is_some_and(|date| date >= now - chrono::TimeDelta::days(30) && date <= now)
}

fn show_wallet(
    ui: &mut egui::Ui,
    state: &AppState,
    now: chrono::DateTime<Utc>,
    actions: &mut DashboardActions,
) {
    widgets::section_title(ui, "Net worth & wallet velocity");
    let active_balance = state.wallet.as_ready().map(|w| w.balance);
    let combined = combined_wallet_balance(
        &state.characters,
        &state.summaries,
        state.active_character_id,
        active_balance,
    );
    if let Some(combined) = combined {
        ui.label(
            widgets::numeric_text(widgets::format_isk(combined))
                .strong()
                .size(super::tokens::TOKENS.typography.focal)
                .color(theme::ACCENT_BRASS),
        );
        let loaded = state
            .characters
            .iter()
            .filter(|c| {
                character_balance(
                    state.summaries.get(&c.character_id),
                    Some(c.character_id) == state.active_character_id,
                    active_balance,
                )
                .is_some()
            })
            .count();
        caption(
            ui,
            format!(
                "Combined wallet · {loaded}/{} characters · cash only",
                state.characters.len()
            ),
        );
    }
    match &state.wallet {
        LoadState::Ready(wallet) => {
            caption(ui, "30-day cash flow · Active pilot");
            let mut income = 0.0;
            let mut expenses = 0.0;
            let mut counted = 0;
            for row in wallet
                .journal
                .iter()
                .filter(|row| row.amount.is_finite() && recent_date(&row.date, now))
            {
                counted += 1;
                if row.is_income() {
                    income += row.amount;
                } else {
                    expenses -= row.amount;
                }
            }
            if counted == 0 {
                ui.label("No journal activity in the last 30 days.");
            } else {
                show_cash_flow(ui, income, expenses);
                ui.columns(2, |cols| {
                    for (ui, (label, amount, color)) in cols.iter_mut().zip([
                        ("Income", income, theme::POSITIVE),
                        ("Expenses", -expenses, theme::NEGATIVE),
                    ]) {
                        caption(ui, label);
                        ui.colored_label(
                            color,
                            widgets::numeric_text(widgets::format_isk_signed(amount)),
                        );
                    }
                });
            }
            let transactions = wallet
                .transactions
                .iter()
                .filter(|row| recent_date(&row.date, now))
                .count();
            caption(
                ui,
                format!(
                    "{} transactions · 30 days",
                    widgets::format_count(transactions as i64)
                ),
            );
        }
        LoadState::Loading => widgets::loading_panel(ui, "Loading wallet..."),
        LoadState::Empty => widgets::empty_panel(ui, "No wallet data yet."),
        LoadState::Error(note) => actions.retry |= widgets::error_panel_with_retry(ui, note),
    }
    let order_status = match &state.market {
        LoadState::Ready(data) if data.selection.character_id == state.active_character_id => {
            match &data.character_orders {
                Ok(data) => format!(
                    "{}{} active orders",
                    widgets::format_count(data.orders.len() as i64),
                    if data.truncated { "+" } else { "" },
                ),
                Err(note) if note.needs_reauthorize => {
                    "Active orders need authorization".to_owned()
                }
                Err(_) => "Active orders unavailable".to_owned(),
            }
        }
        LoadState::Loading => "Loading active orders…".to_owned(),
        LoadState::Error(_) => "Active orders unavailable".to_owned(),
        _ => "Active orders not loaded".to_owned(),
    };
    caption(ui, order_status);
    ui.horizontal_wrapped(|ui| {
        actions.button(ui, "Open Wallet (key 4)", View::Wallet);
        actions.daily_plan |= ui
            .button("Today's plan")
            .on_hover_text("What to buy, build, haul and list today, for all your pilots")
            .clicked();
    });
}

fn show_cash_flow(ui: &mut egui::Ui, income: f64, expenses: f64) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, theme::BORDER_SUBTLE);
    let total = income + expenses;
    if total > 0.0 && total.is_finite() {
        let split = egui::lerp(rect.x_range(), (income / total) as f32);
        painter.rect_filled(
            egui::Rect::from_min_max(rect.min, egui::pos2(split, rect.max.y)),
            2.0,
            theme::POSITIVE,
        );
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(split, rect.min.y), rect.max),
            2.0,
            theme::NEGATIVE,
        );
    }
}

fn show_operations(
    ui: &mut egui::Ui,
    state: &AppState,
    now: chrono::DateTime<Utc>,
    actions: &mut DashboardActions,
) {
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Active operations & mining");
        actions.session |= ui.button("Plan tonight").clicked();
    });
    let operations = operations_snapshot(state, now);
    let rows = [
        (
            "Industry",
            &operations.industry,
            "Open Industry (key 7)",
            View::Industry,
        ),
        (
            "Planetary industry",
            &operations.planets,
            "Open Planets (key 8)",
            View::Planets,
        ),
        (
            "Asset hangars",
            &operations.assets,
            "Open Assets (key 5)",
            View::Assets,
        ),
        (
            "Saved fittings",
            &operations.fittings,
            "Open Fittings (key 9)",
            View::Fittings,
        ),
    ];
    for pair in rows.chunks(2) {
        let mut render =
            |ui: &mut egui::Ui, &(label, metric, button, view): &(&str, &OpsMetric, &str, View)| {
                caption(ui, label);
                ui.colored_label(
                    metric.tone.color(),
                    widgets::numeric_text(metric.value.clone()),
                );
                if let Some(detail) = &metric.detail {
                    caption(ui, detail);
                }
                if let Some((fraction, explanation)) = &metric.meter {
                    ui.add(
                        egui::ProgressBar::new(f32::from(*fraction) / 100.0)
                            .desired_height(4.0)
                            .fill(metric.tone.color()),
                    )
                    .on_hover_text(explanation);
                }
                actions.button(ui, button, view);
            };
        if ui.available_width() >= 240.0 {
            ui.columns(2, |columns| {
                for (ui, row) in columns.iter_mut().zip(pair) {
                    ui.vertical(|ui| render(ui, row));
                }
            });
        } else {
            for row in pair {
                render(ui, row);
            }
        }
    }
    if let LoadState::Ready(data) = &state.mining {
        if !data.needs_reauthorize && !data.entries.is_empty() {
            caption(
                ui,
                format_count_noun(
                    data.entries.len() as i64,
                    "mining ledger entry",
                    "mining ledger entries",
                ),
            );
        }
    }
}

fn character_balance(
    summary: Option<&CharacterSummary>,
    is_active: bool,
    active_balance: Option<f64>,
) -> Option<f64> {
    summary
        .and_then(|summary| summary.balance)
        .filter(|value| value.is_finite())
        .or(active_balance.filter(|value| is_active && value.is_finite()))
}

fn show_characters(
    ui: &mut egui::Ui,
    state: &AppState,
    sde: &Sde,
    resolver: &NameResolver,
    cache: &mut PortraitImageCache,
    now: chrono::DateTime<Utc>,
) -> Option<i64> {
    let mut switch_to = None;
    widgets::section_title(ui, "All characters");
    let table = ui.available_width() >= 510.0;
    if table {
        ui.columns(3, |columns| {
            for (column, heading) in columns.iter_mut().zip(["Pilot", "Wallet", "Training"]) {
                caption(column, heading);
            }
        });
    }
    for (index, character) in state.characters.iter().enumerate() {
        if index != 0 {
            ui.separator();
        }
        let id = character.character_id;
        let summary = state.summaries.get(&id);
        let active = state.active_character_id == Some(id);
        let balance = character_balance(
            summary,
            active,
            state.wallet.as_ready().map(|wallet| wallet.balance),
        );
        let live_skills = state.skills.as_ready().filter(|_| active);
        let (training, _, finishes, _) = character_training_cells(summary, live_skills, sde, now);
        let queue = summary
            .and_then(|summary| summary.queue_len)
            .or_else(|| live_skills.map(|data| data.queue.len()));
        let location = summary.and_then(|summary| summary.location_name.as_deref());
        let ship = summary.and_then(|summary| summary.ship_name.as_deref());
        let mut pilot = |ui: &mut egui::Ui| {
            ui.horizontal_top(|ui| {
                portraits::show_portrait(
                    ui,
                    cache,
                    state,
                    id,
                    &character.name,
                    portraits::LIST_PORTRAIT_PX,
                );
                let label = if active {
                    format!("{} (active)", character.name)
                } else {
                    character.name.clone()
                };
                if ui
                    .selectable_label(active, label)
                    .on_hover_text("Switch character")
                    .clicked()
                {
                    switch_to = Some(id);
                }
            });
            caption(ui, resolver.name(character.corporation_id));
        };
        let finances = |ui: &mut egui::Ui| {
            if !table {
                caption(ui, "Wallet");
            }
            ui.label(widgets::numeric_text(
                balance
                    .map(widgets::format_isk)
                    .unwrap_or_else(|| "not loaded".to_owned()),
            ));
            if let Some(ship) = ship {
                caption(ui, ship);
            }
        };
        let training_rows = |ui: &mut egui::Ui| {
            if !table {
                caption(ui, "Training");
            }
            ui.label(&training);
            caption(
                ui,
                format!(
                    "{finishes} · Queue {}",
                    queue
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "not loaded".to_owned())
                ),
            );
        };
        ui.push_id(id, |ui| {
            if table {
                ui.columns(3, |columns| {
                    pilot(&mut columns[0]);
                    finances(&mut columns[1]);
                    training_rows(&mut columns[2]);
                });
            } else {
                pilot(ui);
                if ui.available_width() >= 300.0 {
                    ui.columns(2, |columns| {
                        finances(&mut columns[0]);
                        training_rows(&mut columns[1]);
                    });
                } else {
                    finances(ui);
                    training_rows(ui);
                }
            }
            if let Some(location) = location {
                caption(ui, location);
            }
        });
    }
    switch_to
}

fn show_recent_activity(ui: &mut egui::Ui, state: &AppState, actions: &mut DashboardActions) {
    widgets::section_title(ui, "Recent combat encounters");
    if state.combat_aar.encounters.is_empty() {
        caption(ui, "No encounters in the loaded combat log");
    }
    for encounter in state.combat_aar.encounters.iter().rev().take(3) {
        let time = encounter
            .started_at
            .as_deref()
            .and_then(crate::combat_aar::parser_and_correlation::parse_timestamp_seconds)
            .and_then(|unix| chrono::DateTime::from_timestamp(unix, 0));
        ui.label(widgets::numeric_text(time.map_or_else(
            || "Time unavailable".to_owned(),
            |time| time.format("%Y-%m-%d %H:%M UTC").to_string(),
        )));
        caption(
            ui,
            format!(
                "{} · {}",
                format_count_noun(encounter.events.len() as i64, "logged hit", "logged hits"),
                widgets::format_countdown(encounter.duration_seconds()),
            ),
        );
    }
    actions.button(ui, "Open Combat AAR", View::CombatAar);
    ui.add_space(5.0);
    widgets::section_title(ui, "Recent wallet activity");
    match &state.wallet {
        LoadState::Ready(wallet) => {
            let mut recent: [Option<(
                chrono::DateTime<Utc>,
                &crate::esi::models::WalletJournalItem,
            )>; 8] = [None; 8];
            for entry in wallet.journal.iter().filter(|row| row.amount.is_finite()) {
                let Some(date) = widgets::parse_esi_date(&entry.date) else {
                    continue;
                };
                if let Some(index) = recent
                    .iter()
                    .position(|item| item.is_none_or(|(time, _)| date > time))
                {
                    recent[index..].rotate_right(1);
                    recent[index] = Some((date, entry));
                }
            }
            if recent[0].is_none() {
                caption(ui, "No dated wallet activity");
            }
            // A journal row contains one control-height amount and one caption.
            let row_height = ui.spacing().interact_size.y
                + ui.text_style_height(&egui::TextStyle::Small)
                + 2.0 * ui.spacing().item_spacing.y;
            let visible = ((ui.available_height() / row_height) as usize).clamp(5, recent.len());
            for (date, entry) in recent.into_iter().flatten().take(visible) {
                ui.horizontal_wrapped(|ui| {
                    ui.label(activity_label(&entry.ref_type));
                    ui.colored_label(
                        widgets::isk_color(entry.amount),
                        widgets::numeric_text(widgets::format_isk_signed(entry.amount)),
                    );
                });
                caption(ui, date.format("%Y-%m-%d %H:%M UTC").to_string());
            }
        }
        LoadState::Loading => widgets::loading_panel(ui, "Loading wallet..."),
        LoadState::Empty => caption(ui, "No wallet data yet."),
        LoadState::Error(_) => caption(ui, "Wallet activity unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_clock_prefers_the_next_end_then_the_latest_elapsed_window() {
        let start = "2026-11-20T12:00:00Z";
        let intervals = [
            (start, "2026-11-21T12:00:00Z", 1),
            (start, "2026-11-24T12:00:00Z", 2),
            (start, "2026-11-23T12:00:00Z", 3),
        ];
        let now = widgets::parse_esi_date("2026-11-22T12:00:00Z").unwrap();
        assert_eq!(
            nearest_schedule(intervals.into_iter(), now)
                .unwrap()
                .type_id,
            3
        );
        let later = now + chrono::TimeDelta::days(7);
        assert_eq!(
            nearest_schedule(intervals.into_iter(), later)
                .unwrap()
                .type_id,
            2
        );
        assert!(
            nearest_schedule([("unknown", start, 1), (start, start, 2)].into_iter(), now).is_none()
        );
    }

    #[test]
    fn training_telemetry_uses_the_scheduled_span_and_known_skill_points() {
        let now = widgets::parse_esi_date("2026-11-28T12:00:00Z").expect("valid date");
        let mut item = SkillQueueItem {
            start_date: Some((now - chrono::TimeDelta::hours(1)).to_rfc3339()),
            finish_date: Some((now + chrono::TimeDelta::hours(3)).to_rfc3339()),
            level_end_sp: Some(10_000),
            training_start_sp: Some(2_000),
            ..Default::default()
        };
        let telemetry = training_telemetry(&item, now).expect("valid training schedule");
        assert_eq!(telemetry.progress, 0.25);
        assert_eq!(telemetry.rate, Some(2_000));
        assert!(telemetry.started);

        item.training_start_sp = None;
        assert_eq!(
            training_telemetry(&item, now).and_then(|entry| entry.rate),
            None
        );
        item.finish_date = None;
        assert!(training_telemetry(&item, now).is_none());
    }

    #[test]
    fn hull_unlock_requires_the_queued_skill_to_be_the_only_unmet_requirement() {
        let fitting = FittingTypes::shared_bundled().expect("bundled fitting types");
        let dogma = crate::fitting::shared_bundled_dogma().expect("bundled dogma");
        let hull = bundled_hull_requirements(&fitting, &dogma)
            .iter()
            .find(|hull| hull.name == "Stork")
            .expect("bundled command destroyer");
        let item = SkillQueueItem {
            skill_id: 33092,
            finished_level: 5,
            ..Default::default()
        };
        assert!(!hull_unlocked_by(hull, &HashMap::from([(33092, 4)]), &item));
        assert!(hull_unlocked_by(
            hull,
            &HashMap::from([(33092, 4), (37615, 1)]),
            &item
        ));
        assert!(!hull_unlocked_by(
            hull,
            &HashMap::from([(33092, 5), (37615, 1)]),
            &item
        ));
    }

    #[test]
    fn command_deck_wraps_narrow_panes_and_preserves_quick_actions() {
        use egui_kittest::{kittest::Queryable, Harness};

        let sde = Sde::load_bundled().expect("bundled skills");
        let mut resolver = NameResolver::new();
        for name in crate::demo::data::load_demo_names().expect("demo names") {
            resolver.insert(name.id, name.name);
        }
        for width in [440.0, 1000.0, 1160.0] {
            let mut state = AppState::new(true);
            crate::demo::data::seed_demo_state(&mut state);
            let mut cache = PortraitImageCache::new();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(width, 1600.0))
                .build_ui_state(
                    |ui, state| {
                        theme::apply(ui.ctx());
                        show(ui, state, &sde, &resolver, &mut cache, None);
                    },
                    state,
                );
            harness.run();
            let titles = [
                "Skill queue & hull unlocks",
                "Net worth & wallet velocity",
                "Active operations & mining",
                "Campaigns — Contested Frontlines",
                "Recent combat encounters",
            ];
            let positions: Vec<_> = titles
                .iter()
                .map(|title| {
                    harness
                        .output()
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) if text.galley.job.text == *title => {
                                Some(text.pos)
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| panic!("missing {title} at width {width}"))
                })
                .collect();
            if width < THREE_CARD_MIN_WIDTH {
                assert!(positions.windows(2).all(|pair| pair[0].y < pair[1].y));
            } else {
                assert_eq!(positions[0].y, positions[1].y);
                assert_eq!(positions[1].y, positions[2].y);
                assert_eq!(positions[3].y, positions[4].y);
            }
            for shape in &harness.output().shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    let rect = text.visual_bounding_rect();
                    assert!(
                        rect.left() >= 0.0 && rect.right() <= width + 1.0,
                        "{} at {rect:?} overflows width {width}",
                        text.galley.job.text
                    );
                }
            }
            for label in [
                "Open Skills (key 3)",
                "Open Wallet (key 4)",
                "Open Industry (key 7)",
                "Open Planets (key 8)",
                "Open Assets (key 5)",
                "Open Fittings (key 9)",
                "Open Combat AAR",
            ] {
                harness.get_by_label(label);
            }
            assert!(!harness.state().combat_aar.encounters.is_empty());
        }
    }

    fn char_row(id: i64, name: &str) -> CharacterRow {
        CharacterRow {
            character_id: id,
            name: name.to_string(),
            corporation_id: 1000166,
            alliance_id: None,
            is_active: false,
        }
    }

    #[test]
    fn combined_wallet_ignores_orphan_summaries_and_falls_back_to_active() {
        let chars = vec![char_row(1, "Aria"), char_row(2, "Marcus")];
        let mut summaries = HashMap::new();
        summaries.insert(
            1,
            CharacterSummary {
                balance: Some(100.0),
                ..Default::default()
            },
        );
        // Orphaned summary for removed character 99 must not contribute.
        summaries.insert(
            99,
            CharacterSummary {
                balance: Some(9_999.0),
                ..Default::default()
            },
        );

        let total = combined_wallet_balance(&chars, &summaries, Some(2), Some(50.0));
        assert_eq!(total, Some(150.0));

        // If no summary or active balance exists, result is None.
        let empty = combined_wallet_balance(&chars, &HashMap::new(), Some(2), None);
        assert_eq!(empty, None);
    }

    #[test]
    fn character_training_cells_distinguishes_unloaded_empty_queue_and_active_training() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let now = AppState::new(true).now_utc();

        let (tr, tr_m, fin, fin_m) = character_training_cells(None, None, &sde, now);
        assert_eq!(
            (tr.as_str(), tr_m, fin.as_str(), fin_m),
            ("not loaded", true, "not loaded", true)
        );

        let empty_summary = CharacterSummary {
            queue_len: Some(0),
            ..Default::default()
        };
        let (tr, tr_m, fin, fin_m) =
            character_training_cells(Some(&empty_summary), None, &sde, now);
        assert_eq!(
            (tr.as_str(), tr_m, fin.as_str(), fin_m),
            ("idle", true, "paused", false)
        );

        let active_summary = CharacterSummary {
            queue_len: Some(1),
            training_skill_name: Some("Gunnery".to_string()),
            training_finish_date: Some((now + chrono::Duration::hours(2)).to_rfc3339()),
            ..Default::default()
        };
        let (tr, tr_m, fin, fin_m) =
            character_training_cells(Some(&active_summary), None, &sde, now);
        assert_eq!(tr, "Gunnery");
        assert!(!tr_m);
        assert!(!fin_m);
        assert!(fin.contains('h') || fin.contains('m'));
    }

    #[test]
    fn operations_snapshot_summarizes_demo_character_without_raw_ids() {
        let mut state = AppState::new(true);
        crate::demo::data::seed_demo_state(&mut state);
        let now = widgets::parse_esi_date("2026-11-18T12:00:00Z").expect("valid date");

        let ops = operations_snapshot(&state, now);
        assert_eq!(ops.industry.value, "1 active, 1 ready");
        assert_eq!(ops.industry.detail.as_deref(), Some("4 blueprints"));
        assert_eq!(ops.industry.tone, OpsTone::Positive);

        assert_eq!(ops.planets.value, "2 colonies");
        assert_eq!(
            ops.planets.detail.as_deref(),
            Some("8 pins total — extracting")
        );
        assert_eq!(ops.planets.tone, OpsTone::Positive);

        assert_eq!(ops.assets.value, "6 stacks");
        assert_eq!(ops.assets.detail.as_deref(), Some("Across 3 locations"));
        assert_eq!(ops.assets.tone, OpsTone::Primary);

        assert_eq!(ops.fittings.value, "2 saved fittings");
        assert_eq!(ops.fittings.detail, None);
        assert_eq!(ops.fittings.tone, OpsTone::Primary);

        for metric in [&ops.industry, &ops.planets, &ops.assets, &ops.fittings] {
            for raw in ["90000001", "60003760", "700000001", "1030000000001"] {
                assert!(!metric.value.contains(raw), "raw id {raw} leaked in value");
                if let Some(detail) = &metric.detail {
                    assert!(!detail.contains(raw), "raw id {raw} leaked in detail");
                }
            }
        }
    }

    #[test]
    fn operations_snapshot_handles_loading_empty_and_reauthorize_states() {
        use crate::app::state::{FittingsData, IndustryData, PlanetaryData, SectionError};

        let now = AppState::new(true).now_utc();
        let loading_state = AppState::new(false);
        let ops = operations_snapshot(&loading_state, now);
        assert_eq!(ops.industry.value, "Loading...");
        assert_eq!(ops.planets.value, "Loading...");
        assert_eq!(ops.assets.value, "Loading...");
        assert_eq!(ops.fittings.value, "Loading...");

        let mut empty_state = AppState::new(false);
        empty_state.industry = LoadState::Empty;
        empty_state.planetary = LoadState::Empty;
        empty_state.assets = LoadState::Empty;
        empty_state.fittings = LoadState::Empty;
        let ops = operations_snapshot(&empty_state, now);
        assert_eq!(ops.industry.value, "Not loaded");
        assert_eq!(ops.planets.value, "Not loaded");
        assert_eq!(ops.assets.value, "Not loaded");
        assert_eq!(ops.fittings.value, "Not loaded");

        let reauth = || SectionError {
            message: "forbidden".to_string(),
            needs_reauthorize: true,
        };
        let mut reauth_state = AppState::new(false);
        reauth_state.industry = LoadState::Ready(IndustryData {
            jobs: Err(reauth()),
            blueprints: Err(reauth()),
        });
        reauth_state.planetary = LoadState::Ready(PlanetaryData {
            colonies: Err(reauth()),
            detail: None,
        });
        reauth_state.assets = LoadState::Error("forbidden".to_string());
        reauth_state.assets_needs_reauthorize = true;
        reauth_state.fittings = LoadState::Ready(FittingsData {
            fittings: Err(reauth()),
        });

        let ops = operations_snapshot(&reauth_state, now);
        for metric in [&ops.industry, &ops.planets, &ops.assets, &ops.fittings] {
            assert_eq!(metric.value, "Needs authorization");
            assert_eq!(metric.tone, OpsTone::Warning);
        }
    }

    #[test]
    fn character_training_cells_prefers_live_active_skills_over_stale_summary() {
        use crate::esi::models::{CharacterSkills, SkillQueueItem};

        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let now = AppState::new(true).now_utc();
        let finished_skill_id = 3300;
        let running_skill_id = 3301;
        let stale_summary = CharacterSummary {
            queue_len: Some(2),
            training_skill_name: Some(sde.skill_name(finished_skill_id)),
            training_finish_date: Some((now - chrono::Duration::minutes(10)).to_rfc3339()),
            ..Default::default()
        };
        let active_skills = SkillsData {
            skills: CharacterSkills::default(),
            queue: vec![
                SkillQueueItem {
                    skill_id: finished_skill_id,
                    finished_level: 5,
                    queue_position: 0,
                    finish_date: Some((now - chrono::Duration::minutes(10)).to_rfc3339()),
                    ..Default::default()
                },
                SkillQueueItem {
                    skill_id: running_skill_id,
                    finished_level: 4,
                    queue_position: 1,
                    finish_date: Some((now + chrono::Duration::hours(3)).to_rfc3339()),
                    ..Default::default()
                },
            ],
        };

        let (training, tr_muted, finish, fin_muted) =
            character_training_cells(Some(&stale_summary), Some(&active_skills), &sde, now);
        assert_eq!(training, sde.skill_name(running_skill_id));
        assert!(!tr_muted);
        assert!(!fin_muted);
        assert!(finish.starts_with("in "));
        assert_ne!(finish, "finished");
    }

    #[test]
    fn operations_snapshot_ignores_planetary_detail_for_other_selected_planet() {
        let mut state = AppState::new(true);
        crate::demo::data::seed_demo_state(&mut state);
        let now = widgets::parse_esi_date("2026-11-18T12:00:00Z").expect("valid date");

        // Switch selection away from 700000001 while bundle.detail is still stamped for 700000001.
        state.set_planetary_selection(700000002);
        let ops = operations_snapshot(&state, now);
        assert_eq!(ops.planets.value, "2 colonies");
        assert_eq!(ops.planets.detail.as_deref(), Some("8 pins total"));
        assert_eq!(ops.planets.tone, OpsTone::Accent);
    }
}
