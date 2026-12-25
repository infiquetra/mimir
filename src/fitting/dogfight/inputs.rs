//! Turns one engine fit into what the moving-fight simulator needs. Every
//! number comes from the ship engine in [`crate::dogma`].

use super::craft::*;
use crate::dogma::{
    attr, catalogue::TypeRow, stats, Catalogue, Fit, FitStats, ModuleStats, Sheet, State,
};

const GROUP_PROPULSION: i64 = 46;
const GROUP_WARP_SCRAMBLER: i64 = 52;
const GROUPS_WEB: [i64; 2] = [65, 1672];
const GROUP_NEUTRALIZER: i64 = 71;
const GROUP_NOSFERATU: i64 = 68;
const GROUP_CAPACITOR_BOOSTER: i64 = 76;
const GROUP_BREACHER_LAUNCHER: i64 = 4807;
/// Shield hardeners, armor hardeners and reactive armor hardeners.
const GROUPS_HARDENER: [i64; 3] = [77, 328, 1150];
/// Tracking and guidance disruptors, sensor dampeners, target painters.
const GROUPS_JAM: [i64; 3] = [291, 208, 379];
const GROUP_ECM: i64 = 201;
/// Shield, armor and hull repairers, ancillary ones included.
const REPAIR_GROUPS: [(i64, usize); 5] = [(40, 0), (1156, 0), (62, 1), (1199, 1), (63, 2)];
/// Present on scramblers, which also switch microwarpdrives off.
const ATTR_BLOCKS_DRIVES: i64 = 1350;
const ATTR_POD_PERCENT: i64 = 5737;
const ATTR_ORBIT_SPEED: i64 = 508;
const ATTR_ORBIT_RANGE: i64 = 416;
const CHARGE_GROUPS: [i64; 5] = [604, 605, 606, 609, 610];
const EFFECT_LAUNCHER: i64 = 40;
const EFFECT_TURRET: i64 = 42;
/// Batteries of the same weapon merge when their numbers match this closely.
const SAME: f64 = 1e-6;

/// Whether `module` can be loaded with `charge`.
pub fn accepts(catalogue: &Catalogue, module: &TypeRow, charge: i64) -> bool {
    let Some(charge) = catalogue.type_row(charge) else {
        return false;
    };
    let size = module.attribute(attr::CHARGE_SIZE);
    CHARGE_GROUPS
        .iter()
        .filter_map(|a| module.attribute(*a))
        .any(|g| g as i64 == charge.group_id)
        && (size.is_none() || size == charge.attribute(attr::CHARGE_SIZE))
}

fn is_weapon(row: &TypeRow) -> bool {
    row.has_effect(EFFECT_TURRET) || row.has_effect(EFFECT_LAUNCHER)
}

