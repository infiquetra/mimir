//! Evidence completeness scoring, per-attacker defense
//! matchups, and fit-comparison BOM diffs (#641).
//!
//! Contracts: `docs/specs/aar-evidence-completeness-score.md`
//! (§3 model, Invariant I1), `aar-per-attacker-matchup.md`
//! (§3.4 EHP/hole math), and `aar-fit-comparison-visuals.md`
//! (§4.3 diff, §6 BOM). Pure functions over plain inputs;
//! score arithmetic is integer (weights × credit-tenths)
//! so the published worked example (49 → Partial, 79 →
//! Good) reproduces exactly. Logs with `[AAR]`.

use std::collections::HashMap;

use crate::combat_aar::{format_tenths, Tenths};
use crate::fitting::eft::{ImportSection, ImportedFitting};

/// Display labels for the four damage channels, in the
/// canonical EM / Thermal / Kinetic / Explosive order used
/// by every typed vector in this crate.
pub const DAMAGE_TYPE_LABELS: [&str; 4] = ["EM", "Thermal", "Kinetic", "Explosive"];

// ---------------------------------------------------------------------------
// Evidence completeness (Invariant I1: Missing <=> actionable CTA)
// ---------------------------------------------------------------------------

/// The five scored evidence dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    PilotFit,
    CombatLog,
    OpponentIdentity,
    OpponentFit,
    DamageProfile,
}

impl Dimension {
    pub const ALL: [Dimension; 5] = [
        Dimension::PilotFit,
        Dimension::CombatLog,
        Dimension::OpponentIdentity,
        Dimension::OpponentFit,
        Dimension::DamageProfile,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Dimension::PilotFit => "Pilot fit",
            Dimension::CombatLog => "Combat log",
            Dimension::OpponentIdentity => "Opponent identity",
            Dimension::OpponentFit => "Opponent fit",
            Dimension::DamageProfile => "Damage profile",
        }
    }

    /// Points out of 100 (spec §3.2; sums to exactly 100).
    pub fn weight(&self) -> i64 {
        match self {
            Dimension::PilotFit => 30,
            Dimension::CombatLog => 20,
            Dimension::OpponentIdentity => 15,
            Dimension::OpponentFit => 20,
            Dimension::DamageProfile => 15,
        }
    }
}

/// One dimension's evidence status. `Missing` means
/// obtainable-but-absent and is the ONLY actionable
/// status; `Unavailable` shrinks the denominator instead
/// of scoring zero (spec §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceStatus {
    Complete,
    Partial,
    Inferred,
    Missing,
    Unavailable,
}

impl EvidenceStatus {
    pub fn label(&self) -> &'static str {
        match self {
            EvidenceStatus::Complete => "Complete",
            EvidenceStatus::Partial => "Partial",
            EvidenceStatus::Inferred => "Inferred",
            EvidenceStatus::Missing => "Missing",
            EvidenceStatus::Unavailable => "Unavailable",
        }
    }

    /// Credit in tenths (Complete 10, Partial 5, Inferred
    /// 3, Missing 0). `Unavailable` never reaches here.
    fn credit_tenths(&self) -> i64 {
        match self {
            EvidenceStatus::Complete => 10,
            EvidenceStatus::Partial => 5,
            EvidenceStatus::Inferred => 3,
            EvidenceStatus::Missing | EvidenceStatus::Unavailable => 0,
        }
    }

    /// Invariant I1, forward direction: only `Missing` is
    /// actionable. The reverse direction (every `Missing`
    /// result carries a CTA) is enforced by construction
    /// in [`DimensionResult::new`] and tested across every
    /// dimension.
    pub fn is_actionable(&self) -> bool {
        matches!(self, EvidenceStatus::Missing)
    }
}

/// The single highest-value next action for one `Missing`
/// dimension. Exactly one CTA exists per dimension that
/// can be `Missing`; dimensions that can never be
/// `Missing` (combat log) have none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceCta {
    AttachPilotFit,
    SearchKillmails,
    AttachOpponentFit,
    ResolveDamageWeapons,
}

