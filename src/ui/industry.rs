//! Industry: the active character's industry jobs and blueprint
//! library, read-only. The view sets request flags only
//! (`retry_requested`, `stepup_requested`); it never fetches.
//! Every rendered string is a resolved EVE name, a section-7 word,
//! a fetched date, or a row count — never a raw numeric ID, and
//! blueprint sentinel values render as words.

use super::widgets;
mod basket;
pub mod schedule;
use crate::app::state::{
    AppState, BlueprintKindFilter, BlueprintsData, IndustryData, IndustryJobsData, LoadState,
    SectionError, StepUpRequest, View,
};
use crate::config::EveConfig;
use crate::esi::models::{CharacterBlueprint, IndustryJob};
use crate::industry_dag::make_vs_buy::basket::{
    price, Assumptions, Report, Requirements, Snapshot,
};
use crate::industry_dag::make_vs_buy::{
    adjusted_requirements, plan_slot_hours, EfficiencyProfile, OrderBooks, SCC_JOB_SURCHARGE_RATE,
};
use crate::industry_dag::{graph_from_chain, DagGraph};
use crate::invention_calculator::{
    invention_calculator_result, parse_base_probability, parse_decryptor_multiplier,
    parse_skill_level,
};
use crate::names::fitting_types::FittingTypes;
use crate::names::industry_ref::IndustryRef;
use crate::names::resolver::NameResolver;
use crate::pantry::indexer::aggregate_available_by_type;
use crate::production_chain::{
    build_plan, parse_quantity, production_chain_result, BuildPlan, ChainNode, ChainNodeKind,
};
use crate::reaction_calculator::{
    parse_facility_bonus_percent, parse_runs, reaction_calculator_result,
};
use crate::ui::canvases::sankey_dag;
use crate::ui::tokens::TOKENS;
use std::collections::{BTreeMap, HashSet};

/// Invention Calculator block wording (industry calculators design
/// section 7): heading, input labels, guidance lines, and
/// disclosure, all verbatim. Named constants so tests assert them
/// byte-exactly without an egui frame.
pub const INVENTION_CALCULATOR_HEADING: &str = "Invention Calculator";
pub const INVENTION_CALCULATOR_INPUT_LABELS: [&str; 5] = [
    "Base Probability (0 to 1, entered by you)",
    "Encryption Skill Level (1 to 5, entered by you)",
    "Datacore Skill 1 Level (1 to 5, entered by you)",
    "Datacore Skill 2 Level (1 to 5, entered by you)",
    "Decryptor Multiplier (entered by you)",
];
pub const INVENTION_CALCULATOR_INPUT_GUIDANCE: &str =
    "Enter a base probability above 0 and at most 1 (for example 0.30 for 30%), skill levels from 1 to 5, and a decryptor multiplier above 0, to see the result.";
pub const INVENTION_CALCULATOR_NO_RESULT_GUIDANCE: &str =
    "No result: the entered values are too large to calculate with.";
pub const INVENTION_CALCULATOR_DISCLOSURE: &str = "Estimate using only the base probability, skill levels, and decryptor multiplier you entered. The starting values (base probability 0.30, each skill level 4, decryptor multiplier 1.0) are starting values to replace with your own: Vardis does not read the base probability from any blueprint, the skill levels from your character, or the multiplier from any decryptor you own. Without a decryptor the multiplier is 1.0. Decryptors: Augmentation x0.6, Optimized Augmentation x0.9, Symmetry x1.0, Process x1.1, Accelerant x1.2, Parity x1.5, Attainment x1.8, and Optimized Attainment x1.9. The chance is capped at 100%. Figures are rounded only for display, so these numbers can differ from EVE.";

pub const REACTION_CALCULATOR_HEADING: &str = "Reaction Calculator";
pub const REACTION_CALCULATOR_INPUT_LABELS: [&str; 3] = [
    "Reaction (chosen by you)",
    "Runs (entered by you)",
    "Facility Material Bonus Percent (entered by you)",
];
pub const REACTION_CHOICE_RENDER_MAX: usize = 100;
pub const REACTION_CALCULATOR_NO_INDUSTRY_DATA: &str =
    "Reaction calculator unavailable: Vardis's bundled industry data failed to load.";
pub const REACTION_CALCULATOR_NO_ITEM_DATA: &str =
    "Reaction calculator unavailable: Vardis's bundled item data failed to load.";
pub const REACTION_CALCULATOR_CHOOSE_GUIDANCE: &str =
    "Choose a reaction above to see its materials.";
pub const REACTION_CALCULATOR_NO_MATCH: &str = "No reactions match the search.";
pub const REACTION_CALCULATOR_INPUT_GUIDANCE: &str = "Enter runs of at least 1 and a facility material bonus percent of at least 0 and below 100, to see the result.";
pub const REACTION_CALCULATOR_NO_RESULT_GUIDANCE: &str =
    "No result: the entered values are too large to calculate with.";
pub const REACTION_CALCULATOR_DISCLOSURE: &str = "Estimate for the reaction you chose, using the per-run materials and products in Vardis's bundled industry data and only the runs and facility material bonus percent you entered. The starting values (1 run, 0.0% facility material bonus) are starting values to replace with your own: Vardis does not read the facility bonus from any structure you use, and it does not check that you own the reaction formula, have the materials, or can run the reaction. An Athanor or Tatara gives no material bonus without a reactor rig: a Tech I rig gives 2% and a Tech II rig 2.4% in low security, or 2.2% and 2.64% in null security and wormhole space. The facility bonus applies to the total input amount for all runs, each input is rounded up to a whole number with a minimum of 1 per run, and outputs are the per-run amount times runs with no bonus. A reaction formula with no name in Vardis's bundled item data cannot be chosen. These numbers can differ from EVE.";

pub const PRODUCTION_CHAIN_HEADING: &str = "Production Chain Calculator";
pub const PRODUCTION_CHAIN_INPUT_LABELS: [&str; 2] = ["Product", "Quantity"];
pub const PRODUCTION_CHAIN_CHOICE_RENDER_MAX: usize = 100;
pub const PRODUCTION_CHAIN_NO_INDUSTRY_DATA: &str =
    "Production chain calculator unavailable: Vardis's bundled industry data failed to load.";
pub const PRODUCTION_CHAIN_NO_ITEM_DATA: &str =
    "Production chain calculator unavailable: Vardis's bundled item data failed to load.";
pub const PRODUCTION_CHAIN_CHOOSE_GUIDANCE: &str =
    "Choose an item above to see its production chain.";
pub const PRODUCTION_CHAIN_NO_MATCH: &str = "No items match the search.";
pub const PRODUCTION_CHAIN_INPUT_GUIDANCE: &str =
    "Enter a quantity of at least 1, to see the result.";
pub const PRODUCTION_CHAIN_NO_RESULT_GUIDANCE: &str =
    "No result: the entered values are too large to calculate with.";
pub const SANKEY_CHOOSE_GUIDANCE: &str = "Choose an item above to see its production flow.";
pub const SANKEY_SCI_INPUT_LABEL: &str = "Cost index (%)";
pub const SANKEY_DISCLOSURE: &str = "The station basket prices the whole batch and its build or buy alternatives. Quantities use the best loaded blueprint efficiency or an unresearched blueprint, without rig bonuses. Job fees estimate the replacement cost of unresearched direct materials times the system index, facility tax and 4% Secure Commerce Commission surcharge. A listed sale models the visible bid value after tax, broker charges and any relists. Only the instant sale uses executable bids without listing charges. Pantry rings cover loaded pilots. Local stock is opt-in and valued at lost net sale proceeds.";
pub const PRODUCTION_CHAIN_DISCLOSURE: &str = "Estimate for the item and quantity you chose, using the per-run materials and products in Vardis's bundled industry data. Each item the bundled data can make is expanded into the materials for the whole runs needed to make at least the quantity shown, so a run that makes more than the chain needs can leave items over, and leftovers are not subtracted from other lines. Quantities are the bundled per-run amounts with no efficiency adjustment: Vardis does not apply blueprint material efficiency, facility bonuses, or skills, and it does not check that you own the blueprints or materials or can run the jobs. The starting quantity (1) is a starting value to replace with your own. An item with no name in Vardis's bundled item data, or made by more than one bundled blueprint, cannot be chosen, and where such an item appears inside a chain it is shown without expansion. An item that appears inside its own chain is shown once without being expanded again. These numbers can differ from EVE.";

// Small Blaster Battery has raw inputs and a component the user can build or buy.
const DEMO_PRODUCTION_PRODUCT: i64 = 17404;

pub fn activity_label(activity_id: i64) -> &'static str {
    match activity_id {
        1 => "Manufacturing",
        3 => "Time efficiency research",
        4 => "Material efficiency research",
        5 => "Copying",
        8 => "Invention",
        11 => "Reaction",
        _ => "Unknown activity",
    }
}

pub fn status_label(status: &str) -> &'static str {
    match status {
        "active" => "Active",
        "paused" => "Paused",
        "ready" => "Ready",
        "delivered" => "Delivered",
        "cancelled" => "Cancelled",
        "reverted" => "Reverted",
        _ => "Unknown status",
    }
}

pub fn is_in_progress_status(status: &str) -> bool {
    matches!(status, "active" | "paused" | "ready")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndustryJobRow {
    pub job_id: i64,
    pub display_type_id: i64,
    pub type_name: String,
    pub activity_label: &'static str,
    pub status_label: &'static str,
    pub in_progress: bool,
    pub runs: i64,
    pub successful_runs: Option<i64>,
    pub facility_name: String,
    pub start_date: String,
    pub end_date: String,
}

fn job_rank(in_progress: bool) -> u8 {
    if in_progress {
        0
    } else {
        1
    }
}

pub fn industry_job_rows(jobs: &[IndustryJob], resolver: &NameResolver) -> Vec<IndustryJobRow> {
    let mut rows: Vec<IndustryJobRow> = jobs
        .iter()
        .map(|job| {
            let display_type_id = match job.product_type_id {
                Some(id) if id > 0 => id,
                _ => job.blueprint_type_id,
            };
            IndustryJobRow {
                job_id: job.job_id,
                display_type_id,
                type_name: resolver.name(display_type_id),
                activity_label: activity_label(job.activity_id),
                status_label: status_label(&job.status),
                in_progress: is_in_progress_status(&job.status),
                runs: job.runs.max(0),
                successful_runs: job.successful_runs.map(|v| v.max(0)),
                facility_name: resolver.location_name(job.facility_id),
                start_date: job.start_date.clone(),
                end_date: job.end_date.clone(),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        job_rank(a.in_progress)
            .cmp(&job_rank(b.in_progress))
            .then_with(|| a.end_date.is_empty().cmp(&b.end_date.is_empty()))
            .then_with(|| a.end_date.cmp(&b.end_date))
            .then_with(|| a.start_date.cmp(&b.start_date))
            .then(a.job_id.cmp(&b.job_id))
    });
    let counts = job_counts(&rows);
    tracing::debug!(
        "[INDUSTRY] job rows total={} in_progress={}",
        counts.total,
        counts.in_progress
    );
    rows
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobCounts {
    pub total: usize,
    pub in_progress: usize,
}

pub fn job_counts(rows: &[IndustryJobRow]) -> JobCounts {
    rows.iter()
        .fold(JobCounts::default(), |acc, row| JobCounts {
            total: acc.total.saturating_add(1),
            in_progress: if row.in_progress {
                acc.in_progress.saturating_add(1)
            } else {
                acc.in_progress
            },
        })
}

pub fn blueprint_is_original(blueprint: &CharacterBlueprint) -> bool {
    blueprint.runs == -1
}

pub fn blueprint_kind_label(blueprint: &CharacterBlueprint) -> &'static str {
    if blueprint_is_original(blueprint) {
        "Original (BPO)"
    } else {
        "Copy (BPC)"
    }
}

pub fn blueprint_quantity_label(quantity: i64) -> String {
    match quantity {
        -1 => "Original".to_string(),
        -2 => "Copy".to_string(),
        q if q < 0 => "Unknown quantity".to_string(),
        q => widgets::format_count(q),
    }
}

pub fn blueprint_runs_label(runs: i64) -> String {
    match runs {
        -1 => "Infinite runs (original)".to_string(),
        r if r < 0 => "Unknown runs".to_string(),
        r => format!("{} runs", widgets::format_count(r)),
    }
}

pub fn efficiency_label(kind: &str, value: i64) -> String {
    format!("{} {}", kind, widgets::format_count(value.max(0)))
}

pub const BLUEPRINT_RENDER_MAX: usize = 100;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BlueprintRow {
    pub item_id: i64,
    pub type_id: i64,
    pub type_name: String,
    pub kind_label: &'static str,
    pub is_original: bool,
    pub quantity_label: String,
    pub runs_label: String,
    pub material_efficiency: i64,
    pub time_efficiency: i64,
    pub location_name: String,
}

pub fn blueprint_rows(
    blueprints: &[CharacterBlueprint],
    resolver: &NameResolver,
) -> Vec<BlueprintRow> {
    let mut rows: Vec<BlueprintRow> = blueprints
        .iter()
        .map(|bp| BlueprintRow {
            item_id: bp.item_id,
            type_id: bp.type_id,
            type_name: resolver.name(bp.type_id),
            kind_label: blueprint_kind_label(bp),
            is_original: blueprint_is_original(bp),
            quantity_label: blueprint_quantity_label(bp.quantity),
            runs_label: blueprint_runs_label(bp.runs),
            material_efficiency: bp.material_efficiency,
            time_efficiency: bp.time_efficiency,
            location_name: resolver.location_name(bp.location_id),
        })
        .collect();
    rows.sort_by(|a, b| {
        a.type_name
            .to_lowercase()
            .cmp(&b.type_name.to_lowercase())
            .then_with(|| a.type_name.cmp(&b.type_name))
            .then_with(|| {
                a.location_name
                    .to_lowercase()
                    .cmp(&b.location_name.to_lowercase())
            })
            .then(a.item_id.cmp(&b.item_id))
    });
    tracing::debug!("[INDUSTRY] blueprint rows={}", rows.len());
    rows
}

pub fn filter_blueprint_rows<'a>(
    rows: &'a [BlueprintRow],
    query: &str,
    kind: BlueprintKindFilter,
) -> Vec<&'a BlueprintRow> {
    let kept: Vec<&BlueprintRow> = rows
        .iter()
        .filter(|row| match kind {
            BlueprintKindFilter::All => true,
            BlueprintKindFilter::Originals => row.is_original,
            BlueprintKindFilter::Copies => !row.is_original,
        })
        .filter(|row| {
            widgets::matches_search(&row.type_name, query)
                || widgets::matches_search(&row.location_name, query)
        })
        .collect();
    tracing::debug!(
        "[INDUSTRY] blueprint filter kept={} total={}",
        kept.len(),
        rows.len()
    );
    kept
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlueprintCounts {
    pub total: usize,
    pub originals: usize,
    pub copies: usize,
}

pub fn blueprint_counts(rows: &[BlueprintRow]) -> BlueprintCounts {
    rows.iter()
        .fold(BlueprintCounts::default(), |acc, row| BlueprintCounts {
            total: acc.total.saturating_add(1),
            originals: if row.is_original {
                acc.originals.saturating_add(1)
            } else {
                acc.originals
            },
            copies: if row.is_original {
                acc.copies
            } else {
                acc.copies.saturating_add(1)
            },
        })
}

/// Uniform per-section failure line, copying the character-detail
/// helper: a scope failure points at the step-up panel above when
/// it is showing. The typed flag is branched on, never the message.
fn section_error_label(ui: &mut egui::Ui, section: &str, error: &SectionError, panel_shown: bool) {
    if error.needs_reauthorize && panel_shown {
        ui.label("Not authorized yet. Re-authorize above to load this section.");
    } else if error.needs_reauthorize {
        ui.label("Not authorized yet for this character.");
    } else {
        ui.label(format!("Could not load {section}: {}", error.message));
    }
}

/// One step-up panel for both sections: the button only sets the
/// generic shell step-up request flag for the active character.
fn industry_reauthorize_panel(ui: &mut egui::Ui, state: &mut AppState) {
    ui.heading("Industry needs two more EVE permissions.");
    ui.label(format!(
        "Industry jobs and the blueprint library will not load for \
         this character until these EVE SSO scopes are granted: {}. \
         Other views are unaffected.",
        EveConfig::INDUSTRY_SCOPES.join(" ")
    ));
    let active_id = state.active_character_id;
    if let Some(name) = state.active_character().map(|c| c.name.clone()) {
        ui.label(format!(
            "Choose Re-authorize and Vardis opens EVE SSO in your browser for {name}, \
             asking for the permissions already granted plus these. Sign in as \
             {name}: approving as a different character is rejected and nothing \
             is saved."
        ));
    }
    let enabled = !state.demo && !state.auth.is_busy() && state.active_character_id.is_some();
    if state.auth.is_busy() {
        ui.spinner();
        ui.label(state.auth.label());
    }
    if ui
        .add_enabled(enabled, egui::Button::new("Re-authorize with EVE SSO"))
        .clicked()
    {
        if let Some(active_id) = active_id {
            tracing::info!(
                "[AUTH] step-up re-authorize requested from Industry view scopes={}",
                EveConfig::INDUSTRY_SCOPES.join(" ")
            );
            state.stepup_requested =
                Some(StepUpRequest::new(active_id, EveConfig::INDUSTRY_SCOPES));
            state.status_message =
                "EVE SSO requested: your browser should open to login.eveonline.com.".to_string();
        }
    }
}

fn show_jobs_section(
    ui: &mut egui::Ui,
    jobs: &crate::app::state::SectionResult<IndustryJobsData>,
    resolver: &NameResolver,
    panel_shown: bool,
    now: chrono::DateTime<chrono::Utc>,
) {
    match jobs {
        Err(error) => {
            ui.heading("Industry jobs");
            section_error_label(ui, "industry jobs", error, panel_shown);
        }
        Ok(data) => {
            let rows = industry_job_rows(&data.jobs, resolver);
            if rows.is_empty() {
                ui.heading("Industry jobs");
                ui.label("No industry jobs for this character.");
                return;
            }
            let counts = job_counts(&rows);
            let summary = format!(
                "{} jobs loaded, {} in progress.",
                widgets::format_count(counts.total as i64),
                widgets::format_count(counts.in_progress as i64)
            );
            let jobs = ui.menu_button("Industry jobs", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| show_job_rows(ui, &rows, data.truncated, now));
            });
            if jobs.response.clicked() && jobs.inner.is_some() {
                tracing::debug!("[INDUSTRY] opened job details");
            }
            ui.label(summary);
            if data.truncated {
                ui.label(egui::RichText::new("Partial list").color(TOKENS.warning))
                    .on_hover_text("Counts cover the pages of jobs loaded so far.");
            }
        }
    }
}

