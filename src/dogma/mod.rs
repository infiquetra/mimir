//! One engine for every ship number.
//!
//! A [`Fit`] goes in, a [`FitStats`] comes out: fitting costs, hit points,
//! resistances, speed, targeting, capacitor, repairs and damage at any skill
//! levels, computed from CCP's official Dogma data. Pure computation; no I/O.

pub mod attr;
pub mod capacitor;
pub mod catalogue;
pub mod effects;
pub mod engine;
pub mod hardener;
pub mod stats;

use std::collections::HashMap;

pub use catalogue::Catalogue;
pub use engine::Sheet;
pub use stats::{CapState, DroneStats, FighterStats, FitStats, ModuleStats, ShipStats};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Offline,
    Online,
    #[default]
    Active,
    Overloaded,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FitModule {
    pub type_id: i64,
    pub state: State,
    pub charge: Option<i64>,
    /// Attribute values of a rolled (mutated) module that replace the
    /// published ones.
    pub rolled: Vec<(i64, f64)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FitDrone {
    pub type_id: i64,
    pub count: u32,
    /// Drones in space. The rest wait in the bay.
    pub active: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FitFighter {
    pub type_id: i64,
    pub count: u32,
    pub active: bool,
}

/// Trained levels; skills missing from `levels` use `default`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Skills {
    pub default: u8,
    pub levels: HashMap<i64, u8>,
}

impl Skills {
    pub fn all_five() -> Self {
        Self {
            default: 5,
            levels: HashMap::new(),
        }
    }

    pub fn level(&self, skill: i64) -> u8 {
        self.levels
            .get(&skill)
            .copied()
            .unwrap_or(self.default)
            .min(5)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fit {
    pub ship: i64,
    /// Tactical destroyer mode.
    pub mode: Option<i64>,
    pub modules: Vec<FitModule>,
    pub drones: Vec<FitDrone>,
    pub fighters: Vec<FitFighter>,
    pub implants: Vec<i64>,
    pub boosters: Vec<i64>,
    pub skills: Skills,
    pub security_status: f64,
}

/// Every number for `fit`, or `None` when the hull is not published.
pub fn evaluate(fit: &Fit, catalogue: &Catalogue) -> Option<FitStats> {
    let sheet = Sheet::new(fit, catalogue)?;
    let stats = stats::collect(fit, &sheet);
    tracing::debug!(
        "[FITTING] ship engine modules={} drones={} fighters={} weapon_dps={:.0}",
        stats.modules.len(),
        stats.drones.len(),
        stats.fighters.len(),
        stats.ship.dps_weapon
    );
    Some(stats)
}
