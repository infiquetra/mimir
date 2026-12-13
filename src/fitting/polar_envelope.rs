//! Pure turret and missile damage-application math for the
//! polar envelope canvas (#640).
//!
//! This module is the single source of truth for two EVE
//! formulas. The WGSL fragment shader in
//! `src/ui/shaders/polar_envelope.wgsl` evaluates exactly
//! these expressions per pixel; the CPU grid here evaluates
//! them per cell for the headless fallback and for tests.
//! Parity contract (each CPU line maps to the named WGSL
//! helper):
//!
//! - [`turret_chance_to_hit`] <-> `turret_chance_to_hit`:
//!   `0.5 ^ (((angular * signature_resolution) / (tracking *
//!   target_sig))^2 + (max(0, dist - optimal) / falloff)^2)`,
//!   computed as `exp2(-(tracking_term + range_term))` on
//!   both sides.
//! - [`expected_hit_multiplier`] <->
//!   `expected_hit_multiplier`: EVE rolls one uniform `r` in
//!   `[0, 1)` per shot; the shot hits when `r < chance`, a
//!   roll below `0.01` is a wrecking hit at 300% damage, and
//!   every other hit scales as `r + 0.49` (50% glancing up
//!   to 149%). The expected multiplier is the closed-form
//!   integral of that model: `3 * c` below `c = 0.01`, else
//!   `0.03 + (c^2 - 0.01^2) / 2 + 0.49 * (c - 0.01)`. At a
//!   100% hit chance it is 1.01505.
//! - [`missile_application`] <-> `missile_application`:
//!   `min(1, min(sig / explosion_radius, ((explosion_velocity
//!   * sig) / (explosion_radius * max(velocity, 1e-3)))^drf))`.
//!     Distances beyond the missile's flight range apply 0.
//!
//! Parameter sources are base (unmodified) dogma values
//! only, following the [`crate::fitting::dps`] precedent:
//! skills, ammo range modifiers, hull bonuses, and implants
//! are never applied, and the UI discloses that. Turret
//! values come from the fitted module type (attributes 54
//! `maxRange`, 158 `falloff`, 160 `trackingSpeed`, 620
//! `signatureResolution`); missile values come from the
//! paired charge type (653 `aoeVelocity`, 654
//! `aoeCloudSize`, 1353 `aoeDamageReductionFactor`, flight
//! range from 37 `maxVelocity` times 281 `flightTime` in
//! seconds). A weapon whose values cannot be grounded in
//! the bundled data is counted as excluded, never guessed.
//! Missile options exist only on the charge-pairing surface
//! (an imported draft recording loaded charges), exactly
//! like launcher DPS: a saved fitting records no loaded
//! charge per launcher, so none is inferred from cargo.
//!
//! The module is pure computation — no egui, no state, no
//! network, no database — and logs nothing: it runs at
//! render cadence, so per-frame `[FITTING]` logging would
//! spam the log; the canvas logs its mode once per change.

use std::collections::{HashMap, HashSet};

use crate::esi::models::CharacterFitting;
use crate::fitting::dogma_catalogue::DogmaCatalogue;
use crate::fitting::eft::{ImportSection, ImportedFitting};
use crate::names::fitting_types::FittingTypes;

/// Dogma 54 `maxRange`: turret optimal range, metres.
pub const ATTR_MAX_RANGE: i64 = 54;
/// Dogma 158 `falloff`: turret falloff range, metres.
pub const ATTR_FALLOFF: i64 = 158;
/// Dogma 160 `trackingSpeed`: turret tracking, in the SDE's
/// signature-resolution-scaled units (the in-game display
/// divides by the 40,000 small-turret resolution).
pub const ATTR_TRACKING_SPEED: i64 = 160;
/// Dogma 620 `signatureResolution`: turret signature
/// resolution. Every bundled turret that carries 620
/// carries 40,000 (verified against `assets/sde/dogma.json`
/// for the `turretFitted` types in `fitting_types.json`),
/// so no small/medium/large split exists in this data.
pub const ATTR_SIGNATURE_RESOLUTION: i64 = 620;
/// Dogma 37 `maxVelocity`: missile flight velocity, m/s.
pub const ATTR_MISSILE_VELOCITY: i64 = 37;
/// Dogma 281 `flightTime`: missile flight time, milliseconds.
pub const ATTR_FLIGHT_TIME: i64 = 281;
/// Dogma 653 `aoeVelocity`: missile explosion velocity, m/s.
pub const ATTR_EXPLOSION_VELOCITY: i64 = 653;
/// Dogma 654 `aoeCloudSize`: missile explosion radius, m.
pub const ATTR_EXPLOSION_RADIUS: i64 = 654;
/// Dogma 1353 `aoeDamageReductionFactor`: missile DRF exponent.
pub const ATTR_DAMAGE_REDUCTION_FACTOR: i64 = 1353;

