//! Equinox fuel clocks: Upwell reported-expiry severity,
//! Metenox dual-input endurance, and Skyhook countdowns
//! (corporation-module.md §4.4, card #649).
//!
//! Three sources stay three fields and never collapse into one
//! another: the ESI-reported `fuel_expires` (the only live
//! depletion countdown), the observed fuel bay (dated asset
//! quantities), and the modeled burn (dated stock capacity,
//! never a new clock). All endurance math is exact integer-
//! second arithmetic — no `f64` division anywhere.

use crate::esi::models::{AssetItem, CorpStructure};

use super::parse_esi_instant;

/// Metenox Moon Drill burn rates (spec §4.4, SDE type 82941):
/// 5 fuel blocks/hour and 150 Magmatic Gas/hour.
pub const METENOX_BLOCKS_PER_HOUR: i64 = 5;
pub const METENOX_GAS_PER_HOUR: i64 = 150;
/// Metenox built-in service/structure type id (spec §4.4).
pub const METENOX_TYPE_ID: i64 = 82941;
/// Standard fuel-block type ids summed into one block count
/// (Nitrogen/Hydrogen/Helium/Oxygen; spec §4.4).
pub const FUEL_BLOCK_TYPE_IDS: [i64; 4] = [4051, 4246, 4247, 4312];
/// Magmatic Gas SDE type id. Gas is matched by this id only:
/// the resolved English name is never load-bearing, so a live
/// Metenox reads correctly before names resolve (review P2-4).
pub const MAGMATIC_GAS_TYPE_ID: i64 = 81143;

/// Whether a structure is a Metenox Moon Drill. The type id is
/// primary; the resolved display name is a secondary signal
/// because the supporting SDE type is unpublished (spec §4.4).
pub fn is_metenox(structure: &CorpStructure) -> bool {
    structure.type_id == METENOX_TYPE_ID
        || structure
            .reported_name()
            .is_some_and(|name| name.contains("Metenox"))
}

/// Reported-expiry severity (spec R22). Thresholds use the
/// unrounded remaining duration; missing expiry is Unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FuelSeverity {
    ReportedExpiryPassed,
    Critical,
    Low,
    Normal,
    Unknown,
}

impl FuelSeverity {
    pub fn label(&self) -> &'static str {
        match self {
            FuelSeverity::ReportedExpiryPassed => "Reported expiry passed",
            FuelSeverity::Critical => "Critical",
            FuelSeverity::Low => "Low",
            FuelSeverity::Normal => "Normal",
            FuelSeverity::Unknown => "Unknown",
        }
    }

    /// Sort rank: passed, Critical, Low, Normal, Unknown.
    pub fn rank(&self) -> u8 {
        match self {
            FuelSeverity::ReportedExpiryPassed => 0,
            FuelSeverity::Critical => 1,
            FuelSeverity::Low => 2,
            FuelSeverity::Normal => 3,
            FuelSeverity::Unknown => 4,
        }
    }
}

/// Severity from seconds remaining until the REPORTED expiry.
/// Exact 72h is Low, exact 24h is Critical, exact zero is
/// passed (spec §4.4). A passed expiry is an estimate, never
/// "out of fuel confirmed".
pub fn fuel_severity(remaining_seconds: Option<i64>) -> FuelSeverity {
    match remaining_seconds {
        None => FuelSeverity::Unknown,
        Some(remaining) if remaining <= 0 => FuelSeverity::ReportedExpiryPassed,
        Some(remaining) if remaining <= 24 * 3_600 => FuelSeverity::Critical,
        Some(remaining) if remaining <= 72 * 3_600 => FuelSeverity::Low,
        Some(_) => FuelSeverity::Normal,
    }
}

