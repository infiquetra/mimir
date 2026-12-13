use super::{BackendMsg, MimirApp};
use crate::{
    app::fit_training::PilotSnapshot,
    esi::endpoints,
    skills::plans::{validate_plan, SkillPlan},
    storage::repositories,
};
use std::sync::Arc;
use tracing::instrument::WithSubscriber;

impl MimirApp {
    pub(super) fn drain_fit_training(&mut self) {
        if !self.state.demo
            && !self.state.offline
            && self
                .state
                .fit_training
                .as_ref()
                .is_some_and(|r| r.requested)
        {
            for owner in self
                .state
                .characters
                .iter()
                .map(|c| c.character_id)
                .collect::<Vec<_>>()
            {
                self.schedule_read(owner, crate::storage::coverage::Source::Skills);
            }
        }
        let Some(review) = self.state.fit_training.as_mut() else {
            return;
        };
        if std::mem::take(&mut review.requested) {
            review.notice = None;
            review.ticket = Arc::new(());
            review.pilots.clear();
            review.loading = false;
            if self.state.demo {
                if let Some(bundle) = &self.demo_bundle {
                    for pilot in &self.state.characters {
                        if let Some(data) = bundle.character_data(pilot.character_id) {
                            review.pilots.insert(
                                pilot.character_id,
                                PilotSnapshot {
                                    skills: Some(data.skills.clone()),
                                    queue: Some(data.queue.clone()),
                                    attributes: data
                                        .detail
                                        .as_ref()
                                        .and_then(|d| d.attributes.as_ref().ok().cloned()),
                                },
                            );
                        }
                    }
                }
                return;
            }
            if self.state.offline || self.backends.is_none() || self.runtime.is_none() {
                if let (Some(id), Some(data)) =
                    (self.state.active_character_id, self.state.skills.as_ready())
                {
                    review.pilots.insert(
                        id,
                        PilotSnapshot {
                            skills: Some(data.skills.clone()),
                            ..Default::default()
                        },
                    );
                }
                review.notice = Some("Offline · Connect to check current queues and attributes");
                return;
            }
            let (Some(backends), Some(runtime)) = (&self.backends, &self.runtime) else {
                return;
            };
            let ids = self
                .state
                .characters
                .iter()
                .map(|c| c.character_id)
                .collect::<Vec<_>>();
            let tx = self.tx.clone();
            let esi = backends.esi.clone();
            review.loading = true;
            let ticket = review.ticket.clone();
            tracing::debug!("[SKILLS] reading linked pilot training count={}", ids.len());
            runtime.spawn(async move {
                let mut pilots = std::collections::BTreeMap::new();
                for id in ids {
                    // The shared client traces endpoint paths, which include the
                    // character number. Keep this explicit comparison count-only.
                    let data = async {
                        PilotSnapshot {
                            // Skills arrive through the same grant and expiry
                            // checks as Dashboard, in either completion order.
                            skills: None,
                            queue: endpoints::get_skill_queue(&esi, id).await.ok(),
                            attributes: endpoints::get_attributes(&esi, id).await.ok(),
                        }
                    }
                    .with_subscriber(tracing::subscriber::NoSubscriber::default())
                    .await;
                    pilots.insert(id, data);
                }
                tx.send(BackendMsg::TrainingCompared { ticket, pilots });
            });
            return;
        }
        if !std::mem::take(&mut review.save) {
            return;
        }
        let saved = self.save_training_plan();
        if let Some(review) = self.state.fit_training.as_mut() {
            review.notice = Some(if saved {
                "Saved locally · Game queue unchanged"
            } else {
                "Could not save this training plan"
            });
        }
    }

    fn save_training_plan(&mut self) -> bool {
        let Some(review) = &self.state.fit_training else {
            return false;
        };
        let Some(id) = review
            .selected
            .filter(|id| self.state.characters.iter().any(|c| c.character_id == *id))
        else {
            return false;
        };
        let now = self.state.now_utc();
        let result = review.timeline(id, &self.sde, now, None);
        let Some(entries) = review.remaining(id, &result) else {
            return false;
        };
        let name = format!("Fit · {}", review.name);
        let now = now.to_rfc3339();
        let plan_id = if self.state.demo {
            let plans = self.state.demo_skill_plans.entry(id).or_default();
            if let Some(p) = plans.iter().find(|p| p.entries == entries) {
                p.plan_id
            } else {
                let plan = SkillPlan {
                    plan_id: self.state.demo_next_plan_id,
                    character_id: id,
                    name,
                    entries,
                    created_at: now.clone(),
                    updated_at: now,
                    ..Default::default()
                };
                if validate_plan(&plan).is_err() {
                    return false;
                }
                self.state.demo_next_plan_id += 1;
                let key = plan.plan_id;
                plans.insert(0, plan);
                key
            }
        } else {
            let Some(plan_id) = self.backends.as_ref().and_then(|b| {
                let conn = b.db.lock().ok()?;
                repositories::save_fit_plan(&conn, id, &name, &entries, &now).ok()
            }) else {
                return false;
            };
            plan_id
        };
        if self.state.active_character_id == Some(id) {
            self.load_skill_plans_into_state();
            self.state.selected_skill_plan_id = Some(plan_id);
        }
        tracing::debug!("[SKILLS] local fit training saved demo={}", self.state.demo);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::fit_training::FitTraining,
        esi::models::{CharacterSkills, SkillQueueItem},
        fitting::{dogma_catalogue::shared_bundled_dogma, eft::EftImportOutcome, parse_import},
        names::FittingTypes,
        skills::plans::{export_training, import_training, merge_training},
    };