fn show_job_rows(
    ui: &mut egui::Ui,
    rows: &[IndustryJobRow],
    truncated: bool,
    now: chrono::DateTime<chrono::Utc>,
) {
    if truncated {
        ui.label("Showing the first pages of jobs only; counts cover the jobs loaded.");
    }
    for row in rows {
        ui.separator();
        ui.label(format!("{} — {}", row.type_name, row.activity_label));
        ui.label(format!("Status: {}", row.status_label));
        match row.successful_runs {
            Some(successful) => ui.label(format!(
                "Runs: {} ({} successful)",
                widgets::format_count(row.runs),
                widgets::format_count(successful)
            )),
            None => ui.label(format!("Runs: {}", widgets::format_count(row.runs))),
        };
        ui.label(format!("Facility: {}", row.facility_name));
        if row.end_date.is_empty() {
            continue;
        }
        if row.in_progress {
            ui.label(format!(
                "Ends: {} ({})",
                widgets::format_date_short(&row.end_date),
                widgets::countdown_label(Some(&row.end_date), now)
            ));
            let span_known = widgets::parse_esi_date(&row.start_date).is_some()
                && widgets::parse_esi_date(&row.end_date).is_some();
            if span_known {
                let fraction =
                    widgets::progress_fraction(Some(&row.start_date), Some(&row.end_date), now);
                ui.add(egui::ProgressBar::new(fraction));
            }
        } else {
            ui.label(format!(
                "Ended: {}",
                widgets::format_date_short(&row.end_date)
            ));
        }
    }
}

fn show_blueprints_section(
    ui: &mut egui::Ui,
    state: &mut AppState,
    blueprints: &crate::app::state::SectionResult<BlueprintsData>,
    resolver: &NameResolver,
    panel_shown: bool,
) {
    let caption = match blueprints {
        Ok(data) => format!(
            "Blueprints · {}{}",
            widgets::format_count(data.blueprints.len() as i64),
            if data.truncated { "+" } else { "" }
        ),
        Err(_) => "Blueprints · unavailable".into(),
    };
    let button = ui.button(caption);
    let mut popup =
        egui::Popup::menu(&button).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    if state.focus_search
        && state.view == View::Industry
        && blueprints
            .as_ref()
            .is_ok_and(|data| !data.blueprints.is_empty())
    {
        popup = popup.open_memory(egui::SetOpenCommand::Bool(true));
    }
    popup.show(|ui| {
        ui.set_width(360.0);
        show_blueprint_details(ui, state, blueprints, resolver, panel_shown);
    });
}

fn show_blueprint_details(
    ui: &mut egui::Ui,
    state: &mut AppState,
    blueprints: &crate::app::state::SectionResult<BlueprintsData>,
    resolver: &NameResolver,
    panel_shown: bool,
) {
    match blueprints {
        Err(error) => section_error_label(ui, "blueprints", error, panel_shown),
        Ok(data) => {
            let rows = blueprint_rows(&data.blueprints, resolver);
            if rows.is_empty() {
                ui.label("No blueprints for this character.");
                return;
            }
            // Controls render even when a filter matches nothing, so
            // the user can undo it.
            let focus = widgets::search_box(
                ui,
                &mut state.industry_search,
                "Filter blueprints by item or location (press / to focus)",
                state.focus_search && state.view == View::Industry,
            );
            state.text_input_focused |= focus;
            if focus && state.view == View::Industry {
                state.focus_search = false;
            }
            ui.horizontal_wrapped(|ui| {
                for kind in BlueprintKindFilter::ALL {
                    let selected = state.industry_blueprint_kind == kind;
                    if ui.selectable_label(selected, kind.label()).clicked() {
                        tracing::debug!("[INDUSTRY] blueprint kind filter chosen={}", kind.label());
                        state.industry_blueprint_kind = kind;
                    }
                }
            });
            let counts = blueprint_counts(&rows);
            ui.label(format!(
                "{} blueprints loaded ({} originals, {} copies).",
                widgets::format_count(counts.total as i64),
                widgets::format_count(counts.originals as i64),
                widgets::format_count(counts.copies as i64)
            ));
            if data.truncated {
                ui.label(
                    "Showing the first pages of blueprints only; counts cover the blueprints loaded.",
                );
            }
            let query = state.industry_search.clone();
            let kind = state.industry_blueprint_kind;
            let filtered = filter_blueprint_rows(&rows, &query, kind);
            if filtered.is_empty() {
                ui.label("No blueprints match the search.");
                return;
            }
            let shown = filtered.len().min(BLUEPRINT_RENDER_MAX);
            ui.label(format!(
                "Showing {shown} of {} blueprints.",
                widgets::format_count(filtered.len() as i64)
            ));
            egui::ScrollArea::vertical()
                .id_salt("industry_blueprints_scroll")
                .max_height(300.0)
                .show(ui, |ui| {
                    for row in filtered.into_iter().take(BLUEPRINT_RENDER_MAX) {
                        ui.separator();
                        ui.label(format!("{} \u{2014} {}", row.type_name, row.kind_label));
                        ui.label(format!(
                            "Quantity: {} \u{00b7} {}",
                            row.quantity_label, row.runs_label
                        ));
                        ui.label(format!(
                            "{} \u{00b7} {}",
                            efficiency_label("ME", row.material_efficiency),
                            efficiency_label("TE", row.time_efficiency)
                        ));
                        ui.label(format!("At: {}", row.location_name));
                    }
                });
        }
    }
}

/// Every line the Invention Calculator block renders after the
/// heading and input rows: the result block plus the disclosure, or
/// one guidance line plus the disclosure. Pure over the drafts so
/// tests assert the rendered strings without an egui frame, like
/// the file's other pure summaries.
fn invention_calculator_lines(state: &AppState) -> Vec<String> {
    let mut lines = match invention_calculator_result(
        &state.industry_invention_base_probability,
        &state.industry_invention_encryption_skill,
        &state.industry_invention_datacore_skill1,
        &state.industry_invention_datacore_skill2,
        &state.industry_invention_decryptor_multiplier,
    ) {
        Some(chance) => vec![
            format!("Invention Chance: {:.1}%", chance * 100.0),
            "With entered skills and decryptor".to_string(),
        ],
        None => {
            // Guidance selection only: no calculation is duplicated
            // here. All five drafts parse but the calculation
            // rejects them means the product overflowed.
            let all_parse = parse_base_probability(&state.industry_invention_base_probability)
                .is_some()
                && parse_skill_level(&state.industry_invention_encryption_skill).is_some()
                && parse_skill_level(&state.industry_invention_datacore_skill1).is_some()
                && parse_skill_level(&state.industry_invention_datacore_skill2).is_some()
                && parse_decryptor_multiplier(&state.industry_invention_decryptor_multiplier)
                    .is_some();
            if all_parse {
                vec![INVENTION_CALCULATOR_NO_RESULT_GUIDANCE.to_string()]
            } else {
                vec![INVENTION_CALCULATOR_INPUT_GUIDANCE.to_string()]
            }
        }
    };
    lines.push(INVENTION_CALCULATOR_DISCLOSURE.to_string());
    lines
}

fn show_invention_calculator(ui: &mut egui::Ui, state: &mut AppState) {
    let mut changed = false;
    egui::Grid::new("invention_calc_inputs")
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.label(INVENTION_CALCULATOR_INPUT_LABELS[0]);
            let response = ui.text_edit_singleline(&mut state.industry_invention_base_probability);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
            ui.label(INVENTION_CALCULATOR_INPUT_LABELS[1]);
            let response = ui.text_edit_singleline(&mut state.industry_invention_encryption_skill);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
            ui.label(INVENTION_CALCULATOR_INPUT_LABELS[2]);
            let response = ui.text_edit_singleline(&mut state.industry_invention_datacore_skill1);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
            ui.label(INVENTION_CALCULATOR_INPUT_LABELS[3]);
            let response = ui.text_edit_singleline(&mut state.industry_invention_datacore_skill2);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
            ui.label(INVENTION_CALCULATOR_INPUT_LABELS[4]);
            let response =
                ui.text_edit_singleline(&mut state.industry_invention_decryptor_multiplier);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
        });
    if changed {
        tracing::debug!("[INDUSTRY] invention calculator input changed");
    }
    for line in invention_calculator_lines(state) {
        ui.label(line);
    }
}

/// One selectable row in the reaction choice list. The type number
/// is an internal key only, never rendered or logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionChoiceRow {
    pub type_id: i64,
    pub name: String,
}

/// Build choice rows for the reaction calculator: every proven
/// reaction blueprint (`industry_data.reaction_blueprint_type_ids`)
/// whose bundled item row yields a chooser name, filtered by the
/// search query and sorted by lowercased name then name then type
/// number. Blueprints with no row, an empty name, or a purely
/// numeric name never appear.
fn reaction_choice_rows(
    industry_data: &IndustryRef,
    fitting_types: &FittingTypes,
    query: &str,
) -> Vec<ReactionChoiceRow> {
    let mut rows: Vec<ReactionChoiceRow> = industry_data
        .reaction_blueprint_type_ids()
        .iter()
        .filter_map(|&type_id| {
            let row = fitting_types.lookup_by_id(type_id)?;
            let trimmed = row.name.trim();
            if trimmed.is_empty() || trimmed.parse::<i64>().is_ok() {
                return None;
            }
            Some(ReactionChoiceRow {
                type_id,
                name: trimmed.to_string(),
            })
        })
        .filter(|row| widgets::matches_search(&row.name, query))
        .collect();
    rows.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.type_id.cmp(&b.type_id))
    });
    rows
}

/// Display name for a material or product row: the bundled item
/// name when it passes the trim/empty/numeric guard, otherwise the
/// resolver fallback (`Unknown Item`). Never renders a raw ID.
fn reaction_item_name(
    type_id: i64,
    fitting_types: &FittingTypes,
    resolver: &NameResolver,
) -> String {
    if let Some(row) = fitting_types.lookup_by_id(type_id) {
        let trimmed = row.name.trim();
        if !trimmed.is_empty() && trimmed.parse::<i64>().is_err() {
            return trimmed.to_string();
        }
    }
    resolver.name(type_id)
}

/// One selectable row in the production chain choice list. The type
/// number is an internal key only, never rendered or logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainChoiceRow {
    pub type_id: i64,
    pub name: String,
}

/// Build choice rows for the production chain calculator: every
/// buildable product made by exactly one blueprint whose bundled
/// item row yields a chooser name, filtered by the search query and
/// sorted by lowercased name then name then type number. Products
/// with no blueprint, more than one blueprint, no row, an empty
/// name, or a purely numeric name never appear.
fn chain_choice_rows(
    industry_data: &IndustryRef,
    fitting_types: &FittingTypes,
    query: &str,
) -> Vec<ChainChoiceRow> {
    let mut rows: Vec<ChainChoiceRow> = industry_data
        .buildable_product_type_ids()
        .iter()
        .filter(|&product| industry_data.blueprints_producing(*product).len() == 1)
        .filter_map(|&type_id| {
            let row = fitting_types.lookup_by_id(type_id)?;
            let trimmed = row.name.trim();
            if trimmed.is_empty() || trimmed.parse::<i64>().is_ok() {
                return None;
            }
            Some(ChainChoiceRow {
                type_id,
                name: trimmed.to_string(),
            })
        })
        .filter(|row| widgets::matches_search(&row.name, query))
        .collect();
    rows.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.type_id.cmp(&b.type_id))
    });
    rows
}

