//! Combat AAR view (#641): synchronized encounter overview, offline damage ledger,
//! `egui_plot` timeline scrubber with a polar-envelope
//! range pin, fit-comparison BOM, and the explicit-CTA AI
//! coaching panel.
//!
//! Offline contract: rendering this view, scanning the
//! session log ring, and opening an encounter make zero
//! network calls. The only network path in the feature is
//! the Generate button, drained by the shell into
//! `crate::ai::generate_coaching`. All colors and geometry
//! resolve through [`TOKENS`]; every rendered name is a
//! resolved display name (log actor text, catalogue names,
//! or `NameResolver` output) — raw numeric EVE ids never
//! reach the screen. Logs with `[AAR]`.

use egui::{Align, Layout, RichText};
use egui_plot::{AxisHints, GridMark, Line, Plot, VLine};

use crate::ai::{provider_status_text, AiMode, KeyStatus};
use crate::app::state::{AarAnalysisCache, AarAnalysisKey, AarTab, AppState, LoadState};
use crate::combat_aar::{
    assess_evidence, attacker_matchup, bom_diff, correlate, parse_log_event, segment_encounters,
    BomMode, CorrelationConfidence, DamageDirection, Dimension, Encounter, EvidenceCta,
    EvidenceInputs, EvidenceStatus, FitInventory, InventoryGroup, InventoryItem, Tenths,
    TypeKnowledge, DAMAGE_TYPE_LABELS, TENTHS_PER_HP,
};
use crate::esi::models::{CharacterFitting, FittingItem};
use crate::fitting::dogma_catalogue::DogmaCatalogue;
use crate::names::fitting_types::FittingTypes;
use crate::names::resolver::NameResolver;
use crate::ui::canvases::polar_wgpu::{show_polar_envelope, PolarInput};
use crate::ui::canvases::GpuFormats;
use crate::ui::tokens::TOKENS;
use crate::ui::widgets;

/// Deterministic per-encounter analysis bundle rebuilt by
/// the view when the selection or inputs change. Held in
/// egui temp memory keyed by a cheap fingerprint so a
/// steady frame reuses it instead of re-correlating.
struct Analysis {
    correlation: crate::combat_aar::CorrelationOutcome,
    typed: [Tenths; 4],
    untyped: Tenths,
    unknown_weapons: Vec<String>,
    assessment: crate::combat_aar::EvidenceAssessment,
}

pub fn show(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    fitting_types: Option<&FittingTypes>,
    dogma: Option<&DogmaCatalogue>,
    gpu_formats: Option<GpuFormats>,
) {
    rebuild_encounters(state);
    forget_loss_text(ui.ctx(), state);

    if state.combat_aar.encounters.is_empty() {
        // Losses on record are reached from storage, with or without
        // their fight in this session's log.
        if state.loss.open {
            show_loss_replacement(ui, state);
            return;
        }
        ui.heading("Combat AAR");
        widgets::empty_panel(
            ui,
            "No combat encounters yet. Damage lines from the EVE gamelog appear here as fights are logged.",
        );
        if ui
            .button("Saved losses")
            .on_hover_text("Losses you bound a kill report to earlier")
            .clicked()
        {
            state.loss.open_for_selected();
            tracing::debug!("[AAR] loss replacement opened with no fight in the log");
        }
        return;
    }

    state.combat_aar.selected_encounter = state
        .combat_aar
        .selected_encounter
        .min(state.combat_aar.encounters.len() - 1);
    let selected = state.combat_aar.selected_encounter;
    if state.loss.open {
        show_loss_replacement(ui, state);
        return;
    }
    let mut encounter = state.combat_aar.encounters[selected].clone();
    let mut analysis = analyze(state, &encounter, fitting_types);
    ui.horizontal_wrapped(|ui| {
        ui.heading("Combat AAR");
        let mut chosen = selected;
        let picker = egui::ComboBox::from_id_salt("aar_encounter")
            .selected_text(format!("Fight {}", selected + 1))
            .width(82.0)
            .show_ui(ui, |ui| {
                for (index, encounter) in state.combat_aar.encounters.iter().enumerate() {
                    ui.selectable_value(&mut chosen, index, encounter_label(encounter, index));
                }
            });
        picker.response.widget_info(|| {
            let mut info =
                egui::WidgetInfo::labeled(egui::Role::ComboBox, ui.is_enabled(), "Encounter");
            info.current_text_value = Some(encounter_label(&encounter, selected));
            info
        });
        picker
            .response
            .on_hover_text(encounter_label(&encounter, selected));
        if chosen != selected {
            state.combat_aar.selected_encounter = chosen;
            state.duel_replay = None;
            state.combat_aar.scrub_seconds = 0.0;
            // Coaching results belong to the encounter they were generated for.
            state.clear_aar_ai_outcome();
            tracing::debug!("[AAR] encounter selected index={chosen}");
            encounter = state.combat_aar.encounters[chosen].clone();
            analysis = analyze(state, &encounter, fitting_types);
        }
        for (tab, label) in [
            (AarTab::Damage, "Damage"),
            (AarTab::Timeline, "Timeline"),
            (AarTab::FitComparison, "Fit"),
            (AarTab::Replay, "What-If Replay"),
            (AarTab::Coaching, "AI"),
        ] {
            if ui
                .selectable_value(&mut state.combat_aar.tab, tab, label)
                .on_hover_text(tab.label())
                .changed()
            {
                state.duel_replay = None;
                tracing::debug!("[AAR] report tab selected tab={}", tab.label());
            }
        }
        evidence_badge(ui, &analysis.assessment);
    });
    ui.separator();

    match state.combat_aar.tab {
        AarTab::Damage => show_damage_tab(ui, state, &encounter, &analysis, fitting_types),
        AarTab::Timeline => show_timeline_tab(
            ui,
            state,
            &encounter,
            &analysis,
            fitting_types,
            dogma,
            gpu_formats,
        ),
        AarTab::FitComparison => show_fit_tab(ui, state, resolver),
        AarTab::Replay => {
            let range = telemetry_at(state, state.combat_aar.scrub_seconds, |s| s.range_km);
            let baseline = state
                .combat_aar
                .baseline_fit
                .as_ref()
                .map(inventory_to_character_fitting);
            super::duel::replay(ui, state, baseline.as_ref(), range, fitting_types);
        }
        AarTab::Coaching => show_coaching_tab(ui, state),
    }
}

fn evidence_badge(ui: &mut egui::Ui, evidence: &crate::combat_aar::EvidenceAssessment) {
    use crate::combat_aar::EvidenceBand;
    let (bg, fg) = match evidence.band {
        EvidenceBand::Complete | EvidenceBand::Good => (TOKENS.positive_bg, TOKENS.positive),
        EvidenceBand::Partial | EvidenceBand::Low => (TOKENS.warning_bg, TOKENS.warning),
    };
    ui.scope(|ui| {
        widgets::badge(ui, &format!("Evidence {}%", evidence.score_percent), bg, fg);
    })
    .response
    .on_hover_text(format!(
        "Evidence completeness · {}",
        evidence.band.label(evidence.capped)
    ));
}

fn encounter_label(encounter: &Encounter, index: usize) -> String {
    match &encounter.started_at {
        Some(stamp) => format!("Fight {} ({})", index + 1, stamp),
        None => format!("Fight {}", index + 1),
    }
}

/// Re-segment the session log ring when its inputs changed.
/// Only the active character's own gamelogs count (listener
/// match when both sides name one), so another pilot's log
/// file can never bleed into this review.
pub(crate) fn rebuild_encounters(state: &mut AppState) {
    // The active character is part of the key (repo
    // invariant 3): a pilot switch re-segments under the
    // new listener even when ring lengths are unchanged.
    let key = (
        state.recent_log_events.len(),
        state.daemon_event_count,
        state.combat_aar.demo_stamp,
        state.active_character_id,
    );
    if state.combat_aar.cache_key == Some(key) {
        return;
    }
    let listener = state.active_character().map(|c| c.name.clone());
    let events: Vec<_> = state
        .recent_log_events
        .iter()
        .filter(|event| match (&event.listener, &listener) {
            (Some(heard), Some(active)) => heard == active,
            _ => true,
        })
        .filter_map(parse_log_event)
        .collect();
    let encounters = segment_encounters(events);
    tracing::info!(
        "[AAR] encounters rebuilt count={} for active pilot",
        encounters.len()
    );
    if state.combat_aar.cache_key.is_none() && state.combat_aar.tab == AarTab::Damage {
        state.combat_aar.tab = AarTab::Timeline;
        tracing::debug!("[AAR] initialized report on timeline");
    }
    state.combat_aar.encounters = encounters;
    state.duel_replay = None;
    state.combat_aar.cache_key = Some(key);
    if state.combat_aar.selected_encounter >= state.combat_aar.encounters.len() {
        state.combat_aar.selected_encounter = 0;
        state.clear_aar_ai_outcome();
    }
}

/// Deterministic fingerprint of the killmail inputs the
/// analysis reads (counts and resolved names hashed,
/// never logged).
fn killmail_fingerprint(state: &AppState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    state.combat_aar.killmail_searched.hash(&mut hasher);
    for attacker in &state.combat_aar.killmail_attackers {
        attacker.character_name.hash(&mut hasher);
        attacker.ship_name.hash(&mut hasher);
        attacker.weapon_name.hash(&mut hasher);
        attacker.damage_done_tenths.hash(&mut hasher);
        attacker.final_blow.hash(&mut hasher);
        attacker.is_player.hash(&mut hasher);
        attacker.sort_key.hash(&mut hasher);
    }
    hasher.finish()
}

