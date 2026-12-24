//! Effects the game publishes by name but without modifier rows. Each is
//! written here from its published attributes and in-game description.

use std::collections::HashMap;

use super::attr;
use super::catalogue::{Domain, Operator, Reach, TypeRow};
use super::engine::{Applied, ItemId, Operand, Role, Sheet, SHIP};
use super::hardener;
use super::State;

/// Missiles and auto-targeting missiles.
const MISSILES: [i64; 2] = [9, 104];
/// Everything else that flies out of a launcher: bombs, defenders, breacher
/// pods, fireworks and snowballs.
const OTHER_PROJECTILES: [i64; 4] = [2971, 103, 12174, 2413];
pub const AUTO_TARGETING: i64 = 104;
/// Snake implants still carry the set bonus of a smuggling mechanic the game
/// removed. Its attribute now belongs to Asklepian implants, whose repair bonus
/// it would wipe out.
pub const RETIRED_SMUGGLING_SET: i64 = 1262;
/// Drawbacks that stay while the module is offline: an expanded cargohold's
/// speed loss and a cloak's scan resolution loss.
pub const OFFLINE_DRAWBACKS: [i64; 2] = [3046, 854];
const NOSFERATU: i64 = 6197;
const CAPACITOR_BOOSTER: i64 = 48;
const REMOTE_SHIELD: [i64; 3] = [6186, 6652, 6688];
const REMOTE_ARMOR: [i64; 4] = [6188, 6651, 7166, 6687];
const REMOTE_HULL: [i64; 2] = [6185, 6689];
pub const REMOTE_CAPACITOR: i64 = 6184;
const MICRO_JUMP_DRIVE: i64 = 4921;
const MICRO_JUMP_FIELDS: [i64; 2] = [6208, 12126];
const SWEEPING_DOOMSDAY: i64 = 6201;
const SHIELD_BOOST: i64 = 4;
const SHIELD_BOOST_CHARGED: i64 = 4936;
const ARMOR_REPAIR: i64 = 27;
const ARMOR_REPAIR_CHARGED: i64 = 5275;
const HULL_REPAIR: i64 = 26;
const EFFECT_MISSILE_EM_SKILL: i64 = 660;
const EFFECT_MISSILE_EXPLOSIVE_SKILL: i64 = 661;
const EFFECT_MISSILE_THERMAL_SKILL: i64 = 662;
const EFFECT_MISSILE_KINETIC_SKILL: i64 = 668;
const EFFECT_DRONE_DAMAGE_SKILL: i64 = 1730;
const EFFECT_SELF_ROF: i64 = 1851;
const EFFECT_WARP_DISRUPT_SPHERE: i64 = 3380;
const EFFECT_HARDPOINT_MODIFIER: i64 = 3773;
const EFFECT_SLOT_MODIFIER: i64 = 3774;
const EFFECT_ADAPTIVE_ARMOR: i64 = 4928;
const EFFECT_ADAPTIVE_SHIELD: i64 = 13096;
const EFFECT_AFTERBURNER: i64 = 6731;
const EFFECT_MICROWARPDRIVE: i64 = 6730;
const EFFECT_EMERGENCY_HULL: i64 = 6484;
const EFFECT_SIEGE: i64 = 6582;
const CLOAKS: [i64; 3] = [607, 980, 5945];
const EFFECT_ENTOSIS: i64 = 6063;
const EFFECT_FIGHTER_AFTERBURNER: i64 = 6440;
const BURST_PROJECTORS: [i64; 8] = [6476, 6477, 6478, 6479, 6480, 6481, 6482, 6513];
const BURST_EFFECTS: [i64; 6] = [6732, 6733, 6734, 6735, 6736, 6753];

