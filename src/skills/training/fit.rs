//! Read-only fit estimates. Queued levels use the game's schedule. Only
//! work appended after the last queue entry uses the chosen attributes.

use chrono::{DateTime, TimeDelta, Utc};

use super::{attribute_value, sp_remaining, training_minutes, TrainedSkill};
use crate::esi::models::{CharacterAttributes, CharacterSkills, SkillQueueItem};
use crate::names::sde::{Sde, SdeSkillType};
use crate::skills::plans::SkillPlanEntry;

#[derive(Clone, Copy, Default)]
pub struct PilotTraining<'a> {
    pub skills: Option<&'a CharacterSkills>,
    pub queue: Option<&'a [SkillQueueItem]>,
    pub attributes: Option<&'a CharacterAttributes>,
    /// Player confirmation that this clone can train and use the required levels.
    pub eligible: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingState {
    Trained,
    Queued,
    Missing,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainingRow {
    pub entry: SkillPlanEntry,
    pub state: TrainingState,
    pub trained: i32,
    pub queued: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FitTimeline {
    pub rows: Vec<TrainingRow>,
    pub remaining: Vec<SkillPlanEntry>,
    /// Start of appended training, or now when no new work is needed.
    pub start: Option<DateTime<Utc>>,
    pub ready: Option<DateTime<Utc>>,
    pub gaps: Vec<String>,
}

impl FitTimeline {
    fn gap(&mut self, reason: &str) {
        if !self.gaps.iter().any(|gap| gap == reason) {
            self.gaps.push(reason.into());
        }
    }
}

/// Estimate a prerequisite-first list with one target per skill. The caller
/// also checks fit catalogue coverage before presenting a ready date.
pub fn fit_timeline(
    sde: &Sde,
    entries: &[SkillPlanEntry],
    pilot: PilotTraining<'_>,
    now: DateTime<Utc>,
) -> FitTimeline {
    let mut result = FitTimeline::default();
    match pilot.eligible {
        Some(true) => {}
        Some(false) => result.gap("This clone cannot train or use the required skills."),
        None => result.gap("Confirm this clone can train and use the required skills."),
    }
    if entries.is_empty() {
        result.gap("No known skill requirements.");
    }
    let mut queue: Vec<_> = pilot.queue.unwrap_or_default().iter().collect();
    queue.sort_by_key(|item| item.queue_position);
    let mut through = 0;
    let mut minutes = 0_i64;
    for entry in entries {
        if result
            .rows
            .iter()
            .any(|r| r.entry.skill_id == entry.skill_id)
        {
            result.gap("Duplicate skill requirement.");
            continue;
        }
        let mut facts = pilot
            .skills
            .into_iter()
            .flat_map(|skills| &skills.skills)
            .filter(|skill| skill.skill_id == entry.skill_id);
        let skill = facts.next();
        let trained = skill.map_or(0, |s| s.trained_skill_level);
        let active = skill.map_or(0, |s| s.active_skill_level);
        let points = skill.map_or(0, |s| s.skillpoints_in_skill);
        let mut queued = 0;
        let mut covered = None;
        let mut invalid_queue = false;
        for (index, item) in queue.iter().enumerate() {
            if item.skill_id != entry.skill_id {
                continue;
            }
            if !(1..=5).contains(&item.finished_level) || item.finished_level <= queued {
                invalid_queue = true;
                continue;
            }
            queued = item.finished_level;
            if queued >= entry.target_level {
                covered.get_or_insert(index + 1);
            }
        }
        let mut row = TrainingRow {
            entry: entry.clone(),
            state: TrainingState::Unknown,
            trained,
            queued,
        };
        let definition = sde.skill(entry.skill_id);
        if definition.is_none() || !(1..=5).contains(&entry.target_level) {
            result.gap("Unknown skill or required level.");
        } else if pilot.skills.is_none() {
            result.gap("Pilot skills are unavailable.");
        } else if facts.next().is_some()
            || !(0..=5).contains(&trained)
            || !(0..=trained).contains(&active)
            || points < 0
        {
            result.gap("Invalid skill progress.");
        } else if active < trained.min(entry.target_level) {
            result.gap("A required trained level is inactive on this clone.");
        } else if trained >= entry.target_level {
            row.state = TrainingState::Trained;
        } else if pilot.queue.is_none() {
            result.gap("Training queue is unavailable.");
        } else if invalid_queue {
            result.gap("Queued skill levels are invalid or out of order.");
        } else if let Some(count) = covered {
            row.state = TrainingState::Queued;
            through = through.max(count);
        } else if let Some(definition) = definition {
            row.state = TrainingState::Missing;
            result.remaining.push(entry.clone());
            through = queue.len();
            match appended_minutes(definition, &row, points, pilot.attributes) {
                Ok(duration) => minutes = minutes.saturating_add(duration),
                Err(reason) => result.gap(reason),
            }
        }
        result.rows.push(row);
    }

    // A fit already covered by the queue is ready at the last required
    // finish, even if unrelated training follows it.
    match queue_end(&queue[..through], now) {
        Err(reason) => result.gap(reason),
        Ok(end) if result.gaps.is_empty() => {
            let ready = TimeDelta::try_minutes(minutes).and_then(|d| end.checked_add_signed(d));
            if let Some(ready) = ready {
                result.start = Some(if result.remaining.is_empty() {
                    now
                } else {
                    end
                });
                result.ready = Some(ready);
            } else {
                result.gap("Training duration is out of range.");
            }
        }
        Ok(_) => {}
    }
    tracing::debug!(
        "[SKILLS] fit timeline requirements={} remaining={} gaps={}",
        result.rows.len(),
        result.remaining.len(),
        result.gaps.len()
    );
    result
}

fn queue_end(queue: &[&SkillQueueItem], now: DateTime<Utc>) -> Result<DateTime<Utc>, &'static str> {
    let mut end = now;
    for (index, item) in queue.iter().enumerate() {
        if item.queue_position != index as i32
            || item.skill_id <= 0
            || !(1..=5).contains(&item.finished_level)
        {
            return Err("Invalid queue position or skill level.");
        }
        let parse = |date: &Option<String>| date.as_deref()?.parse::<DateTime<Utc>>().ok();
        let (Some(start), Some(finish)) = (parse(&item.start_date), parse(&item.finish_date))
        else {
            return Err("Training is paused or queue dates are unavailable.");
        };
        if finish <= start || (index > 0 && start < end) {
            return Err("Queue dates conflict with the training order.");
        }
        if finish <= now {
            return Err("Queue dates are out of date. Refresh pilot skills.");
        }
        end = finish;
    }
    Ok(end)
}

fn appended_minutes(
    definition: &SdeSkillType,
    row: &TrainingRow,
    points: i64,
    attributes: Option<&CharacterAttributes>,
) -> Result<i64, &'static str> {
    let projected = TrainedSkill {
        trained_level: row.trained.max(row.queued),
        skillpoints_in_skill: points,
    };
    let remaining = sp_remaining(definition.rank, Some(projected), row.entry.target_level)
        .ok_or("Skill rank is unavailable.")?;
    if remaining == 0 {
        return Err("Skill points conflict with the trained level.");
    }
    let value = |name: &str| {
        attributes
            .and_then(|attrs| attribute_value(attrs, name))
            .filter(|v| *v > 0)
            .ok_or("Training attributes are unavailable.")
    };
    let primary = value(&definition.primary_attribute)?;
    let secondary = value(&definition.secondary_attribute)?;
    training_minutes(remaining, primary, secondary).ok_or("Training rate is unavailable.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::Skill;

    fn now() -> DateTime<Utc> {
        "2026-11-15T12:00:00Z".parse().unwrap()
    }

    fn entry(skill_id: i64, target_level: i32) -> SkillPlanEntry {
        SkillPlanEntry {
            skill_id,
            target_level,
        }
    }

    fn skill(skill_id: i64, level: i32, points: i64) -> Skill {
        Skill {
            skill_id,
            trained_skill_level: level,
            active_skill_level: level,
            skillpoints_in_skill: points,
        }
    }

    fn queued(skill_id: i64, level: i32, position: i32) -> SkillQueueItem {
        let start = now() + TimeDelta::hours(2 * i64::from(position));
        SkillQueueItem {
            skill_id,
            finished_level: level,
            queue_position: position,
            start_date: Some(start.to_rfc3339()),
            finish_date: Some((start + TimeDelta::hours(2)).to_rfc3339()),
            ..Default::default()
        }
    }

    fn attributes(perception: i32) -> CharacterAttributes {
        CharacterAttributes {
            perception,
            willpower: 20,
            intelligence: 20,
            memory: 20,
            charisma: 19,
            ..Default::default()
        }
    }

    fn pilot<'a>(
        skills: &'a CharacterSkills,
        queue: &'a [SkillQueueItem],
        attributes: &'a CharacterAttributes,
    ) -> PilotTraining<'a> {
        PilotTraining {
            skills: Some(skills),
            queue: Some(queue),
            attributes: Some(attributes),
            eligible: Some(true),
        }
    }

    #[test]
    fn fit_training_gap_two_pilots_partial_points_and_post_queue_remap() {
        let sde = Sde::load_bundled().unwrap();
        let requirements = [entry(3300, 3), entry(3301, 3)];
        let mut skills = CharacterSkills {
            skills: vec![skill(3300, 2, 4400), skill(3301, 2, 2600)],
            ..Default::default()
        };
        let queue = [queued(3300, 3, 0)];
        let estimate = |pilot: PilotTraining<'_>| fit_timeline(&sde, &requirements, pilot, now());
        // Gunnery III ends at 14:00. Small Hybrid Turret III then needs
        // 8000 - 2600 = 5400 points. At 20 + 20/2 = 30 per minute, that's 3h.
        let first = estimate(pilot(&skills, &queue, &attributes(20)));
        assert_eq!(first.gaps, Vec::<String>::new());
        assert_eq!(first.start, Some(now() + TimeDelta::hours(2)));
        assert_eq!(first.ready, Some(now() + TimeDelta::hours(5)));
        assert_eq!(first.rows[0].state, TrainingState::Queued);
        assert_eq!(first.rows[1].state, TrainingState::Missing);
        assert_eq!(first.remaining, [entry(3301, 3)]);
        // The remap only changes new training: 5400 / (26 + 20/2) = 150 min.
        let remap = CharacterAttributes {
            intelligence: 17,
            memory: 17,
            ..attributes(26)
        };
        let remapped = estimate(pilot(&skills, &queue, &remap));
        assert_eq!(remapped.start, first.start);
        assert_eq!(remapped.ready, Some(now() + TimeDelta::minutes(270)));
        // Pilot two already has Gunnery III and starts immediately.
        skills.skills[0] = skill(3300, 3, 8000);
        let second = estimate(pilot(&skills, &[], &attributes(20)));
        assert_eq!(second.rows[0].state, TrainingState::Trained);
        assert_eq!(second.start, Some(now()));
        assert_eq!(second.ready, Some(now() + TimeDelta::hours(3)));
    }

    #[test]
    fn fit_training_gap_queue_order_and_partial_target_credit() {
        let sde = Sde::load_bundled().unwrap();
        let skills = CharacterSkills::default();
        // Queue positions, not response order, determine when each level is ready.
        let queue = [
            queued(3300, 2, 2),
            queued(3300, 1, 0),
            queued(3413, 1, 1),
            queued(3327, 1, 3),
        ];
        let attrs = attributes(20);
        let pilot = pilot(&skills, &queue, &attrs);
        for (level, hours) in [(1, 2), (2, 6)] {
            let covered = fit_timeline(&sde, &[entry(3300, level)], pilot, now());
            assert_eq!(covered.rows[0].state, TrainingState::Queued);
            assert_eq!(covered.rows[0].queued, 2);
            assert!(covered.remaining.is_empty());
            assert_eq!(covered.ready, Some(now() + TimeDelta::hours(hours)));
        }
        // New work waits for the entire 8h queue. From II to III, charge only
        // ceil((8000 - 1414) / 30) = 220 minutes, once.
        let partial = fit_timeline(&sde, &[entry(3300, 3)], pilot, now());
        assert_eq!(partial.rows[0].state, TrainingState::Missing);
        assert_eq!(partial.rows[0].queued, 2);
        assert_eq!(partial.remaining, [entry(3300, 3)]);
        assert_eq!(partial.start, Some(now() + TimeDelta::hours(8)));
        assert_eq!(partial.ready, Some(now() + TimeDelta::minutes(700)));
    }

    #[test]
    fn fit_training_gap_each_level_is_counted_once_across_all_queue_boundaries() {
        let sde = Sde::load_bundled().unwrap();
        let attrs = attributes(20);
        let thresholds = [0_i64, 250, 1414, 8000, 45255, 256000];
        for trained in 0..=5 {
            let skills = CharacterSkills {
                skills: vec![skill(3300, trained, thresholds[trained as usize])],
                ..Default::default()
            };
            for last in trained..=5 {
                let queue: Vec<_> = (trained + 1..=last)
                    .map(|level| queued(3300, level, level - trained - 1))
                    .collect();
                for target in 1..=5 {
                    let result = fit_timeline(
                        &sde,
                        &[entry(3300, target)],
                        pilot(&skills, &queue, &attrs),
                        now(),
                    );
                    let scheduled = (target.min(last) - trained).max(0);
                    let points = (thresholds[target as usize] - thresholds[last as usize]).max(0);
                    let minutes = 120 * i64::from(scheduled) + (points + 29) / 30;
                    assert_eq!(result.ready, Some(now() + TimeDelta::minutes(minutes)));
                    assert_eq!(result.remaining.is_empty(), target <= last);
                }
            }
        }
    }

    #[test]
    fn fit_training_gap_paused_queue_keeps_known_targets_and_order() {
        let sde = Sde::load_bundled().unwrap();
        let skills = CharacterSkills::default();
        let mut queue = [queued(3300, 1, 0)];
        queue[0].finish_date = None;
        let entries = [entry(3327, 1), entry(3300, 1), entry(3301, 1)];
        let paused = fit_timeline(
            &sde,
            &entries,
            pilot(&skills, &queue, &attributes(20)),
            now(),
        );
        assert_eq!(paused.rows[1].state, TrainingState::Queued);
        assert_eq!(paused.remaining, [entry(3327, 1), entry(3301, 1)]);
        assert_eq!((paused.start, paused.ready), (None, None));
        assert!(paused.gaps.iter().any(|gap| gap.contains("paused")));
    }

    #[test]
    fn fit_training_gap_unknown_inputs_and_inactive_skills_never_imply_readiness() {
        let sde = Sde::load_bundled().unwrap();
        let skills = CharacterSkills::default();
        let attrs = attributes(20);
        let available = pilot(&skills, &[], &attrs);
        let incomplete = CharacterAttributes {
            willpower: 0,
            ..attrs.clone()
        };
        let entries = [entry(3300, 1)];
        for input in [
            PilotTraining {
                eligible: None,
                ..available
            },
            PilotTraining {
                eligible: Some(false),
                ..available
            },
            PilotTraining {
                attributes: None,
                ..available
            },
            PilotTraining {
                attributes: Some(&incomplete),
                ..available
            },
        ] {
            let result = fit_timeline(&sde, &entries, input, now());
            assert_eq!(result.remaining, entries);
            assert!(result.ready.is_none());
            assert!(!result.gaps.is_empty());
        }
        let mut trained = CharacterSkills {
            skills: vec![skill(3300, 1, 250)],
            ..Default::default()
        };
        let ready = fit_timeline(&sde, &entries, pilot(&trained, &[], &attrs), now());
        assert_eq!(ready.ready, Some(now()));
        trained.skills[0].active_skill_level = 0;
        for input in [
            PilotTraining {
                skills: None,
                ..available
            },
            PilotTraining {
                queue: None,
                ..available
            },
            pilot(&trained, &[], &attrs),
        ] {
            let result = fit_timeline(&sde, &entries, input, now());
            assert_eq!(result.rows[0].state, TrainingState::Unknown);
            assert!(result.remaining.is_empty());
            assert!(result.ready.is_none());
            assert!(!result.gaps.is_empty());
        }
        let unknown = fit_timeline(&sde, &[entry(999999, 1), entry(3300, 1)], available, now());
        assert_eq!(unknown.rows[0].state, TrainingState::Unknown);
        assert_eq!(unknown.remaining, entries);
        assert!(unknown.ready.is_none());
        assert!(!unknown.gaps.join(" ").contains("999999"));
    }

    #[test]
    fn fit_training_gap_malformed_or_stale_queue_has_no_exact_date() {
        let sde = Sde::load_bundled().unwrap();
        let skills = CharacterSkills::default();
        let first = queued(3300, 1, 0);
        let next = queued(3301, 1, 1);
        for invalid in [
            SkillQueueItem {
                queue_position: 0,
                ..next.clone()
            },
            SkillQueueItem {
                finished_level: 6,
                ..next.clone()
            },
            SkillQueueItem {
                start_date: Some(now().to_rfc3339()),
                ..next.clone()
            },
            SkillQueueItem {
                finish_date: Some("invalid".into()),
                ..next.clone()
            },
        ] {
            let queue = [first.clone(), invalid];
            let result = fit_timeline(
                &sde,
                &[entry(3327, 1)],
                pilot(&skills, &queue, &attributes(20)),
                now(),
            );
            assert!(result.ready.is_none());
            assert!(!result.gaps.is_empty());
        }
        let stale = fit_timeline(
            &sde,
            &[entry(3300, 1)],
            pilot(&skills, &[first], &attributes(20)),
            now() + TimeDelta::hours(3),
        );
        assert!(stale.ready.is_none());
    }
}