/// `fit` is ready to fight: every module that should cycle is active. `hold`
/// lists the ammunition in the cargo hold. The notes name what is left out.
pub fn craft(fit: &Fit, hold: &[i64], catalogue: &Catalogue) -> Option<(Craft, Vec<&'static str>)> {
    let mut notes = Vec::new();
    let rows: Vec<Option<&TypeRow>> = fit
        .modules
        .iter()
        .map(|m| catalogue.type_row(m.type_id))
        .collect();
    let group = |i: usize| rows[i].map_or(0, |r| r.group_id);
    let active = |i: usize| fit.modules[i].state >= State::Active;
    let drives: Vec<usize> = (0..rows.len())
        .filter(|&i| group(i) == GROUP_PROPULSION && fit.modules[i].state >= State::Online)
        .take(2)
        .collect();
    let mut calm = fit.clone();
    for i in 0..rows.len() {
        if group(i) == GROUP_PROPULSION {
            calm.modules[i].state = calm.modules[i].state.min(State::Online);
        }
    }
    let sheet = Sheet::new(&calm, catalogue)?;
    let numbers = stats::collect(&calm, &sheet);
    let ship = &numbers.ship;
    let mut craft = Craft {
        hp: ship.hp,
        resonance: ship.resonance,
        resonance_dry: ship.resonance,
        gaits: vec![gait(&numbers, None, false)],
        capacitor_gj: ship.capacitor,
        cap_recharge_s: ship.capacitor_recharge_secs,
        shield_recharge_s: ship.shield_recharge_secs,
        scan_resolution: ship.scan_resolution,
        lock_range_m: ship.lock_range,
        drone_range_m: ship.drone_range,
        ..Craft::default()
    };
    for drive in drives {
        let mut moving = calm.clone();
        moving.modules[drive].state = State::Active;
        let with = crate::dogma::evaluate(&moving, catalogue)?;
        let micro = rows[drive]?
            .attribute(attr::SIGNATURE_RADIUS_BONUS)
            .is_some_and(|v| v > 0.0);
        craft
            .gaits
            .push(gait(&with, with.modules.get(drive), micro));
    }
    craft.gaits[1..].sort_by(|a, b| b.speed_ms.total_cmp(&a.speed_ms));
    dry_resistances(&calm, &rows, &numbers, catalogue, &mut craft);
    for (i, m) in numbers.modules.iter().enumerate() {
        if active(i) && apply(&sheet, sheet.modules[i], m, &mut craft, &mut notes).is_none() {
            notes.push("A module with incomplete data was left out.");
        }
    }
    batteries(&calm, hold, &rows, &numbers, catalogue, &mut craft);
    if craft.batteries.len() > MAX_BATTERIES {
        craft
            .batteries
            .sort_by(|a, b| total(&b.rounds[0]).total_cmp(&total(&a.rounds[0])));
        craft.batteries.truncate(MAX_BATTERIES);
        notes.push("Only the four strongest weapon groups count.");
    }
    drones(&calm, &sheet, &numbers, &mut craft);
    if numbers.fighters.iter().any(|f| f.dps > 0.0) {
        notes.push("Fighters are not modeled.");
    }
    craft.repairs.truncate(MAX_REPAIRS);
    craft.neuts.truncate(MAX_NEUTS);
    craft.webs.sort_by(|a, b| b.strength.total_cmp(&a.strength));
    craft.webs.truncate(MAX_WEBS);
    craft.jams.truncate(MAX_JAMS);
    notes.sort_unstable();
    notes.dedup();
    tracing::debug!(
        "[FITTING] moving fight inputs batteries={} drives={} notes={}",
        craft.batteries.len(),
        craft.gaits.len() - 1,
        notes.len()
    );
    craft.valid().then_some((craft, notes))
}

fn gait(numbers: &FitStats, drive: Option<&ModuleStats>, micro: bool) -> Gait {
    Gait {
        speed_ms: numbers.ship.velocity,
        signature_m: numbers.ship.signature,
        inertia_s: numbers.ship.agility * numbers.ship.mass / 1.0e6,
        cost_gj: drive.map_or(0.0, |m| m.activation),
        cycle_s: drive
            .and_then(|m| m.cycle_ms)
            .map_or(0.0, |ms| (ms / 1000.0).max(1.0)),
        micro,
    }
}

/// Resistances once the capacitor can no longer feed the hardeners.
fn dry_resistances(
    fit: &Fit,
    rows: &[Option<&TypeRow>],
    numbers: &FitStats,
    catalogue: &Catalogue,
    craft: &mut Craft,
) {
    let mut dry = fit.clone();
    let mut cost = 0.0;
    for (i, m) in dry.modules.iter_mut().enumerate() {
        let hungry = rows[i].is_some_and(|r| GROUPS_HARDENER.contains(&r.group_id))
            && m.state >= State::Active
            && numbers.modules[i].capacitor_per_sec > 0.0;
        if hungry {
            m.state = State::Online;
            cost += numbers.modules[i].capacitor_per_sec;
        }
    }
    craft.hardeners_gj_s = cost;
    if cost > 0.0 {
        if let Some(stats) = crate::dogma::evaluate(&dry, catalogue) {
            craft.resonance_dry = stats.ship.resonance;
        }
    }
}

fn total(round: &Round) -> f64 {
    round.dps.iter().sum()
}