/// Grid resolution on both axes (64x64 cells).
pub const GRID_CELLS: usize = 64;
/// Transversal (turrets) / target velocity (missiles) axis
/// ceiling, m/s. Covers interceptor speeds; the envelope is
/// flat zero long before this for most hulls.
pub const DEFAULT_MAX_TRANSVERSAL_MS: f64 = 3000.0;

/// Base turret parameters for one fitted module type.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurretParams {
    pub tracking: f64,
    pub signature_resolution: f64,
    pub optimal_m: f64,
    pub falloff_m: f64,
}

/// Base missile parameters for one loaded charge type.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MissileParams {
    pub explosion_radius_m: f64,
    pub explosion_velocity_ms: f64,
    pub damage_reduction_factor: f64,
    /// Flight range ceiling (`velocity * flight_time`), m.
    pub max_range_m: f64,
}

/// One weapon's application parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WeaponParams {
    Turret(TurretParams),
    Missile(MissileParams),
}

impl WeaponParams {
    /// Range-axis ceiling for the grid and shader, metres:
    /// turrets show out to optimal plus two falloffs (hit
    /// chance there is at most `0.5^4` from range alone);
    /// missiles show their flight range. Floored at 1 km so
    /// a degenerate weapon never divides by zero.
    pub fn axis_max_range_m(&self) -> f64 {
        let raw = match self {
            WeaponParams::Turret(p) => p.optimal_m + 2.0 * p.falloff_m,
            WeaponParams::Missile(p) => p.max_range_m,
        };
        if raw.is_finite() && raw > 1000.0 {
            raw
        } else {
            1000.0
        }
    }
}

/// One selectable weapon on the fitting. Names are resolved
/// by the UI from the type ids; this pure layer never names.
#[derive(Debug, Clone, PartialEq)]
pub struct WeaponOption {
    /// First fitted flag carrying this weapon (`HiSlot0`...).
    pub flag: String,
    pub module_type_id: i64,
    /// Paired charge type for launchers; turrets carry the
    /// recorded charge when the draft has one (display only —
    /// turret math here is charge-independent at base values).
    pub charge_type_id: Option<i64>,
    pub params: WeaponParams,
}

/// Weapon options for one fitting plus the honest gap count.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WeaponOptions {
    pub options: Vec<WeaponOption>,
    /// Fitted turrets/launchers whose application values the
    /// bundled data cannot ground (missing dogma attributes,
    /// or a launcher with no recorded charge). Never guessed.
    pub excluded_weapons: usize,
    /// Fitted launchers skipped solely because this surface
    /// records no loaded charge (saved fittings). The UI
    /// explains the pairing requirement instead of inferring.
    pub unloaded_launchers: usize,
}

