//! Snapshot the selected fit once, before sweeping the engagement range.

use super::{Hull, Injector, Neut, Repair, Weapon};
use crate::{
    esi::models::{CharacterFitting, CharacterSkills, FittingItem},
    fitting::{
        dogma_catalogue::{is_slot_flag, ATTR_ANCILLARY_MULTIPLIER},
        dps::damage_sum,
        evaluate_attribute, fitting_location_skill_modifiers, fitting_ship_modifiers,
        polar_envelope::{missile_params, turret_params},
        ship_resistances::bonused_resonances,
        skill_location_modifiers,
        variants::{Roll, Variant},
        BreacherPod, DogmaCatalogue, ImportedFitting, ModuleState, SkillContext, WeaponParams,
    },
    names::{FittingType, FittingTypes},
};

/// `fit` is the selected layout, including any module substitutions. Missing skills
/// explicitly select All V. An empty supplied skill list means no active levels.
pub fn from_fit(
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    skills: Option<&CharacterSkills>,
    implants: Option<&[i64]>,
    types: &FittingTypes,
    dogma: &DogmaCatalogue,
) -> Option<(Hull, Vec<&'static str>)> {
    let context = skills.map_or(SkillContext::AllFive, |s| {
        SkillContext::Trained(
            s.skills
                .iter()
                .map(|s| (s.skill_id, s.active_skill_level))
                .collect(),
        )
    });
    let mut notes = vec![
        "Equal damage mix. Online modules cycle continuously. Only supported skill and module bonuses apply.",
        "Jamming, tracking disruption, sensor damping and target painting are unmodeled.",
    ];
    let mut online = CharacterFitting {
        ship_type_id: fit.ship_type_id,
        ..Default::default()
    };
    let mut modules = Vec::new();
    for (i, item) in fit.items.iter().enumerate() {
        if matches!(item.flag.as_str(), "DroneBay" | "FighterBay") {
            notes.push("Drone and fighter damage is unmodeled.");
        }
        if !is_slot_flag(&item.flag) || item.quantity <= 0 {
            continue;
        }
        let slot = variant.and_then(|v| v.slots.get(&item.flag));
        if slot.is_some_and(|s| s.state == ModuleState::Offline) {
            continue;
        }
        if slot.is_some_and(|s| s.state == ModuleState::Overheated) {
            notes.push("Overheated modules use cold values.");
        }
        // A variant may deliberately unload a charge. Never restore its draft pairing.
        let loaded = match slot {
            Some(s) => s.charge,
            None => draft
                .filter(|d| d.ship_type_id == fit.ship_type_id)
                .and_then(|d| d.items.get(i))
                .filter(|row| row.type_id == item.type_id)
                .and_then(|row| row.charge.as_ref())
                .map(|c| c.type_id),
        };
        if item.quantity != 1 || online.items.iter().any(|r| r.flag == item.flag) {
            notes.push("Stacked or duplicate slot entries excluded.");
            continue;
        }
        // Bound the modifier scans even for a malformed import. The fitting
        // flags allow eight slots per rack, three rigs and four subsystems.
        if online.items.len() >= 8 * 3 + 3 + 4 {
            return None;
        }
        let Some(row) = types
            .lookup_by_id(item.type_id)
            .filter(|r| matches!(r.category_id, 7 | 32))
        else {
            notes.push("Unknown module excluded.");
            continue;
        };
        online.items.push(item.clone());
        let charge = loaded.and_then(|id| types.lookup_by_id(id)).filter(|c| {
            let size = dogma.attribute(row.type_id, 128).unwrap_or_default();
            c.charge_group_id
                .zip(row.charge_group_ids.as_ref())
                .is_some_and(|(group, groups)| groups.contains(&group))
                && (size == 0.0 || dogma.attribute(c.type_id, 128) == Some(size))
        });
        if loaded.is_some() && charge.is_none() {
            notes.push("Unknown or incompatible charge excluded.");
        }
        modules.push((row, charge, slot.and_then(|s| s.roll.as_ref())));
    }
    let override_implant = variant.and_then(|v| v.implant);
    let selected = if override_implant.is_some() {
        notes.push("The variant implant replaces the pilot implant set.");
        override_implant.as_slice()
    } else if skills.is_some() {
        if implants.is_none() {
            notes.push("Active implants unavailable. No implant bonuses applied.");
        }
        implants.unwrap_or_default()
    } else {
        &[]
    };
    if selected.len() > 10 {
        return None;
    }
    for (index, &id) in selected.iter().enumerate() {
        if selected[..index].contains(&id) {
            notes.push("Duplicate implant excluded.");
            continue;
        }
        if dogma.type_by_id(id).is_some_and(|r| r.category_id == 20) {
            online.items.push(FittingItem {
                type_id: id,
                flag: format!("ImplantSlot{index}"),
                quantity: 1,
            });
        } else {
            notes.push("Unknown implant excluded.");
        }
    }

    let built = fitting_ship_modifiers(&online, dogma, &context, &[]);
    let resistance = bonused_resonances(&online, types)?;
    if built.excluded_modules + resistance.excluded_modules + resistance.unapplied_modules > 0 {
        notes.push("Incomplete module or resistance data.");
    }
    let mut ship = |attr| {
        let base = dogma.attribute(fit.ship_type_id, attr)?;
        let own: Vec<_> = built
            .modifiers
            .iter()
            .filter(|m| m.attribute_id == attr)
            .cloned()
            .collect();
        let value = evaluate_attribute(base, &own, &context);
        if !value.unapplied_effects.is_empty()
            || built.unsupported.iter().any(|m| m.attribute_id == attr)
        {
            notes.push("Some ship bonuses could not be applied.");
        }
        value.value.filter(|x| *x > 0.0)
    };
    let mut hull = Hull {
        hp: [ship(263)?, ship(265)?, ship(9)?],
        signature_m: ship(552)?,
        capacitor_gj: ship(482)?,
        cap_recharge_s: ship(55)? / 1000.0,
        shield_recharge_s: ship(479)? / 1000.0,
        ..Default::default()
    };
    for (layer, mix) in hull
        .resonance
        .iter_mut()
        .zip(resistance.resonances.as_chunks::<4>().0)
    {
        *layer = mix.iter().copied().sum::<Option<f64>>()? / 4.0;
    }
    for (row, charge, roll) in modules {
        let module = Module {
            row,
            charge,
            roll,
            dogma,
            fit: &online,
            skills: &context,
        };
        if module.apply(&mut hull, &mut notes).is_none() {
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

struct Module<'a> {
    row: &'a FittingType,
    charge: Option<&'a FittingType>,
    roll: Option<&'a Roll>,
    dogma: &'a DogmaCatalogue,
    fit: &'a CharacterFitting,
    skills: &'a SkillContext,
}

fn ticks(ms: f64) -> Option<u16> {
    let seconds = (ms / 1000.0).ceil();
    (1.0..=u16::MAX as f64)
        .contains(&seconds)
        .then_some(seconds as u16)
}

impl Module<'_> {
    fn charge_attr(&self, id: i64) -> Option<f64> {
        self.dogma.attribute(self.charge?.type_id, id)
    }

    // Resolve the rolled instance before applying bonuses for its required skills.
    fn attr(&self, id: i64) -> Option<f64> {
        let base = self
            .roll
            .and_then(|r| r.value(id))
            .or_else(|| self.dogma.attribute(self.row.type_id, id))?;
        let required = self.row.required_skill_ids.as_deref().unwrap_or_default();
        let mut mods: Vec<_> = required
            .iter()
            .flat_map(|&skill| skill_location_modifiers(self.dogma, skill, id))
            .collect();
        mods.extend(
            fitting_location_skill_modifiers(self.fit, self.dogma, id)
                .into_iter()
                .filter_map(|(skill, m)| required.contains(&skill).then_some(m)),
        );
        evaluate_attribute(base, &mods, self.skills).value
    }

    fn weapon(&self) -> Option<Weapon> {
        let charge = self.charge?;
        let cycle = self.attr(51).filter(|v| *v > 0.0)? / 1000.0;
        let mut volley = damage_sum(charge)?;
        let (params, cost) = if self.row.turret_fitted {
            let mut p = turret_params(self.dogma, self.row.type_id)?;
            p.optimal_m = self.attr(54)? * self.charge_attr(120).unwrap_or(1.0);
            p.falloff_m = self.attr(158)? * self.charge_attr(517).unwrap_or(1.0);
            p.tracking = self.attr(160)? * self.charge_attr(244).unwrap_or(1.0);
            volley *= self.attr(64)?;
            (
                WeaponParams::Turret(p),
                self.attr(6)? * (1.0 + self.charge_attr(317).unwrap_or_default() / 100.0),
            )
        } else {
            (
                WeaponParams::Missile(missile_params(self.dogma, charge.type_id)?),
                self.attr(6).unwrap_or_default(),
            )
        };
        (volley > 0.0).then_some(Weapon {
            dps: volley / cycle,
            params,
            cap_gj_s: cost / cycle,
        })
    }

    fn apply(&self, hull: &mut Hull, notes: &mut Vec<&'static str>) -> Option<()> {
        let row = self.row;
        if row.group_id == Some(4807) {
            let pod = BreacherPod {
                flat_dps: self.charge_attr(5736)?,
                pct_max_hp_per_sec: self.charge_attr(5737)?,
            };
            // Both bundled pod sizes scale by the same percentage.
            if hull.pod.is_none_or(|p| p.flat_dps < pod.flat_dps) {
                hull.pod = Some(pod);
            }
            notes.push("Breacher damage assumes continuous pod contact.");
        } else if row.turret_fitted || row.launcher_fitted {
            if self.charge.is_none() {
                notes.push("Unloaded weapons excluded. Load ammunition to include their damage.");
            } else {
                hull.weapons.push(self.weapon()?);
                notes.push("Weapon damage uses sustained fire without reload gaps.");
            }
        } else if row.shield_boosting
            || row.fueled_shield_boosting
            || row.armor_repair
            || row.fueled_armor_repair
            || row.structure_repair
        {
            let (layer, amount) = if row.shield_boosting || row.fueled_shield_boosting {
                (0, 68)
            } else if row.structure_repair {
                (2, 83)
            } else {
                (1, 84)
            };
            let mut repair = Repair {
                layer,
                hp: self.attr(amount)?,
                cost_gj: self.attr(6)?,
                cycle_s: ticks(self.attr(73)?)?,
                charges: 0,
            };
            if row.fueled_shield_boosting || row.fueled_armor_repair {
                if self.charge.is_none() {
                    notes.push("Unloaded ancillary repairs use capacitor without charge bonuses.");
                } else if row.fueled_shield_boosting {
                    repair.cost_gj *= 1.0 + self.charge_attr(317)? / 100.0;
                    repair.charges = 9;
                    notes.push("Ancillary shield boosters assume nine loaded cycles per reload.");
                } else {
                    repair.hp *= self.attr(ATTR_ANCILLARY_MULTIPLIER)?;
                    repair.charges = 8;
                    notes.push("Ancillary armor repairs assume eight pasted cycles per reload.");
                }
            }
            hull.repairs.push(repair);
        } else if row.group_id == Some(76) {
            if hull.injector.is_some() {
                notes.push("Only the first loaded capacitor booster is modeled.");
            } else {
                hull.injector = Some(Injector {
                    gj: self.charge_attr(67)?,
                    cycle_s: ticks(self.attr(73)?)?,
                    charges: 1,
                    reload_s: ticks(self.attr(1795)?)?,
                });
                notes.push("Capacitor booster assumes one charge per reload.");
            }
        } else if row.group_id == Some(71) {
            hull.neuts.push(Neut {
                gj: self.attr(97)?,
                cost_gj: self.attr(6)?,
                reach_m: self.attr(54)?,
                cycle_s: ticks(self.attr(73)?)?,
            });
            notes.push("Neutralizers use optimal range only.");
        } else {
            let draw = match self.attr(6) {
                Some(cost) if cost > 0.0 => {
                    Some(cost * 1000.0 / self.attr(73).filter(|v| *v > 0.0)?)
                }
                _ => None,
            };
            if row.group_id == Some(65) {
                if hull.web_m > 0.0 {
                    notes.push("Only the first web is modeled.");
                    return Some(());
                }
                (hull.web_strength, hull.web_m) = (-self.attr(20)? / 100.0, self.attr(54)?);
                hull.web_gj_s = draw.unwrap_or_default();
                return Some(());
            } else if row.group_id == Some(52) && self.attr(1350).is_some_and(|v| v > 0.0) {
                let reach = self.attr(54)?;
                if reach > hull.scram_m {
                    hull.scram_m = reach;
                    hull.scram_gj_s = draw.unwrap_or_default();
                }
                return Some(());
            }
            if let Some(draw) = draw {
                hull.drain_gj_s += draw;
                notes.push("Other active modules draw average capacitor even outside range.");
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::Skill;
    use crate::fitting::{parse_eft, shared_bundled_dogma, EftImportOutcome, SCARAB_POD_S};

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
        let dogma = shared_bundled_dogma().unwrap();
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
        let (pilot, _) =
            from_fit(&fit, None, Some(&v), Some(&levels), None, &types, &dogma).unwrap();
        let (max, _) = from_fit(&fit, None, Some(&v), None, None, &types, &dogma).unwrap();
        v.implant = None;
        let (active, notes) = from_fit(
            &fit,
            None,
            Some(&v),
            Some(&levels),
            Some(&[27116, 27116]),
            &types,
            &dogma,
        )
        .unwrap();
        assert_eq!(pilot, active);
        assert!(notes.contains(&"Duplicate implant excluded."));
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
            &types,
            &dogma,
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
        let dogma = shared_bundled_dogma().unwrap();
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
            &types,
            &dogma,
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
        let dogma = shared_bundled_dogma().unwrap();
        let d = draft("Medium Ancillary Shield Booster, Navy Cap Booster 50\nSmall Ancillary Armor Repairer, Nanite Repair Paste\nMedium Capacitor Booster II, Cap Booster 400\nMedium Energy Neutralizer II\nSmall Breacher Pod Launcher, SCARAB Breacher Pod S", &types);
        let (h, notes) = from_fit(
            &d.to_character_fitting(),
            Some(&d),
            None,
            Some(&CharacterSkills::default()),
            None,
            &types,
            &dogma,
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
