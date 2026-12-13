//! Offline, fixed-range duel projections. All durations are whole server ticks.
//! Hull layers are always ordered shield, armor, structure.

use super::{
    breacher_dps_multi, missile_application, turret_application, BreacherPod, WeaponParams,
};

pub mod inputs;

pub const HORIZON: u16 = 300;
pub const MAX_THREATS: usize = 5;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hull {
    pub hp: [f64; 3],
    /// Fraction of conventional damage passing each layer (1 = no resistance).
    pub resonance: [f64; 3],
    pub signature_m: f64,
    pub capacitor_gj: f64,
    /// Zero disables passive regeneration in controlled projections.
    pub cap_recharge_s: f64,
    pub shield_recharge_s: f64,
    /// Background draw, excluding the discrete modules below.
    pub drain_gj_s: f64,
    pub weapons: Vec<Weapon>,
    pub pod: Option<BreacherPod>,
    pub repairs: Vec<Repair>,
    pub injector: Option<Injector>,
    pub neuts: Vec<Neut>,
    pub web_m: f64,
    pub web_gj_s: f64,
    /// Fraction removed from target speed (0.6 = 60%).
    pub web_strength: f64,
    pub scram_m: f64,
    pub scram_gj_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Weapon {
    pub dps: f64,
    pub params: WeaponParams,
    pub cap_gj_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Repair {
    pub layer: usize,
    pub hp: f64,
    pub cost_gj: f64,
    pub cycle_s: u16,
    /// Zero for ordinary repairs, otherwise loaded cycles before a 60 s reload.
    pub charges: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Injector {
    pub gj: f64,
    pub cycle_s: u16,
    pub charges: u16,
    pub reload_s: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Neut {
    pub gj: f64,
    pub cost_gj: f64,
    pub reach_m: f64,
    pub cycle_s: u16,
}

/// The specified orbit belongs to one moving side. A scram cuts its assumed
/// fivefold microwarpdrive speed to base. An afterburner ignores scrams.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Engagement {
    pub distance_m: f64,
    pub transversal_ms: f64,
    pub pilot_orbits: bool,
    pub microwarpdrive: bool,
}

impl Default for Engagement {
    fn default() -> Self {
        Self {
            distance_m: 8_000.,
            transversal_ms: 0.,
            pilot_orbits: true,
            microwarpdrive: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Status {
    pub hp: [f64; 3],
    pub cap_gj: f64,
    pub reloading: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tick {
    pub pilot: Status,
    /// Opponents retain their input order. Unused slots are empty.
    pub threats: [Status; MAX_THREATS],
}

#[derive(Debug)]
pub struct Projection {
    pub ticks: Vec<Tick>,
    pub pilot_dry: Option<u16>,
    pub pilot_break: Option<u16>,
    pub stack_break: Option<u16>,
    pub transversal_ms: f64,
}

fn bounded(x: f64) -> bool {
    (0.0..=1e12).contains(&x)
}

impl Hull {
    fn valid(&self) -> bool {
        self.hp.into_iter().all(bounded)
            && self.hp[2] > 0.
            && self.resonance.iter().all(|r| (0.0..=1.).contains(r))
            && [
                self.capacitor_gj,
                self.signature_m,
                self.cap_recharge_s,
                self.shield_recharge_s,
                self.drain_gj_s,
                self.web_m,
                self.web_gj_s,
                self.scram_m,
                self.scram_gj_s,
            ]
            .into_iter()
            .all(bounded)
            && self.capacitor_gj > 0.
            && self.signature_m > 0.
            && (0.0..=1.).contains(&self.web_strength)
            && self.repairs.len() <= 16
            && self.weapons.len() <= 16
            && self.neuts.len() <= 8
            && self
                .repairs
                .iter()
                .all(|r| r.layer < 3 && r.cycle_s > 0 && bounded(r.hp) && bounded(r.cost_gj))
            && self
                .injector
                .is_none_or(|i| i.charges > 0 && i.cycle_s > 0 && bounded(i.gj))
            && self
                .neuts
                .iter()
                .all(|n| n.cycle_s > 0 && bounded(n.cost_gj) && bounded(n.gj) && bounded(n.reach_m))
            && self.weapons.iter().all(|w| {
                bounded(w.dps)
                    && bounded(w.cap_gj_s)
                    && match w.params {
                        WeaponParams::Turret(p) => {
                            [p.tracking, p.signature_resolution, p.optimal_m, p.falloff_m]
                                .into_iter()
                                .all(bounded)
                        }
                        WeaponParams::Missile(p) => [
                            p.explosion_radius_m,
                            p.explosion_velocity_ms,
                            p.damage_reduction_factor,
                            p.max_range_m,
                        ]
                        .into_iter()
                        .all(bounded),
                    }
            })
            && self
                .pod
                .is_none_or(|p| bounded(p.flat_dps) && bounded(p.pct_max_hp_per_sec))
    }
}

#[derive(Clone, Copy, Default)]
struct Cycle {
    ready: u16,
    spent: u16,
    reload_start: Option<u16>,
    lands: Option<u16>,
}

impl Cycle {
    fn activate(&mut self, tick: u16, duration: u16, charges: u16, reload: u16) {
        self.ready = tick.saturating_add(duration);
        self.reload_start = None;
        if charges > 0 {
            self.spent += 1;
            if self.spent == charges {
                self.reload_start = Some(self.ready);
                self.ready = self.ready.saturating_add(reload);
                self.spent = 0;
            }
        }
    }
}

struct Ship<'a> {
    hull: &'a Hull,
    status: Status,
    injector: Cycle,
    repairs: Vec<Cycle>,
    neuts: Vec<u16>,
    /// Per-tick conventional damage with and without powered weapons.
    free: f64,
    powered: f64,
    weapon_cost: f64,
}

fn recharge(value: &mut f64, max: f64, duration: f64) {
    if duration > 0. && *value < max {
        // A derivative sampled at zero would leave an empty capacitor dead forever.
        *value = super::ship_cap_stability::recharge(*value, 1000., duration * 200., max);
    }
}

impl<'a> Ship<'a> {
    fn new(hull: &'a Hull) -> Self {
        Self {
            hull,
            status: Status {
                hp: hull.hp,
                cap_gj: hull.capacitor_gj,
                reloading: 0,
            },
            injector: Cycle::default(),
            repairs: vec![Cycle::default(); hull.repairs.len()],
            neuts: vec![0; hull.neuts.len()],
            free: 0.,
            powered: 0.,
            weapon_cost: 0.,
        }
    }

    fn aim(&mut self, target: &Hull, distance: f64, transversal: f64, target_moves: bool) {
        self.free = 0.;
        self.powered = 0.;
        self.weapon_cost = 0.;
        for weapon in &self.hull.weapons {
            let applied = weapon.dps
                * match weapon.params {
                    WeaponParams::Turret(p) => {
                        turret_application(&p, distance, transversal / distance, target.signature_m)
                    }
                    WeaponParams::Missile(p) if distance <= p.max_range_m => missile_application(
                        &p,
                        target.signature_m,
                        if target_moves { transversal } else { 0. },
                    ),
                    WeaponParams::Missile(_) => continue,
                };
            if weapon.cap_gj_s == 0. {
                self.free += applied;
            } else {
                self.powered += applied;
                self.weapon_cost += weapon.cap_gj_s;
            }
        }
    }

    fn prepare(&mut self, tick: u16) {
        let h = self.hull;
        let cap = &mut self.status.cap_gj;
        // Decide from the last completed tick. A charge larger than the
        // whole capacitor may still fire when empty, with excess discarded.
        let room = h.capacitor_gj - *cap;
        recharge(cap, h.capacitor_gj, h.cap_recharge_s);
        recharge(&mut self.status.hp[0], h.hp[0], h.shield_recharge_s);
        if let Some(i) = h.injector {
            if tick >= self.injector.ready && room >= i.gj.min(h.capacitor_gj) {
                *cap = (*cap + i.gj).min(h.capacitor_gj);
                self.injector
                    .activate(tick, i.cycle_s, i.charges, i.reload_s);
            }
        }
        *cap = (*cap - h.drain_gj_s).max(0.);
    }

    fn neutralize(&mut self, tick: u16, distance: f64) -> f64 {
        let mut total = 0.;
        for (n, next) in self.hull.neuts.iter().zip(&mut self.neuts) {
            if tick >= *next && distance <= n.reach_m && self.status.cap_gj >= n.cost_gj {
                self.status.cap_gj -= n.cost_gj;
                total += n.gj;
                *next = tick.saturating_add(n.cycle_s);
            }
        }
        total
    }

    // An unpaid web or scram cannot keep the other side pinned after depletion.
    fn control(&mut self, distance: f64) -> (f64, bool) {
        let h = self.hull;
        let mut active = |range: f64, cost: f64| {
            if distance <= range && self.status.cap_gj >= cost {
                self.status.cap_gj -= cost;
                true
            } else {
                false
            }
        };
        let web = if active(h.web_m, h.web_gj_s) {
            h.web_strength
        } else {
            0.
        };
        (web, active(h.scram_m, h.scram_gj_s))
    }

    fn fire(&mut self, tick: u16, drain: f64) -> f64 {
        let cap = &mut self.status.cap_gj;
        *cap = (*cap - drain).max(0.);
        self.status.reloading = 0;
        // Parallel boosters decide against the same pre-activation damage.
        let before = self.status.hp;
        for (r, clock) in self.hull.repairs.iter().zip(&mut self.repairs) {
            let hp = &mut self.status.hp[r.layer];
            let max = self.hull.hp[r.layer];
            if clock.lands == Some(tick) {
                *hp = (*hp + r.hp).min(max);
            }
            if tick < clock.ready {
                if clock.reload_start.is_some_and(|start| tick >= start) {
                    self.status.reloading += 1;
                }
            } else if before[r.layer] < max && *cap >= r.cost_gj {
                *cap -= r.cost_gj;
                clock.activate(tick, r.cycle_s, r.charges, 60);
                if r.layer == 0 {
                    *hp = (*hp + r.hp).min(max);
                } else {
                    clock.lands = Some(tick.saturating_add(r.cycle_s));
                }
            }
        }
        if *cap >= self.weapon_cost {
            *cap -= self.weapon_cost;
            self.free + self.powered
        } else {
            self.free
        }
    }

    fn damage(&mut self, mut amount: f64, raw: bool) {
        for (i, hp) in self.status.hp.iter_mut().enumerate() {
            if *hp == 0. {
                continue;
            }
            let pass = if raw { 1. } else { self.hull.resonance[i] };
            if amount * pass <= *hp {
                *hp -= amount * pass;
                return;
            }
            amount -= *hp / pass;
            *hp = 0.;
        }
    }
}

fn speed(orbit: Engagement, (web, scram): (f64, bool)) -> f64 {
    let propulsion = if scram && orbit.microwarpdrive {
        0.2
    } else {
        1.
    };
    orbit.transversal_ms * (1. - web) * propulsion
}

/// Fixed range, focused fire in input order, simultaneous damage. Stop combat
/// when either side breaks. Hold the last sample for the rest of the chart.
pub fn solve(
    pilot: &Hull,
    threats: &[Hull],
    orbit: Engagement,
) -> Result<Projection, &'static str> {
    if !(1..=MAX_THREATS).contains(&threats.len()) {
        return Err("Choose one to five opponents");
    }
    if !(500.0..=150_000.).contains(&orbit.distance_m)
        || !bounded(orbit.transversal_ms)
        || !pilot.valid()
        || !threats.iter().all(Hull::valid)
    {
        return Err("Check hull, range and cycle inputs");
    }
    let mut own = Ship::new(pilot);
    let mut enemies: Vec<_> = threats.iter().map(Ship::new).collect();
    let mut run = Projection {
        ticks: Vec::with_capacity(usize::from(HORIZON) + 1),
        pilot_dry: None,
        pilot_break: None,
        stack_break: None,
        transversal_ms: 0.,
    };
    let mut frame = Tick {
        pilot: own.status,
        threats: [Status::default(); MAX_THREATS],
    };
    for (slot, enemy) in frame.threats.iter_mut().zip(&enemies) {
        *slot = enemy.status;
    }
    run.ticks.push(frame);
    let mut first = 0;
    let mut retarget = true;
    let mut pod_in = 0.;
    let mut pod_out = 0.;
    let mut previous_speed = None;
    for tick in 1..=HORIZON {
        let live = &mut enemies[first..];
        // Pay both sides' activation costs before either incoming pulse.
        own.prepare(tick);
        let pilot_control = own.control(orbit.distance_m);
        let outgoing = own.neutralize(tick, orbit.distance_m);
        let mut incoming = 0.;
        let mut opposition = (0.0_f64, false);
        for ship in live.iter_mut() {
            ship.prepare(tick);
            let (web, scram) = ship.control(orbit.distance_m);
            opposition = (opposition.0.max(web), opposition.1 || scram);
            incoming += ship.neutralize(tick, orbit.distance_m);
        }
        let velocity = speed(
            orbit,
            if orbit.pilot_orbits {
                opposition
            } else {
                pilot_control
            },
        );
        if retarget || previous_speed != Some(velocity) {
            previous_speed = Some(velocity);
            if tick == 1 {
                run.transversal_ms = velocity;
            }
            let target = live[0].hull;
            own.aim(target, orbit.distance_m, velocity, !orbit.pilot_orbits);
            for enemy in live.iter_mut() {
                enemy.aim(pilot, orbit.distance_m, velocity, orbit.pilot_orbits);
            }
        }
        if retarget {
            let target = live[0].hull;
            let pods: Vec<_> = live.iter().filter_map(|s| s.hull.pod).collect();
            pod_in = breacher_dps_multi(&pods, pilot.hp.iter().sum()).unwrap_or_default();
            pod_out = breacher_dps_multi(pilot.pod.as_slice(), target.hp.iter().sum())
                .unwrap_or_default();
            retarget = false;
        }

        let shots = own.fire(tick, incoming);
        let mut return_fire = 0.;
        for (i, ship) in live.iter_mut().enumerate() {
            return_fire += ship.fire(tick, if i == 0 { outgoing } else { 0. });
        }
        own.damage(return_fire, false);
        own.damage(pod_in, true);
        live[0].damage(shots, false);
        live[0].damage(pod_out, true);
        frame.pilot = own.status;
        for (slot, enemy) in frame.threats[first..].iter_mut().zip(live.iter()) {
            *slot = enemy.status;
        }
        run.ticks.push(frame);
        if own.status.cap_gj == 0. {
            run.pilot_dry.get_or_insert(tick);
        }
        if own.status.hp[2] == 0. {
            run.pilot_break = Some(tick);
        }
        if live[0].status.hp[2] == 0. {
            first += 1;
            retarget = true;
            if first == threats.len() {
                run.stack_break = Some(tick);
            }
        }
        if run.pilot_break.is_some() || run.stack_break.is_some() {
            run.ticks.resize(usize::from(HORIZON) + 1, frame);
            break;
        }
    }
    Ok(run)
}