/// The three distinct fuel fields for one structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureFuelView {
    /// ESI-reported depletion instant (unix seconds), the only
    /// live countdown. `None` when ESI reported none.
    pub reported_fuel_expires_at: Option<i64>,
    /// Seconds until `reported_fuel_expires_at` at `now`.
    pub reported_remaining_seconds: Option<i64>,
    pub severity: FuelSeverity,
    /// Observed fuel-bay quantities, only from a qualifying
    /// `StructureFuel` asset observation (see `FuelBay`).
    pub observed_bay: FuelBay,
    /// Modeled endurance over the observed bay, when a rate
    /// qualifies. Dated stock capacity, never a countdown.
    pub modeled: Option<ModeledEndurance>,
}

/// Observed bay state. Absent rows are Unavailable, never zero;
/// an explicit zero quantity is a real empty bay (R20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BayStock {
    #[default]
    Unavailable,
    Observed(i64),
}

impl BayStock {
    pub fn observed(&self) -> Option<i64> {
        match self {
            BayStock::Unavailable => None,
            BayStock::Observed(quantity) => Some(*quantity),
        }
    }
}

/// Observed structure fuel bay: summed standard blocks plus
/// Magmatic Gas, each on the asset observation's own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FuelBay {
    pub fuel_blocks: BayStock,
    pub magmatic_gas: BayStock,
    /// Unix seconds of the asset observation (0 when none).
    pub observed_at: i64,
}

/// Extract the qualifying fuel bay for one structure from a
/// complete asset snapshot. Only rows DIRECTLY located at the
/// structure with the `StructureFuel` flag qualify: hangar
/// reserve, nested containers, and ship fuel never become
/// structure fuel (R20). Negative quantities are unknown
/// markers (§4.3) and disqualify that resource's total rather
/// than flipping positive. Magmatic Gas is matched by SDE
/// type id ([`MAGMATIC_GAS_TYPE_ID`]) only; unknown resources
/// are ignored here, never added to the block count.
pub fn observed_fuel_bay(assets: &[AssetItem], structure_id: i64, observed_at: i64) -> FuelBay {
    let mut blocks: Option<i64> = None;
    let mut gas: Option<i64> = None;
    let mut blocks_unknown = false;
    let mut gas_unknown = false;
    for row in assets {
        if row.location_id != structure_id
            || row.location_type != "structure"
            || row.location_flag != "StructureFuel"
        {
            continue;
        }
        if FUEL_BLOCK_TYPE_IDS.contains(&row.type_id) {
            if row.quantity < 0 {
                blocks_unknown = true;
            } else {
                blocks = Some(blocks.unwrap_or(0).saturating_add(row.quantity));
            }
        } else if row.type_id == MAGMATIC_GAS_TYPE_ID {
            if row.quantity < 0 {
                gas_unknown = true;
            } else {
                gas = Some(gas.unwrap_or(0).saturating_add(row.quantity));
            }
        }
    }
    FuelBay {
        fuel_blocks: if blocks_unknown {
            BayStock::Unavailable
        } else {
            blocks.map_or(BayStock::Unavailable, BayStock::Observed)
        },
        magmatic_gas: if gas_unknown {
            BayStock::Unavailable
        } else {
            gas.map_or(BayStock::Unavailable, BayStock::Observed)
        },
        observed_at,
    }
}

/// Which input exhausts a Metenox first. Unobserved gas is
/// never a zero bottleneck and never infinite: it badges
/// `Hangar Stock Required` while the block endurance still
/// shows on its own terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bottleneck {
    FuelBlocks,
    MagmaticGas,
    HangarStockRequired,
    NotModeled,
}

impl Bottleneck {
    pub fn label(&self) -> &'static str {
        match self {
            Bottleneck::FuelBlocks => "Fuel blocks",
            Bottleneck::MagmaticGas => "Magmatic gas",
            Bottleneck::HangarStockRequired => "Hangar stock required",
            Bottleneck::NotModeled => "Not modeled",
        }
    }
}