impl EvidenceCta {
    pub fn label(&self) -> &'static str {
        match self {
            EvidenceCta::AttachPilotFit => "Attach pilot fit",
            EvidenceCta::SearchKillmails => "Search killmails",
            EvidenceCta::AttachOpponentFit => "Attach opponent fit",
            EvidenceCta::ResolveDamageWeapons => "Resolve weapon types",
        }
    }

    fn for_dimension(dimension: Dimension) -> Option<Self> {
        match dimension {
            Dimension::PilotFit => Some(EvidenceCta::AttachPilotFit),
            Dimension::CombatLog => None,
            Dimension::OpponentIdentity => Some(EvidenceCta::SearchKillmails),
            Dimension::OpponentFit => Some(EvidenceCta::AttachOpponentFit),
            Dimension::DamageProfile => Some(EvidenceCta::ResolveDamageWeapons),
        }
    }
}

/// Plain, already-derived facts the scorer reads. The UI
/// assembles these from the encounter, correlation, and
/// attached fits; the scorer itself does no I/O (R1.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvidenceInputs {
    /// Pilot fit attached and confirmed for this fight.
    pub pilot_fit_confirmed: bool,
    /// Pilot fit attached but unconfirmed or partial.
    pub pilot_fit_present: bool,
    /// Attached fit has items the catalogue cannot resolve.
    pub pilot_fit_has_unresolved: bool,
    pub damage_event_count: usize,
    pub has_incoming: bool,
    pub has_outgoing: bool,
    /// Killmail search has run for this encounter.
    pub killmail_searched: bool,
    /// A real in-app killmail search action exists in
    /// this build. `false` in the shipped app (no live
    /// killmail fetcher has landed): D3 is then
    /// `Unavailable`, never `Missing` behind a dead
    /// "Search killmails" button (Invariant I1).
    pub killmail_search_available: bool,
    /// An opponent fit can actually be attached in-app.
    /// `false` in the shipped app (killmail hulls are
    /// identity only; saved/AI fits compare as
    /// candidates, not opponent evidence): unobtainable
    /// D4 evidence is `Unavailable`, never `Missing`.
    pub opponent_fit_attachable: bool,
    /// A killmail matched; confidence in thousandths.
    pub killmail_match_milli: Option<i32>,
    /// Opponent named from log actors without a killmail.
    pub opponent_named_from_log: bool,
    /// Opponent fit known completely from a non-killmail
    /// source with full slot coverage (the rare D4
    /// Complete case; killmail fits cap at Inferred).
    pub opponent_fit_complete: bool,
    /// Opponent fit derived (killmail victim fit or import).
    pub opponent_fit_derived: bool,
    /// Opponent hull known but no fit derivation.
    pub opponent_hull_known: bool,
    pub typed_incoming_tenths: Tenths,
    pub total_incoming_tenths: Tenths,
    pub unknown_weapon_count: usize,
}

/// One scored dimension with its inspectable detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimensionResult {
    pub dimension: Dimension,
    pub status: EvidenceStatus,
    pub detail: String,
    pub cta: Option<EvidenceCta>,
}

impl DimensionResult {
    /// The I1 choke point: a CTA is attached if and only
    /// if the status is `Missing` (and the dimension has
    /// an action at all). No other constructor exists, so
    /// neither direction of the invariant can be violated
    /// by a status-rule edit.
    fn new(dimension: Dimension, status: EvidenceStatus, detail: String) -> Self {
        let cta = if status.is_actionable() {
            EvidenceCta::for_dimension(dimension)
        } else {
            None
        };
        Self {
            dimension,
            status,
            detail,
            cta,
        }
    }

    /// Points this row would gain at `Complete` (the
    /// "+30 points" projection on Missing rows, AC2.4).
    pub fn points_to_complete(&self) -> i64 {
        let weight = self.dimension.weight();
        weight - (weight * self.status.credit_tenths()) / 10
    }
}

/// Score band (spec §3.5); `capped` rides separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceBand {
    Complete,
    Good,
    Partial,
    Low,
}

impl EvidenceBand {
    pub fn label(&self, capped: bool) -> String {
        let base = match self {
            EvidenceBand::Complete => "Complete",
            EvidenceBand::Good => "Good",
            EvidenceBand::Partial => "Partial",
            EvidenceBand::Low => "Low",
        };
        if capped {
            format!("{base} (capped)")
        } else {
            base.to_string()
        }
    }

    fn from_score(score: i64) -> Self {
        if score >= 90 {
            EvidenceBand::Complete
        } else if score >= 75 {
            EvidenceBand::Good
        } else if score >= 40 {
            EvidenceBand::Partial
        } else {
            EvidenceBand::Low
        }
    }
}