/// The first loads of every weapon, then each other charge from the hold.
fn batteries(
    fit: &Fit,
    hold: &[i64],
    rows: &[Option<&TypeRow>],
    numbers: &FitStats,
    catalogue: &Catalogue,
    craft: &mut Craft,
) {
    let weapons: Vec<usize> = (0..rows.len())
        .filter(|&i| fit.modules[i].state >= State::Active)
        .filter(|&i| rows[i].is_some_and(|r| is_weapon(r) && r.group_id != GROUP_BREACHER_LAUNCHER))
        .collect();
    if weapons.is_empty() {
        return;
    }
    // Charges per weapon type, loaded one first.
    let mut options: Vec<(i64, Vec<Option<i64>>)> = Vec::new();
    for &i in &weapons {
        let m = &fit.modules[i];
        let at = options
            .iter()
            .position(|o| o.0 == m.type_id)
            .unwrap_or_else(|| {
                options.push((m.type_id, Vec::new()));
                options.len() - 1
            });
        let list = &mut options[at].1;
        if !list.contains(&m.charge) {
            list.push(m.charge);
        }
        for charge in hold {
            let fits = rows[i].is_some_and(|r| accepts(catalogue, r, *charge));
            if fits && !list.contains(&Some(*charge)) {
                list.push(Some(*charge));
            }
        }
    }
    let most = options.iter().map(|o| o.1.len()).max().unwrap_or(0).min(24);
    let mut found: Vec<Battery> = Vec::new();
    for k in 0..most {
        let mut loaded = fit.clone();
        let mut changed = false;
        for &i in &weapons {
            let m = &mut loaded.modules[i];
            let Some((_, list)) = options.iter().find(|o| o.0 == m.type_id) else {
                continue;
            };
            let charge = list.get(k).copied().unwrap_or(list[0]);
            changed |= charge != m.charge;
            m.charge = charge;
        }
        let evaluated = changed.then(|| charged(&loaded, catalogue)).flatten();
        let (stats, speeds) = match evaluated {
            Some(v) => v,
            None if k == 0 || !changed => (numbers.clone(), missile_speeds(fit, catalogue)),
            None => continue,
        };
        let mut group: Vec<Battery> = Vec::new();
        for &i in &weapons {
            let known = options
                .iter()
                .find(|o| o.0 == fit.modules[i].type_id)
                .is_some_and(|o| k < o.1.len());
            if !known {
                continue;
            }
            let Some(round) = round(&stats.modules[i], speeds[i]) else {
                continue;
            };
            let weapon = fit.modules[i].type_id;
            match group
                .iter_mut()
                .find(|b| b.weapon == weapon && same_aim(&b.rounds[0].aim, &round.aim))
            {
                Some(b) => {
                    let first = &mut b.rounds[0];
                    for t in 0..4 {
                        first.dps[t] += round.dps[t];
                    }
                    first.cap_gj_s += round.cap_gj_s;
                }
                None => group.push(Battery {
                    weapon,
                    rounds: vec![round],
                }),
            }
        }
        for mut battery in group {
            match found.iter_mut().find(|b| b.weapon == battery.weapon) {
                Some(b) => b.rounds.append(&mut battery.rounds),
                None => found.push(battery),
            }
        }
    }
    for battery in &mut found {
        trim(&mut battery.rounds);
    }
    craft.batteries = found;
}

/// Keep the loaded round and the most useful others.
fn trim(rounds: &mut Vec<Round>) {
    let mut kept: Vec<Round> = Vec::new();
    for r in rounds.iter() {
        let double = kept
            .iter()
            .any(|k| k.dps == r.dps && same_aim(&k.aim, &r.aim));
        if !double {
            kept.push(*r);
        }
    }
    if kept.len() > MAX_ROUNDS {
        let far = |r: &Round| match r.aim {
            Aim::Turret {
                optimal_m,
                falloff_m,
                ..
            } => optimal_m + falloff_m,
            Aim::Missile { range_m, .. } => range_m,
        };
        kept[1..].sort_by(|a, b| (total(b) * far(b).sqrt()).total_cmp(&(total(a) * far(a).sqrt())));
        kept.truncate(MAX_ROUNDS);
    }
    *rounds = kept;
}

fn charged(fit: &Fit, catalogue: &Catalogue) -> Option<(FitStats, Vec<f64>)> {
    let sheet = Sheet::new(fit, catalogue)?;
    let stats = stats::collect(fit, &sheet);
    let speeds = speeds(&sheet);
    Some((stats, speeds))
}

fn missile_speeds(fit: &Fit, catalogue: &Catalogue) -> Vec<f64> {
    Sheet::new(fit, catalogue).map_or_else(Vec::new, |s| speeds(&s))
}

fn speeds(sheet: &Sheet<'_>) -> Vec<f64> {
    sheet
        .modules
        .iter()
        .map(|m| {
            sheet.items[*m]
                .other
                .map_or(0.0, |c| sheet.value(c, attr::MAX_VELOCITY))
        })
        .collect()
}

