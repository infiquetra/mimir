//! A comparison is scoped to one explicit fit selection. A new selection,
//! refresh or character transition invalidates any outstanding worker.
use crate::{
    esi::models::{CharacterAttributes, CharacterFitting, CharacterSkills, SkillQueueItem},
    fitting::{
        dogma_catalogue::DogmaCatalogue,
        eft::{ImportedFitting, CATEGORY_CHARGE, CATEGORY_DRONE, CATEGORY_FIGHTER},
    },
    names::sde::Sde,
    skills::{
        plans::{merge_training, SkillPlanEntry},
        prereqs::{fit_requirements, FitRequirements},
        training::{fit_timeline, FitTimeline, PilotTraining, TrainingState},
    },
};
use chrono::{DateTime, Utc};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Default)]
pub struct PilotSnapshot {
    pub skills: Option<CharacterSkills>,
    pub queue: Option<Vec<SkillQueueItem>>,
    pub attributes: Option<CharacterAttributes>,
}

#[derive(Debug, Default)]
pub struct FitTraining {
    pub name: String,
    pub requirements: FitRequirements,
    pub pilots: BTreeMap<i64, PilotSnapshot>,
    pub eligible: BTreeSet<i64>,
    pub selected: Option<i64>,
    pub scenario: Option<CharacterAttributes>,
    pub requested: bool,
    pub loading: bool,
    pub save: bool,
    pub notice: Option<&'static str>,
    pub(crate) ticket: Arc<()>,
}

impl FitTraining {
    pub fn new(name: &str, requirements: FitRequirements) -> Self {
        tracing::debug!(
            "[SKILLS] fit comparison targets={} gaps={}",
            requirements.entries.len(),
            requirements.gaps.len()
        );
        Self {
            name: name.chars().take(90).collect(),
            requirements,
            requested: true,
            ..Default::default()
        }
    }

    pub fn for_fit(
        name: &str,
        saved: &CharacterFitting,
        draft: Option<&ImportedFitting>,
        sde: &Sde,
        dogma: &DogmaCatalogue,
    ) -> Self {
        let mut items = vec![saved.ship_type_id];
        items.extend(
            saved
                .items
                .iter()
                .filter(|item| {
                    item.flag != "Cargo"
                        || dogma.type_by_id(item.type_id).is_none_or(|t| {
                            matches!(
                                t.category_id,
                                CATEGORY_CHARGE | CATEGORY_DRONE | CATEGORY_FIGHTER
                            )
                        })
                })
                .map(|item| item.type_id),
        );
        // The saved shape omits charges loaded in the draft's slots.
        if let Some(draft) = draft {
            items.extend(
                draft
                    .items
                    .iter()
                    .filter_map(|item| item.charge.as_ref().map(|c| c.type_id)),
            );
        }
        let mut requirements = fit_requirements(sde, dogma, &items);
        if draft.is_some_and(|d| !d.report.issues.is_empty()) {
            requirements
                .gaps
                .push("Some pasted items could not be resolved.".into());
        }
        Self::new(name, requirements)
    }

    pub fn timeline(
        &self,
        id: i64,
        sde: &Sde,
        now: DateTime<Utc>,
        scenario: Option<&CharacterAttributes>,
    ) -> FitTimeline {
        let data = self.pilots.get(&id);
        let mut result = fit_timeline(
            sde,
            &self.requirements.entries,
            PilotTraining {
                skills: data.and_then(|p| p.skills.as_ref()),
                queue: data.and_then(|p| p.queue.as_deref()),
                attributes: scenario.or_else(|| data.and_then(|p| p.attributes.as_ref())),
                eligible: self.eligible.contains(&id).then_some(true),
            },
            now,
        );
        if !self.requirements.gaps.is_empty() || self.loading || self.requested {
            result.ready = None;
            result.start = None;
        }
        result
    }

    /// Only known, unqueued work can be written to a local plan or copied.
    pub fn remaining(&self, id: i64, timeline: &FitTimeline) -> Option<Vec<SkillPlanEntry>> {
        if self.loading
            || self.requested
            || !self.requirements.gaps.is_empty()
            || timeline
                .rows
                .iter()
                .any(|r| r.state == TrainingState::Unknown)
        {
            return None;
        }
        let data = self.pilots.get(&id)?;
        let entries = merge_training(
            &[],
            &timeline.remaining,
            data.skills.as_ref()?,
            data.queue.as_deref()?,
        );
        (!entries.is_empty()).then_some(entries)
    }
}
