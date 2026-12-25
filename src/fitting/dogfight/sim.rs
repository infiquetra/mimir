//! One ship against one ship, both moving, in one-second steps.
//!
//! Flight is flat (two dimensions). Damage is the average the hit formulas
//! give, not rolled shot by shot, so the same [`Start`] always ends the same
//! way. The chance in the advice comes from varying the start.

use super::craft::*;

/// How one pilot flies. Distances in metres, shares from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    /// Range to hold while neither ship is webbed or scrambled.
    pub free_m: f64,
    /// Range to hold once one of them is.
    pub tight_m: f64,
    /// 0 sits at the range, 1 circles at full speed.
    pub orbit: f64,
    /// Share of the speed that goes straight in or out while far from the
    /// wanted range. Lower values spiral, which is harder to hit.
    pub straight: f64,
    /// Run the drive when farther out than the wanted range by this much.
    pub burn_over_m: f64,
    /// Run the drive when closer in than this share of the wanted range.
    pub burn_under: f64,
    /// Keep the drive running at the wanted range too.
    pub burn_always: bool,
    /// Capacitor share the drive and the neutralizers must leave.
    pub cap_keep: f64,
    pub neuts: bool,
    /// Repair a layer once it is below this share.
    pub repair_at: f64,
    /// Leave when this far behind in remaining hit points. Zero leaves at
    /// once, one or more never leaves.
    pub leave_behind: f64,
}

impl Plan {
    /// Circle at one range with the drive on until there.
    pub fn orbit_at(range_m: f64) -> Self {
        Self {
            free_m: range_m,
            tight_m: range_m,
            orbit: 1.0,
            straight: 0.8,
            burn_over_m: (range_m * 0.2).max(500.0),
            burn_under: 0.5,
            burn_always: false,
            cap_keep: 0.0,
            neuts: true,
            repair_at: 0.8,
            leave_behind: 1.0,
        }
    }
}

/// Everything that differs between two fights with the same ships and plans.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Start {
    pub distance_m: f64,
    /// Which way each pilot circles.
    pub spin: [f64; 2],
    /// Seconds before each pilot starts locking.
    pub lag_s: [f64; 2],
    /// Luck and handling: each side's damage is multiplied by this.
    pub luck: [f64; 2],
    /// Starting velocity of each ship as a share of its undriven top speed.
    pub drift: [[f64; 2]; 2],
}

