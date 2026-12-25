//! What the moving-fight simulator knows about one ship.
//!
//! Damage types are ordered EM, thermal, kinetic, explosive. Layers are
//! ordered shield, armor, structure.

pub type Damage = [f64; 4];

/// The most of each module kind that one fight keeps track of.
pub const MAX_BATTERIES: usize = 4;
pub const MAX_ROUNDS: usize = 6;
pub const MAX_REPAIRS: usize = 4;
pub const MAX_NEUTS: usize = 6;
pub const MAX_WEBS: usize = 3;
pub const MAX_JAMS: usize = 5;
pub const MAX_DRONES: usize = 3;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Craft {
    pub hp: [f64; 3],
    /// Share of each damage type that gets through, with hardeners running.
    pub resonance: [Damage; 3],
    /// The same with every capacitor-hungry hardener off.
    pub resonance_dry: [Damage; 3],
    pub hardeners_gj_s: f64,
    /// Drives off first, then each fitted drive, fastest first.
    pub gaits: Vec<Gait>,
    pub capacitor_gj: f64,
    pub cap_recharge_s: f64,
    pub shield_recharge_s: f64,
    pub scan_resolution: f64,
    pub lock_range_m: f64,
    pub batteries: Vec<Battery>,
    pub pod: Option<Pod>,
    pub drones: Vec<Drones>,
    pub drone_range_m: f64,
    pub repairs: Vec<Repair>,
    pub injector: Option<Injector>,
    pub neuts: Vec<Neut>,
    pub webs: Vec<Web>,
    /// Stops microwarpdrives and warping.
    pub scram: Option<Tackle>,
    /// Stops warping only.
    pub point: Option<Tackle>,
    pub jams: Vec<Jam>,
}

/// Flight with one propulsion choice.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Gait {
    pub speed_ms: f64,
    pub signature_m: f64,
    /// Seconds to reach 63% of top speed.
    pub inertia_s: f64,
    pub cost_gj: f64,
    pub cycle_s: f64,
    /// A warp scrambler switches it off.
    pub micro: bool,
}