/// The full pre-analysis judgement: available before any
/// AI spend, with zero token or network cost (R2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceAssessment {
    pub dimensions: Vec<DimensionResult>,
    pub score_percent: i64,
    pub band: EvidenceBand,
    pub capped: bool,
}

impl EvidenceAssessment {
    /// The top-ranked actionable gap, if any (Missing rows
    /// sort first by weight in `dimensions` order after
    /// [`assess_evidence`]'s presentation sort).
    pub fn top_cta(&self) -> Option<&DimensionResult> {
        self.dimensions.iter().find(|row| row.cta.is_some())
    }
}

fn pilot_fit_result(inputs: &EvidenceInputs) -> DimensionResult {
    let (status, detail) = if inputs.pilot_fit_confirmed && !inputs.pilot_fit_has_unresolved {
        (
            EvidenceStatus::Complete,
            "Pilot fit confirmed for this fight".to_string(),
        )
    } else if inputs.pilot_fit_present && inputs.pilot_fit_has_unresolved {
        (
            EvidenceStatus::Partial,
            "Pilot fit attached with unresolved items".to_string(),
        )
    } else if inputs.pilot_fit_present {
        (
            EvidenceStatus::Inferred,
            "Pilot fit attached but not confirmed for this fight".to_string(),
        )
    } else {
        (
            EvidenceStatus::Missing,
            "No pilot fit attached for this fight".to_string(),
        )
    };
    DimensionResult::new(Dimension::PilotFit, status, detail)
}

fn combat_log_result(inputs: &EvidenceInputs) -> DimensionResult {
    let (status, detail) =
        if inputs.damage_event_count >= 20 && inputs.has_incoming && inputs.has_outgoing {
            (
                EvidenceStatus::Complete,
                format!(
                    "{} damage events, both directions",
                    inputs.damage_event_count
                ),
            )
        } else if inputs.damage_event_count > 0 {
            (
                EvidenceStatus::Partial,
                format!("{} damage events recorded", inputs.damage_event_count),
            )
        } else {
            // An encounter exists only because a log parsed;
            // zero damage events is thin telemetry, never a
            // fixable Missing (spec §3.6 D2).
            (
                EvidenceStatus::Partial,
                "Combat log present with no damage events".to_string(),
            )
        };
    DimensionResult::new(Dimension::CombatLog, status, detail)
}

fn opponent_identity_result(inputs: &EvidenceInputs) -> DimensionResult {
    let (status, detail) = match inputs.killmail_match_milli {
        Some(milli) if milli >= 800 => (
            EvidenceStatus::Complete,
            format!("Killmail matched ({}% confidence)", milli / 10),
        ),
        Some(milli) => (
            EvidenceStatus::Partial,
            format!("Killmail matched ({}% confidence)", milli / 10),
        ),
        None if !inputs.killmail_searched && inputs.killmail_search_available => (
            EvidenceStatus::Missing,
            "Killmail search has not run for this encounter".to_string(),
        ),
        // No in-app search exists to run: D3 can never be
        // Missing behind a dead button (Invariant I1).
        // Log actor names still identify opponents in the
        // attackers list; that is display, not a search.
        None if !inputs.killmail_searched => (
            EvidenceStatus::Unavailable,
            if inputs.opponent_named_from_log {
                "Killmail search is not available in this build; opponents are named from combat log actors only".to_string()
            } else {
                "Killmail search is not available in this build".to_string()
            },
        ),
        None if inputs.opponent_named_from_log => (
            EvidenceStatus::Inferred,
            "Opponent named from combat log actors only".to_string(),
        ),
        None => (
            EvidenceStatus::Unavailable,
            "No killmail exists for this encounter".to_string(),
        ),
    };
    DimensionResult::new(Dimension::OpponentIdentity, status, detail)
}