impl Start {
    pub fn plain(distance_m: f64) -> Self {
        Self {
            distance_m,
            spin: [1.0, 1.0],
            lag_s: [1.0; 2],
            luck: [1.0; 2],
            drift: [[0.0; 2]; 2],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    /// This side won.
    Destroyed(usize),
    BothDestroyed,
    /// This side warped off.
    Left(usize),
    /// Time ran out, or nobody could hurt anybody any more.
    Undecided,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outcome {
    pub end: End,
    /// Remaining share of all hit points.
    pub left: [f64; 2],
    pub seconds: f64,
}

/// Warping off is a slightly worse result than being left alone.
const LEAVING: f64 = 0.03;

impl Outcome {
    /// Result for side 0 between -1.1 and 1.1. Side 1 gets the negative.
    pub fn score(&self) -> f64 {
        let ahead = 0.1 * (self.left[0] - self.left[1]);
        match self.end {
            End::Destroyed(winner) => 1.0 - 2.0 * winner as f64 + ahead,
            End::BothDestroyed => 0.0,
            End::Left(side) => ahead + LEAVING * (2.0 * side as f64 - 1.0),
            End::Undecided => ahead,
        }
    }
}

/// One second of a fight, for charts and explanations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub seconds: f64,
    pub distance_m: f64,
    pub hp: [f64; 2],
    pub cap: [f64; 2],
    /// Drive in use: 0 is none.
    pub gait: [usize; 2],
    /// Ammunition in the first battery, and whether it did damage.
    pub round: [usize; 2],
    pub firing: [bool; 2],
    /// Whether this side is kept from warping.
    pub held: [bool; 2],
    pub leaving: [bool; 2],
}

pub const HORIZON_S: f64 = 400.0;
/// Closer than this the ships would bump, which is not modelled.
const CLOSEST_M: f64 = 300.0;
/// Seconds without either ship reaching a new low before a fight counts as
/// undecided.
const QUIET_S: f64 = 75.0;
/// A new low is at least this share of all hit points below the last one.
const PROGRESS: f64 = 0.005;
/// Swap ammunition only for this much more damage.
const SWAP_GAIN: f64 = 1.3;
const WARP_COMMAND_S: f64 = 3.0;
const TACKLE_CYCLE_S: f64 = 5.0;

#[derive(Clone, Copy, Default)]
struct Layered {
    hard: [f64; 3],
    dry: [f64; 3],
    /// Sum over the layers, to rank ammunition.
    weight: f64,
}

impl Layered {
    fn new(dps: &Damage, target: &Craft) -> Self {
        let through = |res: &[Damage; 3]| {
            std::array::from_fn(|l| (0..4).map(|k| dps[k] * res[l][k]).sum::<f64>())
        };
        let hard = through(&target.resonance);
        Self {
            hard,
            dry: through(&target.resonance_dry),
            weight: hard.iter().sum(),
        }
    }
}

struct Table {
    rounds: [[Layered; MAX_ROUNDS]; MAX_BATTERIES],
    drones: [Layered; MAX_DRONES],
    pod: f64,
    lock_work: f64,
    /// Decay over one step of the capacitor, the shield and each gait.
    cap_fade: f64,
    shield_fade: f64,
    fades: [f64; 3],
}

/// Two ships with everything about the pairing worked out once.
pub struct Arena<'a> {
    pub craft: [&'a Craft; 2],
    table: [Table; 2],
    step_s: f64,
}

#[derive(Clone, Copy, Default)]
struct BatteryState {
    round: usize,
    /// Seconds of fire left in the magazine.
    fire: f64,
    /// Seconds until it can fire.
    busy: f64,
    fired: bool,
    /// Whether it did damage in the last step.
    firing: bool,
    score: [f64; MAX_ROUNDS],
}

#[derive(Clone, Copy, Default)]
struct Clock {
    wait: f64,
    spent: u16,
    pending: f64,
}

#[derive(Clone, Copy)]
struct Pilot {
    at: [f64; 2],
    velocity: [f64; 2],
    hp: [f64; 3],
    cap: f64,
    hard: bool,
    gait: usize,
    gait_left: f64,
    lag: f64,
    /// Lock work left, 1 to 0.
    lock: f64,
    batteries: [BatteryState; MAX_BATTERIES],
    drones_away: f64,
    repairs: [Clock; MAX_REPAIRS],
    injector: Clock,
    neuts: [f64; MAX_NEUTS],
    leaving: bool,
    leaving_for: f64,
    heading: [f64; 2],
}

/// What the other ship does to this one during a step.
#[derive(Clone, Copy)]
struct Pressure {
    slow: f64,
    scrammed: bool,
    held: bool,
    jam: Jam,
}

fn reach(distance: f64, optimal: f64, falloff: f64) -> f64 {
    if distance <= optimal {
        1.0
    } else if falloff <= 0.0 {
        0.0
    } else {
        let over = (distance - optimal) / falloff;
        (-over * over * std::f64::consts::LN_2).exp()
    }
}

/// Average damage of a turret as a share of its listed damage.
pub fn turret_share(tracking_term: f64, range_term: f64) -> f64 {
    let term = tracking_term * tracking_term + range_term * range_term;
    if term > 12.0 {
        return 0.0;
    }
    let c = (-term * std::f64::consts::LN_2).exp();
    if c < 0.01 {
        3.0 * c
    } else {
        0.03 + (c * c - 1e-4) / 2.0 + 0.49 * (c - 0.01)
    }
}

/// Share of listed damage a missile does.
pub fn missile_share(signature: f64, speed: f64, size: f64, blast_ms: f64, reduction: f64) -> f64 {
    let ratio = signature / size;
    let slow = ratio * blast_ms / speed.max(1e-3);
    let applied = if slow >= 1.0 {
        1.0
    } else {
        (slow.ln() * reduction).exp()
    };
    applied.min(ratio).min(1.0)
}

struct View {
    distance: f64,
    angular: f64,
    /// Target speed, and its part straight away from the shooter.
    speed: f64,
    away: f64,
    signature: f64,
}

fn share(aim: &Aim, view: &View, jam: &Jam) -> f64 {
    match *aim {
        Aim::Turret {
            tracking,
            signature_m,
            optimal_m,
            falloff_m,
        } => {
            let over = view.distance - optimal_m * (1.0 + jam.turret_optimal);
            let falloff = (falloff_m * (1.0 + jam.turret_falloff)).max(1.0);
            if over > 3.5 * falloff {
                return 0.0;
            }
            let track = (tracking * (1.0 + jam.tracking)).max(1e-9);
            turret_share(
                view.angular * signature_m / (track * view.signature),
                over.max(0.0) / falloff,
            )
        }
        Aim::Missile {
            explosion_m,
            explosion_ms,
            reduction,
            range_m,
            speed_ms,
        } => {
            let gain = speed_ms - view.away.max(0.0);
            if gain <= 0.0 || view.distance * speed_ms > range_m * (1.0 + jam.missile_range) * gain
            {
                return 0.0;
            }
            missile_share(
                view.signature,
                view.speed,
                explosion_m * (1.0 + jam.explosion_size),
                explosion_ms * (1.0 + jam.explosion_speed),
                reduction,
            )
        }
    }
}

fn drone_share(d: &Drones, view: &View) -> f64 {
    if d.speed_ms < 100.0 {
        // Sentries shoot from about where they were dropped.
        return turret_share(
            view.angular * d.signature_m / (d.tracking * view.signature),
            (view.distance - d.optimal_m).max(0.0) / d.falloff_m.max(1.0),
        );
    }
    let near = turret_share(
        d.orbit_ms / d.orbit_m.max(100.0) * d.signature_m / (d.tracking * view.signature),
        (d.orbit_m - d.optimal_m).max(0.0) / d.falloff_m.max(1.0),
    );
    // A target faster than their orbit makes them chase instead of shoot.
    let chase = (d.speed_ms - view.speed) / (d.speed_ms - d.orbit_ms).max(1.0);
    near * chase.clamp(0.0, 1.0)
}

/// Exact answer of the game's recharge curve over one step.
fn recharge(value: &mut f64, full: f64, fade: f64) {
    if *value < full {
        let gone = 1.0 - (*value / full).max(0.0).sqrt();
        let rest = 1.0 - gone * fade;
        *value = full * rest * rest;
    }
}

fn hurt(hp: &mut [f64; 3], damage: &[f64; 3]) -> bool {
    let mut rest = 1.0;
    for layer in 0..3 {
        if hp[layer] <= 0.0 {
            continue;
        }
        let taken = damage[layer] * rest;
        if taken < hp[layer] {
            hp[layer] -= taken;
            return false;
        }
        rest *= 1.0 - hp[layer] / taken;
        hp[layer] = 0.0;
    }
    true
}

impl<'a> Arena<'a> {
    pub fn new(a: &'a Craft, b: &'a Craft) -> Self {
        Self::with_step(a, b, 1.0)
    }

    /// A finer step than the game's own second, to check the results hold.
    pub fn with_step(a: &'a Craft, b: &'a Craft, step_s: f64) -> Self {
        let table = |me: &Craft, other: &Craft| {
            let mut rounds = [[Layered::default(); MAX_ROUNDS]; MAX_BATTERIES];
            for (row, battery) in rounds.iter_mut().zip(&me.batteries) {
                for (cell, round) in row.iter_mut().zip(&battery.rounds) {
                    *cell = Layered::new(&round.dps, other);
                }
            }
            let mut drones = [Layered::default(); MAX_DRONES];
            for (cell, d) in drones.iter_mut().zip(&me.drones) {
                *cell = Layered::new(&d.dps, other);
            }
            Table {
                rounds,
                drones,
                pod: me
                    .pod
                    .map_or(0.0, |p| p.dps.min(p.share_per_s * other.total_hp())),
                lock_work: me.scan_resolution / 40_000.0,
                cap_fade: (-5.0 * step_s / me.cap_recharge_s).exp(),
                shield_fade: (-5.0 * step_s / me.shield_recharge_s).exp(),
                fades: std::array::from_fn(|i| {
                    me.gaits
                        .get(i)
                        .map_or(0.0, |g| (-step_s / g.inertia_s).exp())
                }),
            }
        };
        Self {
            craft: [a, b],
            table: [table(a, b), table(b, a)],
            step_s,
        }
    }

    pub fn fight(&self, plans: [&Plan; 2], start: &Start) -> Outcome {
        self.watch(plans, start, |_| {})
    }

    fn pilot(&self, side: usize, start: &Start) -> Pilot {
        let craft = self.craft[side];
        let speed = craft.gaits[0].speed_ms;
        let mut batteries = [BatteryState::default(); MAX_BATTERIES];
        for (state, battery) in batteries.iter_mut().zip(&craft.batteries) {
            state.fire = battery.rounds[0].magazine_s;
        }
        Pilot {
            at: [start.distance_m * side as f64, 0.0],
            velocity: start.drift[side].map(|v| v * speed),
            hp: craft.hp,
            cap: craft.capacitor_gj,
            hard: true,
            gait: 0,
            gait_left: 0.0,
            lag: start.lag_s[side],
            lock: 1.0,
            batteries,
            drones_away: f64::NAN,
            repairs: [Clock::default(); MAX_REPAIRS],
            injector: Clock::default(),
            neuts: [0.0; MAX_NEUTS],
            leaving: false,
            leaving_for: 0.0,
            heading: [0.0; 2],
        }
    }

    pub fn watch(&self, plans: [&Plan; 2], start: &Start, mut see: impl FnMut(Frame)) -> Outcome {
        let dt = self.step_s;
        let mut pilots = [self.pilot(0, start), self.pilot(1, start)];
        let full = self.craft.map(Craft::total_hp);
        let left = |p: &[Pilot; 2]| [0, 1].map(|i| p[i].hp.iter().sum::<f64>() / full[i]);
        let mut seconds = 0.0;
        let mut quiet = 0.0;
        let mut low = [1.0_f64; 2];
        let mut step = 0_u32;
        while seconds < HORIZON_S && quiet < QUIET_S {
            seconds += dt;
            step += 1;
            let (line, distance) = between(&pilots);
            for (i, p) in pilots.iter_mut().enumerate() {
                self.breathe(i, p, distance, dt);
            }
            self.drain(&mut pilots, plans, distance, dt);
            let pressure = {
                let [a, b] = &mut pilots;
                let on_b = self.tackle(0, a, distance, dt);
                let on_a = self.tackle(1, b, distance, dt);
                [on_a, on_b]
            };
            let fraction = left(&pilots);
            let engaged = pressure.iter().any(|p| p.scrammed || p.slow < 1.0);
            let along =
                [0, 1].map(|i| pilots[i].velocity[0] * line[0] + pilots[i].velocity[1] * line[1]);
            let receding = [along[1], -along[0]];
            let passing = sideways(&pilots, line);
            for i in 0..2 {
                let towards = if i == 0 { line } else { line.map(|v| -v) };
                let behind = fraction[1 - i] - fraction[i];
                self.fly(
                    i,
                    &mut pilots[i],
                    plans[i],
                    &pressure[i],
                    &Sight {
                        towards,
                        distance,
                        receding: receding[i],
                        sideways: passing,
                        engaged,
                        behind,
                        spin: start.spin[i],
                    },
                    dt,
                );
            }
            let (line, distance) = between(&pilots);
            let angular = sideways(&pilots, line) / distance;
            let mut damage = [[0.0; 3]; 2];
            for i in 0..2 {
                let target = 1 - i;
                let velocity = pilots[target].velocity;
                let away = velocity[0] * line[0] + velocity[1] * line[1];
                let view = View {
                    distance,
                    angular,
                    speed: length(velocity),
                    away: if i == 0 { away } else { -away },
                    signature: self.craft[target].gaits[pilots[target].gait].signature_m
                        * (1.0 + pressure[target].jam.signature),
                };
                let hard = pilots[target].hard;
                damage[target] =
                    self.shoot(i, &mut pilots[i], &view, &pressure[i].jam, hard, step, dt);
                damage[target].iter_mut().for_each(|v| *v *= start.luck[i]);
            }
            let dead = [0, 1].map(|i| hurt(&mut pilots[i].hp, &damage[i]));
            for i in 0..2 {
                if !dead[i] {
                    self.mend(i, &mut pilots[i], plans[i], dt);
                }
            }
            let remaining = left(&pilots);
            quiet += dt;
            for (low, now) in low.iter_mut().zip(remaining) {
                if now < *low - PROGRESS {
                    *low = now;
                    quiet = 0.0;
                }
            }
            see(Frame {
                seconds,
                distance_m: distance,
                hp: remaining,
                cap: [0, 1].map(|i| pilots[i].cap / self.craft[i].capacitor_gj),
                gait: [pilots[0].gait, pilots[1].gait],
                round: [pilots[0].batteries[0].round, pilots[1].batteries[0].round],
                firing: [pilots[0].batteries[0].firing, pilots[1].batteries[0].firing],
                held: [pressure[0].held, pressure[1].held],
                leaving: [pilots[0].leaving, pilots[1].leaving],
            });
            let end = match dead {
                [true, true] => Some(End::BothDestroyed),
                [true, false] => Some(End::Destroyed(1)),
                [false, true] => Some(End::Destroyed(0)),
                _ => (0..2)
                    .find(|&i| self.warps(i, &pilots[i], &pressure[i]))
                    .map(End::Left),
            };
            if let Some(end) = end {
                return Outcome {
                    end,
                    left: left(&pilots),
                    seconds,
                };
            }
        }
        Outcome {
            end: End::Undecided,
            left: left(&pilots),
            seconds,
        }
    }

    /// Recharge, capacitor injection, hardeners and locking.
    fn breathe(&self, side: usize, p: &mut Pilot, distance: f64, dt: f64) {
        let c = self.craft[side];
        recharge(&mut p.cap, c.capacitor_gj, self.table[side].cap_fade);
        if p.hp[0] < c.hp[0] {
            recharge(&mut p.hp[0], c.hp[0], self.table[side].shield_fade);
        }
        if let Some(i) = c.injector {
            p.injector.wait -= dt;
            let room = c.capacitor_gj - p.cap;
            let wanted = room >= i.gj || p.cap < 0.25 * c.capacitor_gj;
            if p.injector.wait <= 0.0 && wanted {
                p.cap = (p.cap + i.gj).min(c.capacitor_gj);
                p.injector.wait = i.cycle_s;
                p.injector.spent += 1;
                if p.injector.spent >= i.charges {
                    p.injector.spent = 0;
                    p.injector.wait += i.reload_s;
                }
            }
        }
        p.hard = p.cap >= c.hardeners_gj_s * TACKLE_CYCLE_S;
        if p.hard {
            p.cap -= c.hardeners_gj_s * dt;
        }
        p.lag -= dt;
        if p.lock <= 0.0 && distance > c.lock_range_m {
            p.lock = 1.0;
        }
    }

    fn drain(&self, pilots: &mut [Pilot; 2], plans: [&Plan; 2], distance: f64, dt: f64) {
        let before = [pilots[0].cap, pilots[1].cap];
        let mut change = [0.0; 2];
        for i in 0..2 {
            let c = self.craft[i];
            if c.neuts.is_empty() {
                continue;
            }
            let locked = pilots[i].lock <= 0.0;
            let keep = plans[i].cap_keep * c.capacitor_gj;
            for (n, wait) in c.neuts.iter().zip(&mut pilots[i].neuts) {
                *wait -= dt;
                if *wait > 0.0 || !locked {
                    continue;
                }
                let part = reach(distance, n.optimal_m, n.falloff_m);
                if part < 0.1 {
                    continue;
                }
                if n.steals {
                    if before[1 - i] > before[i] {
                        let taken = (n.gj * part).min(before[1 - i]);
                        change[1 - i] -= taken;
                        change[i] += taken;
                        *wait = n.cycle_s;
                    }
                } else if plans[i].neuts && before[i] + change[i].min(0.0) >= n.cost_gj + keep {
                    change[i] -= n.cost_gj;
                    change[1 - i] -= n.gj * part;
                    *wait = n.cycle_s;
                }
            }
        }
        for i in 0..2 {
            pilots[i].cap = (pilots[i].cap + change[i]).clamp(0.0, self.craft[i].capacitor_gj);
        }
    }

    /// What `side` does to the other ship, paid from its own capacitor.
    fn tackle(&self, side: usize, p: &mut Pilot, distance: f64, dt: f64) -> Pressure {
        let c = self.craft[side];
        let mut out = Pressure {
            slow: 1.0,
            scrammed: false,
            held: false,
            jam: Jam::default(),
        };
        if p.lock > 0.0 {
            return out;
        }
        // These modules pay for a whole cycle at once, about five seconds.
        let mut pay = |cost: f64| {
            let paid = p.cap >= cost * TACKLE_CYCLE_S;
            if paid {
                p.cap -= cost * dt;
            }
            paid
        };
        if let Some(t) = c.scram {
            out.scrammed = distance <= t.reach_m && pay(t.cost_gj_s);
            out.held = out.scrammed;
        }
        let mut webs = 0;
        for w in &c.webs {
            let part = reach(distance, w.optimal_m, w.falloff_m);
            if part > 0.05 && pay(w.cost_gj_s) {
                // The game's stacking penalty for equal effects.
                let stacked = [1.0, 0.869_119_980_8, 0.570_583_143_5][webs.min(2)];
                out.slow *= 1.0 - w.strength * part * stacked;
                webs += 1;
            }
        }
        if let (false, Some(t)) = (out.held, c.point) {
            out.held = distance <= t.reach_m && pay(t.cost_gj_s);
        }
        for j in &c.jams {
            let part = reach(distance, j.optimal_m, j.falloff_m);
            if part < 0.05 || !pay(j.cost_gj_s) {
                continue;
            }
            let sum = &mut out.jam;
            sum.signature += j.signature * part;
            sum.tracking += j.tracking * part;
            sum.turret_optimal += j.turret_optimal * part;
            sum.turret_falloff += j.turret_falloff * part;
            sum.missile_range += j.missile_range * part;
            sum.explosion_size += j.explosion_size * part;
            sum.explosion_speed += j.explosion_speed * part;
            sum.lock_range += j.lock_range * part;
        }
        // Stacking penalties keep the game away from total loss.
        let j = &mut out.jam;
        for v in [
            &mut j.tracking,
            &mut j.turret_optimal,
            &mut j.turret_falloff,
            &mut j.missile_range,
            &mut j.explosion_speed,
            &mut j.lock_range,
        ] {
            *v = v.max(-0.8);
        }
        out
    }

    fn fly(&self, side: usize, p: &mut Pilot, plan: &Plan, on: &Pressure, s: &Sight, dt: f64) {
        let c = self.craft[side];
        if !p.leaving
            && plan.leave_behind < 1.0
            && (plan.leave_behind <= 0.0 || s.behind > plan.leave_behind)
        {
            p.leaving = true;
            p.heading = s.towards.map(|v| -v);
        }
        let range = if s.engaged { plan.tight_m } else { plan.free_m };
        // Drives run whole cycles. A scrambler stops a microwarpdrive at once.
        p.gait_left -= dt;
        if on.scrammed && c.gaits[p.gait].micro {
            p.gait = 0;
            p.gait_left = 0.0;
        }
        if p.gait_left <= 0.0 && c.gaits.len() > 1 {
            let wanted = if p.leaving {
                on.held
            } else {
                plan.burn_always
                    || s.distance > range + plan.burn_over_m
                    || s.distance < range * plan.burn_under
            };
            p.gait = 0;
            if wanted {
                let keep = if p.leaving {
                    0.0
                } else {
                    plan.cap_keep * c.capacitor_gj
                };
                let drive = c
                    .gaits
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, g)| !(g.micro && on.scrammed) && p.cap >= g.cost_gj + keep);
                if let Some((i, g)) = drive {
                    p.gait = i;
                    p.gait_left = g.cycle_s;
                    p.cap -= g.cost_gj;
                }
            }
        }
        let gait = &c.gaits[p.gait];
        let top = gait.speed_ms * on.slow;
        let want = if p.leaving {
            p.leaving_for += dt;
            if on.held {
                p.heading = s.towards.map(|v| -v);
            }
            p.heading.map(|v| v * top)
        } else {
            // Match the target's own movement and close the gap no faster
            // than the ship can brake. Circling needs a steady pull inward:
            // a heavy or fast ship cannot fly a tight circle at full speed.
            let gap = (s.distance - range) / (2.0 * gait.inertia_s).max(2.0) + s.receding;
            let most = plan.straight * top;
            let pull = gait.inertia_s * s.sideways * s.sideways / s.distance;
            let straight = ((gap.clamp(-most, most) + pull) / top.max(1.0)).clamp(-1.0, 1.0);
            let aside = plan.orbit * (1.0 - straight * straight).sqrt() * s.spin;
            let [x, y] = s.towards;
            [
                top * (straight * x - aside * y),
                top * (straight * y + aside * x),
            ]
        };
        let fade = self.table[side].fades[p.gait];
        for (k, want) in want.into_iter().enumerate() {
            let gap = p.velocity[k] - want;
            p.at[k] += want * dt + gap * gait.inertia_s * (1.0 - fade);
            p.velocity[k] = want + gap * fade;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn shoot(
        &self,
        side: usize,
        p: &mut Pilot,
        view: &View,
        jam: &Jam,
        hard: bool,
        step: u32,
        dt: f64,
    ) -> [f64; 3] {
        let c = self.craft[side];
        let table = &self.table[side];
        let mut total = [0.0; 3];
        let lock_range = c.lock_range_m * (1.0 + jam.lock_range);
        if view.distance > lock_range {
            p.lock = p.lock.max(1.0);
            return total;
        }
        let was_locked = p.lock <= 0.0;
        if !was_locked && p.lag <= 0.0 {
            p.lock -= dt * table.lock_work * view.signature.asinh().powi(2);
        }
        let choose = step % 4 == 1;
        for (b, (battery, state)) in c.batteries.iter().zip(&mut p.batteries).enumerate() {
            let pick = |l: &Layered| if hard { l.hard } else { l.dry };
            state.firing = false;
            if choose && battery.rounds.len() > 1 {
                let mut best = 0;
                for (r, round) in battery.rounds.iter().enumerate() {
                    let now = share(&round.aim, view, jam) * table.rounds[b][r].weight;
                    let old = &mut state.score[r];
                    *old = if state.fired {
                        0.6 * *old + 0.4 * now
                    } else {
                        now
                    };
                    if state.score[r] > state.score[best] {
                        best = r;
                    }
                }
                let better = state.score[best] > SWAP_GAIN * state.score[state.round];
                let free = !state.fired && state.score[best] > state.score[state.round];
                if best != state.round && (free || (better && state.busy <= 0.0)) {
                    if state.fired {
                        state.busy = battery.rounds[best].swap_s;
                    }
                    state.round = best;
                    state.fire = battery.rounds[best].magazine_s;
                }
            }
            if !was_locked {
                continue;
            }
            if state.busy > 0.0 {
                state.busy -= dt;
                continue;
            }
            let round = &battery.rounds[state.round];
            let part = share(&round.aim, view, jam);
            if part <= 0.0 {
                continue;
            }
            if !state.fired {
                state.fired = true;
                if let Aim::Missile { speed_ms, .. } = round.aim {
                    state.busy = view.distance / speed_ms;
                    if state.busy > dt {
                        continue;
                    }
                }
            }
            let cost = round.cap_gj_s * dt;
            if p.cap < cost {
                continue;
            }
            p.cap -= cost;
            state.firing = true;
            let layers = pick(&table.rounds[b][state.round]);
            for l in 0..3 {
                total[l] += layers[l] * part * dt;
            }
            state.fire -= dt;
            if state.fire <= 0.0 {
                state.fire = round.magazine_s;
                state.busy = round.reload_s;
            }
        }
        if !was_locked {
            return total;
        }
        if c.pod.is_some_and(|x| view.distance <= x.range_m) {
            total.iter_mut().for_each(|v| *v += table.pod * dt);
        }
        if !c.drones.is_empty() && view.distance <= c.drone_range_m {
            if p.drones_away.is_nan() {
                let slowest = c
                    .drones
                    .iter()
                    .map(|d| d.speed_ms)
                    .filter(|v| *v >= 100.0)
                    .fold(f64::INFINITY, f64::min);
                p.drones_away = 2.0 + view.distance / slowest;
            }
            p.drones_away -= dt;
            if p.drones_away <= 0.0 {
                for (d, l) in c.drones.iter().zip(&table.drones) {
                    let part = drone_share(d, view) * dt;
                    let layers = if hard { l.hard } else { l.dry };
                    for k in 0..3 {
                        total[k] += layers[k] * part;
                    }
                }
            }
        }
        total
    }

    fn mend(&self, side: usize, p: &mut Pilot, plan: &Plan, dt: f64) {
        let c = self.craft[side];
        for (r, clock) in c.repairs.iter().zip(&mut p.repairs) {
            let full = c.hp[r.layer];
            let hp = &mut p.hp[r.layer];
            clock.wait -= dt;
            if clock.pending > 0.0 && clock.wait <= clock.pending_until(r) {
                *hp = (*hp + clock.pending).min(full);
                clock.pending = 0.0;
            }
            let wanted = *hp < plan.repair_at * full && full - *hp >= 0.5 * r.hp;
            if clock.wait > 0.0 || !wanted || p.cap < r.cost_gj {
                continue;
            }
            p.cap -= r.cost_gj;
            clock.wait += r.cycle_s;
            clock.wait = clock.wait.max(r.cycle_s - dt);
            if r.charges > 0 {
                clock.spent += 1;
                if clock.spent >= r.charges {
                    clock.spent = 0;
                    clock.wait += r.reload_s;
                }
            }
            if r.layer == 0 {
                *hp = (*hp + r.hp).min(full);
            } else {
                // Armor and structure repairs land when the cycle ends.
                clock.pending = r.hp;
            }
        }
    }

    fn warps(&self, side: usize, p: &Pilot, on: &Pressure) -> bool {
        if !p.leaving || on.held || p.leaving_for < WARP_COMMAND_S {
            return false;
        }
        let top = self.craft[side].gaits[p.gait].speed_ms * on.slow;
        p.velocity[0] * p.heading[0] + p.velocity[1] * p.heading[1] >= 0.75 * top
    }
}

impl Clock {
    /// Clock reading at which the running cycle ends: a reload may follow it.
    fn pending_until(&self, r: &Repair) -> f64 {
        if r.charges > 0 && self.spent == 0 {
            r.reload_s
        } else {
            0.0
        }
    }
}

struct Sight {
    towards: [f64; 2],
    distance: f64,
    /// The target's speed straight away from this ship.
    receding: f64,
    /// How fast the ships pass each other sideways.
    sideways: f64,
    engaged: bool,
    behind: f64,
    spin: f64,
}

/// Faster than `hypot`, and these numbers can neither overflow nor vanish.
fn length(v: [f64; 2]) -> f64 {
    (v[0] * v[0] + v[1] * v[1]).sqrt()
}

/// Speed of the two ships past each other, across the line between them.
fn sideways(p: &[Pilot; 2], line: [f64; 2]) -> f64 {
    let relative = [0, 1].map(|k| p[1].velocity[k] - p[0].velocity[k]);
    (line[0] * relative[1] - line[1] * relative[0]).abs()
}

/// Unit vector from side 0 to side 1 and the distance.
fn between(p: &[Pilot; 2]) -> ([f64; 2], f64) {
    let gap = [p[1].at[0] - p[0].at[0], p[1].at[1] - p[0].at[1]];
    let distance = length(gap);
    if distance < 1.0 {
        return ([1.0, 0.0], CLOSEST_M);
    }
    (gap.map(|v| v / distance), distance.max(CLOSEST_M))
}
