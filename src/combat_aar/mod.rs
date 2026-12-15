//! Combat Log Analyzer + After-Action Report domain (#641).
//!
//! Pure, deterministic core for the AAR: gamelog damage
//! parsing and encounter segmentation, exact integer-tenths
//! damage accounting, zKillboard attacker correlation,
//! evidence-completeness scoring (Invariant I1), per-attacker
//! defense matchups, and fit-comparison BOM diffs. Product
//! contracts live in `docs/specs/aar-*.md`; this module is
//! their Rust port. No egui, no network, no database here —
//! the UI (`src/ui/combat_aar.rs`), persistence
//! (`src/storage/repositories.rs`), and the AI provider
//! (`src/ai/`) consume these types. Damage is tracked in
//! integer tenths of one hit point so every conservation
//! identity holds exactly, with zero floating-point drift.
//! Logs with the `[AAR]` tag; never logs raw numeric EVE ids
//! (attacker identity is carried as resolved display names).

pub mod loss_replacement;
pub mod matchup_and_bom;
pub mod parser_and_correlation;

pub use matchup_and_bom::{
    assess_evidence, attacker_matchup, bom_diff, ehp_against, resist_assessment, BomDiff, BomLine,
    BomMode, ConfigChange, DefenseLayer, DefenseProfile, Dimension, DimensionResult,
    EvidenceAssessment, EvidenceBand, EvidenceCta, EvidenceInputs, EvidenceStatus, FitInventory,
    InventoryGroup, InventoryItem, MatchupResult, ResistClass, DAMAGE_TYPE_LABELS,
};
pub use parser_and_correlation::{
    allocate_typed_tenths, classify_actor, correlate, normalize_actor_name, parse_combat_body,
    parse_log_event, segment_encounters, ActorClass, CombatActor, CorrelatedAttacker,
    CorrelationConfidence, CorrelationOutcome, DamageDirection, DamageEvent, Encounter,
    KillmailAttackerInput, TypeKnowledge, UncorrelatedReason, WeaponRatios, ENCOUNTER_GAP_SECONDS,
    W_DAMAGE, W_DAMAGE_HALF, W_NAME, W_SHIP, W_SOLE, W_TIME, W_WEAPON,
};

/// Damage unit: integer tenths of one hit point. A logged
/// hit of `123` is stored as `1230`, so typed splits of one
/// hit (for example a 25/25/25/25 omni weapon dealing 1 HP)
/// stay representable without fractions of a unit.
pub type Tenths = i64;

/// Tenths per whole hit point.
pub const TENTHS_PER_HP: Tenths = 10;

/// Whole hit points to tenths (checked, saturating).
pub fn hp_to_tenths(hp: i64) -> Tenths {
    hp.saturating_mul(TENTHS_PER_HP)
}

/// Display form for a tenths quantity: whole hit points with
/// one decimal only when the fractional tenth is non-zero,
/// so exact whole values never render as `4200.0`.
pub fn format_tenths(tenths: Tenths) -> String {
    let sign = if tenths < 0 { "-" } else { "" };
    let abs = tenths.unsigned_abs();
    let whole = abs / 10;
    let frac = abs % 10;
    if frac == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac}")
    }
}

#[cfg(test)]
mod bom_diff;
#[cfg(test)]
mod completeness;
#[cfg(test)]
mod conservation;
#[cfg(test)]
mod correlation;