/// Dated stock-capacity estimate: how long the OBSERVED stock
/// lasts at a constant modeled rate. Anchored at the quantity
/// observation time; reopening an hour later leaves the same
/// dated endurance (spec §4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeledEndurance {
    pub bottleneck: Bottleneck,
    /// Endurance in whole seconds at the observation instant.
    /// `None` when no complete input pair qualifies (zero rate
    /// and unobserved stock are never infinite measured uptime).
    pub endurance_seconds: Option<i64>,
    /// Per-input endurances, each on the same exact math.
    pub fuel_blocks_seconds: Option<i64>,
    pub magmatic_gas_seconds: Option<i64>,
    /// Unix seconds of the quantity observation.
    pub observed_at: i64,
}

/// Exact endurance seconds for `quantity` units consumed at
/// `per_hour`: `quantity * 3600 / per_hour`, floored to whole
/// seconds in `i128` so no float rounding ever enters (§4.4).
/// A non-positive rate or a negative quantity qualifies
/// nothing; a known zero quantity is exactly zero seconds.
pub fn endurance_seconds(quantity: i64, per_hour: i64) -> Option<i64> {
    if quantity < 0 || per_hour <= 0 {
        return None;
    }
    let seconds = (i128::from(quantity) * 3_600) / i128::from(per_hour);
    i64::try_from(seconds).ok()
}

/// Metenox dual-input bottleneck:
/// `min(blocks / 5, gas / 150)` hours, computed as exact
/// integer seconds with the bottleneck named. Ties resolve to
/// fuel blocks deterministically.
pub fn metenox_endurance(bay: &FuelBay) -> ModeledEndurance {
    let blocks_seconds = bay
        .fuel_blocks
        .observed()
        .and_then(|quantity| endurance_seconds(quantity, METENOX_BLOCKS_PER_HOUR));
    let gas_seconds = bay
        .magmatic_gas
        .observed()
        .and_then(|quantity| endurance_seconds(quantity, METENOX_GAS_PER_HOUR));
    let (bottleneck, endurance) = match (blocks_seconds, gas_seconds) {
        (Some(blocks), Some(gas)) => {
            if blocks <= gas {
                (Bottleneck::FuelBlocks, Some(blocks))
            } else {
                (Bottleneck::MagmaticGas, Some(gas))
            }
        }
        // Gas unobserved: the block endurance stands alone,
        // badged — the missing input is neither zero nor infinite.
        (Some(blocks), None) => (Bottleneck::HangarStockRequired, Some(blocks)),
        // Blocks unobserved: no structure endurance claim at
        // all (review P2-4). The gas gauge still shows through
        // `magmatic_gas_seconds`; only the combined endurance
        // is `None`, symmetrically badged hangar-stock-required
        // because a required stock observation is missing.
        (None, Some(_gas)) => (Bottleneck::HangarStockRequired, None),
        (None, None) => (Bottleneck::NotModeled, None),
    };
    ModeledEndurance {
        bottleneck,
        endurance_seconds: endurance,
        fuel_blocks_seconds: blocks_seconds,
        magmatic_gas_seconds: gas_seconds,
        observed_at: bay.observed_at,
    }
}

/// Modeled endurance for an ordinary Upwell structure at an
/// explicit blocks/hour rate. A zero rate is "no modeled
/// consumption" (`None`), never infinite endurance (§4.4).
pub fn upwell_endurance(bay: &FuelBay, blocks_per_hour: i64) -> ModeledEndurance {
    let blocks_seconds = bay
        .fuel_blocks
        .observed()
        .and_then(|quantity| endurance_seconds(quantity, blocks_per_hour));
    ModeledEndurance {
        bottleneck: if blocks_seconds.is_some() {
            Bottleneck::FuelBlocks
        } else {
            Bottleneck::NotModeled
        },
        endurance_seconds: blocks_seconds,
        fuel_blocks_seconds: blocks_seconds,
        // Ordinary Upwell services consume no Magmatic Gas;
        // the gas dimension belongs to the Metenox model only.
        magmatic_gas_seconds: None,
        observed_at: bay.observed_at,
    }
}

