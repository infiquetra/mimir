use super::{Slot, Variant, FIELDS};
use crate::fitting::{
    live::{numbers, Pilot, Running},
    DogmaCatalogue, ModuleState,
};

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
    Damage,
    Effective,
}
use Metric::*;
impl Metric {
    pub const ALL: [Self; 14] = [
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
        Damage,
        Effective,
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
            Damage => ("Damage", "DPS"),
            Effective => ("Effective hit points", "HP"),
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
    /// Some overheated module's inputs are left out of `rolls`.
    pub heated_inputs: bool,
}
impl std::ops::Index<Metric> for Comparison {
    type Output = Values;
    fn index(&self, key: Metric) -> &Values {
        &self.stats[key as usize]
    }
}

impl Variant {
    /// The fit this variant was forked from.
    fn unchanged(&self) -> Self {
        let mut baseline = self.clone();
        baseline.skills.clone_from(&self.baseline_skills);
        baseline.implant = None;
        for item in &self.source.items {
            if let Some(slot) = baseline.slots.get_mut(&item.flag) {
                *slot = Slot {
                    type_id: item.type_id,
                    state: ModuleState::Online,
                    charge: self.baseline_charge(&item.flag),
                    roll: None,
                };
            }
        }
        baseline
    }

    pub fn compare(&self, dogma: &DogmaCatalogue) -> Comparison {
        let baseline = solve(&self.unchanged());
        let result = solve(self);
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
                // A true input comparison only. Heat shows in the ship
                // statistics, never as a changed input.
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
            heated_inputs: self
                .slots
                .values()
                .any(|s| s.state == ModuleState::Overheated),
        }
    }
}

/// Every metric of one side of the comparison, from the ship engine. Only an
/// unknown hull or module leaves gaps.
fn solve(side: &Variant) -> [Option<f64>; Metric::ALL.len()] {
    let pilot = match &side.skills {
        Some(skills) => Pilot::new(Some(skills), None),
        None => Pilot::untrained(),
    };
    let Some(numbers) =
        numbers(&side.source, None, Some(side), Running::AsSet, &pilot).filter(|n| n.unknown == 0)
    else {
        return [None; Metric::ALL.len()];
    };
    let ship = &numbers.stats.ship;
    let resist = |i: usize| (1.0 - ship.resonance[0][i]) * 100.0;
    Metric::ALL.map(|metric| {
        Some(match metric {
            CpuUsed => ship.cpu_used,
            CpuOutput => ship.cpu_output,
            PowerUsed => ship.power_used,
            PowerOutput => ship.power_output,
            Capacitor => ship.capacitor,
            Velocity => ship.velocity,
            Shield => ship.hp[0],
            Armor => ship.hp[1],
            Em => resist(0),
            Thermal => resist(1),
            Kinetic => resist(2),
            Explosive => resist(3),
            Damage => ship.dps_total(),
            Effective => ship.ehp_total(),
        })
    })
}