/// Bonuses that apply in full whatever else is fitted, though the published
/// data does not say so: siege mode's damage and rate of fire, and the speed
/// penalty of a running cloak.
pub fn never_penalised(effect: i64, attribute: i64) -> bool {
    match effect {
        EFFECT_SIEGE => matches!(attribute, attr::DAMAGE_MULTIPLIER | attr::SPEED),
        id if CLOAKS.contains(&id) => attribute == attr::MAX_VELOCITY,
        _ => false,
    }
}

pub fn wire(sheet: &mut Sheet<'_>) {
    let mut bursts = Vec::new();
    let mut hardeners = Vec::new();
    for item in 0..sheet.items.len() {
        let row = sheet.items[item].row;
        let running = sheet.items[item].state >= State::Active;
        for effect in &row.effects {
            match *effect {
                EFFECT_MISSILE_EM_SKILL => skill_damage(sheet, item, attr::EM_DAMAGE),
                EFFECT_MISSILE_EXPLOSIVE_SKILL => {
                    skill_damage(sheet, item, attr::EXPLOSIVE_DAMAGE);
                }
                EFFECT_MISSILE_THERMAL_SKILL => skill_damage(sheet, item, attr::THERMAL_DAMAGE),
                EFFECT_MISSILE_KINETIC_SKILL => skill_damage(sheet, item, attr::KINETIC_DAMAGE),
                EFFECT_DRONE_DAMAGE_SKILL => skill_damage(sheet, item, attr::DAMAGE_MULTIPLIER),
                EFFECT_SELF_ROF => launcher_rate(sheet, item),
                EFFECT_SLOT_MODIFIER => {
                    add_to_ship(sheet, item, attr::HI_SLOTS, attr::HI_SLOT_MODIFIER);
                    add_to_ship(sheet, item, attr::MED_SLOTS, attr::MED_SLOT_MODIFIER);
                    add_to_ship(sheet, item, attr::LOW_SLOTS, attr::LOW_SLOT_MODIFIER);
                }
                EFFECT_HARDPOINT_MODIFIER => {
                    add_to_ship(
                        sheet,
                        item,
                        attr::TURRET_HARDPOINTS,
                        attr::TURRET_SLOT_MODIFIER,
                    );
                    add_to_ship(
                        sheet,
                        item,
                        attr::LAUNCHER_HARDPOINTS,
                        attr::LAUNCHER_SLOT_MODIFIER,
                    );
                }
                EFFECT_AFTERBURNER | EFFECT_MICROWARPDRIVE if running => {
                    add_to_ship(sheet, item, attr::MASS, attr::MASS_ADDITION);
                    let boost = Applied {
                        operator: Operator::PostPercent,
                        operand: Operand::Thrust(item),
                        penalised: false,
                    };
                    sheet.push_modifier(SHIP, attr::MAX_VELOCITY, boost);
                    if *effect == EFFECT_MICROWARPDRIVE {
                        signature(sheet, item, attr::SIGNATURE_RADIUS_BONUS);
                    }
                }
                EFFECT_WARP_DISRUPT_SPHERE if running => {
                    bloom(sheet, item, attr::SIGNATURE_RADIUS_BONUS);
                }
                MICRO_JUMP_DRIVE if running => {
                    bloom(sheet, item, attr::SIGNATURE_RADIUS_BONUS_PERCENT);
                }
                id if running && MICRO_JUMP_FIELDS.contains(&id) => {
                    signature(sheet, item, attr::SIGNATURE_RADIUS_BONUS_PERCENT);
                }
                EFFECT_ENTOSIS if running => {
                    let own = attr::SENSOR_STRENGTH_PERCENTS;
                    for (ship, own) in attr::SENSOR_STRENGTHS.into_iter().zip(own) {
                        percent(sheet, item, SHIP, ship, own);
                    }
                }
                EFFECT_FIGHTER_AFTERBURNER if running => {
                    let bonus = attr::FIGHTER_AFTERBURNER_BONUS;
                    percent(sheet, item, item, attr::MAX_VELOCITY, bonus);
                }
                EFFECT_EMERGENCY_HULL if running => {
                    for (ship, own) in attr::HULL_RESONANCES.into_iter().zip([974, 977, 976, 975]) {
                        let applied = Applied {
                            operator: Operator::PostMul,
                            operand: Operand::Attribute(item, own),
                            penalised: true,
                        };
                        sheet.push_modifier(SHIP, ship, applied);
                    }
                }
                EFFECT_ADAPTIVE_ARMOR if running => hardeners.push((item, attr::ARMOR_RESONANCES)),
                EFFECT_ADAPTIVE_SHIELD if running => {
                    hardeners.push((item, attr::SHIELD_RESONANCES));
                }
                id if running && BURST_EFFECTS.contains(&id) => bursts.push(item),
                _ => {}
            }
        }
    }
    for item in 0..sheet.items.len() {
        let firing = sheet.items[item].state >= State::Active;
        if firing
            && sheet.items[item]
                .row
                .attribute(attr::DOOMSDAY_IMMOBILITY)
                .is_some()
        {
            percent(sheet, item, SHIP, attr::MAX_VELOCITY, attr::SPEED_FACTOR);
        }
    }
    wire_buffs(sheet, &bursts);
    for (item, resonances) in hardeners {
        hardener::wire(sheet, item, resonances);
    }
}

