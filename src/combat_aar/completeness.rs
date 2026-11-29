//! Evidence completeness tests (`combat_aar::completeness`):
//! the spec §3.7 worked example, bands, capped denominator,
//! and Invariant I1 (Missing <=> actionable CTA) proven in
//! both directions across every dimension.

use super::matchup_and_bom::*;
use crate::combat_aar::hp_to_tenths;

fn s1_inputs() -> EvidenceInputs {
    EvidenceInputs {
        pilot_fit_confirmed: false,
        pilot_fit_present: false,
        pilot_fit_has_unresolved: false,
        damage_event_count: 25,
        has_incoming: true,
        has_outgoing: true,
        killmail_searched: true,
        // The spec worked example lives in the world where
        // both in-app actions exist; the shipped app passes
        // false/false (see the Unavailable test below).
        killmail_search_available: true,
        opponent_fit_attachable: true,
        killmail_match_milli: Some(920),
        opponent_named_from_log: true,
        opponent_fit_complete: false,
        opponent_fit_derived: true,
        opponent_hull_known: true,
        typed_incoming_tenths: hp_to_tenths(750),
        total_incoming_tenths: hp_to_tenths(1000),
        unknown_weapon_count: 2,
    }
}

fn row(assessment: &EvidenceAssessment, dimension: Dimension) -> &DimensionResult {
    assessment
        .dimensions
        .iter()
        .find(|row| row.dimension == dimension)
        .expect("dimension row exists")
}

#[test]
fn weights_sum_to_exactly_100() {
    assert_eq!(Dimension::ALL.iter().map(|d| d.weight()).sum::<i64>(), 100);
}

#[test]
fn worked_example_s1_scores_49_partial_then_79_good() {
    let assessment = assess_evidence(&s1_inputs());
    assert_eq!(assessment.score_percent, 49);
    assert_eq!(assessment.band, EvidenceBand::Partial);
    assert!(!assessment.capped);
    assert_eq!(
        row(&assessment, Dimension::PilotFit).status,
        EvidenceStatus::Missing
    );
    assert_eq!(
        row(&assessment, Dimension::CombatLog).status,
        EvidenceStatus::Complete
    );
    assert_eq!(
        row(&assessment, Dimension::OpponentIdentity).status,
        EvidenceStatus::Complete
    );
    assert_eq!(
        row(&assessment, Dimension::OpponentFit).status,
        EvidenceStatus::Inferred
    );
    assert_eq!(
        row(&assessment, Dimension::DamageProfile).status,
        EvidenceStatus::Partial
    );
    // The top-ranked gap is the pilot fit, worth +30.
    let top = assessment.top_cta().expect("a cta exists");
    assert_eq!(top.dimension, Dimension::PilotFit);
    assert_eq!(top.points_to_complete(), 30);
    assert_eq!(top.cta, Some(EvidenceCta::AttachPilotFit));

    let mut fixed = s1_inputs();
    fixed.pilot_fit_present = true;
    fixed.pilot_fit_confirmed = true;
    let assessment = assess_evidence(&fixed);
    assert_eq!(assessment.score_percent, 79);
    assert_eq!(assessment.band, EvidenceBand::Good);
}

#[test]
fn full_evidence_scores_100_complete() {
    let inputs = EvidenceInputs {
        pilot_fit_confirmed: true,
        pilot_fit_present: true,
        damage_event_count: 40,
        has_incoming: true,
        has_outgoing: true,
        killmail_searched: true,
        killmail_match_milli: Some(1000),
        opponent_named_from_log: true,
        opponent_fit_complete: true,
        opponent_fit_derived: true,
        opponent_hull_known: true,
        typed_incoming_tenths: hp_to_tenths(5000),
        total_incoming_tenths: hp_to_tenths(5000),
        unknown_weapon_count: 0,
        ..EvidenceInputs::default()
    };
    let assessment = assess_evidence(&inputs);
    assert_eq!(assessment.score_percent, 100);
    assert_eq!(assessment.band, EvidenceBand::Complete);
    assert!(assessment.top_cta().is_none());
}