/// Finite, non-negative clamp shared by every formula entry:
/// a non-finite input reads as 0 rather than poisoning the
/// grid or the shader with NaN.
fn sane(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

/// EVE turret chance to hit. `angular_rad_s` is the target's
/// angular velocity as seen from the shooter; callers derive
/// it as `transversal / distance`. Mirrors WGSL
/// `turret_chance_to_hit` term for term.
pub fn turret_chance_to_hit(
    params: &TurretParams,
    distance_m: f64,
    angular_rad_s: f64,
    target_sig_radius_m: f64,
) -> f64 {
    let tracking_denom = sane(params.tracking) * sane(target_sig_radius_m);
    let tracking_term = if tracking_denom > 0.0 {
        let ratio = (sane(angular_rad_s) * sane(params.signature_resolution)) / tracking_denom;
        ratio * ratio
    } else if sane(angular_rad_s) > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };
    let over_optimal = (sane(distance_m) - sane(params.optimal_m)).max(0.0);
    let range_term = if sane(params.falloff_m) > 0.0 {
        let ratio = over_optimal / params.falloff_m;
        ratio * ratio
    } else if over_optimal > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };
    let chance = (-(tracking_term + range_term)).exp2();
    if chance.is_finite() {
        chance.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Expected damage multiplier for one shot at `chance_to_hit`,
/// averaging EVE's hit-quality roll (see module docs).
/// Mirrors WGSL `expected_hit_multiplier`.
pub fn expected_hit_multiplier(chance_to_hit: f64) -> f64 {
    let c = if chance_to_hit.is_finite() {
        chance_to_hit.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if c <= 0.0 {
        0.0
    } else if c < 0.01 {
        // Every hit is below the 0.01 roll line: all wrecking.
        3.0 * c
    } else {
        0.03 + (c * c - 0.0001) / 2.0 + 0.49 * (c - 0.01)
    }
}

/// Expected turret damage application (hit quality included).
pub fn turret_application(
    params: &TurretParams,
    distance_m: f64,
    angular_rad_s: f64,
    target_sig_radius_m: f64,
) -> f64 {
    expected_hit_multiplier(turret_chance_to_hit(
        params,
        distance_m,
        angular_rad_s,
        target_sig_radius_m,
    ))
}

/// EVE missile damage application factor in `[0, 1]`.
/// Mirrors WGSL `missile_application`.
pub fn missile_application(
    params: &MissileParams,
    target_sig_radius_m: f64,
    target_velocity_ms: f64,
) -> f64 {
    let sig = sane(target_sig_radius_m);
    let radius = sane(params.explosion_radius_m);
    if radius <= 0.0 || sig <= 0.0 {
        return 0.0;
    }
    let sig_term = sig / radius;
    let velocity_ratio =
        (sane(params.explosion_velocity_ms) * sig) / (radius * sane(target_velocity_ms).max(1e-3));
    let velocity_term = velocity_ratio.powf(sane(params.damage_reduction_factor));
    let factor = 1.0f64.min(sig_term.min(velocity_term));
    if factor.is_finite() {
        factor.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// A 64x64 application grid over (range, transversal).
/// `values` is row-major: row `iy` is a transversal band,
/// column `ix` a range band, both sampled at cell centers.
#[derive(Debug, Clone, PartialEq)]
pub struct PolarGrid {
    pub values: Vec<f32>,
    pub max_range_km: f32,
    pub max_transversal_ms: f32,
}

impl PolarGrid {
    pub fn value_at(&self, ix: usize, iy: usize) -> f32 {
        self.values[iy * GRID_CELLS + ix]
    }
}

/// Build the CPU grid for one weapon against a target of
/// `target_sig_radius_m`. The transversal axis doubles as
/// target velocity for missiles (the UI labels it as such).
pub fn build_grid(
    params: &WeaponParams,
    target_sig_radius_m: f64,
    max_transversal_ms: f64,
) -> PolarGrid {
    let max_range_m = params.axis_max_range_m();
    let max_transversal = if max_transversal_ms.is_finite() && max_transversal_ms > 0.0 {
        max_transversal_ms
    } else {
        DEFAULT_MAX_TRANSVERSAL_MS
    };
    let mut values = vec![0.0f32; GRID_CELLS * GRID_CELLS];
    for iy in 0..GRID_CELLS {
        let transversal = (iy as f64 + 0.5) / GRID_CELLS as f64 * max_transversal;
        for ix in 0..GRID_CELLS {
            let distance_m = (ix as f64 + 0.5) / GRID_CELLS as f64 * max_range_m;
            let value = match params {
                WeaponParams::Turret(p) => {
                    let angular = transversal / distance_m.max(1.0);
                    turret_application(p, distance_m, angular, target_sig_radius_m)
                }
                WeaponParams::Missile(p) => {
                    if distance_m > p.max_range_m {
                        0.0
                    } else {
                        missile_application(p, target_sig_radius_m, transversal)
                    }
                }
            };
            values[iy * GRID_CELLS + ix] = value as f32;
        }
    }
    PolarGrid {
        values,
        max_range_km: (max_range_m / 1000.0) as f32,
        max_transversal_ms: max_transversal as f32,
    }
}

/// A dogma value is usable only when present, finite, and
/// strictly positive (a 0 tracking or explosion radius
/// grounds no envelope).
fn usable_positive(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v > 0.0)
}

/// A dogma value usable at zero (optimal/falloff may be a
/// real 0.0; absence is no data, never a substituted 0).
fn usable_nonnegative(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v >= 0.0)
}

pub(super) fn turret_params(dogma: &DogmaCatalogue, module_type_id: i64) -> Option<TurretParams> {
    let params = TurretParams {
        tracking: usable_positive(dogma.attribute(module_type_id, ATTR_TRACKING_SPEED))?,
        signature_resolution: usable_positive(
            dogma.attribute(module_type_id, ATTR_SIGNATURE_RESOLUTION),
        )?,
        optimal_m: usable_nonnegative(dogma.attribute(module_type_id, ATTR_MAX_RANGE))?,
        falloff_m: usable_nonnegative(dogma.attribute(module_type_id, ATTR_FALLOFF))?,
    };
    (params.optimal_m + params.falloff_m > 0.0).then_some(params)
}

pub(super) fn missile_params(dogma: &DogmaCatalogue, charge_type_id: i64) -> Option<MissileParams> {
    let velocity = usable_positive(dogma.attribute(charge_type_id, ATTR_MISSILE_VELOCITY))?;
    let flight_ms = usable_positive(dogma.attribute(charge_type_id, ATTR_FLIGHT_TIME))?;
    Some(MissileParams {
        explosion_radius_m: usable_positive(
            dogma.attribute(charge_type_id, ATTR_EXPLOSION_RADIUS),
        )?,
        explosion_velocity_ms: usable_positive(
            dogma.attribute(charge_type_id, ATTR_EXPLOSION_VELOCITY),
        )?,
        damage_reduction_factor: usable_positive(
            dogma.attribute(charge_type_id, ATTR_DAMAGE_REDUCTION_FACTOR),
        )?,
        max_range_m: velocity * (flight_ms / 1000.0),
    })
}

/// Charge pairing by flag for the imported draft, replaying
/// the `to_character_fitting` flag synthesis (High counter
/// in draft item order). Empty off the pairing surface.
fn paired_charges(imported: Option<&ImportedFitting>) -> HashMap<String, i64> {
    let mut paired = HashMap::new();
    let Some(imp) = imported else {
        return paired;
    };
    let mut high_index: usize = 0;
    for item in &imp.items {
        if item.section == ImportSection::High {
            if let Some(charge) = &item.charge {
                paired.insert(format!("HiSlot{high_index}"), charge.type_id);
            }
            high_index = high_index.saturating_add(1);
        }
    }
    paired
}

/// Selectable weapons for one fitting. High slots walk in
/// `fitting.items` order, first row per distinct flag wins
/// (the `slot_layout` occupancy precedent). Identical
/// (module, charge) pairs collapse to one option carrying
/// the first flag, so the UI lists distinct weapons.
pub fn weapon_options(
    fitting: &CharacterFitting,
    imported: Option<&ImportedFitting>,
    catalogue: &FittingTypes,
    dogma: &DogmaCatalogue,
) -> WeaponOptions {
    let paired = paired_charges(imported);
    let mut out = WeaponOptions::default();
    let mut seen_flags: HashSet<String> = HashSet::new();
    let mut seen_weapons: HashSet<(i64, Option<i64>)> = HashSet::new();
    for item in &fitting.items {
        if item.type_id <= 0 || item.quantity <= 0 || !item.flag.starts_with("HiSlot") {
            continue;
        }
        if !seen_flags.insert(item.flag.clone()) {
            continue;
        }
        let Some(row) = catalogue.lookup_by_id(item.type_id) else {
            continue;
        };
        let charge_type_id = paired.get(&item.flag).copied();
        if row.turret_fitted {
            match turret_params(dogma, item.type_id) {
                Some(params) => {
                    if seen_weapons.insert((item.type_id, charge_type_id)) {
                        out.options.push(WeaponOption {
                            flag: item.flag.clone(),
                            module_type_id: item.type_id,
                            charge_type_id,
                            params: WeaponParams::Turret(params),
                        });
                    }
                }
                None => out.excluded_weapons = out.excluded_weapons.saturating_add(1),
            }
        } else if row.launcher_fitted {
            match charge_type_id {
                Some(charge_id) => match missile_params(dogma, charge_id) {
                    Some(params) => {
                        if seen_weapons.insert((item.type_id, charge_type_id)) {
                            out.options.push(WeaponOption {
                                flag: item.flag.clone(),
                                module_type_id: item.type_id,
                                charge_type_id,
                                params: WeaponParams::Missile(params),
                            });
                        }
                    }
                    None => out.excluded_weapons = out.excluded_weapons.saturating_add(1),
                },
                None => out.unloaded_launchers = out.unloaded_launchers.saturating_add(1),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::FittingItem;
    use crate::fitting::eft::{ImportFormat, ImportReport, ImportedCharge, ImportedItem};

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    fn turret() -> TurretParams {
        TurretParams {
            tracking: 400.0,
            signature_resolution: 40_000.0,
            optimal_m: 10_000.0,
            falloff_m: 5_000.0,
        }
    }

    fn missile() -> MissileParams {
        MissileParams {
            explosion_radius_m: 100.0,
            explosion_velocity_ms: 100.0,
            damage_reduction_factor: 0.5,
            max_range_m: 50_000.0,
        }
    }

    #[test]
    fn turret_chance_is_one_at_optimal_with_no_angular() {
        assert_close(turret_chance_to_hit(&turret(), 10_000.0, 0.0, 40.0), 1.0);
        assert_close(turret_chance_to_hit(&turret(), 1_000.0, 0.0, 40.0), 1.0);
    }

    #[test]
    fn turret_chance_halves_one_falloff_past_optimal() {
        // Range term alone: (5000/5000)^2 = 1 -> 0.5^1.
        assert_close(turret_chance_to_hit(&turret(), 15_000.0, 0.0, 40.0), 0.5);
        // Two falloffs past: 0.5^4.
        assert_close(turret_chance_to_hit(&turret(), 20_000.0, 0.0, 40.0), 0.0625);
    }

    #[test]
    fn turret_tracking_term_matches_hand_computed_ratio() {
        // (0.4 * 40000 / (400 * 40))^2 = 1^2 = 1 -> 0.5 at optimal.
        assert_close(turret_chance_to_hit(&turret(), 10_000.0, 0.4, 40.0), 0.5);
        // Double sig halves the ratio: (0.5)^2=0.25 -> 0.5^0.25.
        assert_close(
            turret_chance_to_hit(&turret(), 10_000.0, 0.4, 80.0),
            0.5f64.powf(0.25),
        );
    }

    #[test]
    fn turret_degenerate_inputs_never_nan() {
        let zero = TurretParams {
            tracking: 0.0,
            signature_resolution: 0.0,
            optimal_m: 0.0,
            falloff_m: 0.0,
        };
        for value in [
            turret_chance_to_hit(&zero, 0.0, 0.0, 0.0),
            turret_chance_to_hit(&zero, 5_000.0, 1.0, 40.0),
            turret_chance_to_hit(&turret(), f64::NAN, f64::INFINITY, f64::NAN),
            turret_application(&turret(), -5.0, -1.0, -40.0),
        ] {
            assert!(
                value.is_finite() && (0.0..=1.02).contains(&value),
                "{value}"
            );
        }
        // Zero tracking still hits a stationary target inside optimal.
        let still = TurretParams {
            falloff_m: 1_000.0,
            optimal_m: 1_000.0,
            ..zero
        };
        assert_close(turret_chance_to_hit(&still, 500.0, 0.0, 40.0), 1.0);
    }

    #[test]
    fn expected_multiplier_matches_hit_quality_integral() {
        assert_close(expected_hit_multiplier(0.0), 0.0);
        // Below the 1% wrecking line every hit wrecks at 300%.
        assert_close(expected_hit_multiplier(0.005), 0.015);
        // Hand integral at 100%: 0.03 + (1-0.0001)/2 + 0.49*0.99.
        assert_close(expected_hit_multiplier(1.0), 1.01505);
        // Monotone across the band boundary.
        assert!(expected_hit_multiplier(0.011) > expected_hit_multiplier(0.010));
        assert!(expected_hit_multiplier(0.010) >= expected_hit_multiplier(0.009));
        // Out-of-range clamps, never NaN.
        assert_close(expected_hit_multiplier(2.0), 1.01505);
        assert_close(expected_hit_multiplier(f64::NAN), 0.0);
    }

    #[test]
    fn missile_application_matches_formula_by_hand() {
        // Big slow target: full application.
        assert_close(missile_application(&missile(), 100.0, 50.0), 1.0);
        // sig/er = 0.5 caps when slower than explosion velocity.
        assert_close(
            missile_application(&missile(), 50.0, 100.0),
            0.5f64.min(0.5f64.powf(0.5)),
        );
        // Fast target: ((100*100)/(100*400))^0.5 = (0.25)^0.5 = 0.5.
        assert_close(missile_application(&missile(), 100.0, 400.0), 0.5);
        // Stationary target: velocity term explodes, sig term caps.
        assert_close(missile_application(&missile(), 25.0, 0.0), 0.25);
        // Degenerate values never NaN.
        let zero = MissileParams {
            explosion_radius_m: 0.0,
            ..missile()
        };
        assert_close(missile_application(&zero, 100.0, 100.0), 0.0);
        assert!(missile_application(&missile(), f64::NAN, f64::NAN).is_finite());
    }

    #[test]
    fn grid_is_bounded_and_range_gated_for_missiles() {
        let turret_grid = build_grid(&WeaponParams::Turret(turret()), 40.0, 3_000.0);
        assert_eq!(turret_grid.values.len(), GRID_CELLS * GRID_CELLS);
        assert!(turret_grid
            .values
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.02).contains(v)));
        // Axis ceiling: optimal + 2 falloffs = 20 km.
        assert_close(f64::from(turret_grid.max_range_km), 20.0);
        // Low transversal inside optimal applies near fully.
        assert!(turret_grid.value_at(16, 0) > 0.9);
        // Close range at top transversal: angular kills it.
        assert!(turret_grid.value_at(0, GRID_CELLS - 1) < 0.05);

        let missile_grid = build_grid(&WeaponParams::Missile(missile()), 100.0, 3_000.0);
        assert_close(f64::from(missile_grid.max_range_km), 50.0);
        assert!(missile_grid.value_at(4, 0) > 0.99);
        // The range axis ends at flight range, so a shorter
        // missile rescales the axis instead of leaving a dead
        // band; the in-cell gate then only binds at the edge.
        let short = MissileParams {
            max_range_m: 10_000.0,
            ..missile()
        };
        let gated = build_grid(&WeaponParams::Missile(short), 100.0, 3_000.0);
        assert_close(f64::from(gated.max_range_km), 10.0);
        assert!(gated.value_at(GRID_CELLS - 1, 0) > 0.0);
    }

    // --- f32 WGSL emulation for the parity test below ---
    // Each helper transcribes the named WGSL function in
    // src/ui/shaders/polar_envelope.wgsl with f32 math
    // (exp2/pow included), so drift between the shader text
    // and these expressions is the only unguarded surface;
    // the GPU pixel-parity kittest covers the real shader.

    fn sane32(x: f32) -> f32 {
        if x > 0.0 && x < 3.402_823_5e38 {
            x
        } else {
            0.0
        }
    }

    fn wgsl_turret(p: &TurretParams, distance_m: f32, angular: f32, sig: f32) -> f32 {
        let denom = sane32(p.tracking as f32) * sane32(sig);
        let tracking_term = if denom > 0.0 {
            let ratio = (sane32(angular) * sane32(p.signature_resolution as f32)) / denom;
            ratio * ratio
        } else if sane32(angular) > 0.0 {
            1e30
        } else {
            0.0
        };
        let over_optimal = (sane32(distance_m) - sane32(p.optimal_m as f32)).max(0.0);
        let range_term = if sane32(p.falloff_m as f32) > 0.0 {
            let ratio = over_optimal / p.falloff_m as f32;
            ratio * ratio
        } else if over_optimal > 0.0 {
            1e30
        } else {
            0.0
        };
        let chance = (-(tracking_term + range_term)).exp2().clamp(0.0, 1.0);
        let c = chance;
        if c <= 0.0 {
            0.0
        } else if c < 0.01 {
            3.0 * c
        } else {
            0.03 + (c * c - 0.0001) / 2.0 + 0.49 * (c - 0.01)
        }
    }

    fn wgsl_missile(p: &MissileParams, sig: f32, velocity: f32) -> f32 {
        let sig = sane32(sig);
        let radius = sane32(p.explosion_radius_m as f32);
        if radius <= 0.0 || sig <= 0.0 {
            return 0.0;
        }
        let sig_term = sig / radius;
        let velocity_ratio =
            (sane32(p.explosion_velocity_ms as f32) * sig) / (radius * sane32(velocity).max(1e-3));
        let velocity_term = velocity_ratio.powf(sane32(p.damage_reduction_factor as f32));
        1.0f32.min(sig_term.min(velocity_term)).clamp(0.0, 1.0)
    }

    /// CPU f64 grid vs emulated WGSL f32 expressions across
    /// turret + missile fixtures and target sizes: formula
    /// parity guarded at 1e-5 (the review probe measured a
    /// worst difference of 1.19e-7 on bundled weapons).
    #[test]
    fn wgsl_f32_emulation_matches_cpu_grid_within_1e5() {
        let turrets = [
            turret(),
            TurretParams {
                tracking: 315.0,
                signature_resolution: 40_000.0,
                optimal_m: 1_000.0,
                falloff_m: 5_160.0,
            },
            TurretParams {
                tracking: 12.5,
                signature_resolution: 40_000.0,
                optimal_m: 120_000.0,
                falloff_m: 40_000.0,
            },
        ];
        let missiles = [
            missile(),
            MissileParams {
                explosion_radius_m: 40.0,
                explosion_velocity_ms: 170.0,
                damage_reduction_factor: 0.682,
                max_range_m: 18_750.0,
            },
        ];
        let mut worst = 0.0f32;
        for sig in [25.0f64, 40.0, 130.0, 400.0, 3_000.0] {
            for p in &turrets {
                let params = WeaponParams::Turret(*p);
                let grid = build_grid(&params, sig, 3_000.0);
                let max_range = params.axis_max_range_m();
                for iy in 0..GRID_CELLS {
                    let transversal = (iy as f64 + 0.5) / GRID_CELLS as f64 * 3_000.0;
                    for ix in 0..GRID_CELLS {
                        let distance = (ix as f64 + 0.5) / GRID_CELLS as f64 * max_range;
                        let angular = (transversal / distance.max(1.0)) as f32;
                        let emulated = wgsl_turret(p, distance as f32, angular, sig as f32);
                        worst = worst.max((emulated - grid.value_at(ix, iy)).abs());
                    }
                }
            }
            for p in &missiles {
                let params = WeaponParams::Missile(*p);
                let grid = build_grid(&params, sig, 3_000.0);
                let max_range = params.axis_max_range_m();
                for iy in 0..GRID_CELLS {
                    let transversal = (iy as f64 + 0.5) / GRID_CELLS as f64 * 3_000.0;
                    for ix in 0..GRID_CELLS {
                        let distance = (ix as f64 + 0.5) / GRID_CELLS as f64 * max_range;
                        let emulated = if distance > p.max_range_m {
                            0.0
                        } else {
                            wgsl_missile(p, sig as f32, transversal as f32)
                        };
                        worst = worst.max((emulated - grid.value_at(ix, iy)).abs());
                    }
                }
            }
        }
        assert!(
            worst <= 1e-5,
            "WGSL f32 emulation drifted from the CPU grid by {worst:e}"
        );
    }

    #[test]
    fn grid_build_meets_half_millisecond_capability_budget() {
        // Capability assertion (best-of-N, like the kittest
        // structural budget): warm, then take the fastest of
        // 25 builds per family. Single cold or contended runs
        // never decide this.
        for params in [
            WeaponParams::Turret(turret()),
            WeaponParams::Missile(missile()),
        ] {
            for _ in 0..3 {
                std::hint::black_box(build_grid(&params, 40.0, 3_000.0));
            }
            let mut best = std::time::Duration::MAX;
            for _ in 0..25 {
                let started = std::time::Instant::now();
                std::hint::black_box(build_grid(&params, 40.0, 3_000.0));
                best = best.min(started.elapsed());
            }
            // The 0.5ms capability budget is a RELEASE
            // contract (enforced by the CI release step,
            // the #645 starmap pattern); debug keeps a 5ms
            // regression tripwire so shared CI CPUs in
            // unoptimized builds cannot flake it.
            #[cfg(not(debug_assertions))]
            let budget = std::time::Duration::from_micros(500);
            #[cfg(debug_assertions)]
            let budget = std::time::Duration::from_micros(5_000);
            assert!(
                best < budget,
                "64x64 grid best-of-25 was {best:?}, budget {budget:?}"
            );
        }
    }

    fn fixture_catalogue() -> FittingTypes {
        FittingTypes::from_json(
            r#"{"types":[
                {"typeId":587,"typeName":"Fixture Ship","categoryId":6,"slotEffects":[],"hiSlots":4.0},
                {"typeId":700,"typeName":"Fixture Turret","categoryId":7,"slotEffects":[12],"turretFitted":true},
                {"typeId":701,"typeName":"Fixture Launcher","categoryId":7,"slotEffects":[12],"launcherFitted":true},
                {"typeId":702,"typeName":"Fixture Web","categoryId":7,"slotEffects":[12]},
                {"typeId":703,"typeName":"Fixture Bare Turret","categoryId":7,"slotEffects":[12],"turretFitted":true}
            ]}"#,
        )
        .expect("fixture catalogue")
    }

    fn fixture_dogma() -> DogmaCatalogue {
        DogmaCatalogue::from_json(
            r#"{"categories":[],"groups":[],"types":[
                {"typeId":700,"typeName":"Fixture Turret","groupId":1,"dogmaAttributes":[
                    {"attributeId":54,"value":10000.0},{"attributeId":158,"value":5000.0},
                    {"attributeId":160,"value":400.0},{"attributeId":620,"value":40000.0}],"dogmaEffects":[]},
                {"typeId":800,"typeName":"Fixture Missile","groupId":2,"dogmaAttributes":[
                    {"attributeId":37,"value":5000.0},{"attributeId":281,"value":10000.0},
                    {"attributeId":653,"value":100.0},{"attributeId":654,"value":100.0},
                    {"attributeId":1353,"value":0.5}],"dogmaEffects":[]}
            ]}"#,
            "{}",
        )
        .expect("fixture dogma")
    }

    fn fitting(items: Vec<FittingItem>) -> CharacterFitting {
        CharacterFitting {
            fitting_id: 1,
            name: "Fixture".to_string(),
            description: None,
            ship_type_id: 587,
            items,
        }
    }

    fn item(flag: &str, type_id: i64) -> FittingItem {
        FittingItem {
            flag: flag.to_string(),
            quantity: 1,
            type_id,
        }
    }

    #[test]
    fn weapon_options_extract_turrets_and_count_the_rest() {
        let catalogue = fixture_catalogue();
        let dogma = fixture_dogma();
        let fit = fitting(vec![
            item("HiSlot0", 700),
            item("HiSlot1", 700),
            item("HiSlot2", 701),
            item("HiSlot3", 702),
            item("HiSlot4", 703),
        ]);
        let out = weapon_options(&fit, None, &catalogue, &dogma);
        // Duplicate turret collapses; web ignored; bare turret
        // excluded (no dogma row); launcher unloaded (saved
        // surface records no charge).
        assert_eq!(out.options.len(), 1);
        assert_eq!(out.options[0].flag, "HiSlot0");
        assert_eq!(out.options[0].module_type_id, 700);
        assert_eq!(
            out.options[0].params,
            WeaponParams::Turret(TurretParams {
                tracking: 400.0,
                signature_resolution: 40_000.0,
                optimal_m: 10_000.0,
                falloff_m: 5_000.0,
            })
        );
        assert_eq!(out.excluded_weapons, 1);
        assert_eq!(out.unloaded_launchers, 1);
    }

    #[test]
    fn weapon_options_pair_missiles_only_with_recorded_charge() {
        let catalogue = fixture_catalogue();
        let dogma = fixture_dogma();
        let imported = ImportedFitting {
            name: "Fixture".to_string(),
            ship_type_id: 587,
            ship_name: "Fixture Ship".to_string(),
            format: ImportFormat::Eft,
            items: vec![ImportedItem {
                type_id: 701,
                name: "Fixture Launcher".to_string(),
                section: ImportSection::High,
                quantity: 1,
                charge: Some(ImportedCharge {
                    type_id: 800,
                    name: "Fixture Missile".to_string(),
                }),
            }],
            report: ImportReport {
                imported_lines: 1,
                placeholder_lines: 0,
                charges_noted: 1,
                issues: Vec::new(),
            },
        };
        let synth = imported.to_character_fitting();
        let out = weapon_options(&synth, Some(&imported), &catalogue, &dogma);
        assert_eq!(out.options.len(), 1);
        assert_eq!(out.options[0].charge_type_id, Some(800));
        assert_eq!(
            out.options[0].params,
            WeaponParams::Missile(MissileParams {
                explosion_radius_m: 100.0,
                explosion_velocity_ms: 100.0,
                damage_reduction_factor: 0.5,
                max_range_m: 50_000.0,
            })
        );
        assert_eq!(out.unloaded_launchers, 0);
        // Same fitting without the draft: never inferred.
        let unpaired = weapon_options(&synth, None, &catalogue, &dogma);
        assert!(unpaired.options.is_empty());
        assert_eq!(unpaired.unloaded_launchers, 1);
    }
}