fn analyze(
    state: &mut AppState,
    encounter: &Encounter,
    fitting_types: Option<&FittingTypes>,
) -> Analysis {
    // Cached on an exact input fingerprint (#641
    // repair): steady frames reuse the last typed split,
    // correlation, and assessment instead of rebuilding
    // catalogue knowledge and re-correlating per frame.
    let key = AarAnalysisKey {
        encounters_key: state.combat_aar.cache_key,
        selected_encounter: state.combat_aar.selected_encounter,
        killmail_fingerprint: killmail_fingerprint(state),
        baseline_present: state.combat_aar.baseline_fit.is_some(),
        baseline_complete: state
            .combat_aar
            .baseline_fit
            .as_ref()
            .is_some_and(|fit| fit.complete),
        has_fitting_types: fitting_types.is_some(),
    };
    if let Some(cache) = &state.combat_aar.analysis_cache {
        if cache.key == key {
            return Analysis {
                correlation: cache.correlation.clone(),
                typed: cache.typed,
                untyped: cache.untyped,
                unknown_weapons: cache.unknown_weapons.clone(),
                assessment: cache.assessment.clone(),
            };
        }
    }
    let (typed, untyped, unknown_weapons) = match fitting_types {
        Some(types) => encounter.incoming_typed_totals(types),
        None => ([0; 4], encounter.total_incoming_tenths(), Vec::new()),
    };
    let knowledge = match fitting_types {
        Some(types) => TypeKnowledge::from_fitting_types(types),
        None => TypeKnowledge::default(),
    };
    let correlation = correlate(encounter, &state.combat_aar.killmail_attackers, &knowledge);
    let typed_total: Tenths = typed.iter().sum();
    let match_milli = correlation
        .correlated
        .iter()
        .map(|hit| hit.score_milli)
        .max();
    let baseline = state.combat_aar.baseline_fit.as_ref();
    let inputs = EvidenceInputs {
        pilot_fit_confirmed: baseline.is_some_and(|fit| fit.complete),
        pilot_fit_present: baseline.is_some(),
        pilot_fit_has_unresolved: baseline.is_some_and(|fit| !fit.complete),
        damage_event_count: encounter.events.len(),
        has_incoming: encounter
            .events
            .iter()
            .any(|e| e.direction == DamageDirection::Incoming),
        has_outgoing: encounter
            .events
            .iter()
            .any(|e| e.direction == DamageDirection::Outgoing),
        killmail_searched: state.combat_aar.killmail_searched,
        // Shipped build (#641 repair, Invariant I1): no
        // live killmail fetcher exists and no opponent
        // fit can be attached, so D3/D4 score Unavailable
        // instead of Missing behind dead buttons. Demo
        // seeds `killmail_searched = true` with fixture
        // attackers, so offline correlation still runs.
        killmail_search_available: false,
        opponent_fit_attachable: false,
        killmail_match_milli: if state.combat_aar.killmail_attackers.is_empty() {
            None
        } else {
            match_milli
        },
        opponent_named_from_log: !correlation.unattributed_actors.is_empty()
            || !correlation.correlated.is_empty(),
        opponent_fit_complete: false,
        opponent_fit_derived: false,
        opponent_hull_known: state
            .combat_aar
            .killmail_attackers
            .iter()
            .any(|attacker| attacker.ship_name.is_some()),
        typed_incoming_tenths: typed_total,
        total_incoming_tenths: encounter.total_incoming_tenths(),
        unknown_weapon_count: unknown_weapons.len(),
    };
    let assessment = assess_evidence(&inputs);
    state.combat_aar.analysis_cache = Some(AarAnalysisCache {
        key,
        typed,
        untyped,
        unknown_weapons: unknown_weapons.clone(),
        correlation: correlation.clone(),
        assessment: assessment.clone(),
    });
    Analysis {
        correlation,
        typed,
        untyped,
        unknown_weapons,
        assessment,
    }
}

/// The real state transition behind an evidence CTA, or
/// `None` when the CTA has no in-app action in this
/// build (#641 repair, Invariant I1 product direction:
/// every rendered Missing CTA must DO something). The
/// shipped capability flags keep `SearchKillmails` and
/// `ResolveDamageWeapons` rows `Unavailable`, so their
/// buttons never render; the unit test sweeps shipped
/// assessments proving every Missing CTA lands here
/// with `Some`.
pub(crate) fn evidence_cta_target_tab(cta: EvidenceCta) -> Option<AarTab> {
    match cta {
        EvidenceCta::AttachPilotFit | EvidenceCta::AttachOpponentFit => Some(AarTab::FitComparison),
        EvidenceCta::SearchKillmails | EvidenceCta::ResolveDamageWeapons => None,
    }
}

/// Apply one evidence CTA click. Actionable CTAs move
/// the view to the fit-comparison tab where the fit can
/// actually be attached. The `None` arm is defensive
/// dead code under shipped flags; if ever reached it
/// says honestly that nothing was fetched or resolved —
/// never that a later refresh will do it.
fn apply_evidence_cta(state: &mut AppState, cta: EvidenceCta) {
    match evidence_cta_target_tab(cta) {
        Some(tab) => {
            state.combat_aar.tab = tab;
        }
        None => {
            state.status_message = match cta {
                EvidenceCta::SearchKillmails => {
                    "Killmail search is not available in this build; nothing was fetched."
                        .to_string()
                }
                _ => "Weapon damage types resolve automatically from the bundled catalogue; unresolved names stay untyped."
                    .to_string(),
            };
        }
    }
}

// ---------------------------------------------------------------------------
// Damage tab (offline)
// ---------------------------------------------------------------------------

fn confidence_badge(ui: &mut egui::Ui, confidence: CorrelationConfidence) {
    let (bg, fg) = match confidence {
        CorrelationConfidence::Confirmed => (TOKENS.positive_bg, TOKENS.positive),
        CorrelationConfidence::Probable | CorrelationConfidence::Possible => {
            (TOKENS.warning_bg, TOKENS.warning)
        }
    };
    widgets::badge(ui, confidence.label(), bg, fg);
}

fn format_damage(tenths: Tenths) -> String {
    let whole = widgets::format_count(tenths / TENTHS_PER_HP);
    let fraction = (tenths % TENTHS_PER_HP).abs();
    if fraction == 0 {
        format!("{whole} HP")
    } else {
        let sign = if (-TENTHS_PER_HP..0).contains(&tenths) {
            "-"
        } else {
            ""
        };
        format!("{sign}{whole}.{fraction} HP")
    }
}

