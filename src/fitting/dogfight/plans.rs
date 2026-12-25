//! Plans as numbers a search can change, and as playbook entries that carry
//! over from one pair of ships to another.

use super::craft::{Aim, Craft};
use super::sim::{turret_share, Plan};

pub const GENES: usize = 11;
/// Every gene runs from 0 to 1.
pub type Genes = [f64; GENES];

const FREE_M: (f64, f64) = (500.0, 100_000.0);
const TIGHT_M: (f64, f64) = (500.0, 30_000.0);
const BURN_M: (f64, f64) = (300.0, 40_000.0);

fn log_up(g: f64, (low, high): (f64, f64)) -> f64 {
    low * (high / low).powf(g)
}

fn log_down(v: f64, (low, high): (f64, f64)) -> f64 {
    ((v / low).max(1e-9).ln() / (high / low).ln()).clamp(0.0, 1.0)
}

impl Plan {
    pub fn from_genes(g: &Genes) -> Self {
        Self {
            free_m: log_up(g[0], FREE_M),
            tight_m: log_up(g[1], TIGHT_M),
            orbit: g[2],
            straight: 0.35 + 0.65 * g[3],
            burn_over_m: log_up(g[4], BURN_M),
            burn_under: g[5],
            burn_always: g[6] > 0.5,
            cap_keep: (0.7 * g[7] - 0.1).max(0.0),
            neuts: g[8] > 0.3,
            repair_at: 0.3 + 0.7 * g[9],
            leave_behind: match g[10] {
                x if x < 0.08 => 0.0,
                x if x > 0.6 => 1.0,
                x => 0.02 + (x - 0.08) * 1.15,
            },
        }
    }

    pub fn genes(&self) -> Genes {
        [
            log_down(self.free_m, FREE_M),
            log_down(self.tight_m, TIGHT_M),
            self.orbit,
            (self.straight - 0.35) / 0.65,
            log_down(self.burn_over_m, BURN_M),
            self.burn_under,
            if self.burn_always { 0.8 } else { 0.2 },
            (self.cap_keep + 0.1) / 0.7,
            if self.neuts { 0.8 } else { 0.1 },
            (self.repair_at - 0.3) / 0.7,
            match self.leave_behind {
                x if x <= 0.0 => 0.02,
                x if x >= 1.0 => 0.8,
                x => 0.08 + (x - 0.02) / 1.15,
            },
        ]
        .map(|v| v.clamp(0.0, 1.0))
    }
}

/// Whether a pilot may warp off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// At any time, also right at the start.
    Any,
    /// Only once the fight goes badly.
    IfLosing,
    Never,
}

/// What a pilot is allowed to do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rules {
    pub exit: Exit,
    /// Never plan to hold a longer range than this.
    pub farthest_m: f64,
}

impl Rules {
    pub const FREE: Self = Self {
        exit: Exit::Any,
        farthest_m: f64::INFINITY,
    };

    /// Stay where `craft` can still hurt somebody.
    pub fn fighting(craft: &Craft, exit: Exit) -> Self {
        Self {
            exit,
            farthest_m: fighting_range(craft),
        }
    }

    pub fn limit(&self, mut genes: Genes) -> Genes {
        if self.farthest_m.is_finite() {
            genes[0] = genes[0].min(log_down(self.farthest_m, FREE_M));
            genes[1] = genes[1].min(log_down(self.farthest_m, TIGHT_M));
        }
        let last = &mut genes[GENES - 1];
        *last = match self.exit {
            Exit::Any => *last,
            Exit::IfLosing => last.max(0.13),
            Exit::Never => 0.8,
        };
        genes
    }
}

/// Distances that mean the same thing for every pair of ships.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchors(pub [f64; 6]);

pub const ANCHOR_NAMES: [&str; 6] = [
    "one kilometer",
    "own weapon reach",
    "their weapon reach",
    "own scrambler or web",
    "their scrambler or web",
    "own warp disruptor",
];

/// Farthest range at which the guns still do half of their best damage.
pub fn weapon_reach(craft: &Craft) -> f64 {
    let at = |range: f64| {
        craft
            .batteries
            .iter()
            .map(|b| {
                b.rounds
                    .iter()
                    .map(|r| {
                        let share = match r.aim {
                            Aim::Turret {
                                optimal_m,
                                falloff_m,
                                ..
                            } => {
                                turret_share(0.0, (range - optimal_m).max(0.0) / falloff_m.max(1.0))
                            }
                            Aim::Missile { range_m, .. } => f64::from(range <= range_m),
                        };
                        share * r.dps.iter().sum::<f64>()
                    })
                    .fold(0.0, f64::max)
            })
            .sum::<f64>()
    };
    let best = at(300.0);
    if best <= 0.0 {
        return craft.drone_range_m.clamp(5_000.0, 40_000.0);
    }
    let mut range = 300.0;
    while range < 250_000.0 && at(range * 1.08) >= 0.5 * best {
        range *= 1.08;
    }
    range.min(craft.lock_range_m)
}

/// Farthest range at which this ship is still fighting: most of its damage,
/// drones included, can land from there.
pub fn fighting_range(craft: &Craft) -> f64 {
    let sum = |d: &[f64; 4]| d.iter().sum::<f64>();
    let guns: f64 = craft
        .batteries
        .iter()
        .map(|b| b.rounds.iter().map(|r| sum(&r.dps)).fold(0.0, f64::max))
        .sum();
    let drones: f64 = craft.drones.iter().map(|d| sum(&d.dps)).sum();
    let reach = weapon_reach(craft);
    if drones > 0.35 * (guns + drones) {
        reach.max(craft.drone_range_m.min(craft.lock_range_m).min(45_000.0))
    } else {
        1.2 * reach
    }
}

fn close_tackle(craft: &Craft) -> f64 {
    let web = craft.webs.iter().map(|w| w.optimal_m).fold(0.0, f64::max);
    let scram = craft.scram.map_or(0.0, |t| t.reach_m);
    match web.max(scram) {
        v if v > 0.0 => v,
        _ => 9_000.0,
    }
}

impl Anchors {
    pub fn new(me: &Craft, them: &Craft) -> Self {
        let mine = close_tackle(me);
        Self([
            1_000.0,
            weapon_reach(me),
            weapon_reach(them),
            mine,
            close_tackle(them),
            me.point.map_or(20_000.0_f64.max(mine), |t| t.reach_m),
        ])
    }
}

/// A playbook entry: ranges are multiples of an anchor, the rest are genes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Play {
    pub free: (usize, f64),
    pub tight: (usize, f64),
    pub rest: [f64; GENES - 2],
}

impl Play {
    pub fn plan(&self, anchors: &Anchors) -> Plan {
        Plan::from_genes(&self.genes(anchors))
    }

    pub fn genes(&self, anchors: &Anchors) -> Genes {
        let mut genes = [0.0; GENES];
        genes[0] = log_down(anchors.0[self.free.0] * self.free.1, FREE_M);
        genes[1] = log_down(anchors.0[self.tight.0] * self.tight.1, TIGHT_M);
        genes[2..].copy_from_slice(&self.rest);
        genes
    }

    /// Restate a plan that worked for one pair relative to two anchors.
    pub fn new(genes: &Genes, anchors: &Anchors, free: usize, tight: usize) -> Self {
        let mut rest = [0.0; GENES - 2];
        rest.copy_from_slice(&genes[2..]);
        Self {
            free: (free, log_up(genes[0], FREE_M) / anchors.0[free]),
            tight: (tight, log_up(genes[1], TIGHT_M) / anchors.0[tight]),
            rest,
        }
    }
}
