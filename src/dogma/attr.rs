//! Dogma attribute, effect, group and category IDs the engine names directly.

pub const MASS: i64 = 4;
pub const CAPACITOR_NEED: i64 = 6;
pub const HP: i64 = 9;
pub const POWER_OUTPUT: i64 = 11;
pub const LOW_SLOTS: i64 = 12;
pub const MED_SLOTS: i64 = 13;
pub const HI_SLOTS: i64 = 14;
pub const POWER_LOAD: i64 = 15;
pub const SPEED_FACTOR: i64 = 20;
pub const POWER: i64 = 30;
pub const MAX_VELOCITY: i64 = 37;
pub const CAPACITY: i64 = 38;
pub const CPU_OUTPUT: i64 = 48;
pub const CPU_LOAD: i64 = 49;
pub const CPU: i64 = 50;
pub const SPEED: i64 = 51;
pub const MAX_RANGE: i64 = 54;
pub const RECHARGE_RATE: i64 = 55;
pub const CHARGE_RATE: i64 = 56;
pub const DAMAGE_MULTIPLIER: i64 = 64;
pub const CAPACITOR_BONUS: i64 = 67;
pub const SHIELD_BONUS: i64 = 68;
pub const AGILITY: i64 = 70;
pub const DURATION: i64 = 73;
pub const MAX_TARGET_RANGE: i64 = 76;
/// How far an auto-targeting missile looks for a target.
pub const SEEKER_RANGE: i64 = 2700;
pub const MINING_AMOUNT: i64 = 77;
pub const HULL_REPAIR: i64 = 83;
pub const ARMOR_REPAIR: i64 = 84;
pub const TURRET_HARDPOINTS: i64 = 102;
pub const LAUNCHER_HARDPOINTS: i64 = 101;
pub const EM_DAMAGE: i64 = 114;
pub const EXPLOSIVE_DAMAGE: i64 = 116;
pub const KINETIC_DAMAGE: i64 = 117;
pub const THERMAL_DAMAGE: i64 = 118;
pub const CHARGE_SIZE: i64 = 128;
pub const FALLOFF: i64 = 158;
pub const TRACKING: i64 = 160;
pub const VOLUME: i64 = 161;
pub const MAX_LOCKED_TARGETS: i64 = 192;
pub const SENSOR_STRENGTHS: [i64; 4] = [208, 209, 210, 211];
pub const MISSILE_DAMAGE_MULTIPLIER: i64 = 212;
pub const SHIELD_CAPACITY: i64 = 263;
pub const ARMOR_HP: i64 = 265;
/// EM, thermal, kinetic, explosive.
pub const ARMOR_RESONANCES: [i64; 4] = [267, 270, 269, 268];
pub const SHIELD_RESONANCES: [i64; 4] = [271, 274, 273, 272];
pub const HULL_RESONANCES: [i64; 4] = [113, 110, 109, 111];
pub const DAMAGE: [i64; 4] = [EM_DAMAGE, THERMAL_DAMAGE, KINETIC_DAMAGE, EXPLOSIVE_DAMAGE];
pub const SKILL_LEVEL: i64 = 280;
pub const FLIGHT_TIME: i64 = 281;
pub const DRONE_CAPACITY: i64 = 283;
pub const DAMAGE_MULTIPLIER_BONUS: i64 = 292;
pub const ROF_BONUS: i64 = 293;
pub const MAX_ACTIVE_DRONES: i64 = 352;
pub const DRONE_CONTROL_RANGE: i64 = 458;
pub const SHIELD_RECHARGE_RATE: i64 = 479;
pub const CAPACITOR_CAPACITY: i64 = 482;
pub const SIGNATURE_RADIUS: i64 = 552;
pub const SIGNATURE_RADIUS_BONUS: i64 = 554;
pub const SCAN_RESOLUTION: i64 = 564;
pub const SPEED_BOOST_FACTOR: i64 = 567;
pub const WARP_SPEED_MULTIPLIER: i64 = 600;
pub const OPTIMAL_SIG: i64 = 620;
pub const EXPLOSION_VELOCITY: i64 = 653;
pub const EXPLOSION_RADIUS: i64 = 654;
pub const REACTIVATION_DELAY: i64 = 669;
pub const MASS_ADDITION: i64 = 796;
pub const TURRET_SLOT_MODIFIER: i64 = 1368;
pub const LAUNCHER_SLOT_MODIFIER: i64 = 1369;
pub const HI_SLOT_MODIFIER: i64 = 1374;
pub const MED_SLOT_MODIFIER: i64 = 1375;
pub const LOW_SLOT_MODIFIER: i64 = 1376;
pub const CALIBRATION: i64 = 1132;
pub const CALIBRATION_COST: i64 = 1153;
pub const DRONE_BANDWIDTH: i64 = 1271;
pub const DRONE_BANDWIDTH_USED: i64 = 1272;
pub const DAMAGE_REDUCTION_FACTOR: i64 = 1353;
pub const RELOAD_TIME: i64 = 1795;
pub const RESISTANCE_SHIFT: i64 = 1849;
pub const CHARGED_ARMOR_MULTIPLIER: i64 = 1886;
/// Warfare buff ID and value attribute pairs on bursts and phenomena generators.
pub const WARFARE_BUFFS: [(i64, i64); 4] = [(2468, 2469), (2470, 2471), (2472, 2473), (2536, 2537)];

