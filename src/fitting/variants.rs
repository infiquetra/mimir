//! A local branch of a frozen fit. All edits are by **slot**, never type:
//! two modules of the same type can have different rolls and states.
mod comparison;
mod roll;
use super::eft::MAX_STACK_QUANTITY;
use super::saved_copy::{is_slot_section, section_for_flag};
use super::{dogma_catalogue::is_slot_flag, DogmaCatalogue, ImportedFitting, ModuleState};
use crate::esi::models::{CharacterFitting, CharacterSkills};
pub use comparison::{Comparison, Metric, Values};
pub use roll::{Roll, FIELDS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    pub type_id: i64,
    pub state: ModuleState,
    pub charge: Option<i64>,
    pub roll: Option<Roll>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Variant {
    source: CharacterFitting,
    pub revision: String,
    baseline_skills: Option<CharacterSkills>,
    baseline_charges: BTreeMap<String, i64>,
    pub name: String,
    pub slots: BTreeMap<String, Slot>,
    pub skills: Option<CharacterSkills>,
    pub implant: Option<i64>,
}

impl Variant {
    pub fn new(
        source: &CharacterFitting,
        draft: Option<&ImportedFitting>,
        skills: Option<&CharacterSkills>,
        revision: &str,
    ) -> Self {
        let mut slots = BTreeMap::new();
        let mut baseline_charges = BTreeMap::new();
        for (i, item) in source
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| is_slot_flag(&item.flag))
        {
            let charge = draft
                .and_then(|d| d.items.get(i))
                .filter(|row| row.type_id == item.type_id)
                .and_then(|row| row.charge.as_ref())
                .map(|c| c.type_id);
            if let Some(id) = charge {
                baseline_charges.insert(item.flag.clone(), id);
            }
            slots.insert(
                item.flag.clone(),
                Slot {
                    type_id: item.type_id,
                    state: ModuleState::Online,
                    charge,
                    roll: None,
                },
            );
        }
        tracing::debug!("[FITTING] forked local variant slots={}", slots.len());
        Self {
            source: source.clone(),
            name: "Local variant".into(),
            revision: revision.into(),
            baseline_skills: skills.cloned(),
            baseline_charges,
            slots,
            skills: skills.cloned(),
            implant: None,
        }
    }

    pub fn source(&self) -> &CharacterFitting {
        &self.source
    }
    pub fn baseline_charge(&self, flag: &str) -> Option<i64> {
        self.baseline_charges.get(flag).copied()
    }
    pub fn baseline_skills(&self) -> Option<&CharacterSkills> {
        self.baseline_skills.as_ref()
    }

    /// The layout retains offline modules. Only the solver drops their effects.
    pub fn selected(&self) -> CharacterFitting {
        let mut fit = self.source.clone();
        fit.name = self.name.clone();
        for item in &mut fit.items {
            if let Some(slot) = self.slots.get(&item.flag) {
                item.type_id = slot.type_id;
            }
        }
        fit
    }

    pub fn export_notice(&self) -> &'static str {
        super::eft::VARIANT_EXPORT_NOTICE
    }
}