fn damage_totals(ui: &mut egui::Ui, encounter: &Encounter) {
    ui.columns(3, |columns| {
        let metrics = [
            (
                "Incoming damage",
                format_damage(encounter.total_incoming_tenths()),
                TOKENS.negative,
            ),
            (
                "Outgoing damage",
                format_damage(encounter.total_outgoing_tenths()),
                TOKENS.cyan_telemetry,
            ),
            (
                "Duration",
                format!("{} s", encounter.duration_seconds()),
                TOKENS.text_primary,
            ),
        ];
        for (ui, (label, value, color)) in columns.iter_mut().zip(metrics) {
            ui.label(
                RichText::new(label)
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
            ui.label(widgets::numeric_text(value).strong().color(color));
        }
    });
}

fn show_damage_tab(
    ui: &mut egui::Ui,
    state: &mut AppState,
    encounter: &Encounter,
    analysis: &Analysis,
    fitting_types: Option<&FittingTypes>,
) {
    let correlation = &analysis.correlation;
    damage_totals(ui, encounter);

    // Typed damage share bar (token damage colors).
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Incoming damage by type");
        let typed_total: Tenths = analysis.typed.iter().sum();
        if typed_total <= 0 {
            ui.label("Damage types unresolved: no logged weapon resolved to a damage profile.");
        } else {
            let width = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(width, TOKENS.aar_bar_height),
                egui::Sense::hover(),
            );
            let painter = ui.painter();
            let colors = [
                TOKENS.dmg_em,
                TOKENS.dmg_thermal,
                TOKENS.dmg_kinetic,
                TOKENS.dmg_explosive,
            ];
            let mut x = rect.left();
            for (amount, color) in analysis.typed.iter().zip(colors) {
                let frac = *amount as f32 / typed_total as f32;
                let segment = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top()),
                    egui::vec2(width * frac, TOKENS.aar_bar_height),
                );
                painter.rect_filled(segment, 0.0, color);
                x += width * frac;
            }
            for (label, amount) in DAMAGE_TYPE_LABELS.iter().zip(analysis.typed) {
                if amount > 0 {
                    ui.label(format!(
                        "{}: {} ({}%)",
                        label,
                        format_damage(amount),
                        (i128::from(amount) * 100) / i128::from(typed_total)
                    ));
                }
            }
        }
        if analysis.untyped > 0 {
            ui.label(format!(
                "Untyped damage: {}",
                format_damage(analysis.untyped)
            ));
        }
        if !analysis.unknown_weapons.is_empty() {
            ui.label(format!(
                "Unresolved weapons: {}",
                analysis.unknown_weapons.join(", ")
            ));
        }
        ui.label(
            RichText::new("Known limit: engagement range is not recorded in EVE combat logs.")
                .color(TOKENS.text_muted),
        );
    });

    // Attackers.
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Attackers");
        if correlation.correlated.is_empty() && correlation.unattributed_actors.is_empty() {
            ui.label("No incoming attackers in this encounter.");
        }
        for hit in &correlation.correlated {
            ui.horizontal_wrapped(|ui| {
                ui.label(&hit.actor_name);
                // Ship-type actors display the hull as their
                // log name; repeating it would read "Sabre Sabre".
                if let Some(ship) = &hit.ship_name {
                    if ship != &hit.actor_name {
                        ui.label(ship);
                    }
                }
                ui.label(widgets::numeric_text(format_damage(hit.damage_tenths)));
                confidence_badge(ui, hit.confidence);
            });
            ui.label(RichText::new(hit.signals.join(", ")).color(TOKENS.text_muted));
        }
        for actor in &correlation.unattributed_actors {
            let reason = correlation
                .reasons
                .get(&actor.display_name)
                .map(|r| r.label())
                .unwrap_or("Unattributed");
            ui.horizontal_wrapped(|ui| {
                ui.label(&actor.display_name);
                ui.label(actor.actor_class.label());
                ui.label(widgets::numeric_text(format_damage(actor.damage_tenths)));
                ui.label(RichText::new(reason).color(TOKENS.text_muted));
            });
        }
        if correlation.npc_tenths > 0 {
            ui.label(format!(
                "NPC damage: {}",
                format_damage(correlation.npc_tenths)
            ));
        }
        if correlation.unattributed_tenths > 0 {
            ui.label(format!(
                "Unattributed damage: {}",
                format_damage(correlation.unattributed_tenths)
            ));
        }
        if !correlation.npc_classification_available {
            // Honest split disclosure (#641 repair): with
            // no NPC name knowledge, NPC damage cannot be
            // separated from player damage and sits in
            // Unattributed — never a measured "NPC: 0".
            ui.label(
                RichText::new(
                    "NPC split unavailable: the bundled catalogue has no NPC name table, so NPC damage is counted in Unattributed until killmail evidence names it.",
                )
                .color(TOKENS.text_muted),
            );
        }
        if !correlation.uncorrelated_attackers.is_empty() {
            ui.collapsing(
                format!(
                    "{} attacker(s) not present in your combat log",
                    correlation.uncorrelated_attackers.len()
                ),
                |ui| {
                    for attacker in &correlation.uncorrelated_attackers {
                        let name = attacker
                            .character_name
                            .clone()
                            .unwrap_or_else(|| "Unknown pilot".to_string());
                        let ship = attacker
                            .ship_name
                            .clone()
                            .unwrap_or_else(|| "Unknown ship".to_string());
                        ui.label(format!("{name} ({ship})"));
                    }
                },
            );
        }
        if state.combat_aar.killmail_attackers.is_empty() {
            ui.label(
                RichText::new(
                    "No killmail correlation yet: log actors are shown without identity badges.",
                )
                .color(TOKENS.text_muted),
            );
        } else {
            ui.label(
                RichText::new(
                    "Attacker fits are not exposed by killmails; hulls above are identity only.",
                )
                .color(TOKENS.text_muted),
            );
        }
    });

    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Evidence completeness");
        for row in &analysis.assessment.dimensions {
            ui.horizontal_wrapped(|ui| {
                let color = match row.status {
                    EvidenceStatus::Complete => TOKENS.positive,
                    EvidenceStatus::Partial | EvidenceStatus::Inferred => TOKENS.warning,
                    EvidenceStatus::Missing => TOKENS.negative,
                    EvidenceStatus::Unavailable => TOKENS.text_muted,
                };
                ui.label(RichText::new(row.status.label()).color(color));
                let detail = match (row.dimension, row.status) {
                    (
                        Dimension::DamageProfile,
                        EvidenceStatus::Partial | EvidenceStatus::Inferred,
                    ) => {
                        let typed = format_damage(analysis.typed.iter().sum());
                        let incoming = format_damage(encounter.total_incoming_tenths());
                        let unresolved = analysis.unknown_weapons.len();
                        format!("{typed} of {incoming} typed · {unresolved} unresolved weapons")
                    }
                    _ => row.detail.clone(),
                };
                ui.label(format!("{}: {}", row.dimension.label(), detail));
            });
            if let Some(cta) = row.cta {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("+{} points", row.points_to_complete()));
                    if ui.button(cta.label()).clicked() {
                        apply_evidence_cta(state, cta);
                        tracing::debug!("[AAR] evidence cta clicked label={}", cta.label());
                    }
                });
            }
        }
    });

    // Per-attacker matchups (Confirmed/Probable only).
    let eligible: Vec<_> = correlation
        .correlated
        .iter()
        .filter(|hit| {
            matches!(
                hit.confidence,
                CorrelationConfidence::Confirmed | CorrelationConfidence::Probable
            )
        })
        .collect();
    if !eligible.is_empty() {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "Per-attacker matchups");
            if eligible.len() >= 2 {
                ui.label(
                    RichText::new(
                        "Each card uses that attacker's own logged weapons; the aggregate profile blends attackers and is shown only as a reference.",
                    )
                    .color(TOKENS.warning),
                );
            }
            for hit in &eligible {
                let typed = actor_typed_vector(encounter, &hit.actor_name, fitting_types);
                let matchup = attacker_matchup(
                    &hit.actor_name,
                    typed,
                    hit.damage_tenths,
                    state.combat_aar.pilot_defense.as_ref(),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Your defense vs {}", matchup.attacker_name));
                    confidence_badge(ui, hit.confidence);
                });
                if matchup.typed_tenths <= 0 {
                    ui.label("Damage types unresolved for this attacker.");
                    continue;
                }
                let split: Vec<String> = (0..4)
                    .filter(|t| matchup.fractions[*t] > 0.0)
                    .map(|t| {
                        format!(
                            "{} {}%",
                            DAMAGE_TYPE_LABELS[t],
                            (matchup.fractions[t] * 100.0).round() as i64
                        )
                    })
                    .collect();
                ui.label(format!(
                    "Typed split: {} ({}% of this attacker's damage typed)",
                    split.join(", "),
                    matchup.coverage_percent
                ));
                match matchup.ehp_total {
                    Some(ehp) => {
                        ui.label(format!(
                            "Modeled EHP against this attacker: {} HP",
                            widgets::format_count(ehp.round() as i64)
                        ));
                        if let Some(hole) = matchup.primary_hole {
                            ui.label(format!(
                                "Primary pressure: {} ({})",
                                DAMAGE_TYPE_LABELS[hole],
                                matchup.resist_classes[hole].label()
                            ));
                        }
                    }
                    None => {
                        ui.label("Pilot defense unavailable: attach a pilot fit for EHP.");
                    }
                }
            }
        });
    }
}

/// Canonical typed vector for one actor's incoming events
/// through the shell-supplied fitting catalogue. Without
/// a catalogue every event stays untyped (never guessed).
fn actor_typed_vector(
    encounter: &Encounter,
    actor_name: &str,
    fitting_types: Option<&FittingTypes>,
) -> [Tenths; 4] {
    let Some(types) = fitting_types else {
        return [0; 4];
    };
    let mut typed = [0 as Tenths; 4];
    for event in encounter
        .events
        .iter()
        .filter(|e| e.direction == DamageDirection::Incoming && e.actor_name == actor_name)
    {
        if let Some(ratios) =
            crate::combat_aar::parser_and_correlation::weapon_ratios(types, &event.weapon_name)
        {
            let split = crate::combat_aar::allocate_typed_tenths(event.amount_tenths, ratios);
            for i in 0..4 {
                typed[i] = typed[i].saturating_add(split[i]);
            }
        }
    }
    typed
}

// ---------------------------------------------------------------------------
// Timeline tab (synchronized scrubber + polar range pin)
// ---------------------------------------------------------------------------

/// Rolling DPS in whole HP per second over a trailing
/// 5-second window, sampled once per encounter second.
fn rolling_dps(encounter: &Encounter, direction: DamageDirection) -> Vec<[f64; 2]> {
    let duration = encounter.duration_seconds().max(0);
    let mut points = Vec::new();
    for second in 0..=duration {
        let window: Tenths = encounter
            .events
            .iter()
            .filter(|e| {
                e.direction == direction
                    && e.second_offset > second - 5
                    && e.second_offset <= second
            })
            .map(|e| e.amount_tenths)
            .sum();
        points.push([second as f64, window as f64 / 10.0 / 5.0]);
    }
    points
}

/// Remaining modeled EHP percent: 100 at fight start,
/// falling by cumulative incoming damage over total EHP
/// against the encounter's typed profile. `None` without
/// a pilot defense or typed damage (never faked).
fn ehp_remaining_series(
    encounter: &Encounter,
    analysis: &Analysis,
    state: &AppState,
) -> Option<Vec<[f64; 2]>> {
    let defense = state.combat_aar.pilot_defense.as_ref()?;
    let typed_total: Tenths = analysis.typed.iter().sum();
    if typed_total <= 0 {
        return None;
    }
    let fractions = [
        analysis.typed[0] as f64 / typed_total as f64,
        analysis.typed[1] as f64 / typed_total as f64,
        analysis.typed[2] as f64 / typed_total as f64,
        analysis.typed[3] as f64 / typed_total as f64,
    ];
    let (total_ehp, _) = crate::combat_aar::ehp_against(defense, fractions)?;
    if total_ehp <= 0.0 {
        return None;
    }
    let duration = encounter.duration_seconds().max(0);
    let mut points = Vec::new();
    let mut cumulative: Tenths = 0;
    let mut events = encounter
        .events
        .iter()
        .filter(|e| e.direction == DamageDirection::Incoming)
        .peekable();
    for second in 0..=duration {
        while events.peek().is_some_and(|e| e.second_offset <= second) {
            cumulative = cumulative.saturating_add(events.next().unwrap().amount_tenths);
        }
        let remaining = (100.0 - (cumulative as f64 / 10.0 / total_ehp) * 100.0).max(0.0);
        points.push([second as f64, remaining]);
    }
    Some(points)
}

fn telemetry_series(
    state: &AppState,
    pick: impl Fn(&crate::app::state::AarTelemetrySample) -> Option<f64>,
) -> Vec<[f64; 2]> {
    state
        .combat_aar
        .telemetry
        .iter()
        .filter_map(|sample| pick(sample).map(|value| [sample.second, value]))
        .collect()
}

fn telemetry_at(
    state: &AppState,
    second: f64,
    pick: impl Fn(&crate::app::state::AarTelemetrySample) -> Option<f64>,
) -> Option<f64> {
    let series = telemetry_series(state, pick);
    if series.is_empty() {
        return None;
    }
    // Nearest sample at or before the scrub position.
    let mut best: Option<[f64; 2]> = None;
    for point in &series {
        if point[0] <= second {
            best = Some(*point);
        }
    }
    best.or(series.first().copied()).map(|point| point[1])
}

