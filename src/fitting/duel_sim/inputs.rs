//! Snapshot the selected fit once, before sweeping the engagement range.
//! Every number comes from the ship engine, so the simulator and the fitting
//! screen can never disagree.

use super::{Hull, Injector, Neut, Repair, Weapon};
use crate::{
    dogma::{Catalogue, ModuleStats, State},
    esi::models::{CharacterFitting, CharacterSkills},
    fitting::{
        live::{
            numbers, weapon_params, FitNumbers, Pilot, Running, EFFECT_LAUNCHER, EFFECT_TURRET,
        },
        variants::Variant,
        BreacherPod, ImportedFitting,
    },
};

const GROUP_PROPULSION: i64 = 46;
const GROUP_WARP_SCRAMBLER: i64 = 52;
const GROUP_WEB: i64 = 65;
const GROUP_NEUTRALIZER: i64 = 71;
const GROUP_CAPACITOR_BOOSTER: i64 = 76;
const GROUP_BREACHER_LAUNCHER: i64 = 4807;
/// Shield, armor and hull repairers, ancillary ones included.
const REPAIR_GROUPS: [(i64, usize); 5] = [(40, 0), (1156, 0), (62, 1), (1199, 1), (63, 2)];
/// Present on scramblers, which also switch microwarpdrives off.
const ATTR_BLOCKS_DRIVES: i64 = 1350;
const ATTR_POD_PERCENT: i64 = 5737;

/// `fit` is the selected layout, including any module substitutions. Missing skills
/// explicitly select All V. An empty supplied skill list means no active levels.
pub fn from_fit(
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    skills: Option<&CharacterSkills>,
    implants: Option<&[i64]>,
) -> Option<(Hull, Vec<&'static str>)> {
    let pilot = Pilot::new(skills, implants);
    let running = numbers(fit, draft, variant, Running::Fight, &pilot)?;
    let mut notes = vec![
        "Equal damage mix. Online modules cycle continuously.",
        "Jamming, tracking disruption, sensor damping and target painting are unmodeled.",
    ];
    disclose(&running, fit, variant, skills, implants, &mut notes);
    let ship = &running.stats.ship;
    // The signature is the one in a slugging match, without drive bloom.
    let drives = running.stats.modules.iter().any(is_running_drive);
    let signature_m = if drives {
        let quiet = numbers(fit, draft, variant, Running::DrivesOff, &pilot)?;
        quiet.stats.ship.signature
    } else {
        ship.signature
    };
    let mut hull = Hull {
        hp: ship.hp,
        resonance: ship.resonance.map(|mix| mix.iter().sum::<f64>() / 4.0),
        signature_m,
        capacitor_gj: ship.capacitor,
        cap_recharge_s: ship.capacitor_recharge_secs,
        shield_recharge_s: ship.shield_recharge_secs,
        ..Default::default()
    };
    for module in &running.stats.modules {
        if apply(module, &mut hull, &mut notes).is_none() {
            notes.push("A module with incomplete cycle, charge or application data was excluded.");
        }
    }
    notes.sort_unstable();
    notes.dedup();
    tracing::debug!(
        "[FITTING] duel inputs weapons={} repairs={} disclosures={}",
        hull.weapons.len(),
        hull.repairs.len(),
        notes.len()
    );
    hull.valid().then_some((hull, notes))
}

fn disclose(
    running: &FitNumbers,
    fit: &CharacterFitting,
    variant: Option<&Variant>,
    skills: Option<&CharacterSkills>,
    implants: Option<&[i64]>,
    notes: &mut Vec<&'static str>,
) {
    if fit
        .items
        .iter()
        .any(|i| matches!(i.flag.as_str(), "DroneBay" | "FighterBay"))
    {
        notes.push("Drone and fighter damage is unmodeled.");
    }
    if running.mode.is_some() {
        notes.push("Tactical destroyers fly in Defense mode.");
    }
    if running.from_hold > 0 {
        notes.push("Weapons use the strongest matching ammunition from the cargo hold.");
    }
    if running.unknown > 0 {
        notes.push("Unknown, stacked or duplicate slot entries excluded.");
    }
    if running.wrong_charges > 0 {
        notes.push("Unknown or incompatible charge excluded.");
    }
    if variant.is_some_and(|v| v.implant.is_some()) {
        notes.push("The variant implant replaces the pilot implant set.");
    } else if skills.is_some() {
        if implants.is_none() {
            notes.push("Active implants unavailable. No implant bonuses applied.");
        }
        if running.implants < implants.map(<[i64]>::len) {
            notes.push("Unknown or duplicate implant excluded.");
        }
    }
}

fn group(type_id: i64) -> Option<i64> {
    Catalogue::bundled().type_row(type_id).map(|r| r.group_id)
}

fn is_running_drive(module: &ModuleStats) -> bool {
    module.state >= State::Active && group(module.type_id) == Some(GROUP_PROPULSION)
}

fn ticks(ms: f64) -> Option<u16> {
    let seconds = (ms / 1000.0 - 1e-9).ceil();
    (1.0..=f64::from(u16::MAX))
        .contains(&seconds)
        .then_some(seconds as u16)
}