/// The fields of a variant that may leave this machine in a portable archive
/// (#704). Everything else stays behind: the game's fitting number, the fit
/// description, and both pilot skill snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Portable {
    pub name: String,
    pub revision: String,
    pub fit_name: String,
    pub ship: i64,
    pub items: Vec<PortableItem>,
    pub baseline_charges: BTreeMap<String, i64>,
    pub slots: BTreeMap<String, PortableSlot>,
    pub implant: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableItem {
    pub flag: String,
    pub type_id: i64,
    pub quantity: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableSlot {
    pub type_id: i64,
    pub state: ModuleState,
    pub charge: Option<i64>,
    pub roll: Option<PortableRoll>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableRoll {
    pub attributes: BTreeMap<i64, f64>,
    pub public_item: bool,
}

pub const NAME_LIMIT: usize = 90;
const ITEM_LIMIT: usize = 512;

fn plain(text: &str, limit: usize) -> bool {
    text.chars().count() <= limit && !text.chars().any(char::is_control)
}

/// The same bounds `Roll::from_attributes` applies when a roll is entered.
fn roll_value_ok(attribute: i64, value: f64) -> bool {
    let in_range = match attribute {
        20 => (-100.0..=100.0).contains(&value),
        51 | 73 | 64 | 204 => value > 0.0,
        _ => value >= 0.0,
    };
    in_range && value.is_finite() && value <= 1e9
}

impl Portable {
    /// Structural checks that need no game data. A portable variant that
    /// passes can always be rebuilt and saved.
    ///
    /// Rows follow the rules a saved fit is copied under: a flag is one the
    /// game defines, with its slot number in range, a fitted slot holds
    /// exactly one module, and anything in a bay is a positive stack. No
    /// slot is fitted twice, so the slot list is the fitted rows one for one.
    pub fn valid(&self) -> bool {
        let mut fitted = std::collections::BTreeSet::new();
        let rows = self.items.iter().all(|item| {
            item.type_id > 0
                && match section_for_flag(&item.flag) {
                    Some(section) if is_slot_section(section) => {
                        item.quantity == 1 && fitted.insert(item.flag.as_str())
                    }
                    Some(_) => (1..=MAX_STACK_QUANTITY).contains(&item.quantity),
                    None => false,
                }
        });
        let name = self.name.trim();
        rows && name == self.name
            && !name.is_empty()
            && plain(name, NAME_LIMIT)
            && plain(&self.fit_name, 200)
            && plain(&self.revision, 80)
            && self.ship > 0
            && self.items.len() <= ITEM_LIMIT
            && self.slots.len() == fitted.len()
            && self.slots.iter().all(|(flag, slot)| {
                fitted.contains(flag.as_str())
                    && slot.type_id > 0
                    && slot.charge.is_none_or(|id| id > 0)
                    && slot.roll.as_ref().is_none_or(|roll| {
                        !roll.attributes.is_empty()
                            && roll.attributes.iter().all(|(&id, &value)| {
                                FIELDS.iter().any(|&(field, _, _)| field == id)
                                    && roll_value_ok(id, value)
                            })
                    })
            })
            && self
                .baseline_charges
                .iter()
                .all(|(flag, &id)| self.slots.contains_key(flag) && id > 0)
            && self.implant.is_none_or(|id| id > 0)
    }

    /// Every game type this variant names, for checking against local data.
    pub fn types(&self) -> impl Iterator<Item = i64> + '_ {
        std::iter::once(self.ship)
            .chain(self.items.iter().map(|item| item.type_id))
            .chain(
                self.slots
                    .values()
                    .flat_map(|slot| std::iter::once(slot.type_id).chain(slot.charge)),
            )
            .chain(self.baseline_charges.values().copied())
            .chain(self.implant)
    }
}

impl Variant {
    /// Naming every field makes a field added later a compile error here,
    /// so it cannot reach an archive without a decision.
    pub fn portable(&self) -> Portable {
        let Self {
            source,
            revision,
            baseline_skills: _,
            baseline_charges,
            name,
            slots,
            skills: _,
            implant,
        } = self;
        let CharacterFitting {
            fitting_id: _,
            name: fit_name,
            description: _,
            ship_type_id,
            items,
        } = source;
        let items = items.iter().map(|item| {
            let crate::esi::models::FittingItem {
                flag,
                quantity,
                type_id,
            } = item;
            PortableItem {
                flag: flag.clone(),
                type_id: *type_id,
                quantity: *quantity,
            }
        });
        let slots = slots.iter().map(|(flag, slot)| {
            let Slot {
                type_id,
                state,
                charge,
                roll,
            } = slot;
            let roll = roll.as_ref().map(|roll| {
                let Roll {
                    attributes,
                    public_item,
                } = roll;
                PortableRoll {
                    attributes: attributes.clone(),
                    public_item: *public_item,
                }
            });
            let slot = PortableSlot {
                type_id: *type_id,
                state: *state,
                charge: *charge,
                roll,
            };
            (flag.clone(), slot)
        });
        Portable {
            name: name.clone(),
            revision: revision.clone(),
            fit_name: fit_name.clone(),
            ship: *ship_type_id,
            items: items.collect(),
            baseline_charges: baseline_charges.clone(),
            slots: slots.collect(),
            implant: *implant,
        }
    }

    /// Rebuild a variant with no pilot snapshot. The destination pilot's own
    /// skills are applied from the editor, never carried in the archive.
    pub fn from_portable(portable: &Portable) -> Option<Self> {
        if !portable.valid() {
            tracing::debug!("[FITTING] portable variant rejected");
            return None;
        }
        let items = portable
            .items
            .iter()
            .map(|item| crate::esi::models::FittingItem {
                flag: item.flag.clone(),
                quantity: item.quantity,
                type_id: item.type_id,
            })
            .collect();
        let slots = portable
            .slots
            .iter()
            .map(|(flag, slot)| {
                let roll = slot.roll.as_ref().map(|roll| Roll {
                    attributes: roll.attributes.clone(),
                    public_item: roll.public_item,
                });
                (
                    flag.clone(),
                    Slot {
                        type_id: slot.type_id,
                        state: slot.state,
                        charge: slot.charge,
                        roll,
                    },
                )
            })
            .collect();
        Some(Self {
            source: CharacterFitting {
                name: portable.fit_name.clone(),
                ship_type_id: portable.ship,
                items,
                ..Default::default()
            },
            revision: portable.revision.clone(),
            baseline_skills: None,
            baseline_charges: portable.baseline_charges.clone(),
            name: portable.name.clone(),
            slots,
            skills: None,
            implant: portable.implant,
        })
    }
}
