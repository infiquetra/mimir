//! One-way rolling estimates for one connection. The caller owns the draft.
//! Manual what-if values never change route eligibility or notebook records.

use crate::fitting::resistance_stacking_penalty;

// The number editor converts to f64 and back. Stay in its exact integer range.
pub(crate) const MAX_KG: u64 = (1 << 53) - 1;

#[derive(Clone, Debug)]
pub struct Draft {
    pub(crate) total_kg: Option<u64>,
    pub(crate) jump_kg: Option<u64>,
    pub(crate) manual_total_kg: u64,
    pub(crate) manual_jump_kg: u64,
    pub(crate) used_kg: u64,
    pub(crate) passes_kg: [u64; 4],
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Estimate {
    Unknown,
    OverLimit,
    Passes {
        shrink: [u64; 2],
        collapse: [u64; 2],
    },
}

impl Default for Draft {
    fn default() -> Self {
        Self::new(None, None)
    }
}

// Four active Zero-Point Mass Entanglers, propulsion off, otherwise bare
// hulls. Mass is stacking penalized (https://everef.net/dogma-attributes/4
// and https://wiki.eveuniversity.org/Stacking_penalties). Use the fitting
// solver's standard curve and round the example up to a whole tonne.
fn entangled_kg(hull_kg: f64) -> u64 {
    let kg = (1..=4).fold(hull_kg, |mass, n| {
        mass * (1.0 - 0.8 * resistance_stacking_penalty(n))
    });
    (kg / 1_000.0).ceil() as u64 * 1_000
}

impl Draft {
    pub fn new(total_kg: Option<f64>, jump_kg: Option<i64>) -> Self {
        // Example from the EVE University static rolling guide. Both 100MN
        // and 500MN drives add 50 million kg before the Higgs Anchor doubles
        // mass. Hulls and module attributes are in assets/sde/dogma.json.
        const COLD: u64 = 200_000_000;
        const HOT: u64 = COLD + 2 * 50_000_000;
        Self {
            total_kg: total_kg
                .filter(|v| (1.0..=MAX_KG as f64).contains(v) && v.fract() == 0.0)
                .map(|v| v as u64),
            jump_kg: jump_kg
                .and_then(|v| u64::try_from(v).ok())
                .filter(|v| (1..=MAX_KG).contains(v)),
            manual_total_kg: 0,
            manual_jump_kg: 0,
            used_kg: 0,
            passes_kg: [
                COLD,
                HOT,
                entangled_kg(16_200_000.0),
                entangled_kg(15_400_000.0),
            ],
        }
    }

    pub(crate) fn remaining_kg(&self) -> Option<[u64; 2]> {
        let total = self.total_kg.unwrap_or(self.manual_total_kg);
        (total > 0).then(|| {
            [
                (total * 9 / 10).saturating_sub(self.used_kg),
                (total * 11).div_ceil(10).saturating_sub(self.used_kg),
            ]
        })
    }

    pub(crate) fn estimate(&self, pass_kg: u64) -> Estimate {
        let total = self.total_kg.unwrap_or(self.manual_total_kg);
        let limit = self.jump_kg.unwrap_or(self.manual_jump_kg);
        if limit == 0 || pass_kg == 0 {
            return Estimate::Unknown;
        }
        if pass_kg > limit {
            return Estimate::OverLimit;
        }
        if total == 0 {
            return Estimate::Unknown;
        }

        // Apply ±10% to the original mass ONCE, then subtract logged traffic.
        // Count complete passes strictly before reaching 50% or 0% remaining.
        // Scale by 20 or 10 to avoid rounding even for odd kg. The crossing
        // which could trigger shrink/collapse is excluded at exact equality.
        let before = |scale: u64| {
            [9, 11].map(|n| {
                let threshold = total * n;
                threshold.saturating_sub(self.used_kg * scale + 1) / (pass_kg * scale)
            })
        };
        Estimate::Passes {
            shrink: before(20),
            collapse: before(10),
        }
    }