#[allow(clippy::too_many_arguments)]
fn show_timeline_tab(
    ui: &mut egui::Ui,
    state: &mut AppState,
    encounter: &Encounter,
    analysis: &Analysis,
    fitting_types: Option<&FittingTypes>,
    dogma: Option<&DogmaCatalogue>,
    gpu_formats: Option<GpuFormats>,
) {
    let duration = encounter.duration_seconds().max(1) as f64;
    state.combat_aar.scrub_seconds = state.combat_aar.scrub_seconds.clamp(0.0, duration);
    let timeline_id = ui.make_persistent_id((
        "aar_timeline",
        state.active_character_id,
        state.combat_aar.selected_encounter,
        encounter.started_at.as_deref(),
    ));
    let compact = ui.clip_rect().height() < TOKENS.aar_plot_height * 2.0;
    let details_id = timeline_id.with("telemetry_expanded");
    let mut show_details = !compact || ui.data(|data| data.get_temp(details_id).unwrap_or(false));

    let show_timeline = |ui: &mut egui::Ui, state: &mut AppState| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Damage rate");
            for (label, color) in [
                ("Incoming", TOKENS.negative),
                ("Outgoing", TOKENS.cyan_telemetry),
                ("HP/s · 5 s average", TOKENS.text_muted),
            ] {
                ui.label(
                    RichText::new(label)
                        .font(TOKENS.typography.small_font())
                        .color(color),
                );
            }
            ui.spacing_mut().slider_width = 78.0;
            let response = ui.add(
                egui::Slider::new(&mut state.combat_aar.scrub_seconds, 0.0..=duration)
                    .integer()
                    .text("Replay (s)"),
            );
            if response.changed() {
                tracing::debug!(
                    "[AAR] timeline scrubbed second={:.0}",
                    state.combat_aar.scrub_seconds
                );
            }
        });

        let height = if compact {
            (ui.clip_rect().bottom() - ui.cursor().top() - ui.spacing().item_spacing.y)
                .clamp(70.0, TOKENS.aar_plot_height_compact)
        } else {
            TOKENS.aar_plot_height
        };
        TimelinePlots::new(timeline_id, duration, state.combat_aar.scrub_seconds).show(
            ui,
            "damage",
            height,
            [
                Line::new(
                    "Incoming",
                    rolling_dps(encounter, DamageDirection::Incoming),
                )
                .color(TOKENS.negative)
                .width(2.0),
                Line::new(
                    "Outgoing",
                    rolling_dps(encounter, DamageDirection::Outgoing),
                )
                .color(TOKENS.cyan_telemetry)
                .width(2.0),
            ],
        );
    };

    let findings = |ui: &mut egui::Ui, show_details: &mut bool| {
        if compact {
            ui.spacing_mut().item_spacing.y *= 0.5;
        }
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Tactical findings");
            if compact
                && ui
                    .toggle_value(show_details, "Telemetry and range pin")
                    .changed()
            {
                ui.data_mut(|data| data.insert_temp(details_id, *show_details));
            }
        });
        show_tactical_findings(ui, encounter, analysis);
    };
    timeline_columns(
        ui,
        |ui| show_timeline(ui, state),
        |ui| findings(ui, &mut show_details),
    );

    if !show_details {
        return;
    }

    ui.add_space(TOKENS.spacing_item_y);
    ui.separator();
    let scrub = state.combat_aar.scrub_seconds;
    let range_at_scrub = telemetry_at(state, scrub, |s| s.range_km);
    let cap_at_scrub = telemetry_at(state, scrub, |s| s.capacitor_percent);
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Replay telemetry");
        ui.label(widgets::numeric_text(format!("{scrub:.0} s")));
        match range_at_scrub {
            Some(km) => ui.label(format!("Range {km:.1} km")),
            None => ui.label("Range not recorded"),
        };
        match cap_at_scrub {
            Some(pct) => ui.label(format!("Capacitor {pct:.0}%")),
            None => ui.label("Capacitor not recorded"),
        };
    });

    let plots = TimelinePlots::new(timeline_id, duration, scrub);
    let plot = |ui: &mut egui::Ui, id: &str, title: &str, series: Option<Vec<[f64; 2]>>, color| {
        ui.label(title);
        if let Some(series) = series.filter(|series| !series.is_empty()) {
            plots.show(
                ui,
                id,
                TOKENS.aar_plot_height_compact,
                [Line::new(title, series).color(color)],
            );
        } else {
            ui.label(RichText::new("Not recorded for this encounter.").color(TOKENS.text_muted));
        }
    };
    let telemetry = |ui: &mut egui::Ui| {
        if let Some(series) = ehp_remaining_series(encounter, analysis, state) {
            plot(
                ui,
                "ehp",
                "Modeled EHP remaining (%)",
                Some(series),
                TOKENS.positive,
            );
        } else {
            ui.label("Modeled EHP remaining (%)");
            ui.label(
                RichText::new(
                    "Attach a pilot fit with resolved damage types to model EHP over time.",
                )
                .color(TOKENS.text_muted),
            );
        }
        plot(
            ui,
            "capacitor",
            "Capacitor (%)",
            Some(telemetry_series(state, |s| s.capacitor_percent)),
            TOKENS.warning,
        );
        plot(
            ui,
            "range",
            "Range (km)",
            Some(telemetry_series(state, |s| s.range_km)),
            TOKENS.brass_sight,
        );
    };
    let polar = |ui: &mut egui::Ui| {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "Polar envelope at scrub range");
            match range_at_scrub {
                Some(km) => ui.label(format!("Range pin: {km:.1} km at {scrub:.0} s")),
                None => ui.label("Range pin unavailable: range is not recorded in combat logs."),
            };
            match polar_input(state, fitting_types, dogma, range_at_scrub) {
                Some(input) => {
                    // The polar pin label is centered on its marker, including at the right edge.
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            right: 18,
                            ..egui::Margin::ZERO
                        })
                        .show(ui, |ui| {
                            show_polar_envelope(ui, "combat_aar", &input, gpu_formats)
                        });
                }
                None => {
                    ui.label("Polar envelope needs a baseline fit with a resolvable weapon (see Fit comparison).");
                }
            }
        });
    };
    timeline_columns(ui, telemetry, polar);
}

fn timeline_columns(
    ui: &mut egui::Ui,
    timeline: impl FnOnce(&mut egui::Ui),
    findings: impl FnOnce(&mut egui::Ui),
) {
    if ui.available_width() >= 650.0 {
        let timeline_width = (ui.available_width() - ui.spacing().item_spacing.x) * 0.55;
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(timeline_width, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(timeline_width);
                    timeline(ui);
                },
            );
            ui.vertical(findings);
        });
    } else {
        timeline(ui);
        findings(ui);
    }
}

struct TimelinePlots {
    id: egui::Id,
    duration: f64,
    scrub: f64,
}

impl TimelinePlots {
    fn new(id: egui::Id, duration: f64, scrub: f64) -> Self {
        Self {
            id,
            duration,
            scrub,
        }
    }

    fn show<'a>(
        &self,
        ui: &mut egui::Ui,
        id: &str,
        height: f32,
        lines: impl IntoIterator<Item = Line<'a>>,
    ) {
        let x = egui::Vec2b::new(true, false);
        let x_axis = AxisHints::new_x()
            .label_spacing(egui::Rangef::new(30.0, 50.0))
            .tick_label_font(TOKENS.typography.small_font())
            .formatter(|mark, _| format!("{} s", format_tick(mark)));
        let y_axis = AxisHints::new_y()
            .tick_label_font(TOKENS.typography.small_font())
            .formatter(|mark, _| format_tick(mark));
        Plot::new(self.id.with(id))
            .height(height)
            .link_axis(self.id.with("axes"), x)
            .link_cursor(self.id.with("cursor"), x)
            .allow_scroll(false)
            .allow_zoom(x)
            .include_x(0.0)
            .include_x(self.duration)
            .include_y(0.0)
            .custom_x_axes(vec![x_axis])
            .custom_y_axes(vec![y_axis])
            .show(ui, |plot_ui| {
                for line in lines {
                    plot_ui.line(line);
                }
                plot_ui.vline(
                    VLine::new("Replay position", self.scrub)
                        .color(TOKENS.brass_sight)
                        .width(TOKENS.aar_scrub_stroke),
                );
            });
    }
}

fn format_tick(mark: GridMark) -> String {
    if mark.step_size >= 1.0 {
        widgets::format_count(mark.value.round() as i64)
    } else {
        let decimals = (-mark.step_size.log10()).ceil() as usize;
        egui_plot::format_number(mark.value, decimals.min(6))
    }
}

fn show_tactical_findings(ui: &mut egui::Ui, encounter: &Encounter, analysis: &Analysis) {
    damage_totals(ui, encounter);
    let correlation = &analysis.correlation;
    let largest = correlation
        .correlated
        .iter()
        .map(|hit| (hit.actor_name.as_str(), hit.damage_tenths))
        .chain(
            correlation
                .unattributed_actors
                .iter()
                .map(|actor| (actor.display_name.as_str(), actor.damage_tenths)),
        )
        .max_by_key(|(_, damage)| *damage);
    if let Some((name, amount)) = largest {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Largest incoming source").color(TOKENS.text_muted));
            ui.label(name);
            ui.label(widgets::numeric_text(format_damage(amount)).color(TOKENS.negative));
        });
    }
    if analysis.untyped > 0 {
        ui.label(format!(
            "Untyped damage: {}",
            format_damage(analysis.untyped)
        ));
    }
}

/// First weapon option of the baseline fit as polar input,
/// through the shipped #640 builder (dogma-grounded only).
fn polar_input(
    state: &AppState,
    fitting_types: Option<&FittingTypes>,
    dogma: Option<&DogmaCatalogue>,
    pin_range_km: Option<f64>,
) -> Option<PolarInput> {
    let baseline = state.combat_aar.baseline_fit.as_ref()?;
    let types = fitting_types?;
    let dogma = dogma?;
    let fitting = inventory_to_character_fitting(baseline);
    let mut options = crate::fitting::polar_envelope::weapon_options(&fitting, None, types, dogma);
    let pilot = crate::fitting::live::Pilot::of(state);
    if let Some(numbers) = state.fit_numbers.get(&fitting, None, &pilot) {
        numbers.apply_to(&mut options);
    }
    let first = options.options.first()?;
    Some(PolarInput {
        params: first.params,
        target_sig_radius_m: 40.0,
        max_transversal_ms: crate::fitting::polar_envelope::DEFAULT_MAX_TRANSVERSAL_MS,
        pin_range_km,
    })
}