/// Fitted in a turret or launcher hardpoint.
pub fn is_weapon(row: &TypeRow) -> bool {
    row.has_effect(40) || row.has_effect(42)
}

/// Gains from the pilot's missile damage multiplier. Bombs do not.
pub fn is_missile(row: &TypeRow) -> bool {
    MISSILES.iter().any(|e| row.has_effect(*e))
}

pub fn is_projectile(row: &TypeRow) -> bool {
    is_missile(row) || OTHER_PROJECTILES.iter().any(|e| row.has_effect(*e))
}

/// A beam that sweeps across, so it passes each target once.
pub fn is_sweep(row: &TypeRow) -> bool {
    row.has_effect(SWEEPING_DOOMSDAY)
}

/// Supercarrier modules that throw an area effect at a point.
pub fn is_burst_projector(row: &TypeRow) -> bool {
    BURST_PROJECTORS.iter().any(|e| row.has_effect(*e))
}

pub fn is_nosferatu(row: &TypeRow) -> bool {
    row.has_effect(NOSFERATU)
}

pub fn is_capacitor_booster(row: &TypeRow) -> bool {
    row.has_effect(CAPACITOR_BOOSTER)
}

/// Shield, armor, hull or capacitor (0 to 3) for a module or drone that
/// repairs others.
pub fn remote_repair_layer(row: &TypeRow) -> Option<usize> {
    row.effects.iter().find_map(|e| match e {
        e if REMOTE_SHIELD.contains(e) => Some(0),
        e if REMOTE_ARMOR.contains(e) => Some(1),
        e if REMOTE_HULL.contains(e) => Some(2),
        &REMOTE_CAPACITOR => Some(3),
        _ => None,
    })
}

/// Shield, armor or hull (0, 1, 2) for a module that repairs its own ship.
pub fn local_repair_layer(row: &TypeRow) -> Option<usize> {
    row.effects.iter().find_map(|e| match *e {
        SHIELD_BOOST | SHIELD_BOOST_CHARGED => Some(0),
        ARMOR_REPAIR | ARMOR_REPAIR_CHARGED => Some(1),
        HULL_REPAIR => Some(2),
        _ => None,
    })
}

fn add_to_ship(sheet: &mut Sheet<'_>, item: ItemId, ship: i64, own: i64) {
    let applied = Applied {
        operator: Operator::Add,
        operand: Operand::Attribute(item, own),
        penalised: false,
    };
    sheet.push_modifier(SHIP, ship, applied);
}

