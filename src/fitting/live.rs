//! Ship numbers for the fits Vardis knows: saved fits, imported drafts and
//! local variants, all through the one engine in [`crate::dogma`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use crate::dogma::{
    self, attr, Catalogue, FitDrone, FitFighter, FitModule, FitStats, Skills, State,
};
use crate::esi::models::{CharacterFitting, CharacterSkills};

use super::dogma_catalogue::is_slot_flag;
use super::variants::Variant;
use super::{
    ImportedFitting, MissileParams, ModuleState, TurretParams, WeaponOptions, WeaponParams,
};

/// Whose skills the numbers assume.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SkillBasis {
    /// The pilot's usable levels.
    Pilot,
    /// Skills are not loaded, so every skill counts as level V.
    #[default]
    AllFive,
}

/// The pilot flying the fit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pilot {
    pub basis: SkillBasis,
    pub skills: Skills,
    /// `None` when the implants could not be loaded.
    pub implants: Option<Vec<i64>>,
    /// Which of a tactical destroyer's modes it flies in: 0 is Defense.
    pub mode: usize,
}

/// The modes of each hull that always flies in one.
pub const MODES: [(i64, [(i64, &str); 3]); 6] = [
    (34317, tactical([34319, 34323, 34321])),
    (34562, tactical([34564, 34566, 34570])),
    (34828, tactical([35676, 35677, 35678])),
    (35683, tactical([35686, 35687, 35688])),
    (89808, tactical([90060, 90062, 90064])),
    (
        89807,
        [
            (90061, "Primary"),
            (90063, "Secondary"),
            (90065, "Tertiary"),
        ],
    ),
];

const fn tactical([defense, propulsion, sharpshooter]: [i64; 3]) -> [(i64, &'static str); 3] {
    [
        (defense, "Defense"),
        (propulsion, "Propulsion"),
        (sharpshooter, "Sharpshooter"),
    ]
}

/// The modes `ship` can choose from, if it has any.
pub fn modes(ship: i64) -> Option<[(i64, &'static str); 3]> {
    MODES.iter().find(|(id, _)| *id == ship).map(|(_, m)| *m)
}

impl Pilot {
    /// Usable (active) levels, or level V in everything when `skills` is
    /// missing. An empty list means an untrained pilot.
    pub fn new(skills: Option<&CharacterSkills>, implants: Option<&[i64]>) -> Self {
        let Some(known) = skills else {
            return Self {
                basis: SkillBasis::AllFive,
                skills: Skills::all_five(),
                implants: None,
                mode: 0,
            };
        };
        let level = |v: i32| u8::try_from(v.clamp(0, 5)).unwrap_or(0);
        Self {
            basis: SkillBasis::Pilot,
            skills: Skills {
                default: 0,
                levels: known
                    .skills
                    .iter()
                    .map(|s| (s.skill_id, level(s.active_skill_level)))
                    .collect(),
            },
            implants: implants.map(<[i64]>::to_vec),
            mode: 0,
        }
    }

    pub fn all_five() -> Self {
        Self::new(None, None)
    }

    /// No skills at all, for comparisons that name their skills.
    pub fn untrained() -> Self {
        Self {
            basis: SkillBasis::Pilot,
            ..Self::default()
        }
    }

    /// The active character as far as it has loaded.
    pub fn of(state: &crate::app::state::AppState) -> Self {
        Self {
            mode: state.fit_mode,
            ..Self::new(
                state.skills.as_ready().map(|s| &s.skills),
                state
                    .character_details
                    .as_ready()
                    .and_then(|d| d.implants.as_deref().ok()),
            )
        }
    }
}

/// How a module state that nobody chose is filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Running {
    /// Everything that can cycle does, as in a fight.
    Fight,
    /// A fight with every propulsion module switched off.
    DrivesOff,
    /// A variant's own states, exactly as set.
    AsSet,
}

/// Every number of one fit plus what had to be assumed to get it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FitNumbers {
    pub hull: i64,
    pub stats: FitStats,
    /// Slot flag of each entry in `stats.modules`.
    pub flags: Vec<String>,
    pub basis: SkillBasis,
    /// Implants counted, or `None` when they are not loaded.
    pub implants: Option<usize>,
    /// Fitted modules that stay off in the numbers: cloaks, siege and jump
    /// modules, spare propulsion, and modules beyond a "one active" limit.
    pub idle: usize,
    /// Fitted entries that are not in the published data.
    pub unknown: usize,
    /// Charges that do not fit their module.
    pub wrong_charges: usize,
    pub launched_drones: u32,
    /// The tactical mode in use, by position in [`modes`].
    pub mode: Option<usize>,
    /// Modules given ammunition from the cargo hold, because a saved fit does
    /// not say what is loaded.
    pub from_hold: usize,
}