/// Parenthetical word for one chain node line: the producing
/// activity for expanded nodes, or the honest leaf reason. A
/// truncated node renders only the chain-limit word; its activity
/// is not also rendered.
fn production_chain_kind_word(node: &ChainNode) -> &'static str {
    match node.kind {
        ChainNodeKind::Produced => match node.production_activity_id {
            Some(crate::names::industry_ref::MANUFACTURING_ACTIVITY_ID) => "Manufacturing",
            Some(crate::names::industry_ref::REACTION_ACTIVITY_ID) => "Reaction",
            _ => "Manufacturing",
        },
        ChainNodeKind::RawMaterial => "Raw Material",
        ChainNodeKind::Cycle => "already in this chain; not expanded again",
        ChainNodeKind::MultipleBlueprints => {
            "more than one blueprint makes this item; not expanded"
        }
        ChainNodeKind::Truncated => "chain limit reached; not expanded",
    }
}

fn production_chain_node_lines(
    node: &ChainNode,
    depth: usize,
    fitting_types: &FittingTypes,
    resolver: &NameResolver,
    out: &mut Vec<String>,
) {
    let indent = "  ".repeat(depth);
    let name = reaction_item_name(node.type_id, fitting_types, resolver);
    out.push(format!(
        "{indent}{name}: {} ({})",
        widgets::format_count(node.quantity_required),
        production_chain_kind_word(node)
    ));
    for child in &node.dependencies {
        production_chain_node_lines(child, depth + 1, fitting_types, resolver, out);
    }
}

/// Every line the Production Chain Calculator block renders after
/// the input rows: the result block plus the disclosure, or one
/// guidance line plus the disclosure. Pure over the drafts so tests
/// assert the rendered strings without an egui frame. First match
/// wins in the locked precedence; node lines are never capped.
fn production_chain_calculator_lines(
    state: &AppState,
    industry_data: Option<&IndustryRef>,
    fitting_types: Option<&FittingTypes>,
    resolver: &NameResolver,
) -> Vec<String> {
    let Some(industry_data) = industry_data else {
        return vec![PRODUCTION_CHAIN_NO_INDUSTRY_DATA.to_string()];
    };
    let Some(fitting_types) = fitting_types else {
        return vec![PRODUCTION_CHAIN_NO_ITEM_DATA.to_string()];
    };
    let Some(selected) = state.industry_chain_selected_type_id else {
        return vec![
            PRODUCTION_CHAIN_CHOOSE_GUIDANCE.to_string(),
            PRODUCTION_CHAIN_DISCLOSURE.to_string(),
        ];
    };
    if industry_data.blueprints_producing(selected).len() != 1 {
        return vec![
            PRODUCTION_CHAIN_CHOOSE_GUIDANCE.to_string(),
            PRODUCTION_CHAIN_DISCLOSURE.to_string(),
        ];
    }
    let Some(chosen_row) = fitting_types.lookup_by_id(selected) else {
        return vec![
            PRODUCTION_CHAIN_CHOOSE_GUIDANCE.to_string(),
            PRODUCTION_CHAIN_DISCLOSURE.to_string(),
        ];
    };
    let chosen_trimmed = chosen_row.name.trim();
    if chosen_trimmed.is_empty() || chosen_trimmed.parse::<i64>().is_ok() {
        return vec![
            PRODUCTION_CHAIN_CHOOSE_GUIDANCE.to_string(),
            PRODUCTION_CHAIN_DISCLOSURE.to_string(),
        ];
    }
    let chosen_name = chosen_trimmed.to_string();
    if parse_quantity(&state.industry_chain_quantity).is_none() {
        return vec![
            PRODUCTION_CHAIN_INPUT_GUIDANCE.to_string(),
            PRODUCTION_CHAIN_DISCLOSURE.to_string(),
        ];
    }
    match production_chain_result(industry_data, selected, &state.industry_chain_quantity) {
        Some(tree) => {
            let mut lines = vec![format!("Production Chain: {chosen_name}")];
            production_chain_node_lines(&tree, 0, fitting_types, resolver, &mut lines);
            lines.push(PRODUCTION_CHAIN_DISCLOSURE.to_string());
            lines
        }
        None => vec![
            PRODUCTION_CHAIN_NO_RESULT_GUIDANCE.to_string(),
            PRODUCTION_CHAIN_DISCLOSURE.to_string(),
        ],
    }
}