fn opponent_fit_result(inputs: &EvidenceInputs, identity: &DimensionResult) -> DimensionResult {
    let (status, detail) = if identity.status == EvidenceStatus::Unavailable {
        (
            EvidenceStatus::Unavailable,
            "No identified opponent to derive a fit for".to_string(),
        )
    } else if inputs.opponent_fit_complete {
        (
            EvidenceStatus::Complete,
            "Opponent fit known with full slot coverage".to_string(),
        )
    } else if inputs.opponent_fit_derived {
        // Killmail-derived fits prove destroyed/dropped
        // items only: capped at Inferred by construction.
        (
            EvidenceStatus::Inferred,
            "Killmail shows destroyed and dropped modules only".to_string(),
        )
    } else if inputs.opponent_hull_known {
        (
            EvidenceStatus::Partial,
            "Opponent hull known; fit not derived".to_string(),
        )
    } else if identity.status == EvidenceStatus::Missing {
        (
            EvidenceStatus::Unavailable,
            "Opponent fit waits on opponent identity".to_string(),
        )
    } else if inputs.opponent_fit_attachable {
        (
            EvidenceStatus::Missing,
            "Opponent identified with no fit evidence".to_string(),
        )
    } else {
        // No in-app action can supply an opponent fit:
        // killmails expose attacker hulls as identity
        // only (Invariant I1, spec C7).
        (
            EvidenceStatus::Unavailable,
            "Opponent fit cannot be obtained in this build; killmail hulls are identity only"
                .to_string(),
        )
    };
    DimensionResult::new(Dimension::OpponentFit, status, detail)
}

fn damage_profile_result(inputs: &EvidenceInputs) -> DimensionResult {
    let total = inputs.total_incoming_tenths;
    let typed = inputs.typed_incoming_tenths;
    // Nothing typeable is never Missing: weapon names
    // are what the log recorded, and resolution against
    // the bundled catalogue is automatic — no in-app
    // action can change either (Invariant I1, spec C7).
    let (status, detail) = if total <= 0 {
        (
            EvidenceStatus::Unavailable,
            "No incoming damage to profile".to_string(),
        )
    } else if typed <= 0 {
        (
            EvidenceStatus::Unavailable,
            "No incoming weapon resolved to a damage type in the bundled catalogue".to_string(),
        )
    } else if typed >= total && inputs.unknown_weapon_count == 0 {
        (
            EvidenceStatus::Complete,
            "All incoming weapons resolved to damage types".to_string(),
        )
    } else if typed.saturating_mul(100) >= total.saturating_mul(70) {
        (
            EvidenceStatus::Partial,
            format!(
                "{} of {} incoming damage typed; {} unresolved weapon(s)",
                format_tenths(typed),
                format_tenths(total),
                inputs.unknown_weapon_count
            ),
        )
    } else {
        (
            EvidenceStatus::Inferred,
            format!(
                "Only {} of {} incoming damage typed",
                format_tenths(typed),
                format_tenths(total)
            ),
        )
    };
    DimensionResult::new(Dimension::DamageProfile, status, detail)
}

/// Assess evidence completeness (spec §3.4). Deterministic
/// pure function; rows are returned in presentation order
/// (Missing by descending weight, then Partial, Inferred,
/// Complete, Unavailable — AC2.2).
pub fn assess_evidence(inputs: &EvidenceInputs) -> EvidenceAssessment {
    let identity = opponent_identity_result(inputs);
    let mut rows = vec![
        pilot_fit_result(inputs),
        combat_log_result(inputs),
        identity.clone(),
        opponent_fit_result(inputs, &identity),
        damage_profile_result(inputs),
    ];
    let mut earned_tenths: i64 = 0;
    let mut available: i64 = 0;
    let mut capped = false;
    for row in &rows {
        if row.status == EvidenceStatus::Unavailable {
            capped = true;
            continue;
        }
        available += row.dimension.weight();
        earned_tenths += row.dimension.weight() * row.status.credit_tenths();
    }
    // round(100 * earned / available) in integer tenths.
    let score = if available <= 0 {
        0
    } else {
        (earned_tenths * 100 + available * 5) / (available * 10)
    };
    let rank = |status: EvidenceStatus| match status {
        EvidenceStatus::Missing => 0,
        EvidenceStatus::Partial => 1,
        EvidenceStatus::Inferred => 2,
        EvidenceStatus::Complete => 3,
        EvidenceStatus::Unavailable => 4,
    };
    rows.sort_by(|a, b| {
        rank(a.status)
            .cmp(&rank(b.status))
            .then(b.dimension.weight().cmp(&a.dimension.weight()))
    });
    let assessment = EvidenceAssessment {
        dimensions: rows,
        score_percent: score,
        band: EvidenceBand::from_score(score),
        capped,
    };
    tracing::info!(
        "[AAR] evidence assessed score={} band={} capped={}",
        assessment.score_percent,
        assessment.band.label(assessment.capped),
        assessment.capped
    );
    assessment
}

// ---------------------------------------------------------------------------
// Per-attacker defense matchup (spec §3.4)
// ---------------------------------------------------------------------------

