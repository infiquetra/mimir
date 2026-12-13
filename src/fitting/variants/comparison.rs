use super::{Slot, Variant, FIELDS};
use crate::{
    esi::models::{CharacterFitting, CharacterSkills, FittingItem},
    fitting::{
        evaluate_attribute, fitting_ship_modifiers, resource_skill_levels,
        resources::{resources_with_overrides, FittingResources},
        ship_resistances::{ship_resistances_with_module_bonuses, BonusedShipResistancesOutcome},
        DogmaCatalogue, ModuleState, SkillContext,
    },
    names::FittingTypes,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    CpuUsed,
    CpuOutput,
    PowerUsed,
    PowerOutput,
    Capacitor,
    Velocity,
    Shield,
    Armor,
    Em,
    Thermal,
    Kinetic,
    Explosive,
}
use Metric::*;
impl Metric {
    pub const ALL: [Self; 12] = [
        CpuUsed,
        CpuOutput,
        PowerUsed,
        PowerOutput,
        Capacitor,
        Velocity,
        Shield,
        Armor,
        Em,
        Thermal,
        Kinetic,
        Explosive,
    ];
    pub fn label(self) -> (&'static str, &'static str) {
        match self {
            CpuUsed => ("CPU load", "tf"),
            CpuOutput => ("CPU output", "tf"),
            PowerUsed => ("Grid load", "MW"),
            PowerOutput => ("Grid output", "MW"),
            Capacitor => ("Capacitor", "GJ"),
            Velocity => ("Speed", "m/s"),
            Shield => ("Shield", "HP"),
            Armor => ("Armor", "HP"),
            Em => ("Shield · EM", "%"),
            Thermal => ("Thermal", "%"),
            Kinetic => ("Kinetic", "%"),
            Explosive => ("Explosive", "%"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Values {
    pub baseline: Option<f64>,
    pub value: Option<f64>,
}
impl Values {
    pub fn delta(self) -> Option<f64> {
        Some(self.value? - self.baseline?)
    }
}

#[derive(Debug)]
pub struct RollChange {
    pub flag: String,
    pub attribute: i64,
    pub label: &'static str,
    pub unit: &'static str,
    pub values: Values,
}

#[derive(Debug)]
pub struct Comparison {
    stats: [Values; Metric::ALL.len()],
    pub rolls: Vec<RollChange>,
    pub heat_unsupported: bool,
}
impl std::ops::Index<Metric> for Comparison {
    type Output = Values;
    fn index(&self, key: Metric) -> &Values {
        &self.stats[key as usize]
    }
}

impl Variant {
    pub fn compare(&self, types: &FittingTypes, dogma: &DogmaCatalogue) -> Comparison {
        let baseline = solve(
            self.source(),
            self.baseline_skills(),
            None,
            &BTreeMap::new(),
            types,
            dogma,
        );
        let selected = self.selected();
        let result = solve(
            &selected,
            self.skills.as_ref(),
            self.implant,
            &self.slots,
            types,
            dogma,
        );
        let mut rolls = Vec::new();
        for (flag, slot) in &self.slots {
            let original = self.source().items.iter().find(|r| r.flag == *flag);
            for &(attribute, label, unit) in FIELDS {
                let rolled = slot.roll.as_ref().and_then(|r| r.value(attribute));
                let turret = (attribute == 51
                    || attribute == 54 && dogma.attribute(slot.type_id, 54).is_some())
                    && dogma.attribute(slot.type_id, 51).is_some();
                if !turret && rolled.is_none() {
                    continue;
                }
                // Report the charge-adjusted base optimal. No unmeasured
                // tracking, damage, hull or skill bonuses enter this input.
                let adjusted = |id, charge: Option<i64>, over: Option<f64>| {
                    let raw = over.or_else(|| dogma.attribute(id, attribute))?;
                    if attribute == 54 && dogma.attribute(id, 51).is_some() {
                        if let Some(charge) = charge {
                            return Some(raw * dogma.attribute(charge, 120)?);
                        }
                    }
                    Some(raw)
                };
                let baseline =
                    original.and_then(|r| adjusted(r.type_id, self.baseline_charge(flag), None));
                let value = adjusted(slot.type_id, slot.charge, rolled);
                // A true input comparison only. Never convert a heat marker
                // into a simulated cycle, repair or application delta.
                let supported =
                    !matches!(slot.state, ModuleState::Overheated | ModuleState::Offline)
                        || matches!(attribute, 30 | 50);
                rolls.push(RollChange {
                    flag: flag.clone(),
                    attribute,
                    label,
                    unit,
                    values: Values {
                        baseline,
                        value: if supported { value } else { None },
                    },
                });
            }
        }
        Comparison {
            stats: std::array::from_fn(|i| Values {
                baseline: baseline[i],
                value: result[i],
            }),
            rolls,
            heat_unsupported: self
                .slots
                .values()
                .any(|s| s.state == ModuleState::Overheated),
        }
    }
}

fn solve(
    layout: &CharacterFitting,
    skills: Option<&CharacterSkills>,
    implant: Option<i64>,
    slots: &BTreeMap<String, Slot>,
    types: &FittingTypes,
    dogma: &DogmaCatalogue,
) -> [Option<f64>; Metric::ALL.len()] {
    let mut out = [None; Metric::ALL.len()];
    let mut fit = layout.clone();
    fit.items.retain(|item| {
        !slots
            .get(&item.flag)
            .is_some_and(|s| s.state == ModuleState::Offline)
    });
    // ESI distinguishes usable levels from trained levels (e.g. clone limits).
    // Existing fitting resource filters read the latter, so project active
    // levels on a private copy before calling them.
    let levels = skills.map(|data| {
        let mut active = data.clone();
        for skill in &mut active.skills {
            skill.trained_skill_level = skill.active_skill_level;
        }
        resource_skill_levels(&active)
    });
    if let FittingResources::Available { cpu, power } =
        resources_with_overrides(&fit, types, levels, |flag, attr| {
            slots.get(flag)?.roll.as_ref()?.value(attr)
        })
    {
        for (budget, used, output) in [(cpu, CpuUsed, CpuOutput), (power, PowerUsed, PowerOutput)] {
            if budget.excluded_modules == 0 && budget.unreduced_modules == 0 {
                out[used as usize] = Some(budget.used);
            }
            if budget.excluded_modules == 0 && budget.output_unapplied_modules == 0 {
                out[output as usize] = Some(budget.output);
            }
        }
    }
    if let BonusedShipResistancesOutcome::Available(res) =
        ship_resistances_with_module_bonuses(&fit, types)
    {
        if res.excluded_modules == 0 && res.unapplied_modules == 0 {
            let shield = res.resistances.shield;
            out[Em as usize..].copy_from_slice(&[
                shield.em,
                shield.thermal,
                shield.kinetic,
                shield.explosive,
            ]);
        }
    }
    // Activation bonuses require a cycle model. Withhold affected outputs
    // instead of presenting the passive number as the active result.
    let cycling = slots.values().filter(|s| s.state >= ModuleState::Active);
    let propulsion = cycling
        .clone()
        .any(|s| dogma.attribute(s.type_id, 567).is_some());
    if cycling.clone().any(|s| {
        types
            .lookup_by_id(s.type_id)
            .is_some_and(|m| m.resistance_modifiers.is_some())
    }) {
        out[Em as usize..].fill(None);
    }
    if let Some(id) = implant {
        if !dogma
            .type_by_id(id)
            .is_some_and(|row| row.category_id == 20)
        {
            return out;
        }
        fit.items.push(FittingItem {
            type_id: id,
            flag: "Implant".into(),
            quantity: 1,
        });
    }
    let context = skills.map_or(SkillContext::BaseOnly, |data| {
        SkillContext::Trained(
            data.skills
                .iter()
                .map(|s| (s.skill_id, s.active_skill_level))
                .collect(),
        )
    });
    let built = fitting_ship_modifiers(&fit, dogma, &context, &[]);
    if built.excluded_modules > 0 {
        return out;
    }
    for (metric, attr) in [
        (Capacitor, 482),
        (Velocity, 37),
        (Shield, 263),
        (Armor, 265),
    ] {
        if metric == Velocity && propulsion {
            continue;
        }
        let Some(base) = dogma.attribute(fit.ship_type_id, attr) else {
            continue;
        };
        if built.unsupported.iter().any(|m| m.attribute_id == attr) {
            continue;
        }
        let modifiers = built
            .modifiers
            .iter()
            .filter(|m| m.attribute_id == attr)
            .cloned()
            .collect::<Vec<_>>();
        let evaluated = evaluate_attribute(base, &modifiers, &context);
        if evaluated.unapplied_effects.is_empty() {
            out[metric as usize] = evaluated.value;
        }
    }
    out
}