#[test]
fn log_only_encounter_caps_denominator_at_65() {
    let mut inputs = s1_inputs();
    inputs.pilot_fit_present = true;
    inputs.pilot_fit_confirmed = true;
    inputs.killmail_match_milli = None;
    inputs.opponent_named_from_log = false;
    inputs.opponent_fit_derived = false;
    inputs.opponent_hull_known = false;
    inputs.typed_incoming_tenths = inputs.total_incoming_tenths;
    inputs.unknown_weapon_count = 0;
    let assessment = assess_evidence(&inputs);
    assert!(assessment.capped);
    assert_eq!(assessment.score_percent, 100);
    assert_eq!(
        assessment.band.label(assessment.capped),
        "Complete (capped)"
    );
    assert_eq!(
        row(&assessment, Dimension::OpponentIdentity).status,
        EvidenceStatus::Unavailable
    );
    assert_eq!(
        row(&assessment, Dimension::OpponentFit).status,
        EvidenceStatus::Unavailable
    );
}

#[test]
fn invariant_i1_missing_iff_actionable_cta_across_dimensions() {
    // Sweep a grid of input combinations; for EVERY row of
    // EVERY assessment, a CTA must exist exactly when the
    // status is Missing (CombatLog can never be Missing,
    // so it must never carry one either).
    let mut saw_missing_cta: std::collections::HashSet<&'static str> =
        std::collections::HashSet::new();
    for pilot in 0..3 {
        for killmail in 0..4 {
            for opponent_fit in 0..3 {
                for typed in 0..4 {
                    let inputs = EvidenceInputs {
                        pilot_fit_confirmed: pilot == 2,
                        pilot_fit_present: pilot >= 1,
                        pilot_fit_has_unresolved: pilot == 1,
                        damage_event_count: 25,
                        has_incoming: true,
                        has_outgoing: true,
                        killmail_searched: killmail >= 1,
                        killmail_search_available: true,
                        opponent_fit_attachable: true,
                        killmail_match_milli: match killmail {
                            3 => Some(900),
                            2 => Some(500),
                            _ => None,
                        },
                        opponent_named_from_log: killmail == 1,
                        opponent_fit_complete: opponent_fit == 2,
                        opponent_fit_derived: opponent_fit >= 1,
                        opponent_hull_known: opponent_fit >= 1,
                        typed_incoming_tenths: hp_to_tenths(match typed {
                            0 => 0,
                            1 => 300,
                            2 => 750,
                            _ => 1000,
                        }),
                        total_incoming_tenths: hp_to_tenths(1000),
                        unknown_weapon_count: if typed == 3 { 0 } else { 2 },
                    };
                    let assessment = assess_evidence(&inputs);
                    assert!((0..=100).contains(&assessment.score_percent));
                    for row in &assessment.dimensions {
                        let missing = row.status == EvidenceStatus::Missing;
                        assert_eq!(
                            row.cta.is_some(),
                            missing,
                            "I1 violated for {:?} status {:?} inputs {:?}",
                            row.dimension,
                            row.status,
                            inputs
                        );
                        assert_eq!(row.status.is_actionable(), missing);
                        if missing {
                            saw_missing_cta.insert(row.dimension.label());
                        }
                    }
                }
            }
        }
    }
    // Every dimension that can be Missing produced one in
    // the sweep (CombatLog is never Missing by design,
    // and DamageProfile is never Missing after the #641
    // repair: untyped damage has no in-app action).
    for expected in ["Pilot fit", "Opponent identity", "Opponent fit"] {
        assert!(
            saw_missing_cta.contains(expected),
            "{expected} never produced a Missing+CTA row; saw {saw_missing_cta:?}"
        );
    }
    assert!(!saw_missing_cta.contains("Combat log"));
}

#[test]
fn adding_evidence_never_lowers_the_score() {
    let base = assess_evidence(&s1_inputs()).score_percent;
    let mut better = s1_inputs();
    better.pilot_fit_present = true;
    better.pilot_fit_has_unresolved = true;
    let partial = assess_evidence(&better).score_percent;
    assert!(partial >= base, "{partial} >= {base}");
    better.pilot_fit_confirmed = true;
    better.pilot_fit_has_unresolved = false;
    assert!(assess_evidence(&better).score_percent >= partial);
}

#[test]
fn scoring_is_deterministic() {
    let inputs = s1_inputs();
    let first = assess_evidence(&inputs);
    for _ in 0..100 {
        assert_eq!(assess_evidence(&inputs), first);
    }
}