/// Identical weapons fired together.
#[derive(Clone, Debug, PartialEq)]
pub struct Battery {
    pub weapon: i64,
    /// Ammunition choices. The first is what the fit has loaded.
    pub rounds: Vec<Round>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Round {
    pub charge: Option<i64>,
    pub dps: Damage,
    pub aim: Aim,
    pub cap_gj_s: f64,
    /// Seconds of fire in one load. Infinite for lenses.
    pub magazine_s: f64,
    pub reload_s: f64,
    /// Seconds a change of ammunition takes.
    pub swap_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Aim {
    Turret {
        tracking: f64,
        signature_m: f64,
        optimal_m: f64,
        falloff_m: f64,
    },
    Missile {
        explosion_m: f64,
        explosion_ms: f64,
        reduction: f64,
        range_m: f64,
        speed_ms: f64,
    },
}

/// Breacher pods: damage no resistance reduces, capped by the target's size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pod {
    pub dps: f64,
    /// Share of the target's full hit points per second.
    pub share_per_s: f64,
    pub range_m: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drones {
    pub dps: Damage,
    pub tracking: f64,
    pub signature_m: f64,
    pub optimal_m: f64,
    pub falloff_m: f64,
    /// Chase speed. Sentries have none.
    pub speed_ms: f64,
    pub orbit_ms: f64,
    pub orbit_m: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Repair {
    pub layer: usize,
    pub hp: f64,
    pub cost_gj: f64,
    pub cycle_s: f64,
    /// Zero for repairers that never reload.
    pub charges: u16,
    pub reload_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Injector {
    pub gj: f64,
    pub cycle_s: f64,
    pub charges: u16,
    pub reload_s: f64,
}

/// A neutralizer, or a nosferatu when `steals` is set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Neut {
    pub gj: f64,
    pub cost_gj: f64,
    pub cycle_s: f64,
    pub optimal_m: f64,
    pub falloff_m: f64,
    pub steals: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Web {
    /// Share of the target's speed removed.
    pub strength: f64,
    pub optimal_m: f64,
    pub falloff_m: f64,
    pub cost_gj_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tackle {
    pub reach_m: f64,
    pub cost_gj_s: f64,
}

/// Electronic warfare that changes numbers. Every factor is a change to the
/// target's value: 0.3 adds 30%, -0.17 removes 17%.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Jam {
    pub signature: f64,
    pub tracking: f64,
    pub turret_optimal: f64,
    pub turret_falloff: f64,
    pub missile_range: f64,
    pub explosion_size: f64,
    pub explosion_speed: f64,
    pub lock_range: f64,
    pub optimal_m: f64,
    pub falloff_m: f64,
    pub cost_gj_s: f64,
}

impl Craft {
    pub fn total_hp(&self) -> f64 {
        self.hp.iter().sum()
    }

    pub fn has_damage(&self) -> bool {
        !self.batteries.is_empty() || !self.drones.is_empty() || self.pod.is_some()
    }

    /// Whether every number is usable. The simulator trusts this check.
    pub fn valid(&self) -> bool {
        let good = |v: f64| (0.0..=1e12).contains(&v);
        let positive = |v: f64| good(v) && v > 0.0;
        let shares = |r: &[Damage; 3]| r.iter().flatten().all(|v| (0.0..=1.5).contains(v));
        self.hp.iter().all(|v| good(*v))
            && positive(self.hp[2])
            && shares(&self.resonance)
            && shares(&self.resonance_dry)
            && positive(self.capacitor_gj)
            && positive(self.cap_recharge_s)
            && positive(self.shield_recharge_s)
            && positive(self.scan_resolution)
            && positive(self.lock_range_m)
            && good(self.hardeners_gj_s)
            && !self.gaits.is_empty()
            && self.gaits.len() <= 3
            && self.gaits.iter().enumerate().all(|(i, g)| {
                good(g.speed_ms)
                    && positive(g.signature_m)
                    && positive(g.inertia_s)
                    && good(g.cost_gj)
                    && (i == 0 || positive(g.cycle_s))
            })
            && self.batteries.len() <= MAX_BATTERIES
            && self.batteries.iter().all(|b| {
                (1..=MAX_ROUNDS).contains(&b.rounds.len())
                    && b.rounds.iter().all(|r| {
                        r.dps.iter().all(|v| good(*v))
                            && r.magazine_s > 0.0
                            && good(r.reload_s)
                            && good(r.swap_s)
                            && match r.aim {
                                Aim::Turret {
                                    tracking,
                                    signature_m,
                                    optimal_m,
                                    falloff_m,
                                } => {
                                    positive(tracking)
                                        && positive(signature_m)
                                        && good(optimal_m)
                                        && good(falloff_m)
                                }
                                Aim::Missile {
                                    explosion_m,
                                    explosion_ms,
                                    reduction,
                                    range_m,
                                    speed_ms,
                                } => [explosion_m, explosion_ms, reduction, range_m, speed_ms]
                                    .into_iter()
                                    .all(positive),
                            }
                    })
            })
            && self.drones.len() <= MAX_DRONES
            && self.repairs.len() <= MAX_REPAIRS
            && self
                .repairs
                .iter()
                .all(|r| r.layer < 3 && positive(r.cycle_s) && good(r.hp) && good(r.cost_gj))
            && self
                .injector
                .is_none_or(|i| i.charges > 0 && positive(i.cycle_s) && good(i.gj))
            && self.neuts.len() <= MAX_NEUTS
            && self.neuts.iter().all(|n| positive(n.cycle_s))
            && self.webs.len() <= MAX_WEBS
            && self.webs.iter().all(|w| (0.0..=1.0).contains(&w.strength))
            && self.jams.len() <= MAX_JAMS
    }
}