impl FitNumbers {
    pub fn module(&self, flag: &str) -> Option<&dogma::ModuleStats> {
        let at = self.flags.iter().position(|f| f == flag)?;
        self.stats.modules.get(at)
    }

    /// Replace base values with this fit's own range, tracking and
    /// explosion numbers.
    pub fn apply_to(&self, weapons: &mut WeaponOptions) {
        for option in &mut weapons.options {
            if let Some(real) = self.module(&option.flag).and_then(weapon_params) {
                option.params = real;
            }
        }
    }

    /// Fitted weapons that need ammunition and have none.
    pub fn unloaded(&self) -> usize {
        self.stats
            .modules
            .iter()
            .filter(|m| m.charge.is_none() && m.state >= State::Active)
            .filter(|m| {
                Catalogue::bundled()
                    .type_row(m.type_id)
                    .is_some_and(|r| r.has_effect(EFFECT_TURRET) || r.has_effect(EFFECT_LAUNCHER))
            })
            .filter(|m| m.volley.iter().sum::<f64>() <= 0.0 && m.mining.is_none())
            .count()
    }
}

/// How well one weapon applies, for the envelope and the simulator.
pub fn weapon_params(module: &dogma::ModuleStats) -> Option<WeaponParams> {
    if let Some(tracking) = module.tracking.filter(|t| *t > 0.0) {
        return Some(WeaponParams::Turret(TurretParams {
            tracking,
            signature_resolution: module.signature_resolution.filter(|v| *v > 0.0)?,
            optimal_m: module.optimal?,
            falloff_m: module.falloff.unwrap_or_default(),
        }));
    }
    Some(WeaponParams::Missile(MissileParams {
        explosion_radius_m: module.explosion_radius.filter(|v| *v > 0.0)?,
        explosion_velocity_ms: module.explosion_velocity.filter(|v| *v > 0.0)?,
        damage_reduction_factor: module.damage_reduction_factor.filter(|v| *v > 0.0)?,
        max_range_m: module.missile_range?,
    }))
}

/// More rows than any hull can fit is a malformed import.
const MAX_MODULES: usize = 8 * 3 + 3 + 5;
const GROUP_PROPULSION: i64 = 46;
/// Modules nobody leaves running: cloaks, siege-type modules, superweapons,
/// burst projectors, cynosural fields, jump portals and drives, clone bays,
/// warp stabilizers, interdiction nullifiers, entosis links, phenomena.
const IDLE_GROUPS: [i64; 16] = [
    330, 515, 588, 842, 658, 590, 4127, 4184, 815, 315, 4117, 1189, 1533, 4769, 1313, 1815,
];
/// Short emergency boosts of damage controls.
const IDLE_EFFECTS: [i64; 2] = [7012, 6484];
const EFFECT_ONLINE: i64 = 16;
pub(crate) const EFFECT_LAUNCHER: i64 = 40;
pub(crate) const EFFECT_TURRET: i64 = 42;
const CHARGE_GROUPS: [i64; 5] = [604, 605, 606, 609, 610];
/// EM, explosive, kinetic and thermal damage of a charge.
const DAMAGE: [i64; 4] = [114, 116, 117, 118];
const MAX_GROUP_ACTIVE: i64 = 763;
const FIGHTER_KINDS: [i64; 3] = [2212, 2213, 2214];
const FIGHTER_KIND_TUBES: [i64; 3] = [2217, 2218, 2219];