/// Every line the Reaction Calculator block renders after the input
/// rows: the result block plus the disclosure, or one guidance line
/// plus the disclosure. Pure over the drafts so tests assert the
/// rendered strings without an egui frame. First match wins in the
/// locked precedence.
fn reaction_calculator_lines(
    state: &AppState,
    industry_data: Option<&IndustryRef>,
    fitting_types: Option<&FittingTypes>,
    resolver: &NameResolver,
) -> Vec<String> {
    let Some(industry_data) = industry_data else {
        return vec![REACTION_CALCULATOR_NO_INDUSTRY_DATA.to_string()];
    };
    let Some(fitting_types) = fitting_types else {
        return vec![REACTION_CALCULATOR_NO_ITEM_DATA.to_string()];
    };
    let Some(selected) = state.industry_reaction_selected_type_id else {
        return vec![
            REACTION_CALCULATOR_CHOOSE_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    };
    if !industry_data.is_reaction_blueprint(selected) {
        return vec![
            REACTION_CALCULATOR_CHOOSE_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    }
    let Some(chosen_row) = fitting_types.lookup_by_id(selected) else {
        return vec![
            REACTION_CALCULATOR_CHOOSE_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    };
    let chosen_trimmed = chosen_row.name.trim();
    if chosen_trimmed.is_empty() || chosen_trimmed.parse::<i64>().is_ok() {
        return vec![
            REACTION_CALCULATOR_CHOOSE_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    }
    let chosen_name = chosen_trimmed.to_string();
    if parse_runs(&state.industry_reaction_runs).is_none()
        || parse_facility_bonus_percent(&state.industry_reaction_facility_bonus_percent).is_none()
    {
        return vec![
            REACTION_CALCULATOR_INPUT_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    }
    let Some(material_rows) = industry_data.reaction_materials(selected) else {
        return vec![
            REACTION_CALCULATOR_CHOOSE_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    };
    let Some(product_rows) = industry_data.reaction_products(selected) else {
        return vec![
            REACTION_CALCULATOR_CHOOSE_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ];
    };
    let base_inputs: Vec<(i64, i64)> = material_rows
        .iter()
        .map(|r| (r.material_type_id, r.quantity))
        .collect();
    let base_outputs: Vec<(i64, i64)> = product_rows
        .iter()
        .map(|r| (r.product_type_id, r.quantity))
        .collect();
    match reaction_calculator_result(
        &base_inputs,
        &base_outputs,
        &state.industry_reaction_runs,
        &state.industry_reaction_facility_bonus_percent,
    ) {
        Some(result) => {
            let mut lines = Vec::new();
            lines.push(format!("Reaction: {chosen_name}"));
            lines.push("Input Materials".to_string());
            for (type_id, qty) in &result.inputs {
                let name = reaction_item_name(*type_id, fitting_types, resolver);
                lines.push(format!("{name}: {}", widgets::format_count(*qty)));
            }
            lines.push("Output Products".to_string());
            for (type_id, qty) in &result.outputs {
                let name = reaction_item_name(*type_id, fitting_types, resolver);
                lines.push(format!("{name}: {}", widgets::format_count(*qty)));
            }
            lines.push(REACTION_CALCULATOR_DISCLOSURE.to_string());
            lines
        }
        None => vec![
            REACTION_CALCULATOR_NO_RESULT_GUIDANCE.to_string(),
            REACTION_CALCULATOR_DISCLOSURE.to_string(),
        ],
    }
}

fn show_reaction_calculator(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    industry_data: Option<&IndustryRef>,
    fitting_types: Option<&FittingTypes>,
) {
    let (industry_data, fitting_types) = match (industry_data, fitting_types) {
        (None, _) => {
            ui.label(REACTION_CALCULATOR_NO_INDUSTRY_DATA);
            return;
        }
        (_, None) => {
            ui.label(REACTION_CALCULATOR_NO_ITEM_DATA);
            return;
        }
        (Some(a), Some(b)) => (a, b),
    };
    let mut changed = false;
    ui.label(REACTION_CALCULATOR_INPUT_LABELS[0]);
    let response = ui.text_edit_singleline(&mut state.industry_reaction_search);
    state.text_input_focused |= response.has_focus();
    changed |= response.changed();
    let query = state.industry_reaction_search.clone();
    let rows = reaction_choice_rows(industry_data, fitting_types, &query);
    if rows.is_empty() {
        ui.label(REACTION_CALCULATOR_NO_MATCH);
    } else {
        let shown = rows.len().min(REACTION_CHOICE_RENDER_MAX);
        if rows.len() > REACTION_CHOICE_RENDER_MAX {
            ui.label(format!(
                "Showing {shown} of {} reactions.",
                widgets::format_count(rows.len() as i64)
            ));
        }
        egui::ScrollArea::vertical()
            .id_salt("industry_reaction_picker")
            .max_height(180.0)
            .show(ui, |ui| {
                for row in rows.iter().take(REACTION_CHOICE_RENDER_MAX) {
                    let selected = state.industry_reaction_selected_type_id == Some(row.type_id);
                    if ui.selectable_label(selected, &row.name).clicked() {
                        tracing::debug!("[INDUSTRY] reaction calculator reaction chosen");
                        state.industry_reaction_selected_type_id = Some(row.type_id);
                    }
                }
            });
    }
    egui::Grid::new("reaction_calc_inputs")
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.label(REACTION_CALCULATOR_INPUT_LABELS[1]);
            let response = ui.text_edit_singleline(&mut state.industry_reaction_runs);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
            ui.label(REACTION_CALCULATOR_INPUT_LABELS[2]);
            let response =
                ui.text_edit_singleline(&mut state.industry_reaction_facility_bonus_percent);
            state.text_input_focused |= response.has_focus();
            changed |= response.changed();
            ui.end_row();
        });
    if changed {
        tracing::debug!("[INDUSTRY] reaction calculator input changed");
    }
    for line in reaction_calculator_lines(state, Some(industry_data), Some(fitting_types), resolver)
    {
        ui.label(line);
    }
}

/// Canvas price hints include only complete station books. Exclude orders
/// with larger minimum lots from these unqualified price hints. The basket
/// itself walks exact quantities and minimum lots.
fn sankey_order_books(state: &AppState) -> OrderBooks {
    let Some(snapshot) = state.basket.snapshot.as_ref() else {
        return OrderBooks::default();
    };
    let now = state.now_utc().timestamp();
    let destination = state.basket.hub.destination;
    let orders = snapshot
        .books
        .keys()
        .filter_map(|&kind| snapshot.book(destination, kind, now).ok())
        .flat_map(|book| book.orders.iter())
        .filter(|o| o.location_id == destination.station && o.min_volume <= 1)
        .cloned()
        .collect::<Vec<_>>();
    OrderBooks::from_orders(&orders)
}

/// Cross-character available-stock totals, or `None` when no
/// Pantry snapshot is loaded (rings then render unknown).
fn sankey_pantry_totals(state: &AppState) -> Option<BTreeMap<i64, i64>> {
    if !state.assets_exact() {
        return None;
    }
    state
        .pantry
        .as_ready()
        .map(|snapshot| aggregate_available_by_type(&snapshot.items))
}

/// Best owned-blueprint efficiency per blueprint type (highest
/// ME, then TE, then item id for determinism). Blueprints the
/// character does not own stay unresearched (zero profile).
fn sankey_efficiency_profiles(state: &AppState) -> BTreeMap<i64, EfficiencyProfile> {
    let mut best: BTreeMap<i64, &CharacterBlueprint> = BTreeMap::new();
    if let LoadState::Ready(bundle) = &state.industry {
        if let Ok(data) = &bundle.blueprints {
            for blueprint in &data.blueprints {
                let replace = match best.get(&blueprint.type_id) {
                    None => true,
                    Some(current) => {
                        (
                            blueprint.material_efficiency,
                            blueprint.time_efficiency,
                            blueprint.item_id,
                        ) > (
                            current.material_efficiency,
                            current.time_efficiency,
                            current.item_id,
                        )
                    }
                };
                if replace {
                    best.insert(blueprint.type_id, blueprint);
                }
            }
        }
    }
    best.into_iter()
        .map(|(type_id, blueprint)| {
            (
                type_id,
                EfficiencyProfile::from_blueprint(blueprint, 0.0, 0.0),
            )
        })
        .collect()
}

/// One valued flow: the production-chain plan, its
/// efficiency-adjusted purchase list, market valuation, Pantry
/// coverage, and slot hours from the bundled per-run job times
/// (`None` only when a job's blueprint carries no bundled time
/// — never estimated as zero).
#[derive(Clone)]
struct SankeyValued {
    plan: BuildPlan,
    purchase_type_ids: HashSet<i64>,
    requirements: Requirements,
    coverage: Option<sankey_dag::PlanCoverage>,
    slot_hours: Option<f64>,
}

/// Parse the operator-entered System Cost Index percent draft
/// (#643 repair P2-1): `Some(fraction)` for a finite percent in
/// `0..=100`, `None` for empty or invalid text (not configured).
fn sankey_sci_fraction(state: &AppState) -> Option<f64> {
    percent_fraction(&state.industry_sci_percent)
}

/// A typed percent from 0 to 100 as a fraction, `None` for anything else.
fn percent_fraction(draft: &str) -> Option<f64> {
    let percent: f64 = draft.trim().parse().ok()?;
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

fn sankey_valued_plan(
    industry_data: &IndustryRef,
    tree: &ChainNode,
    buy_type_ids: &HashSet<i64>,
    pantry_totals: Option<&BTreeMap<i64, i64>>,
    profiles: &BTreeMap<i64, EfficiencyProfile>,
    name_for: &dyn Fn(i64) -> String,
) -> Option<SankeyValued> {
    let plan = build_plan(industry_data, tree, buy_type_ids)?;
    let requirements = adjusted_requirements(industry_data, tree, buy_type_ids, &|blueprint| {
        profiles.get(&blueprint).copied().unwrap_or_default()
    })?;
    let purchases: Vec<_> = requirements
        .purchases
        .iter()
        .map(|(&kind, &qty)| (kind, qty))
        .collect();
    let purchase_type_ids: HashSet<i64> = purchases.iter().map(|&(type_id, _)| type_id).collect();
    let coverage =
        pantry_totals.map(|totals| sankey_dag::plan_coverage(&purchases, totals, name_for));
    // Real per-run job times from the bundled extract, keyed by
    // (blueprint, production activity); TE from owned blueprints.
    let slot_hours = plan_slot_hours(
        &plan,
        &|blueprint, activity| {
            industry_data
                .activity_time_secs(blueprint, activity)
                .map(|secs| secs as f64)
        },
        &|blueprint| profiles.get(&blueprint).copied().unwrap_or_default(),
    );
    Some(SankeyValued {
        plan,
        purchase_type_ids,
        requirements,
        coverage,
        slot_hours,
    })
}

/// Per-frame host cache for the Sankey flow (#643 repair P2-3):
/// every expensive input (chain tree + graph, order books,
/// Pantry totals, efficiency profiles, the valued plan) is
/// memoized on its real input revision, so an unchanged frame
/// rebuilds nothing and logs nothing. Kept in egui temp data
/// with the same move-out/move-back discipline as the canvas
/// state. Keys: `(selected type, quantity text)` for the chain;
/// station snapshot plus valid pages for depth, and stock, recipes,
/// efficiency profiles and fee assumptions for the batch comparison.
#[derive(Clone, Default)]
struct IndustryFlowCache {
    chain: sankey_dag::Memo<ChainKey, Option<(ChainNode, DagGraph)>>,
    books: sankey_dag::Memo<BooksKey, OrderBooks>,
    report: sankey_dag::Memo<(Requirements, BooksKey, Assumptions), Report>,
    pantry: sankey_dag::Memo<Option<u64>, Option<BTreeMap<i64, i64>>>,
    profiles: sankey_dag::Memo<u64, BTreeMap<i64, EfficiencyProfile>>,
    valued: sankey_dag::Memo<IndustryValuedKey, Option<SankeyValued>>,
}

// The same product and quantity can have different recipes even when
// release build numbers match.
type ChainKey = (i64, String, String);

#[derive(Clone, PartialEq)]
struct IndustryValuedKey {
    chain: ChainKey,
    buy_fingerprint: u64,
    pantry: Option<u64>,
    profiles: u64,
}

fn take_flow_cache(ctx: &egui::Context, id: egui::Id) -> IndustryFlowCache {
    ctx.data_mut(|data| std::mem::take(data.get_temp_mut_or_default::<IndustryFlowCache>(id)))
}

fn put_flow_cache(ctx: &egui::Context, id: egui::Id, cache: IndustryFlowCache) {
    ctx.data_mut(|data| data.insert_temp(id, cache));
}

/// Retain the immutable snapshot to prevent pointer reuse between revisions.
/// Only expired lines change the key between refreshes.
#[derive(Clone)]
struct BooksKey(Option<std::sync::Arc<Snapshot>>, Vec<i64>);
impl PartialEq for BooksKey {
    fn eq(&self, other: &Self) -> bool {
        self.1 == other.1
            && match (&self.0, &other.0) {
                (None, None) => true,
                (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

fn sankey_books_key(state: &AppState) -> BooksKey {
    let now = state.now_utc().timestamp();
    let snapshot = state.basket.snapshot.clone();
    let valid = snapshot
        .iter()
        .flat_map(|s| {
            s.books
                .keys()
                .copied()
                .filter(|&kind| s.book(state.basket.hub.destination, kind, now).is_ok())
        })
        .collect();
    BooksKey(snapshot, valid)
}

/// Owned-blueprint content fold for the profiles memo.
fn sankey_profiles_key(state: &AppState) -> u64 {
    fn mix(state: u64, value: u64) -> u64 {
        (state.rotate_left(5) ^ value).wrapping_mul(0x517C_C1B7_2722_0A95)
    }
    let mut key = mix(0x4250_524F_4600_0001, 0);
    if let LoadState::Ready(bundle) = &state.industry {
        if let Ok(data) = &bundle.blueprints {
            key = mix(key, data.blueprints.len() as u64);
            for blueprint in &data.blueprints {
                key = mix(key, blueprint.item_id as u64);
                key = mix(key, blueprint.type_id as u64);
                key = mix(key, blueprint.material_efficiency as u64);
                key = mix(key, blueprint.time_efficiency as u64);
            }
        }
    }
    key
}

fn buy_set_fingerprint(buy_type_ids: &HashSet<i64>) -> u64 {
    let mut ids: Vec<i64> = buy_type_ids.iter().copied().collect();
    ids.sort_unstable();
    let mut key = (ids.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for id in ids {
        key = (key.rotate_left(5) ^ id as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    key
}

/// The Sankey-DAG flow for the Production Chain selection:
/// canvas, valuation summary, and Multibuy export. Quantities
/// come from `production_chain` (never re-derived here), prices
/// from the independent basket snapshot and coverage from Pantry.
fn show_sankey_flow(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    industry_data: &IndustryRef,
    fitting_types: &FittingTypes,
) {
    let Some(selected) = state.industry_chain_selected_type_id else {
        state.basket.cancel();
        ui.label(SANKEY_CHOOSE_GUIDANCE);
        return;
    };
    if parse_quantity(&state.industry_chain_quantity).is_none() {
        state.basket.cancel();
        ui.label(PRODUCTION_CHAIN_INPUT_GUIDANCE);
        return;
    }
    let name_for = |type_id: i64| reaction_item_name(type_id, fitting_types, resolver);
    let sci_fraction = sankey_sci_fraction(state);
    let canvas_id = egui::Id::unique("industry_sankey_canvas");
    let cache_id = egui::Id::unique("industry_sankey_flow_cache");
    let mut canvas = sankey_dag::take_canvas_state(ui.ctx(), canvas_id);
    let mut cache = take_flow_cache(ui.ctx(), cache_id);
    if canvas.scope_to_root(Some(selected)) {
        tracing::debug!("[INDUSTRY] production product changed, Build/Buy choices cleared");
    }

    // Memoized inputs (P2-3): each rebuilds only on its own
    // input revision and logs only then (the builders' own
    // debug lines now fire per rebuild, never per frame).
    let chain_key = (
        selected,
        state.industry_chain_quantity.clone(),
        state.sde_release.clone(),
    );
    let quantity_text = state.industry_chain_quantity.clone();
    let (_chain, chain_rebuilt) = cache.chain.ensure(chain_key.clone(), || {
        let tree = production_chain_result(industry_data, selected, &quantity_text)?;
        let graph = graph_from_chain(&tree)?;
        Some((tree, graph))
    });
    if chain_rebuilt {
        tracing::debug!("[INDUSTRY] sankey chain rebuilt for selection change");
    }
    if let Some((tree, graph)) = cache.chain.get().and_then(|entry| entry.as_ref()) {
        basket::controls(ui, state, tree, graph);
    } else {
        state.basket.cancel();
    }
    let books_key = sankey_books_key(state);
    let (_books, books_rebuilt) = cache
        .books
        .ensure(books_key.clone(), || sankey_order_books(state));
    if books_rebuilt {
        tracing::debug!("[INDUSTRY] rebuilt station depth from basket");
    }
    let pantry_key = state
        .pantry
        .as_ready()
        .filter(|_| state.assets_exact())
        .map(|snapshot| snapshot.fingerprint);
    let (_pantry, pantry_rebuilt) = cache
        .pantry
        .ensure(pantry_key, || sankey_pantry_totals(state));
    if pantry_rebuilt {
        tracing::debug!("[INDUSTRY] sankey pantry totals rebuilt for snapshot change");
    }
    let profiles_key = sankey_profiles_key(state);
    let (_profiles, profiles_rebuilt) = cache
        .profiles
        .ensure(profiles_key, || sankey_efficiency_profiles(state));
    if profiles_rebuilt {
        tracing::debug!("[INDUSTRY] sankey efficiency profiles rebuilt");
    }

    let valued_key = |buy_type_ids: &HashSet<i64>| IndustryValuedKey {
        chain: chain_key.clone(),
        buy_fingerprint: buy_set_fingerprint(buy_type_ids),
        pantry: pantry_key,
        profiles: profiles_key,
    };
    let refresh_valued = |cache: &mut IndustryFlowCache, buy_type_ids: &HashSet<i64>| {
        let key = valued_key(buy_type_ids);
        if cache.valued.is_current(&key) {
            return;
        }
        let valued = (|| {
            let (tree, _graph) = cache.chain.get().and_then(|chain| chain.as_ref())?;
            sankey_valued_plan(
                industry_data,
                tree,
                buy_type_ids,
                cache.pantry.get().and_then(|totals| totals.as_ref()),
                cache.profiles.get()?,
                &name_for,
            )
        })();
        cache.valued.store(key, valued);
        tracing::debug!("[INDUSTRY] sankey valued plan rebuilt");
    };
    refresh_valued(&mut cache, &canvas.buy_type_ids);

    let toggles = if state.basket.open {
        Vec::new()
    } else {
        let Some((tree, graph)) = cache.chain.get().and_then(|chain| chain.as_ref()) else {
            put_flow_cache(ui.ctx(), cache_id, cache);
            sankey_dag::put_canvas_state(ui.ctx(), canvas_id, canvas);
            ui.label(PRODUCTION_CHAIN_NO_RESULT_GUIDANCE);
            return;
        };
        let purchase_ids = cache
            .valued
            .get()
            .and_then(|valued| valued.as_ref())
            .map(|valued| &valued.purchase_type_ids);
        let display = sankey_dag::build_node_display(
            graph,
            cache.pantry.get().and_then(|totals| totals.as_ref()),
            cache.books.get().expect("books ensured above"),
            &canvas.buy_type_ids,
            purchase_ids,
            Some(tree.type_id),
            &name_for,
        );
        let pane_height = ui.clip_rect().height();
        let height = (pane_height * 0.66 + 80.0).min(pane_height * 0.77);
        sankey_dag::show_with_height(
            ui,
            &mut canvas,
            graph,
            &display,
            &name_for,
            Some(tree.type_id),
            &state.pantry_advisor.highlighted_type_ids,
            "industry_sankey",
            Some(height),
        )
    };
    if !toggles.is_empty() {
        refresh_valued(&mut cache, &canvas.buy_type_ids);
    }
    let valued = cache.valued.get().and_then(|valued| valued.as_ref());
    let Some(valued) = valued else {
        put_flow_cache(ui.ctx(), cache_id, cache);
        sankey_dag::put_canvas_state(ui.ctx(), canvas_id, canvas);
        ui.label(PRODUCTION_CHAIN_NO_RESULT_GUIDANCE);
        return;
    };
    if !state.demo && state.active_character_id.is_some() {
        ui.horizontal_wrapped(|ui|{
            if ui.button("Save plan for review").on_hover_text("Save this product, quantity and Build/Buy choices for patch checks. Replaces the saved plan for this product.").clicked(){
                if let Some(quantity)=parse_quantity(&state.industry_chain_quantity){
                    state.impact_save=Some(crate::sde::impact::Production{
                        name:name_for(selected),product_type_id:selected,quantity,
                        buy_type_ids:canvas.buy_type_ids.iter().copied().collect(),
                    });
                    state.impact_notice=Some("Saving plan…");
                    tracing::debug!("[SDE] queued production plan for patch review");
                }
            }
            if let Some(notice)=state.impact_notice {ui.label(notice);}
        });
    }
    let now = state.now_utc().timestamp();
    let assumptions = Assumptions {
        sale: (state.basket.override_skills || state.skills.is_ready())
            .then(|| state.basket_fees()),
        system_index: sci_fraction,
        structure_cost_bonus: percent_fraction(&state.basket.structure_bonus_percent),
        facility: percent_fraction(&state.basket.facility_percent),
        available: state.basket_stock(&valued.requirements, now),
    };
    let (report, repriced) = cache.report.ensure(
        (valued.requirements.clone(), books_key, assumptions.clone()),
        || {
            price(
                &valued.requirements,
                state.basket.hub.destination,
                state.basket.snapshot.as_deref(),
                &assumptions,
                now,
            )
        },
    );
    if repriced {
        tracing::debug!(
            job_fees_known = report.job_fees.is_some(),
            scc_surcharge = SCC_JOB_SURCHARGE_RATE,
            facility_tax = assumptions.facility,
            structure_cost_bonus = assumptions.structure_cost_bonus,
            "[INDUSTRY] basket report priced"
        );
    }
    // Keep cost readouts on the same instrument surface as their flow graph.
    egui::Frame::new()
        .fill(TOKENS.bg_abyss)
        .corner_radius(TOKENS.radius_control)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let net = match report.profit {
                    Some(net) => widgets::format_isk_signed(net),
                    None if sci_fraction.is_none() => "Cost index needed".into(),
                    None => "Quote needed".into(),
                };
                let (buy_label, buy_cost) = if report.build.is_some() {("Purchases", report.subtotal)} else {("Priced subtotal",report.subtotal)};
                let stock = valued.coverage.as_ref().map_or_else(
                    || "Stock unavailable".into(),
                    |coverage| format!("{}%", sankey_dag::coverage_percent_display(coverage.ratio)),
                );
                let slots = valued.slot_hours.map_or_else(
                    || "Job time needed".into(),
                    |hours| format!("{} h", sankey_dag::format_slot_hours(hours)),
                );
                for (label, value) in [
                    ("Net profit", net),
                    (buy_label, widgets::format_isk(buy_cost)),
                    ("Pantry", stock),
                    ("Slots", slots),
                ] {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(label)
                                .color(TOKENS.text_muted)
                                .font(TOKENS.typography.small_font()),
                        );
                        ui.label(widgets::numeric_text(value));
                        ui.add_space(TOKENS.spacing_item_x);
                    });
                }
                ui.menu_button("Cost details", |ui| {
                    ui.label(format!("Job runs · {}",valued.plan.total_runs));
                    ui.label("Pantry rings include all loaded pilots. Basket cash uses only the chosen station.");
                    if let Some(coverage) = &valued.coverage {
                        if coverage.unresolved_missing_count > 0
                            || !coverage.multibuy_block.is_empty()
                        {
                            widgets::section_title(ui, sankey_dag::SANKEY_MULTIBUY_HEADING);
                            show_multibuy(ui, coverage);
                        }
                    }
                });
            });
        });
    if state.basket.open {
        basket::details(ui, state, report, &name_for);
    } else if report.relist_risk {
        ui.colored_label(TOKENS.danger, "One relist erases the margin");
    }
    put_flow_cache(ui.ctx(), cache_id, cache);
    sankey_dag::put_canvas_state(ui.ctx(), canvas_id, canvas);
}

fn show_multibuy(ui: &mut egui::Ui, coverage: &sankey_dag::PlanCoverage) {
    if coverage.unresolved_missing_count > 0 {
        ui.label(
            egui::RichText::new(format!(
                "{} missing item(s) could not be named and are not in the Multibuy block.",
                widgets::format_count(coverage.unresolved_missing_count as i64)
            ))
            .color(TOKENS.warning)
            .font(TOKENS.typography.small_font()),
        );
    }
    if !coverage.multibuy_block.is_empty() {
        ui.label(
            egui::RichText::new(&coverage.multibuy_block)
                .color(TOKENS.text_primary)
                .font(TOKENS.typography.mono_font()),
        );
        if ui.button("Copy Multibuy block").clicked() {
            tracing::info!("[INDUSTRY] copied Sankey Multibuy block");
            ui.ctx().copy_text(coverage.multibuy_block.clone());
        }
    }
}

fn show_production_chain_calculator(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    industry_data: Option<&IndustryRef>,
    fitting_types: Option<&FittingTypes>,
) {
    let (industry_data, fitting_types) = match (industry_data, fitting_types) {
        (None, _) => {
            ui.label(PRODUCTION_CHAIN_NO_INDUSTRY_DATA);
            return;
        }
        (_, None) => {
            ui.label(PRODUCTION_CHAIN_NO_ITEM_DATA);
            return;
        }
        (Some(a), Some(b)) => (a, b),
    };
    if state.demo && state.industry_chain_selected_type_id.is_none() {
        state.industry_chain_selected_type_id = Some(DEMO_PRODUCTION_PRODUCT);
        tracing::debug!("[INDUSTRY] selected the bundled demo production product");
    }
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 0.0),
        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
        |ui| {
            widgets::section_title(ui, sankey_dag::SANKEY_HEADING);
            ui.toggle_value(&mut state.basket.open, "Price basket");
            ui.add_space(TOKENS.spacing_item_x);
            for (label, color) in [
                ("Stocked", TOKENS.positive),
                ("Deficit", TOKENS.danger),
                ("Output", TOKENS.brass_sight),
            ] {
                ui.label(
                    egui::RichText::new(label)
                        .font(TOKENS.typography.small_font())
                        .color(color),
                );
            }
        },
    );
    let edited_at = state.now_utc().timestamp();
    ui.horizontal_wrapped(|ui| {
        ui.horizontal(|ui| show_product_picker(ui, state, industry_data, fitting_types));
        for (label, draft, width) in [
            (
                PRODUCTION_CHAIN_INPUT_LABELS[1],
                &mut state.industry_chain_quantity,
                60.0,
            ),
            (
                SANKEY_SCI_INPUT_LABEL,
                &mut state.industry_sci_percent,
                54.0,
            ),
        ] {
            ui.horizontal(|ui| {
                let label = ui.label(label);
                let response = ui
                    .add(
                        egui::TextEdit::singleline(draft)
                            .desired_width(width)
                            .font(TOKENS.typography.mono_font()),
                    )
                    .labelled_by(label.id);
                state.text_input_focused |= response.has_focus();
                if response.changed() {
                    state.basket.assumptions_at = Some(edited_at);
                    tracing::debug!("[INDUSTRY] production chain calculator input changed");
                }
            });
        }
        let methodology = ui.button("Methodology");
        egui::Popup::menu(&methodology)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.vertical(|ui| {
                    ui.set_max_width(460.0);
                    ui.label(SANKEY_DISCLOSURE);
                    egui::CollapsingHeader::new(PRODUCTION_CHAIN_HEADING).show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(320.0)
                            .show(ui, |ui| {
                                for line in production_chain_calculator_lines(
                                    state,
                                    Some(industry_data),
                                    Some(fitting_types),
                                    resolver,
                                ) {
                                    ui.label(line);
                                }
                            });
                    });
                });
            });
    });
    show_sankey_flow(ui, state, resolver, industry_data, fitting_types);
}

