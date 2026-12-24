//! Turns evaluated attributes into the numbers a pilot reads.

use super::attr;
use super::capacitor::{self, Drain};
use super::effects;
use super::engine::{ItemId, Sheet, CHARACTER, SHIP};
use super::{Fit, State};

pub use super::capacitor::CapState;

/// EM, thermal, kinetic, explosive.
pub type Damage = [f64; 4];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShipStats {
    pub cpu_used: f64,
    pub cpu_output: f64,
    pub power_used: f64,
    pub power_output: f64,
    pub calibration_used: f64,
    pub calibration_output: f64,
    /// Shield, armor, hull.
    pub hp: [f64; 3],
    pub resonance: [Damage; 3],
    /// Effective hit points against equal parts of each damage type.
    pub ehp: [f64; 3],
    pub velocity: f64,
    pub mass: f64,
    pub agility: f64,
    pub align_secs: f64,
    pub signature: f64,
    pub warp_au: f64,
    pub capacitor: f64,
    pub capacitor_recharge_secs: f64,
    pub capacitor_peak: f64,
    pub capacitor_used: f64,
    /// Capacitor boosters and nosferatus, per second.
    pub capacitor_added: f64,
    pub capacitor_state: CapState,
    pub shield_recharge_secs: f64,
    pub shield_peak: f64,
    pub lock_range: f64,
    pub scan_resolution: f64,
    pub max_targets: f64,
    /// Radar, ladar, magnetometric, gravimetric.
    pub sensors: [f64; 4],
    pub drone_bandwidth_used: f64,
    pub drone_bandwidth: f64,
    pub drone_bay_used: f64,
    pub drone_bay: f64,
    pub drone_range: f64,
    pub max_active_drones: f64,
    pub turret_hardpoints: f64,
    pub launcher_hardpoints: f64,
    /// High, medium, low, rig, subsystem.
    pub slots: [f64; 5],
    pub cargo: f64,
    /// Shield, armor, hull repair per second with every repairer running.
    pub repair: [f64; 3],
    pub repair_sustained: [f64; 3],
    pub dps_weapon: f64,
    pub dps_drone: f64,
    pub dps_fighter: f64,
    pub volley: f64,
    pub mining: f64,
    /// Shield, armor, hull, capacitor given to others per second.
    pub remote: [f64; 4],
    pub fighter_bay: f64,
    pub fighter_bay_used: f64,
    pub fighter_tubes: f64,
}

impl ShipStats {
    pub fn dps_total(&self) -> f64 {
        self.dps_weapon + self.dps_drone + self.dps_fighter
    }