/// Everything about `fit`, or `None` when the hull is unknown or the layout
/// is malformed. `draft` supplies loaded charges for imported fits, `variant`
/// supplies states, charges, rolls and an implant for local variants.
pub fn numbers(
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    running: Running,
    pilot: &Pilot,
) -> Option<FitNumbers> {
    let (input, mut out) = prepare(fit, draft, variant, running, pilot)?;
    out.stats = dogma::evaluate(&input, Catalogue::bundled())?;
    tracing::debug!(
        "[FITTING] ship numbers modules={} unknown={} idle={} drones={}",
        out.flags.len(),
        out.unknown,
        out.idle,
        out.launched_drones
    );
    Some(out)
}

/// A fit ready for the moving fight simulator: the engine input with
/// everything running, and the ammunition carried in the hold.
#[derive(Debug, Clone, PartialEq)]
pub struct Setup {
    pub fit: dogma::Fit,
    pub hold: Vec<i64>,
}

pub fn setup(
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    pilot: &Pilot,
) -> Option<Setup> {
    let (mut input, _) = prepare(fit, draft, variant, Running::Fight, pilot)?;
    let catalogue = Catalogue::bundled();
    let mut hold: Vec<i64> = Vec::new();
    let carried = fit
        .items
        .iter()
        .filter(|i| i.flag == "Cargo" && i.quantity > 0)
        .map(|i| i.type_id)
        .filter(|id| {
            let row = catalogue.type_row(*id);
            row.is_some_and(|r| r.category_id == 8)
        });
    // Ammunition loaded in one gun is on board for the others too.
    for charge in carried.chain(input.modules.iter().filter_map(|m| m.charge)) {
        if !hold.contains(&charge) {
            hold.push(charge);
        }
    }
    // A pasted fit may list empty guns, capacitor boosters or ancillary
    // repairers. Nobody undocks like that with the charges in the hold. In a
    // variant an empty slot is a choice.
    if variant.is_none() {
        let mut strongest = hold.clone();
        strongest.sort_by(|a, b| damage(catalogue, *b).total_cmp(&damage(catalogue, *a)));
        for module in input.modules.iter_mut().filter(|m| m.charge.is_none()) {
            let row = catalogue.type_row(module.type_id);
            if let Some(row) = row.filter(|r| needs_charge(r)) {
                let fits = |c: &i64| accepts(catalogue, row, *c);
                module.charge = strongest.iter().copied().find(fits);
            }
        }
    }
    Some(Setup { fit: input, hold })
}