#[test]
fn shipped_build_without_actions_marks_d3_d4_d5_unavailable_never_missing() {
    // #641 repair (P1-3): with the shipped capability
    // flags (no live killmail fetcher, no opponent-fit
    // attach), D3/D4/D5 are Unavailable with honest
    // reasons and carry NO CTA. Flipping the flags to
    // the spec world restores Missing + CTA for D3/D4;
    // D5 stays Unavailable either way.
    let shipped = EvidenceInputs {
        pilot_fit_present: true,
        pilot_fit_confirmed: true,
        pilot_fit_has_unresolved: false,
        damage_event_count: 25,
        has_incoming: true,
        has_outgoing: true,
        killmail_searched: false,
        killmail_search_available: false,
        opponent_fit_attachable: false,
        killmail_match_milli: None,
        opponent_named_from_log: true,
        opponent_fit_complete: false,
        opponent_fit_derived: false,
        opponent_hull_known: false,
        typed_incoming_tenths: 0,
        total_incoming_tenths: hp_to_tenths(1000),
        unknown_weapon_count: 3,
    };
    let assessment = assess_evidence(&shipped);
    for dimension in [
        Dimension::OpponentIdentity,
        Dimension::OpponentFit,
        Dimension::DamageProfile,
    ] {
        let row = row(&assessment, dimension);
        assert_eq!(row.status, EvidenceStatus::Unavailable, "{dimension:?}");
        assert_eq!(row.cta, None, "{dimension:?} must carry no dead CTA");
    }
    assert!(row(&assessment, Dimension::OpponentIdentity)
        .detail
        .contains("not available in this build"));
    assert!(assessment.capped);

    // No incoming damage at all: D5 Unavailable too.
    let no_incoming = EvidenceInputs {
        total_incoming_tenths: 0,
        has_incoming: false,
        ..shipped.clone()
    };
    assert_eq!(
        row(&assess_evidence(&no_incoming), Dimension::DamageProfile).status,
        EvidenceStatus::Unavailable
    );

    // Identified opponent (killmail match) with no fit
    // evidence: D4 Unavailable when unattachable,
    // Missing + AttachOpponentFit when attachable.
    let identified = EvidenceInputs {
        killmail_searched: true,
        killmail_match_milli: Some(900),
        typed_incoming_tenths: hp_to_tenths(1000),
        unknown_weapon_count: 0,
        ..shipped.clone()
    };
    assert_eq!(
        row(&assess_evidence(&identified), Dimension::OpponentFit).status,
        EvidenceStatus::Unavailable
    );
    let attachable = EvidenceInputs {
        opponent_fit_attachable: true,
        ..identified.clone()
    };
    let row_d4 = row(&assess_evidence(&attachable), Dimension::OpponentFit).clone();
    assert_eq!(row_d4.status, EvidenceStatus::Missing);
    assert_eq!(row_d4.cta, Some(EvidenceCta::AttachOpponentFit));

    // Search available but not run: D3 Missing + CTA.
    let searchable = EvidenceInputs {
        killmail_search_available: true,
        ..shipped
    };
    let row_d3 = row(&assess_evidence(&searchable), Dimension::OpponentIdentity).clone();
    assert_eq!(row_d3.status, EvidenceStatus::Missing);
    assert_eq!(row_d3.cta, Some(EvidenceCta::SearchKillmails));
}

#[test]
fn rows_sort_missing_first_then_by_weight() {
    let assessment = assess_evidence(&EvidenceInputs::default());
    // Default inputs (shipped flags false): PilotFit
    // Missing, CombatLog Partial, OpponentIdentity /
    // OpponentFit / DamageProfile Unavailable.
    assert_eq!(assessment.dimensions[0].status, EvidenceStatus::Missing);
    assert_eq!(assessment.dimensions[0].dimension, Dimension::PilotFit);
    let statuses: Vec<EvidenceStatus> =
        assessment.dimensions.iter().map(|row| row.status).collect();
    let rank = |s: EvidenceStatus| match s {
        EvidenceStatus::Missing => 0,
        EvidenceStatus::Partial => 1,
        EvidenceStatus::Inferred => 2,
        EvidenceStatus::Complete => 3,
        EvidenceStatus::Unavailable => 4,
    };
    assert!(statuses.windows(2).all(|w| rank(w[0]) <= rank(w[1])));
}