/// Rebuild a `CharacterFitting` from a comparison
/// inventory (group counters become slot flags, the same
/// synthesis `ImportedFitting::to_character_fitting` uses).
fn inventory_to_character_fitting(inventory: &FitInventory) -> CharacterFitting {
    let mut counters = [0usize; 5];
    let mut items = Vec::with_capacity(inventory.items.len());
    for item in &inventory.items {
        let flag = match item.group {
            InventoryGroup::Low => {
                let flag = format!("LoSlot{}", counters[0]);
                counters[0] += 1;
                flag
            }
            InventoryGroup::Medium => {
                let flag = format!("MedSlot{}", counters[1]);
                counters[1] += 1;
                flag
            }
            InventoryGroup::High => {
                let flag = format!("HiSlot{}", counters[2]);
                counters[2] += 1;
                flag
            }
            InventoryGroup::Rig => {
                let flag = format!("RigSlot{}", counters[3]);
                counters[3] += 1;
                flag
            }
            InventoryGroup::Subsystem => {
                let flag = format!("SubSystemSlot{}", counters[4]);
                counters[4] += 1;
                flag
            }
            InventoryGroup::Drone => "DroneBay".to_string(),
            InventoryGroup::Fighter => "FighterBay".to_string(),
            InventoryGroup::Cargo => "Cargo".to_string(),
            InventoryGroup::Other => "Cargo".to_string(),
        };
        items.push(FittingItem {
            flag,
            quantity: item.quantity,
            type_id: item.type_id,
        });
    }
    CharacterFitting {
        fitting_id: -1,
        name: inventory.fit_name.clone(),
        description: None,
        ship_type_id: inventory.hull_type_id,
        items,
    }
}

// ---------------------------------------------------------------------------
// Fit comparison tab
// ---------------------------------------------------------------------------

fn saved_fit_inventory(fitting: &CharacterFitting, resolver: &NameResolver) -> FitInventory {
    let group_for = |flag: &str| {
        if flag.starts_with("HiSlot") {
            InventoryGroup::High
        } else if flag.starts_with("MedSlot") {
            InventoryGroup::Medium
        } else if flag.starts_with("LoSlot") {
            InventoryGroup::Low
        } else if flag.starts_with("RigSlot") {
            InventoryGroup::Rig
        } else if flag.starts_with("SubSystemSlot") {
            InventoryGroup::Subsystem
        } else if flag == "DroneBay" {
            InventoryGroup::Drone
        } else if flag == "FighterBay" {
            InventoryGroup::Fighter
        } else if flag == "Cargo" {
            InventoryGroup::Cargo
        } else {
            InventoryGroup::Other
        }
    };
    FitInventory {
        hull_type_id: fitting.ship_type_id,
        hull_name: resolver.name(fitting.ship_type_id),
        fit_name: fitting.name.clone(),
        items: fitting
            .items
            .iter()
            .map(|item| InventoryItem {
                type_id: item.type_id,
                name: resolver.name(item.type_id),
                group: group_for(&item.flag),
                quantity: item.quantity,
                charge_name: None,
                state_label: "Online".to_string(),
            })
            .collect(),
        complete: true,
    }
}

fn show_fit_tab(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    // Saved-fit pickers (copied snapshots; later edits to
    // the saved fit never rewrite the comparison).
    let saved: Vec<CharacterFitting> = match &state.fittings {
        LoadState::Ready(data) => match &data.fittings {
            Ok(list) => list.clone(),
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    if ui
        .button("Replace this loss")
        .on_hover_text("Buy list and reimbursement request for the selected fight")
        .clicked()
    {
        state.loss.open_for_selected();
        tracing::debug!("[AAR] loss replacement opened from the fit tab");
    }
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Comparison sources");
        match &state.combat_aar.baseline_fit {
            Some(fit) => ui.label(format!("Baseline: {} ({})", fit.fit_name, fit.hull_name)),
            None => ui.label("Baseline: not selected"),
        };
        match (
            &state.combat_aar.candidate_fit,
            &state.combat_aar.candidate_label,
        ) {
            (Some(fit), label) => ui.label(format!(
                "Candidate: {} ({}){}",
                fit.fit_name,
                fit.hull_name,
                label
                    .as_ref()
                    .map(|l| format!(" — {l}"))
                    .unwrap_or_default()
            )),
            _ => ui.label("Candidate: not selected"),
        };
        if saved.is_empty() && state.combat_aar.ai_candidates.is_empty() {
            ui.label("No saved fits or validated AI candidates available to compare.");
        }
        for fitting in &saved {
            ui.horizontal(|ui| {
                ui.label(&fitting.name);
                if ui.button("Use as baseline").clicked() {
                    state.combat_aar.baseline_fit = Some(saved_fit_inventory(fitting, resolver));
                    // The loss desk trusts this fit as the ship flown
                    // only in the fight it was picked under.
                    state.loss.baseline_fight = state
                        .combat_aar
                        .encounters
                        .get(state.combat_aar.selected_encounter)
                        .map(|encounter| encounter.stable_key());
                    tracing::debug!("[AAR] baseline fit selected from saved fits");
                }
                if ui.button("Use as candidate").clicked() {
                    state.combat_aar.candidate_fit = Some(saved_fit_inventory(fitting, resolver));
                    state.combat_aar.candidate_label = Some("Saved reference".to_string());
                    tracing::debug!("[AAR] candidate fit selected from saved fits");
                }
            });
        }
        for (index, candidate) in state.combat_aar.ai_candidates.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(format!("AI proposal: {}", candidate.name));
                if ui.button("Compare this candidate").clicked() {
                    state.combat_aar.candidate_fit = Some(candidate.inventory.clone());
                    state.combat_aar.candidate_label = Some("AI proposal".to_string());
                    state.combat_aar.ai_selected_candidate = index;
                    tracing::debug!("[AAR] ai candidate selected for comparison");
                }
            });
        }
    });

    let (Some(baseline), Some(candidate)) = (
        state.combat_aar.baseline_fit.clone(),
        state.combat_aar.candidate_fit.clone(),
    ) else {
        widgets::empty_panel(
            ui,
            "Select a baseline and a candidate fit to see the deterministic diff and bill of materials.",
        );
        return;
    };

    ui.horizontal(|ui| {
        ui.label("BOM mode:");
        ui.selectable_value(
            &mut state.combat_aar.bom_mode,
            BomMode::Changes,
            BomMode::Changes.label(),
        );
        ui.selectable_value(
            &mut state.combat_aar.bom_mode,
            BomMode::FullReplacement,
            BomMode::FullReplacement.label(),
        );
    });
    let diff = bom_diff(
        &baseline,
        &candidate,
        state.combat_aar.bom_mode,
        &state.combat_aar.hangar_spares,
    );
    widgets::card(ui, |ui| {
        widgets::section_title(
            ui,
            &format!("{} vs baseline {}", diff.mode.label(), baseline.fit_name),
        );
        if diff.different_hulls {
            ui.label("Different hulls: inventories compare by group; no slot-to-slot replacements are inferred.");
        }
        if diff.incomplete {
            ui.label("Incomplete change list: a source inventory is partial, so absence means not present in the record.");
        }
        if diff.required.is_empty() {
            ui.label("No recorded equipment changes.");
        }
        egui::Grid::new("aar_bom_grid")
            .striped(true)
            .show(ui, |ui| {
                ui.label(RichText::new("Item").strong());
                ui.label(RichText::new("Required").strong());
                ui.label(RichText::new("Shortfall vs hangar spares").strong());
                ui.end_row();
                for line in &diff.required {
                    ui.label(&line.name);
                    ui.label(widgets::numeric_text(line.required.to_string()));
                    ui.label(widgets::numeric_text(line.shortfall.to_string()));
                    ui.end_row();
                }
            });
        for (name, count) in &diff.removals {
            ui.label(format!(
                "Removed: {name} x{count} (no resale credit applied)"
            ));
        }
        for change in &diff.config_changes {
            ui.label(format!("Modified: {} — {}", change.name, change.detail));
        }
        ui.label(
            RichText::new(
                "Hangar spares reduce shortfall only; they are never counted as baseline equipment. Prices are not estimated here.",
            )
            .color(TOKENS.text_muted),
        );
    });
}

// ---------------------------------------------------------------------------
// AI coaching tab (explicit CTA only)
// ---------------------------------------------------------------------------