/// The engine input for `fit`, and what had to be assumed to build it.
fn prepare(
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    running: Running,
    pilot: &Pilot,
) -> Option<(dogma::Fit, FitNumbers)> {
    let catalogue = Catalogue::bundled();
    catalogue.type_row(fit.ship_type_id)?;
    let mut out = FitNumbers {
        hull: fit.ship_type_id,
        basis: pilot.basis,
        ..FitNumbers::default()
    };
    let draft = draft.filter(|d| d.ship_type_id == fit.ship_type_id);
    let mode = modes(fit.ship_type_id).map(|m| {
        let at = pilot.mode.min(m.len() - 1);
        (at, m[at].0)
    });
    out.mode = mode.map(|(at, _)| at);
    let hold = (draft.is_none() && variant.is_none()).then(|| hold_charges(fit, catalogue));
    let mut input = dogma::Fit {
        ship: fit.ship_type_id,
        mode: mode.map(|(_, id)| id),
        skills: pilot.skills.clone(),
        implants: implants(variant, pilot, catalogue, &mut out),
        ..dogma::Fit::default()
    };
    let mut bay = Vec::new();
    for (i, item) in fit.items.iter().enumerate() {
        let quantity = u32::try_from(item.quantity.clamp(0, 100_000)).unwrap_or(0);
        if quantity == 0 {
            continue;
        }
        if matches!(item.flag.as_str(), "DroneBay" | "FighterBay") {
            bay.push((item.type_id, quantity));
            continue;
        }
        if !is_slot_flag(&item.flag) {
            continue;
        }
        let slot = variant.and_then(|v| v.slots.get(&item.flag));
        let type_id = slot.map_or(item.type_id, |s| s.type_id);
        let known = catalogue
            .type_row(type_id)
            .filter(|row| matches!(row.category_id, 7 | attr::CATEGORY_SUBSYSTEM));
        let Some(row) = known.filter(|_| quantity == 1 && !out.flags.contains(&item.flag)) else {
            out.unknown += 1;
            continue;
        };
        if out.flags.len() >= MAX_MODULES {
            tracing::debug!("[FITTING] refused a layout with too many modules");
            return None;
        }
        // A variant may deliberately unload a charge, so its slot wins.
        let loaded = match slot {
            Some(slot) => slot.charge,
            None => draft
                .and_then(|d| d.items.get(i))
                .filter(|r| r.type_id == item.type_id)
                .and_then(|r| r.charge.as_ref())
                .map(|c| c.type_id),
        };
        let mut charge = loaded.filter(|c| accepts(catalogue, row, *c));
        out.wrong_charges += usize::from(loaded.is_some() && charge.is_none());
        if let Some(hold) = hold.as_ref().filter(|_| needs_charge(row)) {
            charge = hold.iter().copied().find(|c| accepts(catalogue, row, *c));
            out.from_hold += usize::from(charge.is_some());
        }
        let set = slot.map(|s| s.state);
        let state = match (set, running) {
            (Some(ModuleState::Offline), _) => State::Offline,
            _ if !can_run(catalogue, row) => State::Online,
            (_, Running::DrivesOff) if row.group_id == GROUP_PROPULSION => State::Online,
            (Some(ModuleState::Overheated), _) => State::Overloaded,
            (Some(ModuleState::Active), _) => State::Active,
            (Some(_), Running::AsSet) => State::Online,
            _ if stays_idle(row) => {
                out.idle += 1;
                State::Online
            }
            _ => State::Active,
        };
        let rolled = slot
            .and_then(|s| s.roll.as_ref())
            .map(|r| r.attributes.iter().map(|(id, v)| (*id, *v)).collect())
            .unwrap_or_default();
        out.flags.push(item.flag.clone());
        input.modules.push(FitModule {
            type_id,
            state,
            charge,
            rolled,
        });
    }
    let chosen = running == Running::AsSet && variant.is_some();
    if !chosen {
        one_propulsion(&mut input, catalogue, &mut out);
    }
    settle_limits(&mut input, catalogue, &bay, !chosen, &mut out);
    Some((input, out))
}

fn implants(
    variant: Option<&Variant>,
    pilot: &Pilot,
    catalogue: &Catalogue,
    out: &mut FitNumbers,
) -> Vec<i64> {
    // A variant's implant replaces the pilot's set.
    let chosen = match variant.and_then(|v| v.implant) {
        Some(implant) => vec![implant],
        None => match &pilot.implants {
            Some(known) => known.clone(),
            None => return Vec::new(),
        },
    };
    let mut kept: Vec<i64> = Vec::new();
    for id in chosen.into_iter().take(10) {
        let real = catalogue
            .type_row(id)
            .is_some_and(|r| r.category_id == attr::CATEGORY_IMPLANT);
        if real && !kept.contains(&id) {
            kept.push(id);
        }
    }
    out.implants = Some(kept.len());
    kept
}

/// Charges in the hold, strongest first; ties keep the order of the fit.
fn hold_charges(fit: &CharacterFitting, catalogue: &Catalogue) -> Vec<i64> {
    let mut charges: Vec<i64> = fit
        .items
        .iter()
        .filter(|i| i.flag == "Cargo" && i.quantity > 0)
        .filter(|i| {
            catalogue
                .type_row(i.type_id)
                .is_some_and(|r| r.category_id == 8)
        })
        .map(|i| i.type_id)
        .collect();
    charges.sort_by(|a, b| damage(catalogue, *b).total_cmp(&damage(catalogue, *a)));
    charges
}

/// Damage of one round, all four types together.
fn damage(catalogue: &Catalogue, charge: i64) -> f64 {
    catalogue.type_row(charge).map_or(0.0, |row| {
        DAMAGE.iter().filter_map(|a| row.attribute(*a)).sum::<f64>()
    })
}

/// Weapons, capacitor boosters and ancillary repairers do nothing useful
/// empty. Scripts stay a choice, so other modules are left alone.
fn needs_charge(row: &dogma::catalogue::TypeRow) -> bool {
    row.has_effect(EFFECT_TURRET)
        || row.has_effect(EFFECT_LAUNCHER)
        || matches!(row.group_id, 76 | 1156 | 1199)
}