    pub(crate) fn can_add(&self, pass_kg: u64) -> bool {
        matches!(self.estimate(pass_kg), Estimate::Passes { .. })
            && self.remaining_kg().is_some_and(|[_, high]| high > 0)
            && self.used_kg <= MAX_KG - pass_kg
    }

    pub(crate) fn add_pass(&mut self, pass_kg: u64) {
        if self.can_add(pass_kg) {
            self.used_kg += pass_kg;
            tracing::debug!("[EXPLORE] rolling estimate updated after manual pass");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_chain_overlay_rolling_presets_include_nonzero_entangled_hulls() {
        let d = Draft::new(Some(2_000_000_000.0), Some(375_000_000));
        let [cold, hot, devoter, onyx] = d.passes_kg;
        assert_eq!(
            [cold, hot, devoter, onyx],
            [200_000_000, 300_000_000, 416_000, 395_000]
        );
        for (mass, shrink, collapse) in [
            (cold, [4, 5], [8, 10]),
            (hot, [2, 3], [5, 7]),
            (devoter, [2163, 2644], [4326, 5288]),
            (onyx, [2278, 2784], [4556, 5569]),
        ] {
            assert_eq!(d.estimate(mass), Estimate::Passes { shrink, collapse });
        }
    }

    #[test]
    fn shared_chain_overlay_rolling_variance_precedes_traffic_and_excludes_last_jump() {
        let mut d = Draft::new(Some(2_000.0), Some(100));
        d.used_kg = 900;
        assert_eq!(
            d.estimate(100),
            Estimate::Passes {
                shrink: [0, 1],
                collapse: [8, 12]
            }
        );
        d.used_kg = 1_850;
        assert_eq!(
            d.estimate(100),
            Estimate::Passes {
                shrink: [0, 0],
                collapse: [0, 3]
            }
        );
        d.used_kg = 2_500;
        assert_eq!(
            d.estimate(100),
            Estimate::Passes {
                shrink: [0, 0],
                collapse: [0, 0]
            }
        );
    }

    #[test]
    fn shared_chain_overlay_rolling_mixed_passes_debit_only_the_selected_connection() {
        let other = Draft::new(Some(500_000_000.0), Some(300_000_000));
        let mut d = other.clone();
        d.add_pass(300_000_001);
        assert_eq!(d.used_kg, 0);
        d.add_pass(d.passes_kg[0]);
        d.add_pass(d.passes_kg[1]);
        assert_eq!(d.remaining_kg(), Some([0, 50_000_000]));
        assert_eq!(other.remaining_kg(), Some([450_000_000, 550_000_000]));
        d.add_pass(50_000_000);
        d.add_pass(10);
        assert_eq!(d.used_kg, 550_000_000);
        assert_eq!(d.remaining_kg(), Some([0, 0]));
    }

    #[test]
    fn shared_chain_overlay_rolling_unknown_limits_need_explicit_local_inputs() {
        for total in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(-1.0),
            Some(0.5),
        ] {
            let mut d = Draft::new(total, Some(-1));
            assert_eq!(d.estimate(1), Estimate::Unknown);
            d.manual_total_kg = 101;
            assert_eq!(d.estimate(1), Estimate::Unknown);
            d.manual_jump_kg = 5;
            assert_eq!(d.estimate(0), Estimate::Unknown);
            assert_eq!(d.estimate(6), Estimate::OverLimit);
            assert_eq!(
                d.estimate(5),
                Estimate::Passes {
                    shrink: [9, 11],
                    collapse: [18, 22]
                }
            );
        }
        let mut d = Draft::new(None, Some(5_000_000));
        d.manual_jump_kg = 375_000_000;
        assert_eq!(d.estimate(d.passes_kg[0]), Estimate::OverLimit);
        assert_eq!(d.estimate(d.passes_kg[2]), Estimate::Unknown);
    }
}