fn show_coaching_tab(ui: &mut egui::Ui, state: &mut AppState) {
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "AI provider");
        ui.horizontal(|ui| {
            ui.label("Route:");
            ui.selectable_value(
                &mut state.combat_aar.ai_mode,
                AiMode::Local,
                "Local endpoint",
            );
            ui.selectable_value(&mut state.combat_aar.ai_mode, AiMode::Byok, "BYOK endpoint");
        });
        ui.horizontal(|ui| {
            let label = ui.label("Base URL:");
            ui.text_edit_singleline(&mut state.combat_aar.ai_base_url)
                .labelled_by(label.id);
        });
        ui.horizontal(|ui| {
            let label = ui.label("Model:");
            ui.text_edit_singleline(&mut state.combat_aar.ai_model)
                .labelled_by(label.id);
        });
        let key = KeyStatus::from_flags(
            state.combat_aar.ai_key_checked,
            state.combat_aar.ai_key_present,
        );
        let status = provider_status_text(state.combat_aar.ai_mode, key);
        ui.label(format!("Provider status: {status}"));
        if state.combat_aar.ai_mode == AiMode::Byok {
            ui.horizontal(|ui| {
                let label = ui.label("API key:");
                ui.add(
                    egui::TextEdit::singleline(&mut state.combat_aar.ai_key_draft)
                        .password(true)
                        .hint_text("Stored only in the OS keychain"),
                )
                .labelled_by(label.id);
                let can_save = !state.demo && !state.combat_aar.ai_key_draft.trim().is_empty();
                if ui
                    .add_enabled(can_save, egui::Button::new("Save key to keychain"))
                    .clicked()
                {
                    state.combat_aar.ai_key_save_requested = true;
                }
                if ui
                    .add_enabled(!state.demo, egui::Button::new("Remove key"))
                    .clicked()
                {
                    state.combat_aar.ai_key_delete_requested = true;
                }
            });
            if state.demo {
                ui.label("Demo mode: key storage and AI requests are off; nothing is written or fetched.");
            }
        }
        ui.separator();
        let can_generate = !state.demo
            && !state.combat_aar.ai_in_flight
            && !state.combat_aar.ai_model.trim().is_empty()
            && (state.combat_aar.ai_mode == AiMode::Local || key != KeyStatus::Absent);
        if ui
            .add_enabled(can_generate, egui::Button::new("Generate coaching"))
            .on_hover_text("Sends this encounter's deterministic evidence summary to the configured endpoint. Nothing is sent until you press this.")
            .clicked()
        {
            state.combat_aar.ai_generate_requested = true;
            state.combat_aar.ai_error = None;
            tracing::info!("[AI] coaching generation requested by explicit action");
        }
        if state.combat_aar.ai_in_flight {
            ui.label("Generating coaching...");
        }
        ui.label(
            RichText::new(
                "Coaching is explicit only: opening this view or scanning logs never contacts the endpoint. Candidate fits are validated locally before they can be compared.",
            )
            .color(TOKENS.text_muted),
        );
    });

    if let Some(error) = &state.combat_aar.ai_error {
        widgets::error_panel(ui, error);
    }
    if let Some(summary) = &state.combat_aar.ai_summary {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "Coaching summary");
            ui.label(summary);
        });
    }
    for candidate in &state.combat_aar.ai_candidates {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, &format!("Validated candidate: {}", candidate.name));
            if !candidate.rationale.is_empty() {
                ui.label(&candidate.rationale);
            }
            ui.label(format!(
                "Hull: {} · {} fitted items",
                candidate.inventory.hull_name,
                candidate.inventory.items.len()
            ));
            for warning in &candidate.warnings {
                ui.label(
                    RichText::new(format!("Constraint warning: {warning}")).color(TOKENS.warning),
                );
            }
            if candidate.warnings.is_empty() {
                ui.label("Passed slot, CPU, and powergrid checks.");
            }
        });
    }
    for rejection in &state.combat_aar.ai_rejections {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, &format!("Rejected candidate: {}", rejection.name));
            for reason in &rejection.reasons {
                ui.label(RichText::new(reason.clone()).color(TOKENS.negative));
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Loss replacement (#697)
// ---------------------------------------------------------------------------

/// Which of the panel's text boxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LossText {
    Paste,
    Insurance,
    Note,
}

/// The identity of one of the panel's text boxes. It names the mode, the
/// pilot, the fight or stored loss and the desk's scope, which is never
/// used twice. egui keeps a box's undo history under its identity, so a
/// box drawn for another pilot, mode or loss starts with none.
pub fn loss_text_id(state: &AppState, which: LossText) -> egui::Id {
    let desk = &state.loss;
    egui::Id::unique((
        "loss_replacement_text",
        which,
        desk.scope,
        state.demo,
        state.active_character_id,
        desk.bound.as_ref().map(|record| record.report_id),
        (which == LossText::Paste).then(|| desk.fight.clone()),
    ))
}

/// The text boxes drawn so far and the desk scope they were drawn under.
#[derive(Clone, Default)]
struct LossTextSeen {
    scope: u64,
    ids: Vec<egui::Id>,
}

fn loss_text_seen() -> egui::Id {
    egui::Id::unique("loss_replacement_text_seen")
}

/// Drop what egui remembers of the panel's text boxes once the desk has
/// moved to another pilot, mode or loss: the cursor and the whole undo
/// history, which holds earlier text in full.
fn forget_loss_text(ctx: &egui::Context, state: &AppState) {
    let scope = state.loss.scope;
    ctx.data_mut(|data| {
        let seen = data.get_temp_mut_or_default::<LossTextSeen>(loss_text_seen());
        if seen.scope == scope {
            return;
        }
        let stale = std::mem::take(&mut seen.ids);
        seen.scope = scope;
        for id in &stale {
            data.remove::<egui::text_edit::TextEditState>(*id);
        }
        if !stale.is_empty() {
            tracing::debug!(
                "[UI] loss replacement text history dropped boxes={}",
                stale.len()
            );
        }
    });
}

/// Draw one of the panel's text boxes under its scoped identity.
fn loss_text_edit(
    ui: &mut egui::Ui,
    state: &AppState,
    which: LossText,
    edit: egui::TextEdit<'_>,
) -> egui::Response {
    let id = loss_text_id(state, which);
    ui.ctx().data_mut(|data| {
        let seen = data.get_temp_mut_or_default::<LossTextSeen>(loss_text_seen());
        if !seen.ids.contains(&id) {
            seen.ids.push(id);
        }
    });
    let mut output = edit.id(id).show(ui);
    if which == LossText::Paste {
        // The pasted kill report is never kept, so its box keeps no
        // history either.
        output.state.clear_undoer();
        output.state.store(ui.ctx(), output.response.id);
    }
    output.response.response
}

/// The loss replacement panel. Everything it shows was worked out by
/// `app::loss_replacement::drain` this frame; clicks only queue requests
/// for the next one, each tied to the fight or loss that is on screen.
fn show_loss_replacement(ui: &mut egui::Ui, state: &mut AppState) {
    use crate::app::loss_replacement::Action;
    let selected = state.combat_aar.selected_encounter;
    let subject = match &state.loss.bound {
        // A stored loss names itself. Its fight may be long gone.
        Some(record) => format!("{} · {}", record.loss.hull, record.loss.time_text()),
        None => state
            .combat_aar
            .encounters
            .get(selected)
            .map(|encounter| encounter_label(encounter, selected))
            .unwrap_or_else(|| "No fight in the log".to_string()),
    };
    let mut open = None;
    ui.horizontal_wrapped(|ui| {
        ui.heading("Loss replacement");
        ui.label(RichText::new(subject).color(TOKENS.text_muted));
        if state.loss.bound.is_some() {
            widgets::badge(ui, "Bound", TOKENS.positive_bg, TOKENS.positive);
        } else {
            widgets::badge(ui, "No kill report", TOKENS.warning_bg, TOKENS.warning);
        }
        if ui
            .button("Back to report")
            .on_hover_text("Return to the combat report")
            .clicked()
        {
            state.loss.open = false;
            tracing::debug!("[AAR] loss replacement closed");
        }
        let saved = state.loss.saved.as_deref().unwrap_or_default();
        if !saved.is_empty() {
            let on_desk = state.loss.bound.as_ref().map(|record| record.report_id);
            let title = ui.label("Saved losses");
            egui::ComboBox::from_id_salt("loss_saved")
                .selected_text(format!("{} on record", saved.len()))
                .width(260.0)
                .show_ui(ui, |ui| {
                    for listing in saved {
                        if ui
                            .selectable_label(on_desk == Some(listing.report_id), &listing.label)
                            .clicked()
                            && on_desk != Some(listing.report_id)
                        {
                            open = Some(listing.report_id);
                        }
                    }
                })
                .response
                .labelled_by(title.id);
        }
    });
    if let Some(report_id) = open {
        state.ask_loss(Action::Open(report_id));
    }
    if let Some(notice) = &state.loss.notice {
        ui.colored_label(TOKENS.text_muted, notice);
    }
    ui.separator();
    let on_desk = state.loss.bound.as_ref().map(|record| record.report_id);
    match (on_desk, state.loss.sheet.clone()) {
        // A sheet worked out for another loss is never drawn under this
        // one. The next frame brings its own.
        (Some(report_id), Some(sheet)) if sheet.report_id == report_id => {
            loss_sheet(ui, state, &sheet);
        }
        (Some(_), _) => {
            ui.colored_label(TOKENS.text_muted, "Working out this loss…");
            ui.ctx().request_repaint();
        }
        (None, _) if state.loss.fight.is_some() => loss_import(ui, state),
        (None, _) => {
            ui.colored_label(
                TOKENS.text_muted,
                "No fight is in this session's log. Pick a saved loss above, or come back after a fight to bind a new kill report.",
            );
        }
    }
}

fn loss_check_badge(ui: &mut egui::Ui, check: crate::combat_aar::loss_replacement::Check) {
    use crate::combat_aar::loss_replacement::Check;
    let (bg, fg) = match check {
        Check::Match => (TOKENS.positive_bg, TOKENS.positive),
        Check::Differs => (TOKENS.negative_bg, TOKENS.negative),
        Check::Unknown => (TOKENS.warning_bg, TOKENS.warning),
    };
    widgets::badge(ui, check.label(), bg, fg);
}

fn loss_import(ui: &mut egui::Ui, state: &mut AppState) {
    use crate::app::loss_replacement::Action;
    widgets::card(ui, |ui| {
        let title = ui.label(
            RichText::new("Kill report")
                .size(TOKENS.typography.heading)
                .strong()
                .color(TOKENS.brass_sight),
        );
        ui.colored_label(
            TOKENS.text_muted,
            "Copy the kill information in game and paste it here. Only the victim, ship, system, time and items are kept.",
        );
        // A long paste scrolls inside its box, so the checks below it
        // stay on screen.
        let mut paste = std::mem::take(&mut state.loss.paste);
        let edit = egui::ScrollArea::vertical()
            .id_salt("loss_paste_scroll")
            .max_height(132.0)
            .show(ui, |ui| {
                loss_text_edit(
                    ui,
                    state,
                    LossText::Paste,
                    egui::TextEdit::multiline(&mut paste)
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .hint_text("Paste the kill report text"),
                )
                .labelled_by(title.id)
            })
            .inner;
        state.loss.paste = paste;
        if edit.changed() {
            // An edited paste is a different report: it is checked again.
            state.loss.checked = None;
            state.loss.confirm = false;
        }
        ui.horizontal(|ui| {
            let ready = !state.loss.paste.trim().is_empty();
            if ui
                .add_enabled(ready, egui::Button::new("Check kill report"))
                .clicked()
            {
                state.ask_loss(Action::Check);
            }
            if state.demo && ui.button("Use the example").clicked() {
                state.ask_loss(Action::Example);
            }
        });
    });
    let Some(checked) = state.loss.checked.clone() else {
        return;
    };
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Does it match this fight?");
        let report = &checked.report;
        egui::Grid::new("loss_binding_grid")
            .num_columns(3)
            .show(ui, |ui| {
                for (label, value, check) in [
                    ("Pilot", report.victim.clone(), checked.binding.pilot),
                    ("Ship", report.hull.clone(), checked.binding.hull),
                    ("Time", report.time_text(), checked.binding.time),
                ] {
                    ui.label(RichText::new(label).color(TOKENS.text_muted));
                    ui.label(value);
                    loss_check_badge(ui, check);
                    ui.end_row();
                }
            });
        let (destroyed, dropped) = report.lines.iter().fold((0_i64, 0_i64), |sum, line| {
            (
                sum.0.saturating_add(line.destroyed),
                sum.1.saturating_add(line.dropped),
            )
        });
        ui.label(widgets::numeric_text(format!(
            "{} item lines · {} destroyed · {} dropped",
            report.lines.len(),
            widgets::format_count(destroyed),
            widgets::format_count(dropped)
        )));
        let clear = checked.binding.unambiguous();
        if !clear {
            ui.colored_label(
                TOKENS.warning,
                "This kill report does not clearly belong to this fight. Bind it only if you are sure.",
            );
            ui.checkbox(
                &mut state.loss.confirm,
                "I confirm this kill report is for this fight",
            );
        }
        if ui
            .add_enabled(
                clear || state.loss.confirm,
                egui::Button::new("Bind to this fight"),
            )
            .clicked()
        {
            state.ask_loss(Action::Bind);
        }
    });
}