/// One defense layer: raw HP plus resist percentages in
/// canonical damage order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DefenseLayer {
    pub hp: f64,
    pub resists_percent: [f64; 4],
}

/// Pilot defense snapshot all attacker cards share (R4):
/// derive once, reuse for every comparison.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DefenseProfile {
    pub shield: DefenseLayer,
    pub armor: DefenseLayer,
    pub hull: DefenseLayer,
    /// Index of the tank layer (0 shield, 1 armor, 2 hull)
    /// the hole classification reads.
    pub tank_layer: usize,
}

impl DefenseProfile {
    pub fn layers(&self) -> [DefenseLayer; 3] {
        [self.shield, self.armor, self.hull]
    }

    fn is_usable(&self) -> bool {
        self.layers().iter().all(|layer| {
            layer.hp.is_finite()
                && layer.hp >= 0.0
                && layer
                    .resists_percent
                    .iter()
                    .all(|r| r.is_finite() && (0.0..=100.0).contains(r))
        }) && self.layers().iter().map(|l| l.hp).sum::<f64>() > 0.0
    }
}

/// Resist classification for one damage type on the tank
/// layer (hole branch has precedence, spec §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResistClass {
    Hole,
    Neutral,
    Strong,
}

impl ResistClass {
    pub fn label(&self) -> &'static str {
        match self {
            ResistClass::Hole => "Resist hole",
            ResistClass::Neutral => "Neutral",
            ResistClass::Strong => "Strong resist",
        }
    }
}

/// Classify each damage type on `layer`: hole when the
/// resist is at most 20% or at least 5 points under the
/// layer mean; strong when at least 5 points over it.
pub fn resist_assessment(layer: &DefenseLayer) -> [ResistClass; 4] {
    let mean = layer.resists_percent.iter().sum::<f64>() / 4.0;
    let mut out = [ResistClass::Neutral; 4];
    for (index, resist) in layer.resists_percent.iter().enumerate() {
        out[index] = if *resist <= 20.0 || *resist <= mean - 5.0 {
            ResistClass::Hole
        } else if *resist >= mean + 5.0 {
            ResistClass::Strong
        } else {
            ResistClass::Neutral
        };
    }
    out
}

/// Layered EHP against a normalized four-type profile
/// (fractions summing to 1). Returns `(total, per_layer)`.
/// The shared-engine finite fallback applies per layer:
/// when the weighted pass-through `q <= 0`, EHP is the
/// raw HP and the caller must label it a calculation
/// limitation, never invulnerability (R13).
pub fn ehp_against(profile: &DefenseProfile, fractions: [f64; 4]) -> Option<(f64, [f64; 3])> {
    if !profile.is_usable() || fractions.iter().any(|f| !f.is_finite() || *f < 0.0) {
        return None;
    }
    let sum: f64 = fractions.iter().sum();
    if sum <= 0.0 {
        return None;
    }
    let mut per_layer = [0.0f64; 3];
    for (index, layer) in profile.layers().iter().enumerate() {
        let q: f64 = (0..4)
            .map(|t| (fractions[t] / sum) * (1.0 - layer.resists_percent[t] / 100.0))
            .sum();
        per_layer[index] = if q > 0.0 { layer.hp / q } else { layer.hp };
    }
    Some((per_layer.iter().sum(), per_layer))
}

/// One attacker's matchup against the pilot defense.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchupResult {
    pub attacker_name: String,
    /// Normalized typed split (fractions of typed damage).
    pub fractions: [f64; 4],
    pub typed_tenths: Tenths,
    pub total_tenths: Tenths,
    /// Coverage: typed share of this actor's damage.
    pub coverage_percent: i64,
    pub ehp_total: Option<f64>,
    pub ehp_per_layer: Option<[f64; 3]>,
    /// Highest-pressure damage type index, when computable.
    pub primary_hole: Option<usize>,
    pub resist_classes: [ResistClass; 4],
}