fn percent(sheet: &mut Sheet<'_>, item: ItemId, target: ItemId, attribute: i64, own: i64) {
    let applied = Applied {
        operator: Operator::PostPercent,
        operand: Operand::Attribute(item, own),
        penalised: true,
    };
    sheet.push_modifier(target, attribute, applied);
}

/// A bigger signature that no other module dampens.
fn bloom(sheet: &mut Sheet<'_>, item: ItemId, bonus: i64) {
    let applied = Applied {
        operator: Operator::PostPercent,
        operand: Operand::Attribute(item, bonus),
        penalised: false,
    };
    sheet.push_modifier(SHIP, attr::SIGNATURE_RADIUS, applied);
}

fn signature(sheet: &mut Sheet<'_>, item: ItemId, bonus: i64) {
    percent(sheet, item, SHIP, attr::SIGNATURE_RADIUS, bonus);
}

fn skill_damage(sheet: &mut Sheet<'_>, item: ItemId, attribute: i64) {
    own_skill(sheet, item, attribute, attr::DAMAGE_MULTIPLIER_BONUS);
}

/// A launcher specialisation speeds up the launchers that require it.
fn launcher_rate(sheet: &mut Sheet<'_>, item: ItemId) {
    if sheet.items[item].role != Role::Skill {
        return;
    }
    let applied = Applied {
        operator: Operator::PostPercent,
        operand: Operand::Attribute(item, attr::ROF_BONUS),
        penalised: false,
    };
    let skill = sheet.items[item].row.type_id;
    let reach = Reach::LocationSkill(skill);
    sheet.apply(item, Domain::Ship, reach, attr::SPEED, applied);
}

/// A skill's percent bonus to everything that requires that same skill.
fn own_skill(sheet: &mut Sheet<'_>, item: ItemId, attribute: i64, bonus: i64) {
    if sheet.items[item].role != Role::Skill {
        return;
    }
    let applied = Applied {
        operator: Operator::PostPercent,
        operand: Operand::Attribute(item, bonus),
        penalised: false,
    };
    let skill = sheet.items[item].row.type_id;
    sheet.apply(
        item,
        Domain::Character,
        Reach::OwnerSkill(skill),
        attribute,
        applied,
    );
}

/// Command bursts and phenomena generators also affect the ship that fires
/// them. Only the strongest value of each buff counts.
fn wire_buffs(sheet: &mut Sheet<'_>, bursts: &[ItemId]) {
    let mut best: HashMap<i64, f64> = HashMap::new();
    for item in bursts {
        for (id, value) in attr::WARFARE_BUFFS {
            let buff_id = sheet.get(*item, id).unwrap_or_default() as i64;
            let Some(buff) = sheet.catalogue.buff(buff_id) else {
                continue;
            };
            let value = sheet.value(*item, value);
            let slot = best.entry(buff_id).or_insert(value);
            *slot = if buff.lowest_wins {
                slot.min(value)
            } else {
                slot.max(value)
            };
        }
    }
    let mut best: Vec<(i64, f64)> = best.into_iter().collect();
    best.sort_unstable_by_key(|b| b.0);
    for (id, value) in best {
        let buff = sheet.catalogue.buff(id).expect("looked up above").clone();
        let applied = Applied {
            operator: buff.operator,
            operand: Operand::Constant(value),
            penalised: true,
        };
        for attribute in buff.item {
            sheet.push_modifier(SHIP, attribute, applied);
        }
        for attribute in buff.location {
            sheet.apply(SHIP, Domain::Ship, Reach::Location, attribute, applied);
        }
        for (attribute, group) in buff.location_group {
            sheet.apply(
                SHIP,
                Domain::Ship,
                Reach::LocationGroup(group),
                attribute,
                applied,
            );
        }
        for (attribute, skill) in buff.location_skill {
            sheet.apply(
                SHIP,
                Domain::Ship,
                Reach::LocationSkill(skill),
                attribute,
                applied,
            );
        }
    }
    sheet.reset();
}