fn same_aim(a: &Aim, b: &Aim) -> bool {
    let close = |x: f64, y: f64| (x - y).abs() <= SAME * x.abs().max(y.abs()).max(1.0);
    match (a, b) {
        (
            Aim::Turret {
                tracking: a1,
                optimal_m: a2,
                falloff_m: a3,
                ..
            },
            Aim::Turret {
                tracking: b1,
                optimal_m: b2,
                falloff_m: b3,
                ..
            },
        ) => close(*a1, *b1) && close(*a2, *b2) && close(*a3, *b3),
        (
            Aim::Missile {
                explosion_m: a1,
                explosion_ms: a2,
                range_m: a3,
                ..
            },
            Aim::Missile {
                explosion_m: b1,
                explosion_ms: b2,
                range_m: b3,
                ..
            },
        ) => close(*a1, *b1) && close(*a2, *b2) && close(*a3, *b3),
        _ => false,
    }
}

fn round(m: &ModuleStats, missile_ms: f64) -> Option<Round> {
    if m.dps.iter().sum::<f64>() <= 0.0 {
        return None;
    }
    let aim = match m.tracking.filter(|t| *t > 0.0) {
        Some(tracking) => Aim::Turret {
            tracking,
            signature_m: m.signature_resolution.filter(|v| *v > 0.0)?,
            optimal_m: m.optimal?,
            falloff_m: m.falloff.unwrap_or_default(),
        },
        None => Aim::Missile {
            explosion_m: m.explosion_radius.filter(|v| *v > 0.0)?,
            explosion_ms: m.explosion_velocity.filter(|v| *v > 0.0)?,
            reduction: m.damage_reduction_factor.filter(|v| *v > 0.0)?,
            range_m: m.missile_range.filter(|v| *v > 0.0)?,
            speed_ms: Some(missile_ms).filter(|v| *v > 0.0)?,
        },
    };
    let period = (m.cycle_ms? + m.reactivation_ms) / 1000.0;
    let (magazine_s, reload_s) = match m.magazine {
        // Lenses reload in no time and hardly wear.
        Some((shots, reload)) if reload > 100.0 => (shots * period, reload / 1000.0),
        _ => (f64::INFINITY, 0.0),
    };
    Some(Round {
        charge: m.charge,
        dps: m.dps,
        aim,
        cap_gj_s: m.capacitor_per_sec.max(0.0),
        magazine_s,
        reload_s,
        swap_s: reload_s,
    })
}

fn drones(fit: &Fit, sheet: &Sheet<'_>, numbers: &FitStats, craft: &mut Craft) {
    let _ = fit;
    for (item, d) in sheet.drones.iter().zip(&numbers.drones) {
        let (Some(tracking), true) = (d.tracking, d.dps > 0.0) else {
            continue;
        };
        let parts = attr::DAMAGE.map(|a| sheet.get(*item, a).unwrap_or(0.0).max(0.0));
        let whole: f64 = parts.iter().sum();
        if whole <= 0.0 {
            continue;
        }
        let row = sheet.items[*item].row;
        craft.drones.push(Drones {
            dps: parts.map(|p| d.dps * p / whole),
            tracking,
            signature_m: row.attribute(attr::OPTIMAL_SIG).unwrap_or(40.0).max(1.0),
            optimal_m: d.optimal.unwrap_or(1000.0),
            falloff_m: d.falloff.unwrap_or(1000.0),
            speed_ms: d.velocity,
            orbit_ms: sheet
                .get(*item, ATTR_ORBIT_SPEED)
                .filter(|v| *v > 0.0)
                .unwrap_or(d.velocity * 0.25),
            orbit_m: row
                .attribute(ATTR_ORBIT_RANGE)
                .filter(|v| *v > 1.0)
                .unwrap_or(1000.0),
        });
    }
    let strength = |d: &Drones| d.dps.iter().sum::<f64>();
    craft
        .drones
        .sort_by(|a, b| strength(b).total_cmp(&strength(a)));
    craft.drones.truncate(MAX_DRONES);
}