pub const CATEGORY_SHIP: i64 = 6;
pub const CATEGORY_CHARGE: i64 = 8;
pub const CATEGORY_SKILL: i64 = 16;
pub const CATEGORY_IMPLANT: i64 = 20;
pub const CATEGORY_SUBSYSTEM: i64 = 32;
pub const TYPE_CHARACTER: i64 = 1373;
pub const FALLOFF_EFFECTIVENESS: i64 = 2044;
pub const ENERGY_NEUTRALIZED: i64 = 97;
pub const SPOOL_MAX: i64 = 2734;
pub const SPOOL_PER_CYCLE: i64 = 2733;
pub const BASE_WARP_SPEED: i64 = 1281;
pub const RIG_SLOTS: i64 = 1137;
pub const SUBSYSTEM_SLOTS: i64 = 1367;
pub const FIGHTER_CAPACITY: i64 = 2055;
pub const FIGHTER_TUBES: i64 = 2216;
pub const FIGHTER_SQUADRON_SIZE: i64 = 2215;
/// The attributes modules use for their reach, first match wins.
pub const RANGES: [i64; 6] = [MAX_RANGE, 87, 91, 99, 142, 103];
pub const PILOT_SECURITY_STATUS: i64 = 2610;
/// `powerTransferAmount`: what a nosferatu takes or a transmitter gives.
pub const POWER_TRANSFER: i64 = 90;
pub const SIGNATURE_RADIUS_BONUS_PERCENT: i64 = 973;
pub const REPAIR_SPOOL_MAX: i64 = 2797;
pub const ECM_RANGE_OPTIMAL: i64 = 936;
pub const RADIUS: i64 = 162;
pub const MINING_CRIT_CHANCE: i64 = 5967;
pub const MINING_CRIT_YIELD: i64 = 5969;
/// Damage per type, multiplier and cycle of the standard attack and the
/// missile salvo.
pub const FIGHTER_WEAPONS: [([i64; 4], i64, i64); 2] = [
    ([2227, 2228, 2229, 2230], 2226, 2233),
    ([2131, 2132, 2133, 2134], 2130, 2182),
];
pub const POD_DAMAGE_PER_SECOND: i64 = 5736;
pub const POD_DURATION: i64 = 5735;
pub const CONSTANT_ZERO: i64 = 2623;
/// Everything that can hold a module's cycle time, in milliseconds.
pub const CYCLE_TIMES: [i64; 7] = [SPEED, DURATION, 3115, 2397, 2398, 2399, 2400];
/// Reach of cargo and ship scanners.
pub const SCANNER_RANGES: [i64; 2] = [125, 126];
pub const SHIP_SCAN_FALLOFF: i64 = 510;
/// How long a lance or field keeps hurting, and how often.
pub const DOOMSDAY_DAMAGE_DURATION: i64 = 2264;
pub const DOOMSDAY_DAMAGE_CYCLE: i64 = 2265;
/// Set on superweapons that hold their own ship still.
pub const DOOMSDAY_IMMOBILITY: i64 = 2428;
/// Sensor strength percent an entosis link gives its own ship.
pub const SENSOR_STRENGTH_PERCENTS: [i64; 4] = [1030, 1028, 1029, 1027];
pub const FIGHTER_AFTERBURNER_BONUS: i64 = 2151;