fn show_product_picker(
    ui: &mut egui::Ui,
    state: &mut AppState,
    industry_data: &IndustryRef,
    fitting_types: &FittingTypes,
) {
    let label = ui.label(PRODUCTION_CHAIN_INPUT_LABELS[0]);
    let selected = state.industry_chain_selected_type_id;
    let selected_name = selected
        .and_then(|id| fitting_types.lookup_by_id(id))
        .map(|row| row.name.trim())
        .filter(|name| !name.is_empty() && name.parse::<i64>().is_err())
        .unwrap_or("Choose product");
    let combo = egui::ComboBox::from_id_salt("industry_chain_picker")
        .selected_text(selected_name)
        .wrap_mode(egui::TextWrapMode::Truncate)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(192.0_f32.min(ui.available_width()))
        .height(264.0)
        .show_ui(ui, |ui| {
            let label = ui.label("Search products");
            let search = ui
                .text_edit_singleline(&mut state.industry_chain_search)
                .labelled_by(label.id);
            state.text_input_focused |= search.has_focus();
            let rows =
                chain_choice_rows(industry_data, fitting_types, &state.industry_chain_search);
            if rows.is_empty() {
                ui.label(PRODUCTION_CHAIN_NO_MATCH);
            }
            if rows.len() > PRODUCTION_CHAIN_CHOICE_RENDER_MAX {
                ui.label(format!(
                    "Showing {} of {} products. Refine the search.",
                    PRODUCTION_CHAIN_CHOICE_RENDER_MAX,
                    widgets::format_count(rows.len() as i64),
                ));
            }
            for row in rows.iter().take(PRODUCTION_CHAIN_CHOICE_RENDER_MAX) {
                if ui
                    .selectable_label(selected == Some(row.type_id), &row.name)
                    .clicked()
                {
                    state.industry_chain_selected_type_id = Some(row.type_id);
                    ui.close();
                    tracing::debug!("[INDUSTRY] production chain calculator product chosen");
                }
            }
        });
    combo.response.labelled_by(label.id);
}