/// Compose the three distinct fuel fields for one structure.
/// `modeled` is supplied by the caller (Metenox or a qualified
/// service model); the reported expiry is never replaced or
/// averaged with it.
pub fn structure_fuel_view(
    structure: &CorpStructure,
    bay: FuelBay,
    modeled: Option<ModeledEndurance>,
    now: i64,
) -> StructureFuelView {
    let reported = structure
        .fuel_expires
        .as_deref()
        .and_then(parse_esi_instant);
    let remaining = reported.map(|expires| expires - now);
    StructureFuelView {
        reported_fuel_expires_at: reported,
        reported_remaining_seconds: remaining,
        severity: fuel_severity(remaining),
        observed_bay: bay,
        modeled,
    }
}

/// Sort key for structure cards: severity, then earliest
/// reported expiry, then case-folded name (spec §6.4).
pub fn structure_sort_key(view: &StructureFuelView, display_name: &str) -> (u8, i64, String) {
    (
        view.severity.rank(),
        view.reported_fuel_expires_at.unwrap_or(i64::MAX),
        display_name.to_lowercase(),
    )
}

/// The reagent an Orbital Skyhook silo accumulates (Equinox):
/// Magmatic Gas on lava planets, Superionic Ice on ice
/// planets. A silo holds one kind; the kinds are never summed
/// together and never render under fuel labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SkyhookReagent {
    MagmaticGas,
    SuperionicIce,
}

impl SkyhookReagent {
    pub fn label(&self) -> &'static str {
        match self {
            SkyhookReagent::MagmaticGas => "Magmatic Gas",
            SkyhookReagent::SuperionicIce => "Superionic Ice",
        }
    }
}

/// One observed Orbital Skyhook (Equinox mechanics, card #649
/// repair): reagent silo stock split into mature (stealable /
/// collectable) and immature (still maturing) quantities, plus
/// the next theft vulnerability window instant. Skyhooks burn
/// no fuel and consume no Power/Workforce stock per hour —
/// Power and Workforce are Sovereignty Hub capacity
/// allocations, not depleting inventories — so there is
/// deliberately no per-hour rate, bottleneck, or endurance
/// here. Every quantity is `None` when unobserved; nothing is
/// derived from a structure name or type.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkyhookObservation {
    pub structure_id: i64,
    /// Reported display name (sanitized again at render).
    pub structure_name: String,
    pub reagent: SkyhookReagent,
    /// Mature silo stock (units), `None` when unobserved.
    pub mature_quantity: Option<i64>,
    /// Immature silo stock (units), `None` when unobserved.
    pub immature_quantity: Option<i64>,
    /// Instant the next theft vulnerability window opens,
    /// unix seconds; `None` when unreported.
    pub vulnerable_at: Option<i64>,
    pub observed_at: i64,
}

/// Derived Skyhook view: observed silo quantities passed
/// through verbatim (no burn math exists to apply) plus the
/// vulnerability countdown. Negative remaining means the
/// window instant has passed; unobserved stays `None`, never
/// zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkyhookClock {
    pub reagent: SkyhookReagent,
    pub mature_quantity: Option<i64>,
    pub immature_quantity: Option<i64>,
    /// Mature + immature when BOTH were observed; `None`
    /// otherwise (a partial total would invent stock).
    pub total_quantity: Option<i64>,
    pub vulnerability_remaining_seconds: Option<i64>,
    pub observed_at: i64,
}

impl SkyhookClock {
    /// Whether any silo stock was observed at all.
    pub fn has_stock(&self) -> bool {
        self.mature_quantity.is_some() || self.immature_quantity.is_some()
    }
}

pub fn skyhook_clock(observation: &SkyhookObservation, now: i64) -> SkyhookClock {
    let total = match (observation.mature_quantity, observation.immature_quantity) {
        (Some(mature), Some(immature)) => Some(mature.saturating_add(immature)),
        _ => None,
    };
    SkyhookClock {
        reagent: observation.reagent,
        mature_quantity: observation.mature_quantity,
        immature_quantity: observation.immature_quantity,
        total_quantity: total,
        vulnerability_remaining_seconds: observation.vulnerable_at.map(|at| at - now),
        observed_at: observation.observed_at,
    }
}