fn apply(
    sheet: &Sheet<'_>,
    item: usize,
    m: &ModuleStats,
    craft: &mut Craft,
    notes: &mut Vec<&'static str>,
) -> Option<()> {
    let row = sheet.items[item].row;
    let period = m
        .cycle_ms
        .map(|c| (c + m.reactivation_ms) / 1000.0)
        .filter(|p| *p > 0.0);
    let load = m
        .magazine
        .map(|(shots, reload)| (shots.clamp(1.0, 1000.0) as u16, reload / 1000.0));
    let part = |id| {
        row.attribute(id)
            .map_or(0.0, |_| sheet.value(item, id) / 100.0)
    };
    if row.group_id == GROUP_BREACHER_LAUNCHER {
        let charge = sheet.items[item].other?;
        let pod = Pod {
            dps: m.dps_pure,
            share_per_s: sheet.get(charge, ATTR_POD_PERCENT)? / 100.0,
            range_m: m.missile_range?,
        };
        if craft.pod.is_none_or(|p| p.dps < pod.dps) {
            craft.pod = Some(pod);
        }
    } else if is_weapon(row) {
        if m.dps.iter().sum::<f64>() <= 0.0 {
            notes.push("A weapon without ammunition was left out.");
        } else {
            round(m, 1.0)?;
        }
    } else if let Some((group, layer)) = REPAIR_GROUPS.iter().find(|g| g.0 == row.group_id) {
        let ancillary = matches!(group, 1156 | 1199);
        let (charges, reload_s) = load.filter(|_| ancillary).unwrap_or((0, 0.0));
        if ancillary && charges == 0 {
            notes.push("An ancillary repairer without charges was left out.");
            return Some(());
        }
        craft.repairs.push(Repair {
            layer: *layer,
            hp: m.repair?,
            cost_gj: m.activation.max(0.0),
            cycle_s: period?,
            charges,
            reload_s,
        });
    } else if row.group_id == GROUP_CAPACITOR_BOOSTER {
        match (craft.injector, m.injected, load) {
            (None, Some(gj), Some((charges, reload_s))) => {
                craft.injector = Some(Injector {
                    gj,
                    cycle_s: period?,
                    charges,
                    reload_s,
                });
            }
            (Some(_), ..) => notes.push("Only the first capacitor booster counts."),
            _ => notes.push("A capacitor booster without charges was left out."),
        }
    } else if row.group_id == GROUP_NEUTRALIZER || row.group_id == GROUP_NOSFERATU {
        craft.neuts.push(Neut {
            gj: m.neutralised?,
            cost_gj: m.activation.max(0.0),
            cycle_s: period?,
            optimal_m: m.optimal?,
            falloff_m: m.falloff.unwrap_or(0.0),
            steals: row.group_id == GROUP_NOSFERATU,
        });
    } else if GROUPS_WEB.contains(&row.group_id) {
        craft.webs.push(Web {
            strength: (-m.speed_change? / 100.0).clamp(0.0, 1.0),
            optimal_m: m.optimal?,
            falloff_m: m.falloff.unwrap_or(0.0),
            cost_gj_s: m.capacitor_per_sec.max(0.0),
        });
    } else if row.group_id == GROUP_WARP_SCRAMBLER {
        let tackle = Tackle {
            reach_m: m.optimal?,
            cost_gj_s: m.capacitor_per_sec.max(0.0),
        };
        let slot = if row.attribute(ATTR_BLOCKS_DRIVES).is_some_and(|v| v > 0.0) {
            &mut craft.scram
        } else {
            &mut craft.point
        };
        if slot.is_none_or(|t| t.reach_m < tackle.reach_m) {
            *slot = Some(tackle);
        }
    } else if GROUPS_JAM.contains(&row.group_id) {
        craft.jams.push(Jam {
            signature: part(attr::SIGNATURE_RADIUS_BONUS),
            tracking: part(767),
            turret_optimal: part(351),
            turret_falloff: part(349),
            missile_range: (1.0 + part(547)) * (1.0 + part(596)) - 1.0,
            explosion_size: part(848),
            explosion_speed: part(847),
            lock_range: part(309),
            optimal_m: m.optimal?,
            falloff_m: m.falloff.unwrap_or(0.0),
            cost_gj_s: m.capacitor_per_sec.max(0.0),
        });
    } else if row.group_id == GROUP_ECM {
        notes.push("Jamming that breaks target locks is not modeled.");
    } else if !GROUPS_HARDENER.contains(&row.group_id) && m.capacitor_per_sec > 0.0 {
        // Anything else that runs simply uses capacitor.
        craft.hardeners_gj_s += m.capacitor_per_sec;
    }
    Some(())
}