    #[test]
    fn fit_training_gap_saved_pasted_and_ship_link_use_identical_requirements() {
        let dogma = shared_bundled_dogma().unwrap();
        let types = FittingTypes::shared_bundled().unwrap();
        let sde = crate::names::sde::Sde::load_bundled().unwrap();
        let parse = |text: &str| {
            let EftImportOutcome::Imported(draft) = parse_import(text, &types) else {
                panic!("expected resolved draft")
            };
            draft
        };
        let eft = parse("[Rifter, Scout]\nDamage Control II");
        let dna = parse("587:2048;1::");
        let fit = eft.to_character_fitting();
        let saved = FitTraining::for_fit("Scout", &fit, None, &sde, &dogma);
        assert!(
            saved.requirements.gaps.is_empty(),
            "{:?}",
            saved.requirements.gaps
        );
        assert!(!saved.requirements.entries.is_empty());
        for draft in [eft, dna] {
            assert_eq!(
                FitTraining::for_fit(
                    "Scout",
                    &draft.to_character_fitting(),
                    Some(&draft),
                    &sde,
                    &dogma
                )
                .requirements,
                saved.requirements
            );
        }
        let partial = parse("[Rifter, Scout]\nDamage Control II\nUnknown module");
        let unknown = FitTraining::for_fit(
            "Scout",
            &partial.to_character_fitting(),
            Some(&partial),
            &sde,
            &dogma,
        );
        assert!(!unknown.requirements.gaps.is_empty());
        assert_eq!(unknown.requirements.entries, saved.requirements.entries);
    }

    #[test]
    fn fit_training_gap_demo_saves_to_selected_pilot_without_queue_or_character_changes() {
        let mut app = MimirApp::new(true, Arc::new(std::sync::Mutex::new(vec![])), None, None);
        let owner = app.state.active_character_id.unwrap();
        let other = app
            .state
            .characters
            .iter()
            .find(|p| p.character_id != owner)
            .unwrap()
            .character_id;
        let entry = |skill_id| crate::skills::plans::SkillPlanEntry {
            skill_id,
            target_level: 3,
        };
        let mut review = FitTraining::new(
            "Scout",
            crate::skills::prereqs::FitRequirements {
                entries: vec![entry(3300), entry(3301)],
                gaps: vec![],
            },
        );
        review.selected = Some(other);
        app.state.fit_training = Some(review);
        app.drain_fit_training();
        let review = app.state.fit_training.as_mut().unwrap();
        assert!(review.pilots.contains_key(&owner) && review.pilots.contains_key(&other));
        let queue = vec![SkillQueueItem {
            skill_id: 3300,
            finished_level: 3,
            ..Default::default()
        }];
        review.pilots.insert(
            other,
            PilotSnapshot {
                skills: Some(CharacterSkills::default()),
                queue: Some(queue.clone()),
                ..Default::default()
            },
        );
        for _ in 0..2 {
            app.state.fit_training.as_mut().unwrap().save = true;
            app.drain_fit_training();
        }
        let review = app.state.fit_training.as_ref().unwrap();
        let pilot = &review.pilots[&other];
        assert_eq!(
            serde_json::to_string(&pilot.queue).unwrap(),
            serde_json::to_string(&queue).unwrap()
        );
        assert_eq!(app.state.active_character_id, Some(owner));
        let plans = &app.state.demo_skill_plans[&other];
        assert_eq!(plans.len(), 1);
        let entries = &plans[0].entries;
        assert_eq!(entries, &[entry(3301)]);
        let copy = export_training(&app.sde, entries).unwrap();
        let imported = import_training(&app.sde, &copy).unwrap();
        assert_eq!(
            merge_training(entries, &imported, pilot.skills.as_ref().unwrap(), &queue),
            *entries
        );
        app.state.training_import = Some((1, copy));
        app.state.set_active_character(other);
        assert!(app.state.fit_training.is_none() && app.state.training_import.is_none());
        app.state.clear_for_demo_exit();
        assert!(app.state.demo_skill_plans.is_empty());
    }
}