pub fn show(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    industry_data: Option<&IndustryRef>,
    fitting_types: Option<&FittingTypes>,
) {
    widgets::mode_notice(ui, state.demo, state.offline);
    super::coverage::show(ui, state, false);
    show_production_chain_calculator(ui, state, resolver, industry_data, fitting_types);
    if state.slot_scheduler.open {
        if let Some(fitting_types) = fitting_types {
            widgets::card(ui, |ui| {
                schedule::show(ui, state, &|type_id| {
                    reaction_item_name(type_id, fitting_types, resolver)
                });
            });
        }
    }

    let calculators = |ui: &mut egui::Ui, state: &mut AppState| {
        let button = ui.button("Calculators");
        egui::Popup::menu(&button)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_width(460.0);
                if ui
                    .toggle_value(&mut state.slot_scheduler.open, schedule::OPEN_LABEL)
                    .changed()
                {
                    state.slot_scheduler.reveal = state.slot_scheduler.open;
                    state.slot_scheduler.touch();
                    tracing::debug!(
                        "[UI] order schedule open={} from calculators",
                        state.slot_scheduler.open
                    );
                }
                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        egui::CollapsingHeader::new(INVENTION_CALCULATOR_HEADING)
                            .show(ui, |ui| show_invention_calculator(ui, state));
                        egui::CollapsingHeader::new(REACTION_CALCULATOR_HEADING).show(ui, |ui| {
                            show_reaction_calculator(
                                ui,
                                state,
                                resolver,
                                industry_data,
                                fitting_types,
                            );
                        });
                    });
            });
    };

    // --- Active character Jobs & Blueprints below the flow ---
    if state.active_character().is_none() {
        widgets::card(ui, widgets::no_character_panel);
    } else {
        let snapshot: LoadState<IndustryData> = state.industry.clone();
        match snapshot {
            LoadState::Loading => widgets::card(ui, |ui| {
                widgets::loading_panel(ui, "Loading industry data...");
            }),
            LoadState::Empty => widgets::card(ui, |ui| {
                widgets::empty_panel(ui, "No industry data yet.");
            }),
            LoadState::Error(e) => widgets::card(ui, |ui| {
                if widgets::error_panel_with_retry(ui, &e) {
                    tracing::warn!("[INDUSTRY] retry requested after load error");
                    state.retry_requested = true;
                }
            }),
            LoadState::Ready(bundle) => {
                let panel_shown = !state.demo
                    && state.active_character_id.is_some()
                    && bundle.needs_industry_stepup();
                if panel_shown {
                    widgets::card(ui, |ui| {
                        tracing::debug!(
                            "[INDUSTRY] showing industry re-authorize guidance (missing scopes)"
                        );
                        industry_reauthorize_panel(ui, state);
                    });
                }
                widgets::card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        show_jobs_section(ui, &bundle.jobs, resolver, panel_shown, state.now_utc());
                        show_blueprints_section(
                            ui,
                            state,
                            &bundle.blueprints,
                            resolver,
                            panel_shown,
                        );
                        calculators(ui, state);
                    });
                });
                return;
            }
        }
    }

    calculators(ui, state);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver() -> NameResolver {
        let mut r = NameResolver::new();
        r.insert(681, "Bantam Blueprint".to_string());
        r.insert(682, "Destroyer Blueprint".to_string());
        r.insert(587, "Rifter".to_string());
        r.insert(16679, "Ferrogel".to_string());
        r.insert(60003760, "Jita Station".to_string());
        r.insert(60011866, "Amarr Station".to_string());
        r
    }

    fn job(
        job_id: i64,
        status: &str,
        end: &str,
        activity_id: i64,
        product: Option<i64>,
    ) -> IndustryJob {
        IndustryJob {
            job_id,
            facility_id: 60003760,
            activity_id,
            blueprint_type_id: 681,
            product_type_id: product,
            runs: 1,
            status: status.to_string(),
            start_date: "2026-11-10T10:00:00Z".to_string(),
            end_date: end.to_string(),
            ..Default::default()
        }
    }

    fn bp(item_id: i64, type_id: i64, quantity: i64, runs: i64) -> CharacterBlueprint {
        CharacterBlueprint {
            item_id,
            type_id,
            location_id: 60003760,
            quantity,
            runs,
            ..Default::default()
        }
    }

    #[test]
    fn activity_and_status_words_are_fixed_with_word_fallbacks() {
        assert_eq!(activity_label(1), "Manufacturing");
        assert_eq!(activity_label(3), "Time efficiency research");
        assert_eq!(activity_label(4), "Material efficiency research");
        assert_eq!(activity_label(5), "Copying");
        assert_eq!(activity_label(8), "Invention");
        assert_eq!(activity_label(11), "Reaction");
        // Includes values never enumerated in the design map.
        for other in [0, 2, 6, 7, 9, 10, -1, -5, 42, 99, i64::MAX] {
            assert_eq!(activity_label(other), "Unknown activity", "{other}");
            assert!(activity_label(other).parse::<i64>().is_err());
        }
        assert_eq!(status_label("active"), "Active");
        assert_eq!(status_label("paused"), "Paused");
        assert_eq!(status_label("ready"), "Ready");
        assert_eq!(status_label("delivered"), "Delivered");
        assert_eq!(status_label("cancelled"), "Cancelled");
        assert_eq!(status_label("reverted"), "Reverted");
        for other in ["", "Active", "ACTIVE", "weird-future-status", "123"] {
            assert_eq!(status_label(other), "Unknown status", "{other}");
        }
        assert!(is_in_progress_status("active"));
        assert!(is_in_progress_status("paused"));
        assert!(is_in_progress_status("ready"));
        for other in ["delivered", "cancelled", "reverted", "", "Active"] {
            assert!(!is_in_progress_status(other), "{other}");
        }
    }

    #[test]
    fn sentinel_words_classification_and_efficiency() {
        assert_eq!(blueprint_quantity_label(-1), "Original");
        assert_eq!(blueprint_quantity_label(-2), "Copy");
        assert_eq!(blueprint_quantity_label(-3), "Unknown quantity");
        assert_eq!(blueprint_quantity_label(i64::MIN), "Unknown quantity");
        assert_eq!(blueprint_quantity_label(0), "0");
        assert_eq!(blueprint_quantity_label(7), "7");
        assert_eq!(blueprint_runs_label(-1), "Infinite runs (original)");
        assert_eq!(blueprint_runs_label(-2), "Unknown runs");
        assert_eq!(blueprint_runs_label(0), "0 runs");
        assert_eq!(blueprint_runs_label(10), "10 runs");
        // Classification reads runs only, never quantity.
        assert!(blueprint_is_original(&bp(1, 681, -2, -1)));
        assert!(!blueprint_is_original(&bp(2, 681, -2, 5)));
        assert!(!blueprint_is_original(&bp(3, 681, -1, -2)));
        assert!(!blueprint_is_original(&bp(4, 681, -1, 0)));
        assert_eq!(blueprint_kind_label(&bp(1, 681, 3, -1)), "Original (BPO)");
        assert_eq!(blueprint_kind_label(&bp(2, 681, -1, 5)), "Copy (BPC)");
        assert_eq!(efficiency_label("ME", -4), "ME 0");
        assert_eq!(efficiency_label("TE", 14), "TE 14");
        assert_eq!(efficiency_label("ME", 0), "ME 0");
    }

    #[test]
    fn job_rows_display_type_ordering_clamp_and_counts() {
        // Delivered job ends earliest but ranks last; in-progress
        // soonest first; empty end last within its rank.
        let mut neg = job(6, "active", "2026-11-18T10:00:00Z", 1, Some(587));
        neg.runs = -3;
        let jobs = vec![
            job(1, "delivered", "2026-11-11T10:00:00Z", 1, Some(587)),
            job(2, "active", "2026-11-20T10:00:00Z", 1, Some(587)),
            job(3, "ready", "", 5, None),
            job(4, "paused", "2026-11-19T10:00:00Z", 11, Some(16679)),
            job(5, "cancelled", "2026-11-12T10:00:00Z", 1, None),
            neg,
            // Non-positive product falls back to the blueprint type.
            job(7, "active", "2026-11-18T10:00:00Z", 3, Some(0)),
            job(8, "active", "2026-11-18T10:00:00Z", 3, Some(-9)),
        ];
        let rows = industry_job_rows(&jobs, &resolver());
        let ids: Vec<i64> = rows.iter().map(|r| r.job_id).collect();
        assert_eq!(ids, vec![6, 7, 8, 4, 2, 3, 1, 5]);
        // Reaction job (4) interleaves by the same keys, not grouped.
        assert_eq!(rows[3].activity_label, "Reaction");
        assert_eq!(rows[3].type_name, "Ferrogel");
        // Product preference and fallbacks.
        assert_eq!(rows[0].display_type_id, 587);
        assert_eq!(rows[0].type_name, "Rifter");
        assert_eq!(rows[0].runs, 0, "negative runs clamp to 0");
        assert_eq!(rows[1].display_type_id, 681, "product 0 falls back");
        assert_eq!(rows[2].display_type_id, 681, "negative product falls back");
        let copy_job = rows.iter().find(|r| r.job_id == 3).expect("ready job");
        assert_eq!(copy_job.display_type_id, 681, "None falls back");
        assert_eq!(copy_job.activity_label, "Copying");
        assert_eq!(copy_job.facility_name, "Jita Station");
        let counts = job_counts(&rows);
        assert_eq!(
            counts,
            JobCounts {
                total: 8,
                in_progress: 6
            }
        );
        assert!(industry_job_rows(&[], &resolver()).is_empty());
        assert_eq!(job_counts(&[]), JobCounts::default());
    }

    #[test]
    fn job_rows_clamp_negative_successful_runs() {
        // Successful runs decode from remote JSON unvalidated: a negative
        // value must render as zero, never a raw negative count.
        let mut neg = job(9, "delivered", "2026-11-11T10:00:00Z", 1, None);
        neg.successful_runs = Some(-7);
        let mut ok = job(10, "delivered", "2026-11-10T10:00:00Z", 1, None);
        ok.successful_runs = Some(3);
        let none = job(11, "active", "2026-11-12T10:00:00Z", 1, None);
        let rows = industry_job_rows(&[neg, ok, none], &resolver());
        let by_id = |id: i64| {
            rows.iter()
                .find(|r| r.job_id == id)
                .expect("row")
                .successful_runs
        };
        assert_eq!(by_id(9), Some(0));
        assert_eq!(by_id(10), Some(3));
        assert_eq!(by_id(11), None);
    }

    #[test]
    fn job_rows_tie_break_start_then_job_id() {
        let mut later = job(9, "active", "2026-11-20T10:00:00Z", 1, None);
        later.start_date = "2026-11-12T10:00:00Z".to_string();
        let earlier = job(10, "active", "2026-11-20T10:00:00Z", 1, None);
        // earlier.start is 2026-11-10 from the helper.
        let rows = industry_job_rows(&[later, earlier], &resolver());
        assert_eq!(rows[0].job_id, 10);
        assert_eq!(rows[1].job_id, 9);
    }

    #[test]
    fn blueprint_rows_sort_search_kind_and_counts() {
        // Type-ID order (681, 682) differs from name order:
        // "Bantam Blueprint" < "Destroyer Blueprint" by name anyway,
        // so also prove case-insensitive name sort via location tie.
        let blueprints = vec![
            bp(710000002, 682, -2, 5),
            bp(710000001, 681, -1, -1),
            bp(710000003, 681, 3, -1),
        ];
        let rows = blueprint_rows(&blueprints, &resolver());
        assert_eq!(rows[0].type_name, "Bantam Blueprint");
        assert_eq!(rows[0].item_id, 710000001);
        assert_eq!(rows[1].item_id, 710000003);
        assert_eq!(rows[2].type_name, "Destroyer Blueprint");
        assert_eq!(rows[0].quantity_label, "Original");
        assert_eq!(rows[0].runs_label, "Infinite runs (original)");
        assert_eq!(rows[2].quantity_label, "Copy");
        assert_eq!(rows[2].runs_label, "5 runs");

        let counts = blueprint_counts(&rows);
        assert_eq!(
            counts,
            BlueprintCounts {
                total: 3,
                originals: 2,
                copies: 1
            }
        );
        assert_eq!(counts.originals + counts.copies, counts.total);

        // Search matches names and locations, case-insensitively.
        assert_eq!(
            filter_blueprint_rows(&rows, "bantam", BlueprintKindFilter::All).len(),
            2
        );
        assert_eq!(
            filter_blueprint_rows(&rows, "JITA", BlueprintKindFilter::All).len(),
            3
        );
        assert_eq!(
            filter_blueprint_rows(&rows, "", BlueprintKindFilter::All).len(),
            3
        );
        // Anti-Flutter regression: numeric type/item IDs match nothing.
        assert!(filter_blueprint_rows(&rows, "681", BlueprintKindFilter::All).is_empty());
        assert!(filter_blueprint_rows(&rows, "710000001", BlueprintKindFilter::All).is_empty());
        // Kind filter and composition with search.
        assert_eq!(
            filter_blueprint_rows(&rows, "", BlueprintKindFilter::Originals).len(),
            2
        );
        assert_eq!(
            filter_blueprint_rows(&rows, "", BlueprintKindFilter::Copies).len(),
            1
        );
        assert_eq!(
            filter_blueprint_rows(&rows, "bantam", BlueprintKindFilter::Copies).len(),
            0
        );
        assert_eq!(
            filter_blueprint_rows(&rows, "destroyer", BlueprintKindFilter::Copies).len(),
            1
        );
    }

    #[test]
    fn blueprint_sort_is_by_name_not_type_id() {
        // Give the larger type ID the alphabetically earlier name by
        // reusing resolver names: insert in a fresh resolver.
        let mut r = NameResolver::new();
        r.insert(100, "Zulu Blueprint".to_string());
        r.insert(200, "Alpha Blueprint".to_string());
        r.insert(60003760, "Jita Station".to_string());
        r.insert(60011866, "Amarr Station".to_string());
        let mut at_amarr = bp(2, 200, -1, -1);
        at_amarr.location_id = 60011866;
        let at_jita = bp(1, 200, -1, -1);
        let zulu = bp(3, 100, -2, 2);
        let rows = blueprint_rows(&[zulu, at_jita, at_amarr], &r);
        assert_eq!(rows[0].type_name, "Alpha Blueprint");
        // Same name: location name (Amarr < Jita) breaks the tie.
        assert_eq!(rows[0].location_name, "Amarr Station");
        assert_eq!(rows[1].location_name, "Jita Station");
        assert_eq!(rows[2].type_name, "Zulu Blueprint");
    }

    #[test]
    fn render_cap_keeps_counts_over_full_loaded_set() {
        let blueprints: Vec<CharacterBlueprint> = (0..(BLUEPRINT_RENDER_MAX as i64 + 25))
            .map(|i| {
                bp(
                    710100000 + i,
                    681,
                    if i % 2 == 0 { -1 } else { -2 },
                    if i % 2 == 0 { -1 } else { 3 },
                )
            })
            .collect();
        let rows = blueprint_rows(&blueprints, &resolver());
        assert_eq!(rows.len(), BLUEPRINT_RENDER_MAX + 25);
        let counts = blueprint_counts(&rows);
        assert_eq!(counts.total, BLUEPRINT_RENDER_MAX + 25);
        assert_eq!(counts.originals + counts.copies, counts.total);
        let filtered = filter_blueprint_rows(&rows, "", BlueprintKindFilter::All);
        let shown = filtered.len().min(BLUEPRINT_RENDER_MAX);
        assert_eq!(shown, BLUEPRINT_RENDER_MAX);
        assert_eq!(filtered.len(), BLUEPRINT_RENDER_MAX + 25);
    }

    #[test]
    fn empty_resolver_never_renders_raw_ids_or_sentinel_digits() {
        let jobs = vec![
            job(710000101, "active", "2026-11-20T10:00:00Z", 99, Some(587)),
            job(710000102, "future-status", "", 1, None),
        ];
        let rows = industry_job_rows(&jobs, &NameResolver::new());
        for row in &rows {
            assert_eq!(row.type_name, "Unknown Item");
            assert_eq!(row.facility_name, "Unknown Location");
            for text in [
                row.type_name.as_str(),
                row.facility_name.as_str(),
                row.activity_label,
                row.status_label,
            ] {
                assert!(text.parse::<i64>().is_err(), "raw id text: {text}");
                assert_ne!(text, "710000101");
                assert_ne!(text, "587");
            }
        }
        assert_eq!(rows[0].activity_label, "Unknown activity");
        let blueprints = vec![bp(710001001, 681, -1, -1), bp(710001002, 682, -2, 5)];
        let brows = blueprint_rows(&blueprints, &NameResolver::new());
        for row in &brows {
            assert_eq!(row.type_name, "Unknown Item");
            assert_eq!(row.location_name, "Unknown Location");
            for text in [
                row.type_name.as_str(),
                row.location_name.as_str(),
                row.kind_label,
                row.quantity_label.as_str(),
                row.runs_label.as_str(),
            ] {
                assert!(text.parse::<i64>().is_err(), "raw id text: {text}");
                assert_ne!(text, "-1");
                assert_ne!(text, "-2");
                assert!(!text.contains("710001"), "instance id leaked: {text}");
            }
        }
        assert_eq!(brows[0].quantity_label, "Original");
        assert_eq!(brows[1].quantity_label, "Copy");
    }

    fn invention_state(
        base: &str,
        encryption: &str,
        datacore1: &str,
        datacore2: &str,
        multiplier: &str,
    ) -> AppState {
        let mut state = AppState::new(false);
        state.industry_invention_base_probability = base.to_string();
        state.industry_invention_encryption_skill = encryption.to_string();
        state.industry_invention_datacore_skill1 = datacore1.to_string();
        state.industry_invention_datacore_skill2 = datacore2.to_string();
        state.industry_invention_decryptor_multiplier = multiplier.to_string();
        state
    }

    #[test]
    fn invention_calculator_wording_is_verbatim() {
        assert_eq!(INVENTION_CALCULATOR_HEADING, "Invention Calculator");
        assert_eq!(
            INVENTION_CALCULATOR_INPUT_LABELS,
            [
                "Base Probability (0 to 1, entered by you)",
                "Encryption Skill Level (1 to 5, entered by you)",
                "Datacore Skill 1 Level (1 to 5, entered by you)",
                "Datacore Skill 2 Level (1 to 5, entered by you)",
                "Decryptor Multiplier (entered by you)",
            ]
        );
        assert_eq!(
            INVENTION_CALCULATOR_INPUT_GUIDANCE,
            "Enter a base probability above 0 and at most 1 (for example 0.30 for 30%), skill levels from 1 to 5, and a decryptor multiplier above 0, to see the result."
        );
        assert_eq!(
            INVENTION_CALCULATOR_NO_RESULT_GUIDANCE,
            "No result: the entered values are too large to calculate with."
        );
        assert_eq!(
            INVENTION_CALCULATOR_DISCLOSURE,
            "Estimate using only the base probability, skill levels, \
             and decryptor multiplier you entered. \
             The starting values (base probability 0.30, each skill level 4, \
             decryptor multiplier 1.0) are starting values to replace with your own: \
             Vardis does not read the base probability from any blueprint, \
             the skill levels from your character, or the multiplier from any decryptor \
             you own. \
             Without a decryptor the multiplier is 1.0. \
             Decryptors: Augmentation x0.6, Optimized Augmentation x0.9, \
             Symmetry x1.0, Process x1.1, Accelerant x1.2, Parity x1.5, \
             Attainment x1.8, and Optimized Attainment x1.9. \
             The chance is capped at 100%. \
             Figures are rounded only for display, so these numbers can differ from EVE."
        );
    }

    #[test]
    fn invention_calculator_full_result_block() {
        // Starting values: 0.30 * 1.3666... * 1.0 = 0.41 -> 41.0%.
        let state = invention_state("0.30", "4", "4", "4", "1.0");
        assert_eq!(
            invention_calculator_lines(&state),
            vec![
                "Invention Chance: 41.0%",
                "With entered skills and decryptor",
                INVENTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn invention_calculator_decryptor_result() {
        // 0.40 * 1.3666... * 0.6 = 0.328 -> 32.8%.
        let state = invention_state("0.40", "4", "4", "4", "0.6");
        assert_eq!(
            invention_calculator_lines(&state),
            vec![
                "Invention Chance: 32.8%",
                "With entered skills and decryptor",
                INVENTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn invention_calculator_cap_result() {
        // 0.90 * 1.4583... * 1.8 = 2.3625, capped
        // to 1.0 -> 100.0%. A genuinely computed boundary.
        let state = invention_state("0.90", "5", "5", "5", "1.8");
        assert_eq!(
            invention_calculator_lines(&state),
            vec![
                "Invention Chance: 100.0%",
                "With entered skills and decryptor",
                INVENTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn invention_calculator_guidance_selection() {
        // Any one draft emptied or invalid: exactly the input
        // guidance plus disclosure, with no result line. One case
        // per field, including base 0 and skill 0.
        let expected = vec![
            INVENTION_CALCULATOR_INPUT_GUIDANCE,
            INVENTION_CALCULATOR_DISCLOSURE,
        ];
        assert_eq!(
            invention_calculator_lines(&invention_state("", "4", "4", "4", "1.0")),
            expected
        );
        assert_eq!(
            invention_calculator_lines(&invention_state("0", "4", "4", "4", "1.0")),
            expected
        );
        assert_eq!(
            invention_calculator_lines(&invention_state("0.30", "", "4", "4", "1.0")),
            expected
        );
        assert_eq!(
            invention_calculator_lines(&invention_state("0.30", "0", "4", "4", "1.0")),
            expected
        );
        assert_eq!(
            invention_calculator_lines(&invention_state("0.30", "4", "", "4", "1.0")),
            expected
        );
        assert_eq!(
            invention_calculator_lines(&invention_state("0.30", "4", "4", "", "1.0")),
            expected
        );
        assert_eq!(
            invention_calculator_lines(&invention_state("0.30", "4", "4", "4", "")),
            expected
        );
        // All parse but the product overflows: the no-result
        // guidance plus disclosure.
        assert_eq!(
            invention_calculator_lines(&invention_state("1", "5", "5", "5", "1.5e308")),
            vec![
                INVENTION_CALCULATOR_NO_RESULT_GUIDANCE,
                INVENTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn invention_calculator_demo_independence() {
        use crate::demo::data::seed_demo_state;

        let mut state = invention_state("0.40", "5", "3", "2", "0.6");
        seed_demo_state(&mut state);
        // Seeding installs the demo industry bundle and leaves the
        // five drafts exactly as constructed: no prefill from the
        // demo invention job's 0.4 probability or any demo
        // blueprint.
        assert!(state.industry.is_ready());
        assert_eq!(state.industry_invention_base_probability, "0.40");
        assert_eq!(state.industry_invention_encryption_skill, "5");
        assert_eq!(state.industry_invention_datacore_skill1, "3");
        assert_eq!(state.industry_invention_datacore_skill2, "2");
        assert_eq!(state.industry_invention_decryptor_multiplier, "0.6");
        // The seeded starting drafts render the 41.0% block in
        // that state.
        state.industry_invention_base_probability = "0.30".to_string();
        state.industry_invention_encryption_skill = "4".to_string();
        state.industry_invention_datacore_skill1 = "4".to_string();
        state.industry_invention_datacore_skill2 = "4".to_string();
        state.industry_invention_decryptor_multiplier = "1.0".to_string();
        assert_eq!(
            invention_calculator_lines(&state),
            vec![
                "Invention Chance: 41.0%",
                "With entered skills and decryptor",
                INVENTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn reaction_calculator_wording_is_verbatim() {
        assert_eq!(REACTION_CALCULATOR_HEADING, "Reaction Calculator");
        assert_eq!(
            REACTION_CALCULATOR_INPUT_LABELS,
            [
                "Reaction (chosen by you)",
                "Runs (entered by you)",
                "Facility Material Bonus Percent (entered by you)",
            ]
        );
        assert_eq!(REACTION_CHOICE_RENDER_MAX, 100);
        assert_eq!(
            REACTION_CALCULATOR_NO_INDUSTRY_DATA,
            "Reaction calculator unavailable: Vardis's bundled industry data failed to load."
        );
        assert_eq!(
            REACTION_CALCULATOR_NO_ITEM_DATA,
            "Reaction calculator unavailable: Vardis's bundled item data failed to load."
        );
        assert_eq!(
            REACTION_CALCULATOR_CHOOSE_GUIDANCE,
            "Choose a reaction above to see its materials."
        );
        assert_eq!(
            REACTION_CALCULATOR_NO_MATCH,
            "No reactions match the search."
        );
        assert_eq!(
            REACTION_CALCULATOR_INPUT_GUIDANCE,
            "Enter runs of at least 1 and a facility material bonus percent of at least 0 and below 100, to see the result."
        );
        assert_eq!(
            REACTION_CALCULATOR_NO_RESULT_GUIDANCE,
            "No result: the entered values are too large to calculate with."
        );
        assert_eq!(
            REACTION_CALCULATOR_DISCLOSURE,
            "Estimate for the reaction you chose, using the per-run materials and products in Vardis's bundled industry data and only the runs and facility material bonus percent you entered. The starting values (1 run, 0.0% facility material bonus) are starting values to replace with your own: Vardis does not read the facility bonus from any structure you use, and it does not check that you own the reaction formula, have the materials, or can run the reaction. An Athanor or Tatara gives no material bonus without a reactor rig: a Tech I rig gives 2% and a Tech II rig 2.4% in low security, or 2.2% and 2.64% in null security and wormhole space. The facility bonus applies to the total input amount for all runs, each input is rounded up to a whole number with a minimum of 1 per run, and outputs are the per-run amount times runs with no bonus. A reaction formula with no name in Vardis's bundled item data cannot be chosen. These numbers can differ from EVE."
        );
    }

    #[test]
    fn reaction_choice_rows_over_bundled_catalogues() {
        let industry = IndustryRef::load_bundled().expect("bundled industry data loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting types load");
        let rows = reaction_choice_rows(&industry, &fitting, "");
        assert_eq!(rows.len(), 111);
        assert_eq!(
            rows[0].name,
            "Axosomatic Neurolink Enhancer Reaction Formula"
        );
        assert_eq!(rows[1].name, "C3-FTM Acid Reaction Formula");
        assert_eq!(rows[2].name, "Caesarium Cadmide Reaction Formula");
        assert_eq!(rows[3].name, "Carbon Fiber Reaction Formula");
        for row in &rows {
            assert_ne!(row.type_id, 45732);
            assert!(row.name.ends_with("Reaction Formula"));
        }
        let carbon = reaction_choice_rows(&industry, &fitting, "carbon fiber");
        assert_eq!(
            carbon.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec![
                "Carbon Fiber Reaction Formula",
                "Reinforced Carbon Fiber Reaction Formula"
            ]
        );
        let fulleride = reaction_choice_rows(&industry, &fitting, "FULLERIDE");
        assert_eq!(
            fulleride
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Fulleride Reaction Formula"]
        );
        let nonsense = reaction_choice_rows(&industry, &fitting, "zzz-not-a-reaction-zzz");
        assert!(nonsense.is_empty());
    }

    #[test]
    fn reaction_choice_rows_dual_fixture_exclusion() {
        let industry = IndustryRef::from_json(
            r#"{"materials":[{"typeId":50001,"activityId":11,"materialTypeId":60001,"quantity":10},{"typeId":50002,"activityId":11,"materialTypeId":60001,"quantity":10},{"typeId":50003,"activityId":11,"materialTypeId":60001,"quantity":10}],"products":[{"typeId":50001,"activityId":11,"productTypeId":70001,"quantity":5},{"typeId":50002,"activityId":11,"productTypeId":70001,"quantity":5},{"typeId":50003,"activityId":11,"productTypeId":70001,"quantity":5}]}"#,
        )
        .expect("dual fixture industry loads");
        let fitting = FittingTypes::from_json(
            r#"{"types":[{"typeId":50001,"typeName":"12345","categoryId":9},{"typeId":50003,"typeName":"Named Reaction Formula","categoryId":9},{"typeId":60001,"typeName":"Fixture Material","categoryId":9},{"typeId":70001,"typeName":"Fixture Product","categoryId":9}]}"#,
        )
        .expect("dual fixture fitting loads");
        let rows = reaction_choice_rows(&industry, &fitting, "");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].type_id, 50003);
        assert_eq!(rows[0].name, "Named Reaction Formula");
    }

    fn reaction_state(selected: Option<i64>, runs: &str, bonus: &str) -> AppState {
        let mut state = AppState::new(false);
        state.industry_reaction_search = String::new();
        state.industry_reaction_selected_type_id = selected;
        state.industry_reaction_runs = runs.to_string();
        state.industry_reaction_facility_bonus_percent = bonus.to_string();
        state
    }

    #[test]
    fn reaction_calculator_starting_text_result() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = reaction_state(Some(57490), "1", "0.0");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Reaction: Carbon Fiber Reaction Formula",
                "Input Materials",
                "Hydrogen Fuel Block: 5",
                "Hydrocarbons: 100",
                "Evaporite Deposits: 100",
                "Output Products",
                "Carbon Fiber: 200",
                REACTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn reaction_calculator_bonus_and_runs_results() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = reaction_state(Some(57490), "10", "4.8");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Reaction: Carbon Fiber Reaction Formula",
                "Input Materials",
                "Hydrogen Fuel Block: 48",
                "Hydrocarbons: 952",
                "Evaporite Deposits: 952",
                "Output Products",
                "Carbon Fiber: 2,000",
                REACTION_CALCULATOR_DISCLOSURE,
            ]
        );
        let state = reaction_state(Some(57490), "1", "4.8");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Reaction: Carbon Fiber Reaction Formula",
                "Input Materials",
                "Hydrogen Fuel Block: 5",
                "Hydrocarbons: 96",
                "Evaporite Deposits: 96",
                "Output Products",
                "Carbon Fiber: 200",
                REACTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn reaction_calculator_second_real_data_result() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = reaction_state(Some(46157), "5", "2.8");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Reaction: Methanofullerene Reaction Formula",
                "Input Materials",
                "Hydrogen Fuel Block: 25",
                "Fullerite-C70: 486",
                "Fullerite-C72: 486",
                "Isogen: 1,458",
                "Output Products",
                "Methanofullerene: 800",
                REACTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn reaction_calculator_unknown_fallback() {
        let industry = IndustryRef::from_json(
            r#"{"materials":[{"typeId":50001,"activityId":11,"materialTypeId":60001,"quantity":17}],"products":[{"typeId":50001,"activityId":11,"productTypeId":70001,"quantity":23}]}"#,
        )
        .expect("fallback fixture industry loads");
        let fitting = FittingTypes::from_json(
            r#"{"types":[{"typeId":50001,"typeName":"Test Reaction Formula","categoryId":9},{"typeId":60001,"typeName":"Test Material","categoryId":9}]}"#,
        )
        .expect("fallback fixture fitting loads");
        let resolver = NameResolver::new();
        let state = reaction_state(Some(50001), "1", "0.0");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Reaction: Test Reaction Formula",
                "Input Materials",
                "Test Material: 17",
                "Output Products",
                "Unknown Item: 23",
                REACTION_CALCULATOR_DISCLOSURE,
            ]
        );
        let lines = reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver);
        let joined = lines.join("\n");
        for id in ["50001", "60001", "70001"] {
            assert!(!joined.contains(id), "raw id {id} leaked in {joined}");
        }
    }

    #[test]
    fn reaction_calculator_guidance_precedence() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = reaction_state(None, "1", "0.0");
        // industry_data None with and without fitting types
        assert_eq!(
            reaction_calculator_lines(&state, None, Some(&fitting), &resolver),
            vec![REACTION_CALCULATOR_NO_INDUSTRY_DATA]
        );
        assert_eq!(
            reaction_calculator_lines(&state, None, None, &resolver),
            vec![REACTION_CALCULATOR_NO_INDUSTRY_DATA]
        );
        // fitting types None alone
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), None, &resolver),
            vec![REACTION_CALCULATOR_NO_ITEM_DATA]
        );
        // no selection
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                REACTION_CALCULATOR_CHOOSE_GUIDANCE,
                REACTION_CALCULATOR_DISCLOSURE
            ]
        );
        // fabricated 45732 (unnamed blueprint is never shown as chosen)
        let state = reaction_state(Some(45732), "1", "0.0");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                REACTION_CALCULATOR_CHOOSE_GUIDANCE,
                REACTION_CALCULATOR_DISCLOSURE
            ]
        );
        // fabricated 681 (not a reaction blueprint)
        let state = reaction_state(Some(681), "1", "0.0");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                REACTION_CALCULATOR_CHOOSE_GUIDANCE,
                REACTION_CALCULATOR_DISCLOSURE
            ]
        );
        // input guidance: one case per field
        for (runs, bonus) in [
            ("", "0.0"),
            ("0", "0.0"),
            ("1.5", "0.0"),
            ("1", ""),
            ("1", "100"),
            ("1", "-1"),
        ] {
            let state = reaction_state(Some(57490), runs, bonus);
            assert_eq!(
                reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
                vec![
                    REACTION_CALCULATOR_INPUT_GUIDANCE,
                    REACTION_CALCULATOR_DISCLOSURE
                ],
                "runs={runs} bonus={bonus}"
            );
        }
        // no-result guidance: magnitude too large
        let state = reaction_state(Some(57490), "9223372036854775807", "0.0");
        assert_eq!(
            reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                REACTION_CALCULATOR_NO_RESULT_GUIDANCE,
                REACTION_CALCULATOR_DISCLOSURE
            ]
        );
        // No quantity line appears in any guidance state (checked above
        // by whole-vector equality; assert no "Reaction:" echo leaks).
        for (runs, bonus) in [("", "0.0"), ("9223372036854775807", "0.0")] {
            let state = reaction_state(Some(57490), runs, bonus);
            let lines =
                reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver);
            assert!(lines.iter().all(|l| !l.starts_with("Reaction:")));
            assert!(lines.iter().all(|l| l != "Input Materials"));
        }
    }

    #[test]
    fn reaction_calculator_no_raw_ids_in_success() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = reaction_state(Some(57490), "1", "0.0");
        let lines = reaction_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver);
        let joined = lines.join("\n");
        for id in ["57490", "4246", "16633", "16635", "57453"] {
            assert!(!joined.contains(id), "raw id {id} leaked in {joined}");
        }
    }

    #[test]
    fn reaction_calculator_demo_independence() {
        use crate::demo::data::seed_demo_state;

        let mut state = AppState::new(false);
        state.industry_reaction_search = "carbon".to_string();
        state.industry_reaction_selected_type_id = Some(57490);
        state.industry_reaction_runs = "10".to_string();
        state.industry_reaction_facility_bonus_percent = "4.8".to_string();
        seed_demo_state(&mut state);
        assert_eq!(state.industry_reaction_search, "carbon");
        assert_eq!(state.industry_reaction_selected_type_id, Some(57490));
        assert_eq!(state.industry_reaction_runs, "10");
        assert_eq!(state.industry_reaction_facility_bonus_percent, "4.8");

        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        // Seeded state with no selection renders the choose-guidance block.
        let mut demo_state = AppState::new(false);
        seed_demo_state(&mut demo_state);
        // Reaction fields are untouched by seeding: search empty, no
        // selection, starting drafts.
        assert_eq!(demo_state.industry_reaction_search, "");
        assert_eq!(demo_state.industry_reaction_selected_type_id, None);
        assert_eq!(demo_state.industry_reaction_runs, "1");
        assert_eq!(demo_state.industry_reaction_facility_bonus_percent, "0.0");
        assert_eq!(
            reaction_calculator_lines(&demo_state, Some(&industry), Some(&fitting), &resolver),
            vec![
                REACTION_CALCULATOR_CHOOSE_GUIDANCE,
                REACTION_CALCULATOR_DISCLOSURE
            ]
        );
        demo_state.industry_reaction_selected_type_id = Some(57490);
        assert_eq!(
            reaction_calculator_lines(&demo_state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Reaction: Carbon Fiber Reaction Formula",
                "Input Materials",
                "Hydrogen Fuel Block: 5",
                "Hydrocarbons: 100",
                "Evaporite Deposits: 100",
                "Output Products",
                "Carbon Fiber: 200",
                REACTION_CALCULATOR_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn production_chain_calculator_wording_is_verbatim() {
        assert_eq!(PRODUCTION_CHAIN_HEADING, "Production Chain Calculator");
        assert_eq!(PRODUCTION_CHAIN_INPUT_LABELS, ["Product", "Quantity"]);
        assert_eq!(PRODUCTION_CHAIN_CHOICE_RENDER_MAX, 100);
        assert_eq!(
            PRODUCTION_CHAIN_NO_INDUSTRY_DATA,
            "Production chain calculator unavailable: Vardis's bundled industry data failed to load."
        );
        assert_eq!(
            PRODUCTION_CHAIN_NO_ITEM_DATA,
            "Production chain calculator unavailable: Vardis's bundled item data failed to load."
        );
        assert_eq!(
            PRODUCTION_CHAIN_CHOOSE_GUIDANCE,
            "Choose an item above to see its production chain."
        );
        assert_eq!(PRODUCTION_CHAIN_NO_MATCH, "No items match the search.");
        assert_eq!(
            PRODUCTION_CHAIN_INPUT_GUIDANCE,
            "Enter a quantity of at least 1, to see the result."
        );
        assert_eq!(
            PRODUCTION_CHAIN_NO_RESULT_GUIDANCE,
            "No result: the entered values are too large to calculate with."
        );
        assert_eq!(
            PRODUCTION_CHAIN_DISCLOSURE,
            "Estimate for the item and quantity you chose, using the per-run materials and products in Vardis's bundled industry data. Each item the bundled data can make is expanded into the materials for the whole runs needed to make at least the quantity shown, so a run that makes more than the chain needs can leave items over, and leftovers are not subtracted from other lines. Quantities are the bundled per-run amounts with no efficiency adjustment: Vardis does not apply blueprint material efficiency, facility bonuses, or skills, and it does not check that you own the blueprints or materials or can run the jobs. The starting quantity (1) is a starting value to replace with your own. An item with no name in Vardis's bundled item data, or made by more than one bundled blueprint, cannot be chosen, and where such an item appears inside a chain it is shown without expansion. An item that appears inside its own chain is shown once without being expanded again. These numbers can differ from EVE."
        );
    }

    #[test]
    fn production_chain_choice_rows_over_bundled_catalogues() {
        let industry = IndustryRef::load_bundled().expect("bundled industry data loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting types load");
        let rows = chain_choice_rows(&industry, &fitting, "");
        assert_eq!(rows.len(), 4299);
        assert_eq!(
            rows[..4]
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "'Abatis' 100mm Steel Plates",
                "'Arquebus' Heavy Beam Laser I",
                "'Atgeir' Explosive Disruptive Lance",
                "'Augmented' Acolyte",
            ]
        );
        for row in &rows {
            assert_ne!(row.type_id, 21527);
            assert_ne!(row.type_id, 22925);
            assert_ne!(row.type_id, 23416);
            assert_ne!(row.type_id, 37161);
            assert_ne!(row.type_id, 16672);
            assert_ne!(row.type_id, 165);
        }
        let carbon = chain_choice_rows(&industry, &fitting, "carbon fiber");
        assert_eq!(
            carbon.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["Carbon Fiber", "Reinforced Carbon Fiber"]
        );
        let orca = chain_choice_rows(&industry, &fitting, "ORCA");
        assert_eq!(
            orca.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["Orca"]
        );
        let nonsense = chain_choice_rows(&industry, &fitting, "zzz-not-an-item-zzz");
        assert!(nonsense.is_empty());
    }

    #[test]
    fn production_chain_choice_rows_dual_fixture_exclusions() {
        let industry = IndustryRef::from_json(
            r#"{"materials":[{"typeId":50001,"activityId":1,"materialTypeId":60001,"quantity":10},{"typeId":50002,"activityId":1,"materialTypeId":60001,"quantity":10},{"typeId":50003,"activityId":1,"materialTypeId":60001,"quantity":10},{"typeId":50004,"activityId":1,"materialTypeId":60001,"quantity":10},{"typeId":50005,"activityId":1,"materialTypeId":60001,"quantity":10}],"products":[{"typeId":50001,"activityId":1,"productTypeId":70001,"quantity":5},{"typeId":50002,"activityId":1,"productTypeId":70002,"quantity":5},{"typeId":50003,"activityId":1,"productTypeId":70002,"quantity":5},{"typeId":50004,"activityId":1,"productTypeId":70003,"quantity":5},{"typeId":50005,"activityId":1,"productTypeId":70004,"quantity":5}]}"#,
        )
        .expect("dual fixture industry loads");
        let fitting = FittingTypes::from_json(
            r#"{"types":[{"typeId":70001,"typeName":"Named Item","categoryId":9},{"typeId":70002,"typeName":"Ambiguous Item","categoryId":9},{"typeId":70004,"typeName":"12345","categoryId":9},{"typeId":60001,"typeName":"Fixture Material","categoryId":9}]}"#,
        )
        .expect("dual fixture fitting loads");
        let rows = chain_choice_rows(&industry, &fitting, "");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].type_id, 70001);
        assert_eq!(rows[0].name, "Named Item");
    }

    fn chain_state(selected: Option<i64>, quantity: &str) -> AppState {
        let mut state = AppState::new(false);
        state.industry_chain_search = String::new();
        state.industry_chain_selected_type_id = selected;
        state.industry_chain_quantity = quantity.to_string();
        state
    }

    #[test]
    fn production_chain_calculator_starting_quantity_result() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = chain_state(Some(17404), "1");
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Production Chain: Small Blaster Battery",
                "Small Blaster Battery: 1 (Manufacturing)",
                "  Self-Harmonizing Power Core: 1 (Raw Material)",
                "  Light Neutron Blaster I: 1 (Manufacturing)",
                "    Tritanium: 1,596 (Raw Material)",
                "    Pyerite: 690 (Raw Material)",
                "    Mexallon: 144 (Raw Material)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
        let state = chain_state(Some(17404), "3");
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Production Chain: Small Blaster Battery",
                "Small Blaster Battery: 3 (Manufacturing)",
                "  Self-Harmonizing Power Core: 3 (Raw Material)",
                "  Light Neutron Blaster I: 3 (Manufacturing)",
                "    Tritanium: 4,788 (Raw Material)",
                "    Pyerite: 2,070 (Raw Material)",
                "    Mexallon: 432 (Raw Material)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn production_chain_calculator_batch_results() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = chain_state(Some(57453), "1");
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Production Chain: Carbon Fiber",
                "Carbon Fiber: 1 (Reaction)",
                "  Hydrogen Fuel Block: 5 (Manufacturing)",
                "    Robotics: 1 (Raw Material)",
                "    Enriched Uranium: 4 (Raw Material)",
                "    Mechanical Parts: 4 (Raw Material)",
                "    Coolant: 9 (Raw Material)",
                "    Strontium Clathrates: 20 (Raw Material)",
                "    Oxygen: 22 (Raw Material)",
                "    Heavy Water: 170 (Raw Material)",
                "    Liquid Ozone: 350 (Raw Material)",
                "    Hydrogen Isotopes: 450 (Raw Material)",
                "  Hydrocarbons: 100 (Raw Material)",
                "  Evaporite Deposits: 100 (Raw Material)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
        let state = chain_state(Some(57453), "201");
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Production Chain: Carbon Fiber",
                "Carbon Fiber: 201 (Reaction)",
                "  Hydrogen Fuel Block: 10 (Manufacturing)",
                "    Robotics: 1 (Raw Material)",
                "    Enriched Uranium: 4 (Raw Material)",
                "    Mechanical Parts: 4 (Raw Material)",
                "    Coolant: 9 (Raw Material)",
                "    Strontium Clathrates: 20 (Raw Material)",
                "    Oxygen: 22 (Raw Material)",
                "    Heavy Water: 170 (Raw Material)",
                "    Liquid Ozone: 350 (Raw Material)",
                "    Hydrogen Isotopes: 450 (Raw Material)",
                "  Hydrocarbons: 200 (Raw Material)",
                "  Evaporite Deposits: 200 (Raw Material)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn production_chain_calculator_cycle_result() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = chain_state(Some(12238), "1");
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                "Production Chain: Reprocessing Array",
                "Reprocessing Array: 1 (Manufacturing)",
                "  Reprocessing Array: 1 (already in this chain; not expanded again)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn production_chain_calculator_ambiguous_and_unknown_in_chain() {
        let industry = IndustryRef::from_json(
            r#"{"materials":[{"typeId":105,"activityId":1,"materialTypeId":34,"quantity":1},{"typeId":106,"activityId":1,"materialTypeId":34,"quantity":9},{"typeId":107,"activityId":1,"materialTypeId":600,"quantity":2},{"typeId":107,"activityId":1,"materialTypeId":999,"quantity":3}],"products":[{"typeId":105,"activityId":1,"productTypeId":600,"quantity":1},{"typeId":106,"activityId":1,"productTypeId":600,"quantity":1},{"typeId":107,"activityId":1,"productTypeId":700,"quantity":1}]}"#,
        )
        .expect("ambiguous fixture industry loads");
        let fitting = FittingTypes::from_json(
            r#"{"types":[{"typeId":700,"typeName":"Thingamajig","categoryId":9},{"typeId":600,"typeName":"Doohickey","categoryId":9}]}"#,
        )
        .expect("ambiguous fixture fitting loads");
        let resolver = NameResolver::new();
        let state = chain_state(Some(700), "1");
        let lines =
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver);
        assert_eq!(
            lines,
            vec![
                "Production Chain: Thingamajig",
                "Thingamajig: 1 (Manufacturing)",
                "  Doohickey: 2 (more than one blueprint makes this item; not expanded)",
                "  Unknown Item: 3 (Raw Material)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
        let joined = lines.join("\n");
        for id in ["105", "106", "107", "600", "700", "999", "34"] {
            assert!(!joined.contains(id), "raw id {id} leaked in {joined}");
        }
    }

    #[test]
    fn production_chain_calculator_uncapped_rendering() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = chain_state(Some(28606), "1");
        let lines =
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver);
        assert_eq!(lines.len(), 512);
        assert_eq!(lines[0], "Production Chain: Orca");
        assert_eq!(lines[511], PRODUCTION_CHAIN_DISCLOSURE);
    }

    #[test]
    fn production_chain_calculator_guidance_precedence() {
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let state = chain_state(None, "1");
        assert_eq!(
            production_chain_calculator_lines(&state, None, Some(&fitting), &resolver),
            vec![PRODUCTION_CHAIN_NO_INDUSTRY_DATA]
        );
        assert_eq!(
            production_chain_calculator_lines(&state, None, None, &resolver),
            vec![PRODUCTION_CHAIN_NO_INDUSTRY_DATA]
        );
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), None, &resolver),
            vec![PRODUCTION_CHAIN_NO_ITEM_DATA]
        );
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                PRODUCTION_CHAIN_CHOOSE_GUIDANCE,
                PRODUCTION_CHAIN_DISCLOSURE
            ]
        );
        for fabricated in [21527, 34, 165] {
            let state = chain_state(Some(fabricated), "1");
            assert_eq!(
                production_chain_calculator_lines(
                    &state,
                    Some(&industry),
                    Some(&fitting),
                    &resolver
                ),
                vec![
                    PRODUCTION_CHAIN_CHOOSE_GUIDANCE,
                    PRODUCTION_CHAIN_DISCLOSURE
                ],
                "fabricated {fabricated}"
            );
        }
        for quantity in ["", "0", "1.5"] {
            let state = chain_state(Some(17404), quantity);
            assert_eq!(
                production_chain_calculator_lines(
                    &state,
                    Some(&industry),
                    Some(&fitting),
                    &resolver
                ),
                vec![PRODUCTION_CHAIN_INPUT_GUIDANCE, PRODUCTION_CHAIN_DISCLOSURE],
                "quantity {quantity:?}"
            );
        }
        let state = chain_state(Some(17404), "9223372036854775807");
        assert_eq!(
            production_chain_calculator_lines(&state, Some(&industry), Some(&fitting), &resolver),
            vec![
                PRODUCTION_CHAIN_NO_RESULT_GUIDANCE,
                PRODUCTION_CHAIN_DISCLOSURE
            ]
        );
        for quantity in ["", "0", "1.5", "9223372036854775807"] {
            let state = chain_state(Some(17404), quantity);
            let lines = production_chain_calculator_lines(
                &state,
                Some(&industry),
                Some(&fitting),
                &resolver,
            );
            assert!(lines.iter().all(|l| !l.starts_with("Production Chain:")));
        }
    }

    #[test]
    fn production_chain_calculator_demo_independence() {
        use crate::demo::data::seed_demo_state;

        let mut state = AppState::new(false);
        state.industry_chain_search = "orca".to_string();
        state.industry_chain_selected_type_id = Some(28606);
        state.industry_chain_quantity = "3".to_string();
        seed_demo_state(&mut state);
        assert_eq!(state.industry_chain_search, "orca");
        assert_eq!(state.industry_chain_selected_type_id, Some(28606));
        assert_eq!(state.industry_chain_quantity, "3");

        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let fitting = FittingTypes::load_bundled().expect("bundled fitting loads");
        let resolver = NameResolver::new();
        let mut demo_state = AppState::new(false);
        seed_demo_state(&mut demo_state);
        assert_eq!(demo_state.industry_chain_search, "");
        assert_eq!(demo_state.industry_chain_selected_type_id, None);
        assert_eq!(demo_state.industry_chain_quantity, "1");
        assert_eq!(
            production_chain_calculator_lines(
                &demo_state,
                Some(&industry),
                Some(&fitting),
                &resolver
            ),
            vec![
                PRODUCTION_CHAIN_CHOOSE_GUIDANCE,
                PRODUCTION_CHAIN_DISCLOSURE
            ]
        );
        demo_state.industry_chain_selected_type_id = Some(17404);
        assert_eq!(
            production_chain_calculator_lines(
                &demo_state,
                Some(&industry),
                Some(&fitting),
                &resolver
            ),
            vec![
                "Production Chain: Small Blaster Battery",
                "Small Blaster Battery: 1 (Manufacturing)",
                "  Self-Harmonizing Power Core: 1 (Raw Material)",
                "  Light Neutron Blaster I: 1 (Manufacturing)",
                "    Tritanium: 1,596 (Raw Material)",
                "    Pyerite: 690 (Raw Material)",
                "    Mexallon: 144 (Raw Material)",
                PRODUCTION_CHAIN_DISCLOSURE,
            ]
        );
    }

    #[test]
    fn plan_quote_basket_market_selection_does_not_change_industry() {
        use crate::app::state::{MarketData, MarketSelection, PublicOrdersData};
        let mut state = AppState::new(false);
        let before = sankey_order_books(&state);
        state.market = LoadState::Ready(MarketData {
            selection: MarketSelection {
                type_id: 34,
                type_name: "Tritanium".into(),
                region_id: 10000002,
                character_id: None,
            },
            public_orders: Ok(PublicOrdersData {
                orders: vec![crate::esi::models::RegionalOrder {
                    type_id: 34,
                    location_id: 60003760,
                    price: 10.0,
                    volume_remain: 100,
                    ..Default::default()
                }],
                truncated: false,
            }),
            history: Ok(vec![]),
            character_orders: Ok(Default::default()),
        });
        assert_eq!(sankey_order_books(&state), before);
    }

    #[test]
    fn sankey_valued_plan_quotes_nothing_without_loaded_books() {
        // Real bundled chain (Small Blaster Battery x1) with no
        // Market orders and no Pantry snapshot loaded: every
        // purchase leaf is Market Quote Needed and coverage is
        // unknown — never zero-filled. Slot hours ARE known
        // (#643 repair P2-1): bundled job times are 6000 s for
        // blueprint 2813 (the battery) plus 900 s for blueprint
        // 1115 (its blaster), one run each: 6900/3600 hours.
        let industry = IndustryRef::load_bundled().expect("bundled industry loads");
        let tree = crate::production_chain::build_chain(&industry, 17404, 1).expect("chain");
        let state = AppState::new(false);
        assert_eq!(sankey_sci_fraction(&state), None);
        let books = sankey_order_books(&state);
        assert!(books.asks.is_empty() && books.bids.is_empty());
        assert_eq!(sankey_pantry_totals(&state), None);
        let valued = sankey_valued_plan(
            &industry,
            &tree,
            &HashSet::new(),
            None,
            &BTreeMap::new(),
            &|type_id| format!("Type {type_id}"),
        )
        .expect("valued plan");
        // Leaves of the pinned tree: 2872 x1, 34 x1596, 35 x690,
        // 36 x144 — all unquoted without a loaded book.
        assert_eq!(
            valued.plan.purchases,
            vec![(34, 1596), (35, 690), (36, 144), (2872, 1)]
        );
        assert_eq!(valued.plan.total_runs, 2);
        assert_eq!(
            valued
                .requirements
                .purchases
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![34, 35, 36, 2872]
        );
        assert_eq!(valued.requirements.quantities.len(), 6);
        assert!(valued.coverage.is_none());
        let hours = valued.slot_hours.expect("bundled job times are real");
        assert!((hours - 6900.0 / 3600.0).abs() < 1e-9, "hours={hours}");
    }

    #[test]
    fn sankey_sci_fraction_parses_operator_percent_only() {
        let mut state = AppState::new(false);
        assert_eq!(sankey_sci_fraction(&state), None);
        state.industry_sci_percent = "4.12".to_string();
        assert_eq!(sankey_sci_fraction(&state), Some(0.0412));
        state.industry_sci_percent = " 0 ".to_string();
        assert_eq!(sankey_sci_fraction(&state), Some(0.0));
        for bad in ["-1", "100.1", "abc", "NaN", "inf", ""] {
            state.industry_sci_percent = bad.to_string();
            assert_eq!(sankey_sci_fraction(&state), None, "{bad:?}");
        }
    }

    #[test]
    fn sankey_efficiency_profiles_pick_best_owned_blueprint() {
        let mut state = AppState::new(false);
        let owned = |item_id: i64, me: i64, te: i64| CharacterBlueprint {
            item_id,
            type_id: 681,
            material_efficiency: me,
            time_efficiency: te,
            ..Default::default()
        };
        state.industry = LoadState::Ready(crate::app::state::IndustryData {
            jobs: Ok(crate::app::state::IndustryJobsData::default()),
            blueprints: Ok(crate::app::state::BlueprintsData {
                blueprints: vec![owned(1, 5, 10), owned(2, 10, 4), owned(3, 10, 20)],
                truncated: false,
            }),
        });
        let profiles = sankey_efficiency_profiles(&state);
        let best = profiles.get(&681).expect("profile for owned blueprint");
        assert_eq!((best.me_percent, best.te_percent), (10, 20));
        assert!(!profiles.contains_key(&999));
    }
}