/// Resolved SDE type name of the Orbital Skyhook structure.
/// Live Skyhook detection compares the resolver's name for a
/// structure's `type_id` against this catalogue name; the
/// player-chosen structure name is never the signal.
pub const SKYHOOK_TYPE_NAME: &str = "Orbital Skyhook";

/// Whether a resolved type name identifies an Orbital Skyhook.
pub fn is_skyhook_type_name(resolved_type_name: &str) -> bool {
    resolved_type_name == SKYHOOK_TYPE_NAME
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000;

    fn bay(blocks: BayStock, gas: BayStock) -> FuelBay {
        FuelBay {
            fuel_blocks: blocks,
            magmatic_gas: gas,
            observed_at: T0,
        }
    }

    #[test]
    fn severity_thresholds_match_spec_exactly() {
        assert_eq!(fuel_severity(None), FuelSeverity::Unknown);
        assert_eq!(fuel_severity(Some(0)), FuelSeverity::ReportedExpiryPassed);
        assert_eq!(fuel_severity(Some(-1)), FuelSeverity::ReportedExpiryPassed);
        assert_eq!(fuel_severity(Some(1)), FuelSeverity::Critical);
        assert_eq!(fuel_severity(Some(24 * 3_600)), FuelSeverity::Critical);
        assert_eq!(fuel_severity(Some(24 * 3_600 + 1)), FuelSeverity::Low);
        assert_eq!(fuel_severity(Some(72 * 3_600)), FuelSeverity::Low);
        assert_eq!(fuel_severity(Some(72 * 3_600 + 1)), FuelSeverity::Normal);
    }

    #[test]
    fn metenox_bottleneck_covers_all_four_branches_exactly() {
        // Blocks bottleneck: 100 blocks / 5 = 20h; 9000 gas / 150 = 60h.
        let view = metenox_endurance(&bay(BayStock::Observed(100), BayStock::Observed(9_000)));
        assert_eq!(view.bottleneck, Bottleneck::FuelBlocks);
        assert_eq!(view.endurance_seconds, Some(20 * 3_600));
        assert_eq!(view.fuel_blocks_seconds, Some(72_000));
        assert_eq!(view.magmatic_gas_seconds, Some(216_000));

        // Gas bottleneck: 1000 blocks = 200h; 1500 gas = 10h.
        let view = metenox_endurance(&bay(BayStock::Observed(1_000), BayStock::Observed(1_500)));
        assert_eq!(view.bottleneck, Bottleneck::MagmaticGas);
        assert_eq!(view.endurance_seconds, Some(10 * 3_600));

        // Gas unobserved: block endurance stands, badged; the
        // missing input is neither a zero bottleneck (would
        // claim empty now) nor infinite (would claim uptime).
        let view = metenox_endurance(&bay(BayStock::Observed(100), BayStock::Unavailable));
        assert_eq!(view.bottleneck, Bottleneck::HangarStockRequired);
        assert_eq!(view.endurance_seconds, Some(72_000));
        assert_eq!(view.magmatic_gas_seconds, None);

        // Blocks unobserved, gas observed (review P2-4): no
        // combined endurance claim, but the gas gauge value is
        // preserved for display.
        let view = metenox_endurance(&bay(BayStock::Unavailable, BayStock::Observed(9_000)));
        assert_eq!(view.bottleneck, Bottleneck::HangarStockRequired);
        assert_eq!(
            view.endurance_seconds, None,
            "blocks unobserved means no structure endurance, consistently"
        );
        assert_eq!(view.fuel_blocks_seconds, None);
        assert_eq!(view.magmatic_gas_seconds, Some(216_000));

        // Nothing observed: not modeled, no endurance at all.
        let view = metenox_endurance(&bay(BayStock::Unavailable, BayStock::Unavailable));
        assert_eq!(view.bottleneck, Bottleneck::NotModeled);
        assert_eq!(view.endurance_seconds, None);

        // Exact tie resolves to fuel blocks deterministically:
        // 50 blocks = 10h and 1500 gas = 10h.
        let view = metenox_endurance(&bay(BayStock::Observed(50), BayStock::Observed(1_500)));
        assert_eq!(view.bottleneck, Bottleneck::FuelBlocks);
        assert_eq!(view.endurance_seconds, Some(36_000));

        // Known zero stock is exactly zero seconds (not missing).
        let view = metenox_endurance(&bay(BayStock::Observed(0), BayStock::Observed(150)));
        assert_eq!(view.bottleneck, Bottleneck::FuelBlocks);
        assert_eq!(view.endurance_seconds, Some(0));
    }

    #[test]
    fn endurance_math_is_exact_without_float_drift() {
        // 7 blocks at 5/h = 1.4h = 5040s exactly; a float path
        // (7.0/5.0 hours) cannot represent this cleanly.
        assert_eq!(endurance_seconds(7, 5), Some(5_040));
        // Trillion-scale stock: 1e12 blocks / 5 = 2e11 hours.
        assert_eq!(
            endurance_seconds(1_000_000_000_000, 5),
            Some(720_000_000_000_000)
        );
        assert_eq!(endurance_seconds(0, 5), Some(0));
        assert_eq!(endurance_seconds(10, 0), None, "zero rate models nothing");
        assert_eq!(endurance_seconds(-1, 5), None);
        let zero_rate = upwell_endurance(&bay(BayStock::Observed(10), BayStock::Unavailable), 0);
        assert_eq!(zero_rate.endurance_seconds, None);
        assert_eq!(zero_rate.bottleneck, Bottleneck::NotModeled);
    }

    #[test]
    fn reported_expiry_stays_distinct_from_modeled_endurance() {
        let structure = CorpStructure {
            structure_id: 42,
            fuel_expires: Some("2027-01-15T12:00:00Z".to_string()),
            ..Default::default()
        };
        let expires = parse_esi_instant("2027-01-15T12:00:00Z").expect("instant parses");
        let stock = bay(BayStock::Observed(100), BayStock::Unavailable);
        let modeled = metenox_endurance(&stock);
        let view = structure_fuel_view(&structure, stock, Some(modeled), expires - 90_000);
        assert_eq!(view.reported_fuel_expires_at, Some(expires));
        assert_eq!(view.reported_remaining_seconds, Some(90_000));
        assert_eq!(view.severity, FuelSeverity::Low);
        let modeled = view.modeled.expect("modeled branch kept");
        assert_eq!(modeled.endurance_seconds, Some(72_000));
        assert_eq!(modeled.observed_at, T0, "anchored at observation, not now");
        // A passed state timer invents nothing: missing expiry
        // is Unknown even with a full observed bay.
        let bare = structure_fuel_view(&CorpStructure::default(), stock, None, T0);
        assert_eq!(bare.severity, FuelSeverity::Unknown);
        assert_eq!(bare.reported_remaining_seconds, None);
    }

    #[test]
    fn fuel_bay_counts_only_direct_structure_fuel_rows() {
        let row = |type_id: i64, quantity: i64, flag: &str, location: i64| AssetItem {
            type_id,
            quantity,
            location_id: location,
            location_flag: flag.to_string(),
            location_type: "structure".to_string(),
            ..Default::default()
        };
        let assets = vec![
            row(4051, 40, "StructureFuel", 99),
            row(4247, 10, "StructureFuel", 99),
            row(4051, 500, "CorpSAG1", 99),     // hangar reserve: no
            row(4051, 500, "StructureFuel", 7), // another structure: no
            row(MAGMATIC_GAS_TYPE_ID, 300, "StructureFuel", 99), // gas by SDE id
            row(16275, 300, "StructureFuel", 99), // unrelated: ignored
        ];
        let bay = observed_fuel_bay(&assets, 99, T0);
        assert_eq!(bay.fuel_blocks, BayStock::Observed(50));
        assert_eq!(bay.magmatic_gas, BayStock::Observed(300));
        assert_eq!(bay.observed_at, T0);
        // The gas id is pinned: 81143, matched without any
        // resolved name (review P2-4).
        assert_eq!(MAGMATIC_GAS_TYPE_ID, 81143);
        // No qualifying rows: unavailable, not zero.
        let empty = observed_fuel_bay(&[], 99, T0);
        assert_eq!(empty.fuel_blocks, BayStock::Unavailable);
        // A negative quantity marker disqualifies the total.
        let bad = observed_fuel_bay(&[row(4051, -1, "StructureFuel", 99)], 99, T0);
        assert_eq!(bad.fuel_blocks, BayStock::Unavailable);
        // An explicit zero row is a real empty bay.
        let zero = observed_fuel_bay(&[row(4051, 0, "StructureFuel", 99)], 99, T0);
        assert_eq!(zero.fuel_blocks, BayStock::Observed(0));
        // Gas observed with blocks absent: the gas count is
        // carried, blocks stay unavailable (never zero).
        let gas_only = observed_fuel_bay(
            &[row(MAGMATIC_GAS_TYPE_ID, 750, "StructureFuel", 99)],
            99,
            T0,
        );
        assert_eq!(gas_only.fuel_blocks, BayStock::Unavailable);
        assert_eq!(gas_only.magmatic_gas, BayStock::Observed(750));
    }

    #[test]
    fn skyhook_reagent_stock_and_vulnerability_handle_edges_honestly() {
        // Equinox model (review P1-2): silo stock passes
        // through verbatim — Skyhooks burn nothing, so there
        // is no rate, bottleneck, or endurance to derive.
        let observation = SkyhookObservation {
            structure_id: 7,
            structure_name: "Demo Orbital Skyhook".to_string(),
            reagent: SkyhookReagent::MagmaticGas,
            mature_quantity: Some(4_200),
            immature_quantity: Some(1_800),
            vulnerable_at: Some(T0 + 3_600),
            observed_at: T0,
        };
        let clock = skyhook_clock(&observation, T0);
        assert_eq!(clock.reagent, SkyhookReagent::MagmaticGas);
        assert_eq!(clock.reagent.label(), "Magmatic Gas");
        assert_eq!(clock.mature_quantity, Some(4_200));
        assert_eq!(clock.immature_quantity, Some(1_800));
        assert_eq!(clock.total_quantity, Some(6_000));
        assert!(clock.has_stock());
        assert_eq!(clock.vulnerability_remaining_seconds, Some(3_600));
        // A passed window stays negative, never clamped.
        let passed = skyhook_clock(&observation, T0 + 3_660);
        assert_eq!(passed.vulnerability_remaining_seconds, Some(-60));
        // Partial stock: quantities stay separate and no total
        // is invented from one side alone.
        let partial = SkyhookObservation {
            immature_quantity: None,
            vulnerable_at: None,
            ..observation.clone()
        };
        let clock = skyhook_clock(&partial, T0);
        assert_eq!(clock.mature_quantity, Some(4_200));
        assert_eq!(clock.total_quantity, None);
        assert!(clock.has_stock());
        assert_eq!(clock.vulnerability_remaining_seconds, None);
        // Fully unobserved: nothing, in every field.
        let bare = SkyhookObservation {
            reagent: SkyhookReagent::SuperionicIce,
            mature_quantity: None,
            immature_quantity: None,
            vulnerable_at: None,
            ..observation
        };
        let clock = skyhook_clock(&bare, T0);
        assert_eq!(clock.reagent.label(), "Superionic Ice");
        assert!(!clock.has_stock());
        assert_eq!(clock.total_quantity, None);
        assert_eq!(clock.vulnerability_remaining_seconds, None);
        // Detection is by resolved catalogue type name only.
        assert!(is_skyhook_type_name("Orbital Skyhook"));
        assert!(!is_skyhook_type_name("Unknown Item"));
        assert!(!is_skyhook_type_name("Astrahus"));
    }
}