    pub fn ehp_total(&self) -> f64 {
        self.ehp.iter().sum()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModuleStats {
    pub type_id: i64,
    pub state: State,
    pub charge: Option<i64>,
    pub cpu: f64,
    pub power: f64,
    pub cycle_ms: Option<f64>,
    pub reactivation_ms: f64,
    pub capacitor_per_sec: f64,
    pub dps: Damage,
    pub volley: Damage,
    /// Damage per second no resistance reduces (breacher pods).
    pub dps_pure: f64,
    pub optimal: Option<f64>,
    pub falloff: Option<f64>,
    pub tracking: Option<f64>,
    pub signature_resolution: Option<f64>,
    pub missile_range: Option<f64>,
    pub explosion_radius: Option<f64>,
    pub explosion_velocity: Option<f64>,
    pub damage_reduction_factor: Option<f64>,
    /// Capacitor one activation costs.
    pub activation: f64,
    /// Activations per load and the reload time, for loaded modules.
    pub magazine: Option<(f64, f64)>,
    /// Capacitor one booster charge gives back.
    pub injected: Option<f64>,
    /// Percent change a web or grappler makes to the target's speed.
    pub speed_change: Option<f64>,
    /// Hit points per cycle.
    pub repair: Option<f64>,
    pub mining: Option<f64>,
    pub neutralised: Option<f64>,
    /// Settled resonances of a reactive hardener.
    pub adapted: Option<Damage>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DroneStats {
    pub type_id: i64,
    pub dps: f64,
    pub volley: f64,
    pub optimal: Option<f64>,
    pub falloff: Option<f64>,
    pub tracking: Option<f64>,
    pub velocity: f64,
    pub hp: [f64; 3],
    pub ehp: [f64; 3],
    pub mining: f64,
    pub repair: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FighterStats {
    pub type_id: i64,
    pub dps: f64,
    pub volley: f64,
    pub velocity: f64,
    pub hp: [f64; 3],
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FitStats {
    pub ship: ShipStats,
    /// Same order as [`Fit::modules`]. Unpublished types are left out.
    pub modules: Vec<ModuleStats>,
    pub drones: Vec<DroneStats>,
    pub fighters: Vec<FighterStats>,
}

pub(crate) fn sum(damage: Damage) -> f64 {
    damage.iter().sum()
}

pub fn collect(fit: &Fit, sheet: &Sheet<'_>) -> FitStats {
    let modules: Vec<ModuleStats> = sheet.modules.iter().map(|m| module(sheet, *m)).collect();
    let mut ship = hull(sheet);
    let mut pod = 0.0_f64;
    for (item, m) in sheet.modules.iter().zip(&modules) {
        if m.state >= State::Online {
            ship.cpu_used += m.cpu;
            ship.power_used += m.power;
        }
        ship.calibration_used += sheet.get(*item, attr::CALIBRATION_COST).unwrap_or(0.0);
        if m.state >= State::Active {
            ship.dps_weapon += sum(m.dps);
            ship.volley += sum(m.volley);
            // A target only ever suffers from its strongest breacher pod.
            pod = pod.max(m.dps_pure);
            ship.mining += m.mining.unwrap_or(0.0);
        }
    }
    ship.dps_weapon += pod;
    ship.volley += pod;
    repairs(sheet, &modules, &mut ship);
    capacitor_use(sheet, &modules, &mut ship);
    sustain_repairs(sheet, &modules, &mut ship);

    let mut drones = Vec::new();
    for (item, input) in sheet.drones.iter().zip(&fit.drones) {
        let stats = drone(sheet, *item, f64::from(input.active));
        ship.dps_drone += stats.dps;
        ship.volley += stats.volley;
        ship.mining += stats.mining;
        let bandwidth = sheet.value(*item, attr::DRONE_BANDWIDTH_USED);
        ship.drone_bandwidth_used += bandwidth * f64::from(input.active);
        ship.drone_bay_used += sheet.value(*item, attr::VOLUME) * f64::from(input.count);
        if let Some(layer) = effects::remote_repair_layer(sheet.items[*item].row) {
            ship.remote[layer] += stats.repair;
        }
        drones.push(stats);
    }
    let mut fighters = Vec::new();
    for (item, input) in sheet.fighters.iter().zip(&fit.fighters) {
        let stats = fighter(sheet, *item, input.count);
        ship.dps_fighter += stats.dps;
        ship.volley += stats.volley;
        ship.fighter_bay_used += sheet.value(*item, attr::VOLUME) * f64::from(input.count);
        fighters.push(stats);
    }
    FitStats {
        ship,
        modules,
        drones,
        fighters,
    }
}

fn layers(sheet: &Sheet<'_>, item: ItemId) -> ([f64; 3], [Damage; 3], [f64; 3]) {
    let hp = [attr::SHIELD_CAPACITY, attr::ARMOR_HP, attr::HP].map(|a| sheet.value(item, a));
    let resonance = [
        attr::SHIELD_RESONANCES,
        attr::ARMOR_RESONANCES,
        attr::HULL_RESONANCES,
    ]
    .map(|layer| layer.map(|a| sheet.value(item, a)));
    let ehp = std::array::from_fn(|i| {
        let taken = sum(resonance[i]) / 4.0;
        if taken > 0.0 {
            hp[i] / taken
        } else {
            hp[i]
        }
    });
    (hp, resonance, ehp)
}

fn hull(sheet: &Sheet<'_>) -> ShipStats {
    let v = |a| sheet.value(SHIP, a);
    let (hp, resonance, ehp) = layers(sheet, SHIP);
    let capacitor = v(attr::CAPACITOR_CAPACITY);
    let capacitor_recharge_secs = v(attr::RECHARGE_RATE) / 1000.0;
    let shield_recharge_secs = v(attr::SHIELD_RECHARGE_RATE) / 1000.0;
    let (mass, agility) = (v(attr::MASS), v(attr::AGILITY));
    // Strategic cruisers have had four subsystems since 2017; the published
    // slot count was never lowered from five.
    let subsystem_slots = v(attr::SUBSYSTEM_SLOTS).min(4.0);
    ShipStats {
        cpu_output: v(attr::CPU_OUTPUT),
        power_output: v(attr::POWER_OUTPUT),
        calibration_output: v(attr::CALIBRATION),
        hp,
        resonance,
        ehp,
        velocity: v(attr::MAX_VELOCITY),
        mass,
        agility,
        align_secs: -(0.25_f64.ln()) * agility * mass / 1.0e6,
        signature: v(attr::SIGNATURE_RADIUS),
        warp_au: v(attr::BASE_WARP_SPEED) * v(attr::WARP_SPEED_MULTIPLIER),
        capacitor,
        capacitor_recharge_secs,
        capacitor_peak: peak_recharge(capacitor, capacitor_recharge_secs),
        shield_recharge_secs,
        shield_peak: peak_recharge(hp[0], shield_recharge_secs),
        lock_range: v(attr::MAX_TARGET_RANGE),
        scan_resolution: v(attr::SCAN_RESOLUTION),
        max_targets: v(attr::MAX_LOCKED_TARGETS)
            .min(sheet.value(CHARACTER, attr::MAX_LOCKED_TARGETS)),
        sensors: attr::SENSOR_STRENGTHS.map(v),
        drone_bandwidth: v(attr::DRONE_BANDWIDTH),
        drone_bay: v(attr::DRONE_CAPACITY),
        drone_range: sheet.value(CHARACTER, attr::DRONE_CONTROL_RANGE),
        max_active_drones: sheet.value(CHARACTER, attr::MAX_ACTIVE_DRONES),
        turret_hardpoints: v(attr::TURRET_HARDPOINTS),
        launcher_hardpoints: v(attr::LAUNCHER_HARDPOINTS),
        slots: [
            v(attr::HI_SLOTS),
            v(attr::MED_SLOTS),
            v(attr::LOW_SLOTS),
            v(attr::RIG_SLOTS),
            subsystem_slots,
        ],
        cargo: v(attr::CAPACITY),
        fighter_bay: v(attr::FIGHTER_CAPACITY),
        fighter_tubes: v(attr::FIGHTER_TUBES),
        ..ShipStats::default()
    }
}

/// Passive recharge is fastest at 25% full: 2.5 times the average rate.
fn peak_recharge(amount: f64, seconds: f64) -> f64 {
    if seconds > 0.0 {
        2.5 * amount / seconds
    } else {
        0.0
    }
}

/// Milliseconds per activation, before any forced pause.
pub(crate) fn cycle_ms(sheet: &Sheet<'_>, item: ItemId) -> Option<f64> {
    attr::CYCLE_TIMES
        .into_iter()
        .filter_map(|a| sheet.get(item, a).filter(|v| *v > 0.0))
        .max_by(f64::total_cmp)
}

/// Average flight distance from the ship's center. The server ends flights on
/// whole seconds, and a missile first has to clear the hull and speed up.
fn missile_range(sheet: &Sheet<'_>, charge: ItemId) -> f64 {
    let velocity = sheet.value(charge, attr::MAX_VELOCITY);
    if velocity <= 0.0 {
        return 0.0;
    }
    let radius = sheet.value(SHIP, attr::RADIUS);
    let flight = sheet.value(charge, attr::FLIGHT_TIME) / 1000.0 + radius / velocity;
    let inertia = sheet.value(charge, attr::MASS) * sheet.value(charge, attr::AGILITY) / 1.0e6;
    let reach = |t: f64| velocity * (t - t.min(inertia) / 2.0) - radius;
    let part = flight.fract();
    let range = reach(flight.floor()) * (1.0 - part) + reach(flight.ceil()) * part;
    match sheet.get(charge, attr::SEEKER_RANGE) {
        Some(seeker) if sheet.items[charge].row.has_effect(effects::AUTO_TARGETING) => {
            range.min(seeker - radius)
        }
        _ => range,
    }
}

/// How many charges fit, how many one activation uses, and the reload time.
pub(crate) fn magazine(sheet: &Sheet<'_>, item: ItemId) -> Option<(f64, f64)> {
    let charge = sheet.items[item].other?;
    let volume = sheet.value(charge, attr::VOLUME);
    if volume <= 0.0 {
        return None;
    }
    let loaded = (sheet.value(item, attr::CAPACITY) / volume + 1e-9).floor();
    let rate = sheet.get(item, attr::CHARGE_RATE).unwrap_or(1.0).max(1.0);
    let shots = (loaded / rate).floor();
    let reload = sheet.value(item, attr::RELOAD_TIME);
    (shots > 0.0).then_some((shots, reload))
}

fn optimal(sheet: &Sheet<'_>, item: ItemId) -> Option<f64> {
    let row = sheet.items[item].row;
    let range = attr::RANGES
        .into_iter()
        .chain(attr::SCANNER_RANGES)
        .find_map(|a| row.attribute(a).map(|_| sheet.value(item, a)))?;
    if effects::is_burst_projector(row) {
        // Aimed from the ship's center, shown from its surface.
        return Some(range - sheet.value(SHIP, attr::RADIUS));
    }
    Some(range)
}

fn module(sheet: &Sheet<'_>, item: ItemId) -> ModuleStats {
    let row = sheet.items[item].row;
    let charge = sheet.items[item].other;
    let own = |a| row.attribute(a).map(|_| sheet.value(item, a));
    let cycle = cycle_ms(sheet, item);
    let reactivation_ms = sheet.get(item, attr::REACTIVATION_DELAY).unwrap_or(0.0);
    let period = cycle.map(|c| (c + reactivation_ms) / 1000.0);
    let mut stats = ModuleStats {
        type_id: row.type_id,
        state: sheet.items[item].state,
        charge: charge.map(|c| sheet.items[c].row.type_id),
        cpu: sheet.value(item, attr::CPU),
        power: sheet.value(item, attr::POWER),
        cycle_ms: cycle,
        reactivation_ms,
        falloff: own(attr::FALLOFF_EFFECTIVENESS)
            .filter(|v| *v > 0.0)
            .or_else(|| own(attr::FALLOFF))
            .or_else(|| own(attr::SHIP_SCAN_FALLOFF)),
        tracking: own(attr::TRACKING),
        signature_resolution: own(attr::OPTIMAL_SIG),
        optimal: optimal(sheet, item),
        activation: sheet.get(item, attr::CAPACITOR_NEED).unwrap_or(0.0),
        magazine: magazine(sheet, item),
        injected: charge
            .filter(|_| effects::is_capacitor_booster(row))
            .map(|c| sheet.value(c, attr::CAPACITOR_BONUS)),
        speed_change: own(attr::SPEED_FACTOR),
        neutralised: own(attr::ENERGY_NEUTRALIZED)
            .or_else(|| own(attr::POWER_TRANSFER).filter(|_| effects::is_nosferatu(row))),
        ..ModuleStats::default()
    };
    let is_active = stats.state >= State::Active;
    if let Some(period) = period.filter(|p| is_active && *p > 0.0) {
        stats.capacitor_per_sec = sheet.get(item, attr::CAPACITOR_NEED).unwrap_or(0.0) / period;
        if effects::is_nosferatu(row) {
            stats.capacitor_per_sec -= sheet.value(item, attr::POWER_TRANSFER) / period;
        }
        if let (true, Some(charge)) = (effects::is_capacitor_booster(row), charge) {
            let gain = sheet.value(charge, attr::CAPACITOR_BONUS);
            if let Some((shots, reload)) = magazine(sheet, item) {
                stats.capacitor_per_sec -= gain * shots / (shots * period + reload / 1000.0);
            }
        }
    }
    if is_active {
        stats.volley = volley(sheet, item, charge);
    }
    if let Some(period) = period.filter(|p| *p > 0.0) {
        let hits = match (
            own(attr::DOOMSDAY_DAMAGE_DURATION),
            own(attr::DOOMSDAY_DAMAGE_CYCLE),
        ) {
            (Some(lasts), Some(every)) if every > 0.0 && !effects::is_sweep(row) => {
                (lasts / every).max(1.0)
            }
            _ => 1.0,
        };
        stats.dps = stats.volley.map(|d| d * hits / period);
    }
    if let Some(charge) = charge.filter(|c| effects::is_projectile(sheet.items[*c].row)) {
        stats.missile_range = Some(missile_range(sheet, charge));
        stats.explosion_radius = sheet.get(charge, attr::EXPLOSION_RADIUS);
        stats.explosion_velocity = sheet.get(charge, attr::EXPLOSION_VELOCITY);
        stats.damage_reduction_factor = stats
            .explosion_radius
            .map(|_| sheet.value(charge, attr::DAMAGE_REDUCTION_FACTOR));
    }
    stats.repair = own(attr::SHIELD_BONUS)
        .or_else(|| own(attr::ARMOR_REPAIR))
        .or_else(|| own(attr::HULL_REPAIR))
        .map(|amount| {
            let paste = charge.map_or(1.0, |_| {
                sheet
                    .get(item, attr::CHARGED_ARMOR_MULTIPLIER)
                    .unwrap_or(1.0)
            });
            let spool = sheet.get(item, attr::REPAIR_SPOOL_MAX).unwrap_or(0.0);
            amount * paste * (1.0 + spool)
        });
    stats.adapted = sheet.adapted.get(&item).copied();
    stats.mining = period
        .filter(|p| *p > 0.0 && is_active)
        .and_then(|p| own(attr::MINING_AMOUNT).map(|_| mined(sheet, item) / p));
    if let Some(charge) = charge {
        stats.dps_pure = sheet
            .get(charge, attr::POD_DAMAGE_PER_SECOND)
            .unwrap_or(0.0);
    }
    stats
}

/// Average yield of one cycle, critical hits included.
fn mined(sheet: &Sheet<'_>, item: ItemId) -> f64 {
    let chance = sheet.get(item, attr::MINING_CRIT_CHANCE).unwrap_or(0.0);
    let bonus = sheet.get(item, attr::MINING_CRIT_YIELD).unwrap_or(0.0);
    sheet.value(item, attr::MINING_AMOUNT) * (1.0 + chance * bonus)
}

/// Damage of one activation, fully spooled up.
fn volley(sheet: &Sheet<'_>, item: ItemId, charge: Option<ItemId>) -> Damage {
    let source = charge
        .filter(|c| {
            attr::DAMAGE
                .iter()
                .any(|a| sheet.get(*c, *a).is_some_and(|v| v > 0.0))
        })
        .unwrap_or(item);
    let mut multiplier = sheet.get(item, attr::DAMAGE_MULTIPLIER).unwrap_or(1.0);
    if effects::is_missile(sheet.items[source].row) {
        multiplier = sheet.value(CHARACTER, attr::MISSILE_DAMAGE_MULTIPLIER);
    }
    multiplier *= 1.0 + sheet.get(item, attr::SPOOL_MAX).unwrap_or(0.0);
    attr::DAMAGE.map(|a| sheet.get(source, a).unwrap_or(0.0) * multiplier)
}

fn drone(sheet: &Sheet<'_>, item: ItemId, active: f64) -> DroneStats {
    let row = sheet.items[item].row;
    let own = |a| row.attribute(a).map(|_| sheet.value(item, a));
    let (hp, _, ehp) = layers(sheet, item);
    let shot = sum(volley(sheet, item, None)) * active;
    let cycle = [attr::SPEED, attr::DURATION]
        .into_iter()
        .find_map(|a| sheet.get(item, a).filter(|v| *v > 0.0))
        .unwrap_or(0.0)
        / 1000.0;
    DroneStats {
        type_id: row.type_id,
        dps: if cycle > 0.0 { shot / cycle } else { 0.0 },
        volley: shot,
        optimal: own(attr::MAX_RANGE)
            .or_else(|| own(attr::ECM_RANGE_OPTIMAL))
            .filter(|v| *v > 0.0),
        falloff: own(attr::FALLOFF_EFFECTIVENESS)
            .or_else(|| own(attr::FALLOFF))
            .filter(|v| *v > 0.0),
        tracking: own(attr::TRACKING).filter(|v| *v > 0.0),
        velocity: sheet.value(item, attr::MAX_VELOCITY),
        hp,
        ehp,
        mining: if cycle > 0.0 && own(attr::MINING_AMOUNT).is_some() {
            mined(sheet, item) * active / cycle
        } else {
            0.0
        },
        repair: match effects::remote_repair_layer(row) {
            Some(layer) if cycle > 0.0 => {
                let amount = [attr::SHIELD_BONUS, attr::ARMOR_REPAIR, attr::HULL_REPAIR];
                sheet.value(item, amount[layer.min(2)]) * active / cycle
            }
            _ => 0.0,
        },
    }
}

/// A squadron firing its standard attack and its missile salvo.
fn fighter(sheet: &Sheet<'_>, item: ItemId, count: u32) -> FighterStats {
    let squadron = sheet.value(item, attr::FIGHTER_SQUADRON_SIZE);
    let launched = sheet.items[item].state >= State::Active;
    let size = if launched {
        f64::from(count).min(squadron)
    } else {
        0.0
    };
    let (mut volley, mut dps) = (0.0, 0.0);
    for (damage, multiplier, duration) in attr::FIGHTER_WEAPONS {
        let damage = damage.map(|a| sheet.get(item, a).unwrap_or(0.0));
        let shot = sum(damage) * sheet.get(item, multiplier).unwrap_or(0.0) * size;
        let cycle = sheet.get(item, duration).unwrap_or(0.0) / 1000.0;
        if cycle > 0.0 {
            volley += shot;
            dps += shot / cycle;
        }
    }
    FighterStats {
        type_id: sheet.items[item].row.type_id,
        dps,
        volley,
        velocity: sheet.value(item, attr::MAX_VELOCITY),
        hp: layers(sheet, item).0,
    }
}

fn repairs(sheet: &Sheet<'_>, modules: &[ModuleStats], ship: &mut ShipStats) {
    for (item, m) in sheet.modules.iter().zip(modules) {
        let row = sheet.items[*item].row;
        let given = m.repair.or_else(|| {
            row.has_effect(effects::REMOTE_CAPACITOR)
                .then(|| sheet.value(*item, attr::POWER_TRANSFER))
        });
        let (Some(amount), Some(cycle)) = (given, m.cycle_ms) else {
            continue;
        };
        if m.state < State::Active {
            continue;
        }
        let per_sec = amount / ((cycle + m.reactivation_ms) / 1000.0);
        if let Some(layer) = effects::local_repair_layer(row) {
            ship.repair[layer] += per_sec;
        } else if let Some(layer) = effects::remote_repair_layer(row) {
            ship.remote[layer] += per_sec;
        }
    }
}

/// Local repair the capacitor can feed forever, thriftiest repairer first.
fn sustain_repairs(sheet: &Sheet<'_>, modules: &[ModuleStats], ship: &mut ShipStats) {
    if matches!(ship.capacitor_state, CapState::Stable(_)) {
        ship.repair_sustained = ship.repair;
        return;
    }
    let mut repairers: Vec<(usize, f64, f64)> = Vec::new();
    for (item, m) in sheet.modules.iter().zip(modules) {
        let layer = effects::local_repair_layer(sheet.items[*item].row);
        if let (Some(layer), Some(amount), Some(cycle)) = (layer, m.repair, m.cycle_ms) {
            if m.state >= State::Active {
                let per_sec = amount / ((cycle + m.reactivation_ms) / 1000.0);
                repairers.push((layer, per_sec, m.capacitor_per_sec.max(0.0)));
            }
        }
    }
    let fed: f64 = repairers.iter().map(|r| r.2).sum();
    let mut left =
        (ship.capacitor_peak + ship.capacitor_added - (ship.capacitor_used - fed)).max(0.0);
    repairers.sort_by(|a, b| (b.1 * a.2).total_cmp(&(a.1 * b.2)));
    for (layer, per_sec, cost) in repairers {
        let share = if cost > 0.0 {
            (left / cost).min(1.0)
        } else {
            1.0
        };
        ship.repair_sustained[layer] += per_sec * share;
        left -= cost * share;
    }
}

fn capacitor_use(sheet: &Sheet<'_>, modules: &[ModuleStats], ship: &mut ShipStats) {
    let mut drains = Vec::new();
    for (item, m) in sheet.modules.iter().zip(modules) {
        if m.state < State::Active {
            continue;
        }
        if m.capacitor_per_sec > 0.0 {
            ship.capacitor_used += m.capacitor_per_sec;
        } else {
            ship.capacitor_added -= m.capacitor_per_sec;
        }
        let Some(cycle) = m.cycle_ms else { continue };
        let row = sheet.items[*item].row;
        let mut drain = Drain {
            every_ms: cycle + m.reactivation_ms,
            amount: sheet.get(*item, attr::CAPACITOR_NEED).unwrap_or(0.0),
            magazine: None,
            volley: effects::is_weapon(row),
            injector: false,
        };
        if effects::is_nosferatu(row) {
            drain.amount -= sheet.value(*item, attr::POWER_TRANSFER);
        } else if effects::is_capacitor_booster(row) {
            let Some(charge) = sheet.items[*item].other else {
                continue;
            };
            drain.amount = -sheet.value(charge, attr::CAPACITOR_BONUS);
            drain.magazine = magazine(sheet, *item);
            drain.injector = true;
        }
        if drain.amount != 0.0 {
            drains.push(drain);
        }
    }
    ship.capacitor_state =
        capacitor::simulate(ship.capacitor, ship.capacitor_recharge_secs, &drains);
}