/// Whether the module has anything to switch on beyond being online.
fn can_run(catalogue: &Catalogue, row: &dogma::catalogue::TypeRow) -> bool {
    row.effects
        .iter()
        .filter(|e| **e != EFFECT_ONLINE)
        .filter_map(|e| catalogue.effect(*e))
        .any(|e| matches!(e.category, 1..=3))
}

fn stays_idle(row: &dogma::catalogue::TypeRow) -> bool {
    IDLE_GROUPS.contains(&row.group_id) || IDLE_EFFECTS.iter().any(|e| row.has_effect(*e))
}

fn accepts(catalogue: &Catalogue, module: &dogma::catalogue::TypeRow, charge: i64) -> bool {
    let Some(charge) = catalogue.type_row(charge) else {
        return false;
    };
    let group = CHARGE_GROUPS
        .iter()
        .filter_map(|a| module.attribute(*a))
        .any(|g| g as i64 == charge.group_id);
    let size = module.attribute(attr::CHARGE_SIZE);
    group && (size.is_none() || size == charge.attribute(attr::CHARGE_SIZE))
}

/// Only one propulsion module can run at a time.
fn one_propulsion(input: &mut dogma::Fit, catalogue: &Catalogue, out: &mut FitNumbers) {
    let mut running = false;
    for module in &mut input.modules {
        let is_drive = catalogue
            .type_row(module.type_id)
            .is_some_and(|r| r.group_id == GROUP_PROPULSION);
        if is_drive && module.state == State::Active {
            if running {
                module.state = State::Online;
                out.idle += 1;
            }
            running = true;
        }
    }
}

/// Apply "only N of these active" limits and launch what the hull can control.
fn settle_limits(
    input: &mut dogma::Fit,
    catalogue: &Catalogue,
    bay: &[(i64, u32)],
    limit_groups: bool,
    out: &mut FitNumbers,
) {
    let limited = limit_groups
        && input.modules.iter().any(|m| {
            m.state >= State::Active
                && catalogue
                    .type_row(m.type_id)
                    .is_some_and(|r| r.attribute(MAX_GROUP_ACTIVE).is_some())
        });
    if !limited && bay.is_empty() {
        return;
    }
    let Some(sheet) = dogma::Sheet::new(input, catalogue) else {
        return;
    };
    if limited {
        let mut active: HashMap<i64, f64> = HashMap::new();
        let mut off = Vec::new();
        for (i, item) in sheet.modules.iter().enumerate() {
            let Some(most) = sheet.get(*item, MAX_GROUP_ACTIVE).filter(|v| *v > 0.0) else {
                continue;
            };
            if input.modules[i].state < State::Active {
                continue;
            }
            let count = active.entry(sheet.items[*item].row.group_id).or_default();
            if *count >= most {
                off.push(i);
            } else {
                *count += 1.0;
            }
        }
        out.idle += off.len();
        for i in off {
            input.modules[i].state = State::Online;
        }
    }
    let ship = |a| sheet.value(dogma::engine::SHIP, a);
    let mut control = sheet
        .value(dogma::engine::CHARACTER, attr::MAX_ACTIVE_DRONES)
        .max(0.0) as u32;
    let mut bandwidth = ship(attr::DRONE_BANDWIDTH);
    let mut tubes = ship(attr::FIGHTER_TUBES).max(0.0) as u32;
    let mut kinds = FIGHTER_KIND_TUBES.map(|a| ship(a).max(0.0) as u32);
    for (type_id, quantity) in bay {
        let Some(row) = catalogue.type_row(*type_id) else {
            out.unknown += 1;
            continue;
        };
        if let Some(size) = row
            .attribute(attr::FIGHTER_SQUADRON_SIZE)
            .filter(|s| *s >= 1.0)
        {
            let kind = FIGHTER_KINDS
                .iter()
                .position(|a| row.attribute(*a).is_some_and(|v| v > 0.0));
            let mut left = *quantity;
            while left > 0 && input.fighters.len() < 20 {
                let count = left.min(size as u32);
                left -= count;
                let active = tubes > 0 && kind.is_some_and(|k| kinds[k] > 0);
                if let (true, Some(kind)) = (active, kind) {
                    tubes -= 1;
                    kinds[kind] -= 1;
                }
                input.fighters.push(FitFighter {
                    type_id: *type_id,
                    count,
                    active,
                });
            }
        } else if row.category_id == 18 {
            let each = row.attribute(attr::DRONE_BANDWIDTH_USED).unwrap_or(0.0);
            let room = if each > 0.0 {
                (bandwidth / each + 1e-9).max(0.0) as u32
            } else {
                control
            };
            let active = (*quantity).min(control).min(room);
            control -= active;
            bandwidth -= f64::from(active) * each;
            out.launched_drones += active;
            input.drones.push(FitDrone {
                type_id: *type_id,
                count: *quantity,
                active,
            });
        } else {
            out.unknown += 1;
        }
    }
}