/// Loaded activations before a reload.
fn loads(module: &ModuleStats) -> Option<(u16, u16)> {
    let (shots, reload) = module.magazine?;
    Some((
        shots.clamp(1.0, f64::from(u16::MAX)) as u16,
        ticks(reload.max(1.0))?,
    ))
}

fn weapon(module: &ModuleStats) -> Option<Weapon> {
    let params = weapon_params(module)?;
    let dps = module.dps.iter().sum::<f64>();
    (dps > 0.0).then_some(Weapon {
        dps,
        params,
        cap_gj_s: module.capacitor_per_sec.max(0.0),
    })
}

fn apply(module: &ModuleStats, hull: &mut Hull, notes: &mut Vec<&'static str>) -> Option<()> {
    if module.state < State::Active {
        return Some(());
    }
    let catalogue = Catalogue::bundled();
    let row = catalogue.type_row(module.type_id)?;
    let is_weapon = row.has_effect(EFFECT_TURRET) || row.has_effect(EFFECT_LAUNCHER);
    let period = module.cycle_ms.map(|c| c + module.reactivation_ms);
    if row.group_id == GROUP_BREACHER_LAUNCHER {
        let Some(charge) = module.charge else {
            notes.push("Unloaded weapons excluded. Load ammunition to include their damage.");
            return Some(());
        };
        let pod = BreacherPod {
            flat_dps: module.dps_pure,
            pct_max_hp_per_sec: catalogue.type_row(charge)?.attribute(ATTR_POD_PERCENT)?,
        };
        // Both pod sizes scale by the same percentage.
        if hull.pod.is_none_or(|p| p.flat_dps < pod.flat_dps) {
            hull.pod = Some(pod);
        }
        notes.push("Breacher damage assumes continuous pod contact.");
    } else if is_weapon {
        if module.charge.is_none() && module.dps.iter().sum::<f64>() <= 0.0 {
            notes.push("Unloaded weapons excluded. Load ammunition to include their damage.");
        } else {
            hull.weapons.push(weapon(module)?);
            notes.push("Weapon damage uses sustained fire without reload gaps.");
        }
    } else if let Some((_, layer)) = REPAIR_GROUPS.iter().find(|g| g.0 == row.group_id) {
        let ancillary = matches!(row.group_id, 1156 | 1199);
        let charges = match loads(module).filter(|_| ancillary) {
            Some((shots, _)) => {
                notes.push("Ancillary repairs reload for a minute when their charges run out.");
                shots
            }
            None => 0,
        };
        if ancillary && charges == 0 {
            notes.push("Unloaded ancillary repairs use capacitor without charge bonuses.");
        }
        hull.repairs.push(Repair {
            layer: *layer,
            hp: module.repair?,
            cost_gj: module.activation.max(0.0),
            cycle_s: ticks(period?)?,
            charges,
        });
    } else if row.group_id == GROUP_CAPACITOR_BOOSTER {
        if hull.injector.is_some() {
            notes.push("Only the first loaded capacitor booster is modeled.");
        } else if module.charge.is_none() {
            notes.push("Unloaded capacitor boosters excluded.");
        } else {
            let (charges, reload_s) = loads(module)?;
            hull.injector = Some(Injector {
                gj: module.injected?,
                cycle_s: ticks(period?)?,
                charges,
                reload_s,
            });
        }
    } else if row.group_id == GROUP_NEUTRALIZER {
        hull.neuts.push(Neut {
            gj: module.neutralised?,
            cost_gj: module.activation,
            reach_m: module.optimal?,
            cycle_s: ticks(period?)?,
        });
        notes.push("Neutralizers use optimal range only.");
    } else if row.group_id == GROUP_WEB {
        if hull.web_m > 0.0 {
            notes.push("Only the first web is modeled.");
            return Some(());
        }
        (hull.web_strength, hull.web_m) = (-module.speed_change? / 100.0, module.optimal?);
        hull.web_gj_s = module.capacitor_per_sec;
    } else if row.group_id == GROUP_WARP_SCRAMBLER
        && row.attribute(ATTR_BLOCKS_DRIVES).is_some_and(|v| v > 0.0)
    {
        let reach = module.optimal?;
        if reach > hull.scram_m {
            hull.scram_m = reach;
            hull.scram_gj_s = module.capacitor_per_sec;
        }
    } else if module.capacitor_per_sec != 0.0 {
        hull.drain_gj_s = (hull.drain_gj_s + module.capacitor_per_sec).max(0.0);
        notes.push("Other active modules draw average capacitor even outside range.");
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::Skill;
    use crate::fitting::variants::Roll;
    use crate::fitting::{
        parse_eft, shared_bundled_dogma, EftImportOutcome, ModuleState, WeaponParams, SCARAB_POD_S,
    };
    use crate::names::FittingTypes;

    fn draft(modules: &str, types: &FittingTypes) -> ImportedFitting {
        let EftImportOutcome::Imported(draft) =
            parse_eft(&format!("[Rifter, Duel]\n{modules}"), types)
        else {
            panic!("expected imported fitting");
        };
        assert!(draft.report.issues.is_empty());
        draft
    }

    #[test]
    fn active_levels_and_implant_change_the_online_hull_only() {
        let types = FittingTypes::shared_bundled().unwrap();
        let fit =
            draft("Small Shield Extender II\nDamage Control II", &types).to_character_fitting();
        let mut v = Variant::new(&fit, None, None, "test");
        v.slots.get_mut("MedSlot0").unwrap().state = ModuleState::Offline;
        v.implant = Some(27116); // Squire EM-805, +5% capacitor
        let levels = CharacterSkills {
            skills: vec![Skill {
                skill_id: 3419,
                active_skill_level: 2,
                trained_skill_level: 5,
                ..Default::default()
            }],
            ..Default::default()
        };
        let (pilot, _) = from_fit(&fit, None, Some(&v), Some(&levels), None).unwrap();
        let (max, _) = from_fit(&fit, None, Some(&v), None, None).unwrap();
        v.implant = None;
        let (active, notes) =
            from_fit(&fit, None, Some(&v), Some(&levels), Some(&[27116, 27116])).unwrap();
        assert_eq!(pilot, active);
        assert!(notes.contains(&"Unknown or duplicate implant excluded."));
        assert!((pilot.hp[0] - 495.0).abs() < 1e-8);
        assert!((pilot.capacitor_gj - 262.5).abs() < 1e-8);
        assert!(pilot.resonance[0] < 0.725);
        assert!(max.hp[0] > pilot.hp[0]);
        assert!(max.capacitor_gj > pilot.capacitor_gj);
    }

    #[test]
    fn loaded_weapons_keep_per_slot_range_roll_and_explicit_unload() {
        let types = FittingTypes::shared_bundled().unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        let d = draft("200mm AutoCannon II, EMP S\n200mm AutoCannon II, EMP S\nRocket Launcher II, Scourge Rocket", &types);
        let fit = d.to_character_fitting();
        let mut v = Variant::new(&fit, Some(&d), None, "test");
        v.slots.get_mut("HiSlot0").unwrap().charge = None;
        let gun = v.slots.get_mut("HiSlot1").unwrap();
        gun.roll = Some(Roll::parse("Range = 1500", gun.type_id, &dogma).unwrap());
        let (h, notes) = from_fit(
            &fit,
            Some(&d),
            Some(&v),
            Some(&CharacterSkills::default()),
            None,
        )
        .unwrap();
        assert!(notes.iter().any(|s| s.contains("Unloaded weapons")));
        assert_eq!(h.weapons.len(), 2);
        let WeaponParams::Turret(params) = h.weapons[0].params else {
            panic!("expected turret")
        };
        assert_eq!(params.optimal_m, 750.0);
        assert!((h.weapons[0].dps - 12.0 * 3.465 / 3.75).abs() < 1e-8);
        assert_eq!(h.weapons[1].dps, 33.0 / 4.0);
    }

    #[test]
    fn web_and_scrambler_use_distinct_ranges_from_a_warp_disruptor() {
        let types = FittingTypes::shared_bundled().unwrap();
        let d = draft(
            "Warp Disruptor II\nStasis Webifier II\nWarp Scrambler II",
            &types,
        );
        let (h, _) = from_fit(
            &d.to_character_fitting(),
            Some(&d),
            None,
            Some(&CharacterSkills::default()),
            None,
        )
        .unwrap();
        assert_eq!(h.web_m, 10_000.0);
        assert_eq!(h.web_strength, 0.6);
        assert_eq!(h.scram_m, 9_000.0);
        assert!(h.web_gj_s > 0. && h.scram_gj_s > 0.);
        assert!((h.drain_gj_s + h.web_gj_s + h.scram_gj_s - 8.4).abs() < 1e-8);
    }

    #[test]
    fn discrete_modules_do_not_add_background_drain() {
        let types = FittingTypes::shared_bundled().unwrap();
        let d = draft("Medium Ancillary Shield Booster, Navy Cap Booster 50\nSmall Ancillary Armor Repairer, Nanite Repair Paste\nMedium Capacitor Booster II, Cap Booster 400\nMedium Energy Neutralizer II\nSmall Breacher Pod Launcher, SCARAB Breacher Pod S", &types);
        let (h, notes) = from_fit(
            &d.to_character_fitting(),
            Some(&d),
            None,
            Some(&CharacterSkills::default()),
            None,
        )
        .unwrap();
        assert_eq!(h.repairs[0].charges, 9);
        assert_eq!(h.repairs[0].cost_gj, 0.0);
        assert_eq!(h.repairs[1].hp, 156.0);
        assert_eq!(h.repairs[1].charges, 8);
        assert_eq!(h.neuts[0].gj, 180.0);
        assert_eq!(h.injector.unwrap().gj, 400.0);
        assert_eq!(h.pod, Some(SCARAB_POD_S));
        assert_eq!(h.drain_gj_s, 0.0);
        assert!(notes.iter().any(|s| s.contains("assume")));
    }
}
