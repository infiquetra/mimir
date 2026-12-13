//! A local branch of a frozen fit. All edits are by **slot**, never type:
//! two modules of the same type can have different rolls and states.
mod comparison;
mod roll;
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