/// Keeps the last few answers, so a screen can ask on every frame.
#[derive(Debug, Default)]
pub struct NumbersCache {
    entries: RefCell<Vec<(CacheKey, Option<Arc<FitNumbers>>)>>,
}

#[derive(Debug, Clone, PartialEq)]
struct CacheKey {
    ship: i64,
    items: Vec<(String, i64, i64)>,
    charges: Vec<Option<i64>>,
    pilot: Pilot,
}

impl NumbersCache {
    const KEEP: usize = 4;

    /// The numbers of a saved fit or a draft in a fight.
    pub fn get(
        &self,
        fit: &CharacterFitting,
        draft: Option<&ImportedFitting>,
        pilot: &Pilot,
    ) -> Option<Arc<FitNumbers>> {
        let same = |k: &CacheKey| {
            k.ship == fit.ship_type_id
                && k.items.len() == fit.items.len()
                && k.items
                    .iter()
                    .zip(&fit.items)
                    .all(|(a, b)| a.1 == b.type_id && a.2 == b.quantity && a.0 == b.flag)
                && k.charges.len() == draft.map_or(0, |d| d.items.len())
                && draft.is_none_or(|d| {
                    k.charges
                        .iter()
                        .zip(&d.items)
                        .all(|(a, b)| *a == b.charge.as_ref().map(|c| c.type_id))
                })
                && k.pilot == *pilot
        };
        let mut entries = self.entries.borrow_mut();
        if let Some(at) = entries.iter().position(|(k, _)| same(k)) {
            let hit = entries.remove(at);
            let answer = hit.1.clone();
            entries.push(hit);
            return answer;
        }
        let answer = numbers(fit, draft, None, Running::Fight, pilot).map(Arc::new);
        if entries.len() >= Self::KEEP {
            entries.remove(0);
        }
        let key = CacheKey {
            ship: fit.ship_type_id,
            items: fit
                .items
                .iter()
                .map(|i| (i.flag.clone(), i.type_id, i.quantity))
                .collect(),
            charges: draft
                .map(|d| {
                    d.items
                        .iter()
                        .map(|i| i.charge.as_ref().map(|c| c.type_id))
                        .collect()
                })
                .unwrap_or_default(),
            pilot: pilot.clone(),
        };
        entries.push((key, answer.clone()));
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitting::{parse_eft, EftImportOutcome};
    use crate::names::FittingTypes;

    fn draft(eft: &str) -> ImportedFitting {
        match parse_eft(eft, &FittingTypes::shared_bundled().unwrap()) {
            EftImportOutcome::Imported(fit) => fit,
            _ => panic!("the test fit must import"),
        }
    }

    fn solve(eft: &str) -> FitNumbers {
        let draft = draft(eft);
        let fit = draft.to_character_fitting();
        numbers(&fit, Some(&draft), None, Running::Fight, &Pilot::all_five()).unwrap()
    }

    #[test]
    fn a_second_drive_a_cloak_and_a_siege_module_stay_off() {
        let fit = solve(
            "[Rifter, two drives]\n\n1MN Afterburner II\n5MN Microwarpdrive II\n\nPrototype Cloaking Device I\n",
        );
        assert_eq!(fit.idle, 2);
        let on = |flag: &str| fit.module(flag).unwrap().state >= State::Active;
        assert!(on("MedSlot0") && !on("MedSlot1") && !on("HiSlot0"));
        let siege = solve("[Naglfar, siege]\n\nSiege Module II\n");
        assert_eq!(siege.idle, 1);
    }

    #[test]
    fn drones_launch_up_to_bandwidth_and_control_limit() {
        let vexor = solve("[Vexor, drones]\n\n\nHammerhead II x5\nOgre II x5\n");
        // 75 Mbit/s: five medium drones take 50, one heavy drone the rest,
        // but a pilot controls five.
        assert_eq!(vexor.launched_drones, 5);
        assert!(vexor.stats.ship.dps_drone > 100.0);
        assert_eq!(solve("[Rifter, none]\n").launched_drones, 0);
    }

    #[test]
    fn a_saved_fit_shoots_the_strongest_ammunition_in_its_hold() {
        let draft = draft(
            "[Rifter, saved]\n\n\n200mm AutoCannon II\n200mm AutoCannon II\n\n\nEMP S x100\nHail S x100\nNanite Repair Paste x5\n",
        );
        let fit = draft.to_character_fitting();
        let saved = numbers(&fit, None, None, Running::Fight, &Pilot::all_five()).unwrap();
        assert_eq!(saved.from_hold, 2);
        assert_eq!(saved.unloaded(), 0);
        let hail = draft
            .items
            .iter()
            .find(|i| i.name == "Hail S")
            .unwrap()
            .type_id;
        assert_eq!(saved.module("HiSlot0").unwrap().charge, Some(hail));
        // A draft states what is loaded, so nothing is assumed.
        let imported =
            numbers(&fit, Some(&draft), None, Running::Fight, &Pilot::all_five()).unwrap();
        assert_eq!((imported.from_hold, imported.unloaded()), (0, 2));
    }

    #[test]
    fn a_tactical_destroyer_always_flies_in_a_mode() {
        let draft = draft("[Jackdaw, modes]\n");
        let fit = draft.to_character_fitting();
        let in_mode = |mode| {
            let pilot = Pilot {
                mode,
                ..Pilot::all_five()
            };
            numbers(&fit, Some(&draft), None, Running::Fight, &pilot).unwrap()
        };
        let (defense, propulsion, sharp) = (in_mode(0), in_mode(1), in_mode(2));
        assert_eq!(defense.mode, Some(0));
        let ship = |n: &FitNumbers| n.stats.ship.clone();
        assert!(ship(&defense).ehp_total() > ship(&propulsion).ehp_total() * 1.2);
        assert!(ship(&propulsion).velocity > ship(&defense).velocity * 1.3);
        assert!(ship(&sharp).lock_range > ship(&defense).lock_range * 1.5);
        assert_eq!(solve("[Rifter, none]\n").mode, None);
        for (hull, modes) in MODES {
            assert!(Catalogue::bundled().type_row(hull).is_some());
            for (id, _) in modes {
                assert_eq!(Catalogue::bundled().type_row(id).unwrap().group_id, 1306);
            }
        }
    }

    #[test]
    fn unknown_items_are_counted_and_an_unknown_hull_has_no_numbers() {
        let draft = draft("[Rifter, odd]\n\n1MN Afterburner II\n");
        let mut fit = draft.to_character_fitting();
        fit.items[0].type_id = 999_999_999;
        let odd = numbers(&fit, None, None, Running::Fight, &Pilot::all_five()).unwrap();
        assert_eq!(odd.unknown, 1);
        fit.ship_type_id = 999_999_999;
        assert!(numbers(&fit, None, None, Running::Fight, &Pilot::all_five()).is_none());
    }

    #[test]
    fn the_cache_answers_again_only_for_the_same_question() {
        let draft = draft("[Rifter, cache]\n\n1MN Afterburner II\n");
        let mut fit = draft.to_character_fitting();
        let cache = NumbersCache::default();
        let five = Pilot::all_five();
        let first = cache.get(&fit, Some(&draft), &five).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache.get(&fit, Some(&draft), &five).unwrap()
        ));
        let none = cache.get(&fit, Some(&draft), &Pilot::untrained()).unwrap();
        assert!(none.stats.ship.velocity < first.stats.ship.velocity);
        fit.items.clear();
        let bare = cache.get(&fit, None, &five).unwrap();
        assert!(bare.stats.ship.velocity < first.stats.ship.velocity);
    }
}