/// Build one attacker's matchup from its canonical typed
/// vector. Fractions normalize over typed damage only
/// (R11); zero typed damage yields no percentages, no
/// EHP, and no hole (R6) — the UI shows the unresolved
/// card instead.
pub fn attacker_matchup(
    attacker_name: &str,
    typed_tenths: [Tenths; 4],
    total_tenths: Tenths,
    defense: Option<&DefenseProfile>,
) -> MatchupResult {
    let typed_total: Tenths = typed_tenths.iter().sum();
    let coverage_percent = if total_tenths > 0 {
        ((i128::from(typed_total.max(0)) * 100) / i128::from(total_tenths)) as i64
    } else {
        0
    };
    let fractions = if typed_total > 0 {
        let denom = typed_total as f64;
        [
            typed_tenths[0] as f64 / denom,
            typed_tenths[1] as f64 / denom,
            typed_tenths[2] as f64 / denom,
            typed_tenths[3] as f64 / denom,
        ]
    } else {
        [0.0; 4]
    };
    let (ehp_total, ehp_per_layer, primary_hole, resist_classes) = match defense {
        Some(profile) if typed_total > 0 => {
            let ehp = ehp_against(profile, fractions);
            let tank = profile.layers()[profile.tank_layer.min(2)];
            let classes = resist_assessment(&tank);
            // Hole pressure: share of pass-through damage.
            let weights: [f64; 4] = [
                fractions[0] * (1.0 - tank.resists_percent[0] / 100.0),
                fractions[1] * (1.0 - tank.resists_percent[1] / 100.0),
                fractions[2] * (1.0 - tank.resists_percent[2] / 100.0),
                fractions[3] * (1.0 - tank.resists_percent[3] / 100.0),
            ];
            let hole = (0..4)
                .filter(|t| classes[*t] == ResistClass::Hole)
                .max_by(|a, b| {
                    weights[*a]
                        .partial_cmp(&weights[*b])
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            (
                ehp.map(|(total, _)| total),
                ehp.map(|(_, layers)| layers),
                hole,
                classes,
            )
        }
        Some(profile) => (
            None,
            None,
            None,
            resist_assessment(&profile.layers()[profile.tank_layer.min(2)]),
        ),
        None => (None, None, None, [ResistClass::Neutral; 4]),
    };
    tracing::debug!(
        "[AAR] matchup built attacker name={} typed_tenths={} coverage_percent={}",
        attacker_name,
        typed_total,
        coverage_percent
    );
    MatchupResult {
        attacker_name: attacker_name.to_string(),
        fractions,
        typed_tenths: typed_total,
        total_tenths,
        coverage_percent,
        ehp_total,
        ehp_per_layer,
        primary_hole,
        resist_classes,
    }
}

// ---------------------------------------------------------------------------
// Fit comparison + BOM (spec §4.3, §6)
// ---------------------------------------------------------------------------

/// Inventory group for diff/BOM purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InventoryGroup {
    High,
    Medium,
    Low,
    Rig,
    Subsystem,
    Drone,
    Fighter,
    Cargo,
    Other,
}

impl InventoryGroup {
    pub fn label(&self) -> &'static str {
        match self {
            InventoryGroup::High => "High",
            InventoryGroup::Medium => "Mid",
            InventoryGroup::Low => "Low",
            InventoryGroup::Rig => "Rigs",
            InventoryGroup::Subsystem => "Subsystems",
            InventoryGroup::Drone => "Drones",
            InventoryGroup::Fighter => "Fighters",
            InventoryGroup::Cargo => "Cargo",
            InventoryGroup::Other => "Other",
        }
    }
}

/// One physical inventory line: exact type, quantity, and
/// configuration (loaded charge, module state label).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryItem {
    pub type_id: i64,
    pub name: String,
    pub group: InventoryGroup,
    pub quantity: i64,
    pub charge_name: Option<String>,
    pub state_label: String,
}

/// An immutable comparison inventory (one source role's
/// copied fit). `complete` records whether the source
/// claims a full inventory; incomplete baselines make the
/// Changes BOM a qualified, incomplete list (§6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FitInventory {
    pub hull_type_id: i64,
    pub hull_name: String,
    pub fit_name: String,
    pub items: Vec<InventoryItem>,
    pub complete: bool,
}

impl FitInventory {
    pub fn from_imported(fitting: &ImportedFitting, complete: bool) -> Self {
        let items = fitting
            .items
            .iter()
            .map(|item| InventoryItem {
                type_id: item.type_id,
                name: item.name.clone(),
                group: match item.section {
                    ImportSection::High => InventoryGroup::High,
                    ImportSection::Medium => InventoryGroup::Medium,
                    ImportSection::Low => InventoryGroup::Low,
                    ImportSection::Rig => InventoryGroup::Rig,
                    ImportSection::Subsystem => InventoryGroup::Subsystem,
                    ImportSection::Drones => InventoryGroup::Drone,
                    ImportSection::Fighters => InventoryGroup::Fighter,
                    ImportSection::Cargo => InventoryGroup::Cargo,
                },
                quantity: item.quantity,
                charge_name: item.charge.as_ref().map(|charge| charge.name.clone()),
                state_label: "Online".to_string(),
            })
            .collect();
        Self {
            hull_type_id: fitting.ship_type_id,
            hull_name: fitting.ship_name.clone(),
            fit_name: fitting.name.clone(),
            items,
            complete,
        }
    }