fn loss_price_text(
    units: i64,
    price: crate::combat_aar::loss_replacement::Price,
) -> (String, bool) {
    use crate::combat_aar::loss_replacement::Price;
    if units <= 0 {
        return ("—".to_string(), false);
    }
    match price {
        Price::Full(cost) => (widgets::format_isk(cost), false),
        Price::Part {
            units: covered,
            cost,
        } => (
            format!(
                "{} for {} of {}",
                widgets::format_isk(cost),
                widgets::format_count(covered),
                widgets::format_count(units)
            ),
            true,
        ),
        Price::None(why) => (why.label().to_string(), true),
    }
}

fn loss_money(total: &crate::combat_aar::loss_replacement::Money) -> String {
    if total.priced <= 0.0 {
        "Not priced".to_string()
    } else if total.complete() {
        widgets::format_isk(total.priced)
    } else {
        format!("At least {}", widgets::format_isk(total.priced))
    }
}

fn loss_sheet(
    ui: &mut egui::Ui,
    state: &mut AppState,
    sheet: &crate::app::loss_replacement::Sheet,
) {
    use crate::app::loss_replacement::{basis, reading, Action, Held, Target};
    use crate::combat_aar::loss_replacement::{Field, MAX_NOTE_CHARS};
    let loading = state.loss.loading();
    let pilot = state.active_character_id.unwrap_or_default();
    // The hangar reading in use now: its revision and its time.
    let stock_seen = reading(state, pilot);
    let variants = state.loss.variants.clone();
    let demo = state.demo;
    let insurance_id = loss_text_id(state, LossText::Insurance);
    let note_id = loss_text_id(state, LossText::Note);
    for id in [insurance_id, note_id] {
        ui.ctx().data_mut(|data| {
            let seen = data.get_temp_mut_or_default::<LossTextSeen>(loss_text_seen());
            if !seen.ids.contains(&id) {
                seen.ids.push(id);
            }
        });
    }
    let Some(record) = state.loss.bound.as_mut() else {
        return;
    };
    // Whether the sheet was worked out from the plan as it stands. A
    // sheet from before an edit has nothing that may be copied.
    let current = sheet.basis == basis(record, stock_seen);
    let mut asks = Vec::new();
    let mut plan_changed = false;
    let mut draft_changed = false;

    ui.horizontal_wrapped(|ui| {
        widgets::metric_tile(
            ui,
            "Loss value",
            &loss_money(&sheet.loss_value),
            TOKENS.brass_sight,
        );
        let due = if sheet.net_units == 0 {
            "Nothing to buy".to_string()
        } else {
            loss_money(&sheet.outlay)
        };
        widgets::metric_tile(ui, "Due now", &due, TOKENS.brass_sight);
        widgets::metric_tile(
            ui,
            "Units to buy",
            &widgets::format_count(sheet.net_units),
            TOKENS.text_primary,
        );
        let unpriced = sheet.unpriced.len();
        widgets::metric_tile(
            ui,
            "Not priced",
            &format!("{unpriced} item{}", if unpriced == 1 { "" } else { "s" }),
            if unpriced == 0 {
                TOKENS.positive
            } else {
                TOKENS.warning
            },
        );
    });

    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Reship");
        ui.horizontal_wrapped(|ui| {
            let title = ui.label("Reship as");
            let current = match record.plan.target {
                Target::Lost => "Exact lost fit".to_string(),
                Target::Variant(id) => variants
                    .iter()
                    .flatten()
                    .find(|(known, _)| *known == id)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| "Saved variant".to_string()),
            };
            let before = record.plan.target;
            egui::ComboBox::from_id_salt("loss_target")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut record.plan.target, Target::Lost, "Exact lost fit");
                    for (id, name) in variants.iter().flatten() {
                        ui.selectable_value(&mut record.plan.target, Target::Variant(*id), name);
                    }
                })
                .response
                .labelled_by(title.id);
            plan_changed |= record.plan.target != before;

            let title = ui.label("Reship at");
            let before = record.plan.staging;
            egui::ComboBox::from_id_salt("loss_staging")
                .selected_text(sheet.staging_name.clone())
                .width(300.0)
                .show_ui(ui, |ui| {
                    for (id, name) in &sheet.stations {
                        ui.selectable_value(&mut record.plan.staging, *id, name);
                    }
                })
                .response
                .labelled_by(title.id);
            plan_changed |= record.plan.staging != before;

            if crate::app::session::hub(record.plan.staging).is_none() {
                let title = ui.label("Prices from");
                let before = record.plan.hub;
                egui::ComboBox::from_id_salt("loss_hub")
                    .selected_text(sheet.hub.system)
                    .show_ui(ui, |ui| {
                        for hub in crate::app::basket::HUBS {
                            ui.selectable_value(
                                &mut record.plan.hub,
                                hub.destination.station,
                                hub.system,
                            );
                        }
                    })
                    .response
                    .labelled_by(title.id);
                plan_changed |= record.plan.hub != before;
            }
            plan_changed |= ui
                .checkbox(&mut record.plan.skip_cargo, "Leave out cargo")
                .changed();
        });
        ui.horizontal_wrapped(|ui| {
            let label = if loading {
                "Reading prices…"
            } else {
                "Refresh prices"
            };
            if ui
                .add_enabled(!loading, egui::Button::new(label))
                .on_hover_text(if demo {
                    "Uses the bundled demo sell orders"
                } else {
                    "Reads public sell orders for these items. Nothing about you is sent."
                })
                .clicked()
            {
                asks.push(Action::Reprice);
            }
            ui.colored_label(TOKENS.text_muted, &sheet.quote_note);
        });
        if let Some(note) = &sheet.target_note {
            ui.colored_label(TOKENS.text_muted, note);
        }
        if let Some(note) = sheet.stock_note {
            ui.colored_label(TOKENS.warning, note);
        }
    });

    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Items");
        egui::Grid::new("loss_items_grid")
            .striped(true)
            .num_columns(9)
            .show(ui, |ui| {
                for head in [
                    "Item",
                    "Destroyed",
                    "Dropped",
                    "Back in hangar",
                    "Kept elsewhere",
                    "Free spares",
                    "Needed",
                    "To buy",
                    "Cost now",
                ] {
                    ui.label(RichText::new(head).strong());
                }
                ui.end_row();
                for row in &sheet.rows {
                    ui.label(&row.name);
                    ui.label(widgets::numeric_text(widgets::format_count(row.destroyed)));
                    ui.label(widgets::numeric_text(widgets::format_count(row.dropped)));
                    if row.dropped > 0 {
                        let entry = record.recovered.entry(row.name.clone()).or_default();
                        let stock = ui.add(
                            egui::DragValue::new(&mut entry.in_stock)
                                .range(0..=(row.dropped - entry.apart.clamp(0, row.dropped))),
                        );
                        stock.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::SpinButton,
                                true,
                                format!("{} recovered and back in the hangar", row.name),
                            )
                        });
                        plan_changed |= stock.changed();
                        ui.horizontal(|ui| {
                            let apart = ui.add(
                                egui::DragValue::new(&mut entry.apart).range(0..=row.dropped),
                            );
                            apart.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::SpinButton,
                                    true,
                                    format!("{} recovered and kept elsewhere", row.name),
                                )
                            });
                            if apart.changed() {
                                // Counted against the hangar reading in
                                // use now. A later reading voids it.
                                entry.apart_seen = stock_seen;
                                entry.in_stock =
                                    entry.in_stock.clamp(0, row.dropped - entry.apart);
                                plan_changed = true;
                            }
                            if row.netting.apart_lapsed
                                && ui
                                    .button("Count again")
                                    .on_hover_text(
                                        "Your hangar was read again after you counted these, so they stopped counting. Confirm they are still kept elsewhere.",
                                    )
                                    .clicked()
                            {
                                entry.apart_seen = stock_seen;
                                plan_changed = true;
                            }
                        });
                    } else {
                        ui.colored_label(TOKENS.text_muted, "—");
                        ui.colored_label(TOKENS.text_muted, "—");
                    }
                    if row.spares_counted {
                        ui.label(widgets::numeric_text(widgets::format_count(
                            row.netting.spares,
                        )));
                    } else {
                        ui.colored_label(TOKENS.text_muted, "Not counted");
                    }
                    ui.label(widgets::numeric_text(widgets::format_count(row.required)));
                    let to_buy =
                        widgets::numeric_text(widgets::format_count(row.netting.net_to_buy));
                    if row.netting.net_to_buy > 0 {
                        ui.label(to_buy.strong().color(TOKENS.brass_sight));
                    } else {
                        ui.label(to_buy.color(TOKENS.text_muted));
                    }
                    let (cost, flagged) = loss_price_text(row.netting.net_to_buy, row.buy_price);
                    if flagged {
                        ui.colored_label(TOKENS.warning, cost);
                    } else {
                        ui.label(widgets::numeric_text(cost));
                    }
                    ui.end_row();
                }
            });
    });

    if !sheet.unpriced.is_empty() {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "Not priced");
            for (name, units, why) in &sheet.unpriced {
                ui.colored_label(
                    TOKENS.warning,
                    format!(
                        "{name} x{} · {}",
                        widgets::format_count(*units),
                        why.label()
                    ),
                );
            }
            ui.colored_label(
                TOKENS.text_muted,
                "Left out of both totals. None of these is counted as costing nothing.",
            );
        });
    }

    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Buy list");
        ui.horizontal_wrapped(|ui| {
            // A buy list is for one station and for the plan as it
            // stands: no station, or an edit this frame, and there is
            // nothing to copy yet.
            let ready =
                !sheet.multibuy.is_empty() && record.plan.staging > 0 && current && !plan_changed;
            if ui
                .add_enabled(ready, egui::Button::new("Copy Multibuy"))
                .on_hover_text("Item names and quantities for the in-game Multibuy window")
                .on_disabled_hover_text(if record.plan.staging > 0 {
                    "Nothing to copy yet"
                } else {
                    "Choose where you will reship first"
                })
                .clicked()
            {
                ui.ctx().copy_text(sheet.multibuy.clone());
                tracing::debug!(
                    "[UI] copied loss replacement Multibuy lines={}",
                    sheet.multibuy_lines
                );
            }
            ui.label(widgets::numeric_text(format!(
                "{} line{} for {}",
                sheet.multibuy_lines,
                if sheet.multibuy_lines == 1 { "" } else { "s" },
                sheet.staging_name
            )));
            if sheet.left_out > 0 {
                ui.colored_label(
                    TOKENS.warning,
                    format!(
                        "{} item{} to buy cannot go in a Multibuy list",
                        sheet.left_out,
                        if sheet.left_out == 1 { "" } else { "s" }
                    ),
                );
            }
        });
        ui.horizontal_wrapped(|ui| match sheet.held {
            Held::No => {
                if ui
                    .button("Hold these spares")
                    .on_hover_text(
                        "Reserves the free spares in Stockpile so no other plan takes them",
                    )
                    .clicked()
                {
                    asks.push(Action::Hold);
                }
            }
            held => {
                if held == Held::Current {
                    widgets::badge(ui, "Spares held", TOKENS.positive_bg, TOKENS.positive);
                } else {
                    widgets::badge(
                        ui,
                        "Held for an earlier plan",
                        TOKENS.warning_bg,
                        TOKENS.warning,
                    );
                    if ui.button("Hold again").clicked() {
                        asks.push(Action::Hold);
                    }
                }
                if ui.button("Release hold").clicked() {
                    asks.push(Action::Release);
                }
            }
        });
    });

    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Reimbursement request");
        ui.colored_label(
            TOKENS.text_muted,
            "Tick what the request may say. Nothing else is included, and nothing is sent: you paste it yourself.",
        );
        ui.horizontal_wrapped(|ui| {
            for field in Field::ALL {
                let mut ticked = record.draft.checked.contains(&field);
                if ui.checkbox(&mut ticked, field.label()).changed() {
                    if ticked {
                        record.draft.checked.insert(field);
                    } else {
                        record.draft.checked.remove(&field);
                    }
                    draft_changed = true;
                }
            }
        });
        ui.horizontal(|ui| {
            let title = ui.label("Insurance line");
            draft_changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut record.draft.insurance)
                        .id(insurance_id)
                        .char_limit(120)
                        .desired_width(360.0)
                        .hint_text("What you expect back from insurance"),
                )
                .labelled_by(title.id)
                .changed();
        });
        let title = ui.label("Note text");
        draft_changed |= ui
            .add(
                egui::TextEdit::multiline(&mut record.draft.note)
                    .id(note_id)
                    .char_limit(MAX_NOTE_CHARS)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("Anything the reimbursement team should know"),
            )
            .labelled_by(title.id)
            .changed();
        // A line that holds something private is in neither the request
        // nor storage. Say so next to the box, whether it is ticked or
        // not, and never repeat the text.
        for (field, why) in &sheet.refused {
            ui.colored_label(
                TOKENS.warning,
                format!(
                    "{} is not saved or shared: it holds {}.",
                    field.label(),
                    why.label()
                ),
            );
        }

        let text = &sheet.request.text;
        egui::Frame::new()
            .fill(TOKENS.bg_input)
            .stroke(egui::Stroke::new(1.0_f32, TOKENS.stroke_hairline))
            .corner_radius(egui::CornerRadius::same(TOKENS.radius_control))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if text.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new("Nothing is ticked, so the request is empty.")
                                .color(TOKENS.text_muted),
                        )
                        .selectable(false),
                    );
                } else {
                    // Not selectable: the only way out is the button
                    // below, after the pilot says they read it.
                    ui.add(
                        egui::Label::new(widgets::numeric_text(text.as_str()))
                            .wrap()
                            .selectable(false),
                    );
                }
            });
        if sheet.request.removed > 0 {
            ui.colored_label(
                TOKENS.warning,
                format!(
                    "{} private-looking fragment{} left out: links, file paths, tokens, game identifiers, log lines and other linked pilots never leave.",
                    sheet.request.removed,
                    if sheet.request.removed == 1 { " was" } else { "s were" }
                ),
            );
        }
        ui.horizontal_wrapped(|ui| {
            let mut read = state.loss.consent == Some(sheet.request_key) && !text.is_empty();
            if ui
                .add_enabled(
                    !text.is_empty(),
                    egui::Checkbox::new(&mut read, "I read this text and choose to share it"),
                )
                .changed()
            {
                state.loss.consent = read.then_some(sheet.request_key);
            }
            // An edit made this frame has not reached the preview yet,
            // so nothing is copied until the next frame shows it.
            let ready = read && current && !draft_changed && !plan_changed;
            if ui
                .add_enabled(ready, egui::Button::new("Copy request"))
                .clicked()
            {
                ui.ctx().copy_text(text.clone());
                tracing::debug!("[UI] copied loss reimbursement request");
            }
        });
    });

    if ui
        .button("Remove this loss")
        .on_hover_text("Forgets this kill report and its plan. The combat report stays.")
        .clicked()
    {
        asks.push(Action::Forget);
    }

    if plan_changed {
        state.loss.consent = None;
        asks.push(Action::SavePlan);
    }
    if draft_changed {
        state.loss.consent = None;
        asks.push(Action::SaveDraft);
    }
    for action in asks {
        state.ask_loss(action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat_aar::hp_to_tenths;

    #[test]
    fn ai_key_status_gates_coaching_only_after_confirmed_absence() {
        use egui_kittest::kittest::{NodeT, Queryable};

        for (checked, present, key) in [
            (false, false, KeyStatus::Unknown),
            (true, true, KeyStatus::Present),
            (true, false, KeyStatus::Absent),
        ] {
            let mut state = AppState::new(false);
            state.combat_aar.ai_mode = AiMode::Byok;
            state.combat_aar.ai_model = "test".into();
            state.combat_aar.ai_key_checked = checked;
            state.combat_aar.ai_key_present = present;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1280.0, 800.0))
                .build_ui_state(show_coaching_tab, state);
            let status = provider_status_text(AiMode::Byok, key);
            harness.get_by_label(&format!("Provider status: {status}"));
            let generate = harness.get_by_label("Generate coaching");
            assert_eq!(
                generate.accesskit_node().is_disabled(),
                key == KeyStatus::Absent
            );
            generate.click();
            harness.run_steps(2);
            assert_eq!(
                harness.state().combat_aar.ai_generate_requested,
                key != KeyStatus::Absent
            );
        }
    }

    // #641 repair (P1-3): the product direction of
    // Invariant I1. Under the SHIPPED capability flags
    // (which `analyze` passes), every Missing row's CTA
    // must map to a real view transition — a button
    // that only sets a status message can never render.
    #[test]
    fn every_missing_cta_in_shipped_build_maps_to_a_real_transition() {
        let mut saw_missing = 0usize;
        for pilot_present in [false, true] {
            for searched in [false, true] {
                for match_milli in [None, Some(500), Some(900)] {
                    for typed_hp in [0i64, 300, 1000] {
                        let inputs = EvidenceInputs {
                            pilot_fit_confirmed: pilot_present,
                            pilot_fit_present: pilot_present,
                            pilot_fit_has_unresolved: false,
                            damage_event_count: 25,
                            has_incoming: true,
                            has_outgoing: true,
                            killmail_searched: searched,
                            killmail_search_available: false,
                            opponent_fit_attachable: false,
                            killmail_match_milli: match_milli,
                            opponent_named_from_log: true,
                            opponent_fit_complete: false,
                            opponent_fit_derived: false,
                            opponent_hull_known: match_milli.is_some(),
                            typed_incoming_tenths: hp_to_tenths(typed_hp),
                            total_incoming_tenths: hp_to_tenths(1000),
                            unknown_weapon_count: if typed_hp >= 1000 { 0 } else { 2 },
                        };
                        let assessment = assess_evidence(&inputs);
                        for row in &assessment.dimensions {
                            if row.status == EvidenceStatus::Missing {
                                saw_missing += 1;
                                let cta = row.cta.expect("Missing carries a CTA (domain I1)");
                                assert!(
                                    evidence_cta_target_tab(cta).is_some(),
                                    "Missing {:?} CTA {:?} has no real transition",
                                    row.dimension,
                                    cta
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(saw_missing > 0, "sweep must exercise Missing rows");
    }

    #[test]
    fn apply_evidence_cta_moves_to_fit_comparison() {
        let mut state = AppState::new(false);
        state.combat_aar.tab = AarTab::Damage;
        apply_evidence_cta(&mut state, EvidenceCta::AttachPilotFit);
        assert_eq!(state.combat_aar.tab, AarTab::FitComparison);
        // The defensive arm never promises a future fetch.
        apply_evidence_cta(&mut state, EvidenceCta::SearchKillmails);
        assert!(state.status_message.contains("nothing was fetched"));
        assert!(!state.status_message.contains("next online refresh"));
    }

    // #641 repair (P1-1 probe shape): after a pilot
    // switch the encounter cache key changes with the
    // character, so rebuild re-segments instead of
    // serving the previous pilot's fights.
    #[test]
    fn encounter_cache_key_includes_active_character() {
        let mut state = AppState::new(true);
        state.combat_aar.cache_key = Some((0, 0, 0, Some(90000001)));
        rebuild_encounters(&mut state);
        // No active character seeded here: key now stamps
        // the current (absent) character, proving the
        // fingerprint moved with identity.
        assert_eq!(state.combat_aar.cache_key, Some((0, 0, 0, None)));
    }
}