    /// Physical counts per exact type, hull included once,
    /// aggregated across groups before any subtraction so a
    /// module moved from cargo to a slot never buys twice
    /// (§6.1).
    pub fn physical_counts(&self) -> HashMap<i64, i64> {
        let mut counts: HashMap<i64, i64> = HashMap::new();
        *counts.entry(self.hull_type_id).or_insert(0) += 1;
        for item in &self.items {
            *counts.entry(item.type_id).or_insert(0) += item.quantity.max(0);
        }
        counts
    }

    fn name_for(&self, type_id: i64) -> String {
        if type_id == self.hull_type_id {
            return self.hull_name.clone();
        }
        self.items
            .iter()
            .find(|item| item.type_id == type_id)
            .map(|item| item.name.clone())
            .unwrap_or_else(|| "Unknown Item".to_string())
    }

    /// Deterministic EFT text for this inventory (AI
    /// coaching baseline, #641 repair): canonical header,
    /// fitted groups in Low/Mid/High/Rig/Subsystem order
    /// with one line per fitted copy (`Module, Charge`
    /// when a charge is recorded), then bay/cargo stacks
    /// as `Name xN`. Names only — the same display names
    /// the inventory already carries — so
    /// `parse_import` round-trips it against the bundled
    /// catalogue.
    pub fn to_eft(&self) -> String {
        let mut out = format!("[{}, {}]\n", self.hull_name, self.fit_name);
        let fitted = [
            InventoryGroup::Low,
            InventoryGroup::Medium,
            InventoryGroup::High,
            InventoryGroup::Rig,
            InventoryGroup::Subsystem,
        ];
        let stacked = [
            InventoryGroup::Drone,
            InventoryGroup::Fighter,
            InventoryGroup::Cargo,
            InventoryGroup::Other,
        ];
        let mut wrote_group = false;
        for group in fitted.into_iter().chain(stacked) {
            let rows: Vec<&InventoryItem> = self
                .items
                .iter()
                .filter(|item| item.group == group)
                .collect();
            if rows.is_empty() {
                continue;
            }
            if wrote_group {
                out.push('\n');
            }
            wrote_group = true;
            for item in rows {
                if fitted.contains(&group) {
                    for _ in 0..item.quantity.max(1) {
                        match &item.charge_name {
                            Some(charge) if !charge.is_empty() => {
                                out.push_str(&format!("{}, {}\n", item.name, charge));
                            }
                            _ => out.push_str(&format!("{}\n", item.name)),
                        }
                    }
                } else if item.quantity > 1 {
                    out.push_str(&format!("{} x{}\n", item.name, item.quantity));
                } else {
                    out.push_str(&format!("{}\n", item.name));
                }
            }
        }
        out
    }
}

/// Which materials question the BOM answers (§6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BomMode {
    #[default]
    Changes,
    FullReplacement,
}

impl BomMode {
    pub fn label(&self) -> &'static str {
        match self {
            BomMode::Changes => "Changes from baseline",
            BomMode::FullReplacement => "Full replacement",
        }
    }
}

/// One required-item line with its cached-spares shortfall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BomLine {
    pub type_id: i64,
    pub name: String,
    pub required: i64,
    /// `max(0, required - eligible spares)`; spares are
    /// hangar stock only, never baseline equipment.
    pub shortfall: i64,
}

/// A same-type configuration difference (charge or state),
/// visible in the diff but never a purchase by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigChange {
    pub name: String,
    pub detail: String,
}

/// The deterministic comparison result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BomDiff {
    pub mode: BomMode,
    pub required: Vec<BomLine>,
    /// Types the target drops (Changes mode; informational,
    /// never resale credit).
    pub removals: Vec<(String, i64)>,
    pub config_changes: Vec<ConfigChange>,
    /// True when either inventory is incomplete, so the
    /// change list must be read as qualified (§6.1).
    pub incomplete: bool,
    pub different_hulls: bool,
}

/// Multiset BOM diff of `target` against `baseline`.
///
/// - `Changes`: positive target-minus-baseline physical
///   counts per exact type (hull included when it differs).
/// - `FullReplacement`: every target item including one
///   hull, with no baseline credit at all.
/// - `hangar_spares` (eligible loose stock by type) only
///   ever reduces `shortfall`; it is structurally excluded
///   from the baseline, so spares can never make a lost
///   fit look owned. Baseline equipment and spare credit
///   stay disjoint by construction.
pub fn bom_diff(
    baseline: &FitInventory,
    target: &FitInventory,
    mode: BomMode,
    hangar_spares: &HashMap<i64, i64>,
) -> BomDiff {
    let target_counts = target.physical_counts();
    let baseline_counts = baseline.physical_counts();
    let mut required_counts: Vec<(i64, i64)> = Vec::new();
    let mut removals: Vec<(String, i64)> = Vec::new();
    match mode {
        BomMode::FullReplacement => {
            for (type_id, count) in &target_counts {
                if *count > 0 {
                    required_counts.push((*type_id, *count));
                }
            }
        }
        BomMode::Changes => {
            for (type_id, count) in &target_counts {
                let base = baseline_counts.get(type_id).copied().unwrap_or(0);
                if count > &base {
                    required_counts.push((*type_id, count - base));
                }
            }
            for (type_id, count) in &baseline_counts {
                let next = target_counts.get(type_id).copied().unwrap_or(0);
                if count > &next {
                    removals.push((baseline.name_for(*type_id), count - next));
                }
            }
        }
    }
    // Deterministic presentation: name, then type id.
    required_counts.sort_by(|a, b| {
        target
            .name_for(a.0)
            .cmp(&target.name_for(b.0))
            .then(a.0.cmp(&b.0))
    });
    removals.sort();
    let required = required_counts
        .into_iter()
        .map(|(type_id, required)| {
            let spares = hangar_spares.get(&type_id).copied().unwrap_or(0).max(0);
            BomLine {
                type_id,
                name: target.name_for(type_id),
                required,
                shortfall: (required - spares).max(0),
            }
        })
        .collect();

    // Configuration changes: same type on both sides whose
    // recorded charge/state multisets differ (exact
    // occurrences cancel first, §4.3 step 1–2).
    let configs = |fit: &FitInventory| -> HashMap<i64, Vec<String>> {
        let mut map: HashMap<i64, Vec<String>> = HashMap::new();
        for item in &fit.items {
            map.entry(item.type_id).or_default().push(format!(
                "{}|{}",
                item.state_label,
                item.charge_name.as_deref().unwrap_or("")
            ));
        }
        for values in map.values_mut() {
            values.sort();
        }
        map
    };
    let (base_configs, target_configs) = (configs(baseline), configs(target));
    let mut config_changes: Vec<ConfigChange> = Vec::new();
    for (type_id, target_values) in &target_configs {
        if let Some(base_values) = base_configs.get(type_id) {
            // Cancel exact matching occurrences first
            // (§4.3): leftovers on ONE side only are a pure
            // quantity change (already a required/removal
            // line), never a configuration change. A
            // ConfigChange needs unmatched occurrences on
            // BOTH sides — some fitted copy actually
            // changed charge or state.
            let mut base_left: Vec<&String> = base_values.iter().collect();
            let mut target_left: Vec<&String> = Vec::new();
            for value in target_values {
                if let Some(pos) = base_left.iter().position(|base| *base == value) {
                    base_left.remove(pos);
                } else {
                    target_left.push(value);
                }
            }
            if !base_left.is_empty() && !target_left.is_empty() {
                config_changes.push(ConfigChange {
                    name: target.name_for(*type_id),
                    detail: format!(
                        "configuration differs ({} recorded vs {} recorded)",
                        base_values.len(),
                        target_values.len()
                    ),
                });
            }
        }
    }
    config_changes.sort_by(|a, b| a.name.cmp(&b.name));

    let diff = BomDiff {
        mode,
        required,
        removals,
        config_changes,
        incomplete: !baseline.complete || !target.complete,
        different_hulls: baseline.hull_type_id != target.hull_type_id,
    };
    tracing::info!(
        "[AAR] bom diff mode={} required_lines={} removals={} incomplete={}",
        diff.mode.label(),
        diff.required.len(),
        diff.removals.len(),
        diff.incomplete
    );
    diff
}
