//! Existing plan warnings compare direct prerequisites with trained levels
//! alone. Fit planning expands all dependencies before comparing pilots.

use std::collections::{BTreeMap, BTreeSet};

use crate::fitting::dogma_catalogue::{DogmaCatalogue, DogmaType};
use crate::fitting::eft::{
    CATEGORY_CHARGE, CATEGORY_DRONE, CATEGORY_FIGHTER, CATEGORY_MODULE, CATEGORY_SHIP,
    CATEGORY_SUBSYSTEM,
};
use crate::names::sde::Sde;

use super::plans::{SkillPlan, SkillPlanEntry};
use super::training::TrainedSkill;

/// One direct prerequisite the character has not
/// trained to the required level. Carries ids and
/// levels only: the interface resolves `skill_id`
/// to a display name, so a raw id never becomes
/// user-facing text inside this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnmetPrerequisite {
    pub skill_id: i64,
    pub required_level: i32,
    pub trained_level: i32, // clamped 0..=5; 0 = untrained
}

pub fn unmet_prerequisites(
    sde: &Sde,
    skill_id: i64,
    trained: &BTreeMap<i64, TrainedSkill>,
) -> Vec<UnmetPrerequisite> {
    let Some(skill) = sde.skill(skill_id) else {
        return Vec::new();
    };
    let mut out: Vec<UnmetPrerequisite> = Vec::new();
    for edge in &skill.prerequisites {
        let trained_level = trained
            .get(&edge.skill_id)
            .map(|t| t.trained_level.clamp(0, 5))
            .unwrap_or(0);
        if trained_level < edge.level {
            out.push(UnmetPrerequisite {
                skill_id: edge.skill_id,
                required_level: edge.level,
                trained_level,
            });
        }
    }
    out
}

pub fn plan_prerequisite_warnings(
    plan: &SkillPlan,
    sde: &Sde,
    trained: Option<&BTreeMap<i64, TrainedSkill>>,
) -> Vec<Vec<UnmetPrerequisite>> {
    let Some(map) = trained else {
        return vec![Vec::new(); plan.entries.len()];
    };
    plan.entries
        .iter()
        .map(|entry| unmet_prerequisites(sde, entry.skill_id, map))
        .collect()
}

/// The same targets apply to every pilot, including skills already trained.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FitRequirements {
    /// Each known skill once at its highest level, prerequisites first.
    pub entries: Vec<SkillPlanEntry>,
    /// Any gap prevents a readiness claim. Cycles also preclude a valid order.
    pub gaps: Vec<String>,
}

enum Visit {
    Require(i64, i32),
    Finish(i64),
}

const INVALID_REQUIREMENT: &str = "A skill requirement is incomplete or invalid.";

// Synced inventory records supply mass and volume even without a typeDogma
// record. A real rig or charge can have other attributes but no skill slots.
fn has_dogma(row: &DogmaType) -> bool {
    row.attributes
        .keys()
        .any(|&id| id > 0 && id != 4 && id != 38)
}

fn push_requirements(row: &DogmaType, stack: &mut Vec<Visit>, gaps: &mut BTreeSet<&'static str>) {
    // CCP requiredSkillN and requiredSkillNLevel. Slots five and six are
    // nonconsecutive. Push in reverse so traversal follows the slot order.
    const SLOTS: [(i64, i64); 6] = [
        (182, 277),
        (183, 278),
        (184, 279),
        (1285, 1286),
        (1289, 1287),
        (1290, 1288),
    ];
    for (skill, level) in SLOTS.into_iter().rev() {
        match (row.attribute(skill), row.attribute(level)) {
            (None, None) => {}
            (Some(id), Some(level))
                if (1.0..=f64::from(i32::MAX)).contains(&id)
                    && id.fract() == 0.0
                    && (1.0..=5.0).contains(&level)
                    && level.fract() == 0.0 =>
            {
                stack.push(Visit::Require(id as i64, level as i32));
            }
            _ => {
                gaps.insert(INVALID_REQUIREMENT);
            }
        }
    }
}

/// Expand the hull and required item types from one fit. The active Dogma
/// catalogue includes later skill slots omitted by the compact skill extract.
pub fn fit_requirements(sde: &Sde, dogma: &DogmaCatalogue, item_ids: &[i64]) -> FitRequirements {
    let mut gaps = BTreeSet::new();
    let mut stack = Vec::new();
    if item_ids.is_empty() {
        gaps.insert("No fit items to check.");
    }
    let items: BTreeSet<_> = item_ids.iter().copied().collect();
    for &id in items.iter().rev() {
        let Some(row) = dogma.type_by_id(id).filter(|row| {
            id > 0
                && has_dogma(row)
                && matches!(
                    row.category_id,
                    CATEGORY_SHIP
                        | CATEGORY_MODULE
                        | CATEGORY_CHARGE
                        | CATEGORY_DRONE
                        | CATEGORY_SUBSYSTEM
                        | CATEGORY_FIGHTER
                )
        }) else {
            gaps.insert("A fit item has no usable requirements data.");
            continue;
        };
        push_requirements(row, &mut stack, &mut gaps);
    }

    // Finish each skill after its children. A later path can raise its
    // target without revisiting the same level-independent prerequisites.
    let mut levels = BTreeMap::<i64, i32>::new();
    let mut visiting = BTreeSet::new();
    let mut order = Vec::new();
    while let Some(step) = stack.pop() {
        let (id, level) = match step {
            Visit::Require(id, level) => (id, level),
            Visit::Finish(id) => {
                visiting.remove(&id);
                order.push(id);
                continue;
            }
        };
        if !(1..=i64::from(i32::MAX)).contains(&id) || !(1..=5).contains(&level) {
            gaps.insert(INVALID_REQUIREMENT);
            continue;
        }
        if let Some(target) = levels.get_mut(&id) {
            *target = (*target).max(level);
            if visiting.contains(&id) {
                gaps.insert("Skill prerequisites contain a cycle.");
            }
            continue;
        }
        levels.insert(id, level);
        visiting.insert(id);
        stack.push(Visit::Finish(id));
        if let Some(row) = dogma
            .type_by_id(id)
            .filter(|row| row.category_id == 16 && has_dogma(row))
        {
            push_requirements(row, &mut stack, &mut gaps);
        } else if let Some(skill) = sde.skill(id) {
            gaps.insert("Full prerequisite data is unavailable for a skill.");
            for edge in skill.prerequisites.iter().rev() {
                stack.push(Visit::Require(edge.skill_id, edge.level));
            }
        }
    }
    let mut entries = Vec::new();
    for skill_id in order {
        if sde
            .skill(skill_id)
            .is_none_or(|skill| skill.type_name.trim().is_empty())
        {
            gaps.insert("The fit requires an unknown skill.");
            continue;
        }
        entries.push(SkillPlanEntry {
            skill_id,
            target_level: levels[&skill_id],
        });
    }
    tracing::debug!(
        "[SKILLS] fit requirements items={} skills={} gaps={}",
        items.len(),
        entries.len(),
        gaps.len()
    );
    FitRequirements {
        entries,
        gaps: gaps.into_iter().map(str::to_owned).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitting::dogma_catalogue::shared_bundled_dogma;

    fn trained_map(entries: Vec<(i64, i32)>) -> BTreeMap<i64, TrainedSkill> {
        entries
            .into_iter()
            .map(|(skill_id, trained_level)| {
                (
                    skill_id,
                    TrainedSkill {
                        trained_level,
                        skillpoints_in_skill: 0,
                    },
                )
            })
            .collect()
    }

    fn plan_with(entries: Vec<SkillPlanEntry>) -> SkillPlan {
        SkillPlan {
            plan_id: 1,
            character_id: 90000001,
            name: "Test".to_string(),
            description: String::new(),
            created_at: "2026-11-15T00:00:00Z".to_string(),
            updated_at: "2026-11-15T00:00:00Z".to_string(),
            entries,
        }
    }

    fn entry(skill_id: i64, target_level: i32) -> SkillPlanEntry {
        SkillPlanEntry {
            skill_id,
            target_level,
        }
    }

    #[test]
    fn fit_training_gap_shared_targets_are_unique_and_prerequisite_first() {
        let sde = Sde::load_bundled().unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        // Rifter, two guns with overlapping requirements, a drone, a rig
        // and a charge. The rig and charge have no skill slots.
        let fit = [587, 486, 3170, 2183, 4395, 178, 3170];
        let result = fit_requirements(&sde, &dogma, &fit);
        assert!(result.gaps.is_empty(), "{:?}", result.gaps);
        let expected = [
            entry(3300, 2),
            entry(3302, 1),
            entry(3327, 1),
            entry(3329, 1),
            entry(3436, 3),
            entry(33699, 1),
            entry(3301, 5),
            entry(3312, 3),
            entry(12210, 1),
        ];
        assert_eq!(result.entries.len(), expected.len());
        for target in expected {
            assert!(result.entries.contains(&target));
        }
        for (index, target) in result.entries.iter().enumerate() {
            for edge in &sde.skill(target.skill_id).unwrap().prerequisites {
                assert!(result.entries[..index].iter().any(|prior| prior.skill_id
                    == edge.skill_id
                    && prior.target_level >= edge.level));
            }
        }
        let mut reversed = fit;
        reversed.reverse();
        assert_eq!(fit_requirements(&sde, &dogma, &reversed), result);
    }

    #[test]
    fn fit_training_gap_carrier_includes_later_skill_slots() {
        let sde = Sde::load_bundled().unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        let result = fit_requirements(&sde, &dogma, &[23757]); // Archon
        assert!(result.gaps.is_empty(), "{:?}", result.gaps);
        let carrier = result
            .entries
            .iter()
            .position(|e| e.skill_id == 24311)
            .unwrap();
        // Skills four and five are absent from the compact skill extract.
        assert!(result.entries[..carrier].contains(&entry(21610, 4)));
        assert!(result.entries[..carrier].contains(&entry(21611, 3)));
    }

    #[test]
    fn fit_training_gap_unknown_item_preserves_known_requirements() {
        let sde = Sde::load_bundled().unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        let result = fit_requirements(&sde, &dogma, &[587, 999999, 999999]);
        assert_eq!(result.entries, [entry(3327, 1), entry(3329, 1)]);
        assert_eq!(result.gaps.len(), 1);
        assert!(result.gaps[0].contains("item"));
        assert!(!result.gaps[0].contains("999999"));
        assert!(!fit_requirements(&sde, &dogma, &[]).gaps.is_empty());
    }

    #[test]
    fn fit_training_gap_unknown_skill_retains_its_known_dependencies() {
        // A newer release can include a skill missing from the training
        // extract, while still describing that skill's prerequisites.
        let sde = Sde::from_json(r#"{"types":[{"typeId":3327,"typeName":"Spaceship Command"}]}"#)
            .unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        let result = fit_requirements(&sde, &dogma, &[587]);
        assert_eq!(result.entries, [entry(3327, 1)]);
        assert_eq!(result.gaps.len(), 1);
        assert!(result.gaps[0].contains("unknown skill"));
        assert!(!result.gaps[0].contains("3329"));
    }

    #[test]
    fn fit_training_gap_cycle_and_malformed_slots_keep_valid_edges() {
        let sde = Sde::from_json(
            r#"{"types":[
            {"typeId":1,"typeName":"One","prerequisites":[{"skillId":2,"level":1}]},
            {"typeId":2,"typeName":"Two","prerequisites":[{"skillId":1,"level":3}]}
        ]}"#,
        )
        .unwrap();
        let dogma = DogmaCatalogue::from_json(
            r#"{
            "groups":[{"groupId":1,"categoryId":6}],
            "types":[{"typeId":10,"groupId":1,"dogmaAttributes":[
                {"attributeId":182,"value":1},{"attributeId":277,"value":2},
                {"attributeId":183,"value":1.5},{"attributeId":278,"value":5},
                {"attributeId":184,"value":1},{"attributeId":279,"value":6},
                {"attributeId":1285,"value":2},
                {"attributeId":1287,"value":5},
                {"attributeId":1290,"value":999999},{"attributeId":1288,"value":1}
            ]}]
        }"#,
            "{}",
        )
        .unwrap();
        let result = fit_requirements(&sde, &dogma, &[10]);
        assert_eq!(result.entries, [entry(2, 1), entry(1, 3)]);
        let gaps = result.gaps.join(" ").to_lowercase();
        assert!(gaps.contains("cycle"));
        assert!(gaps.contains("invalid"));
        assert!(gaps.contains("unknown skill"));
        assert!(!gaps.contains("999999"));
    }

    #[test]
    fn fit_training_gap_synced_edges_take_precedence_and_expose_missing_rows() {
        let conn = crate::sde::catalogue::test_records(&[
            ("categories", 6, r#"{"categoryID":6}"#),
            ("categories", 16, r#"{"categoryID":16}"#),
            ("groups", 25, r#"{"groupID":25,"categoryID":6}"#),
            ("groups", 255, r#"{"groupID":255,"categoryID":16}"#),
            ("types", 587, r#"{"typeID":587,"groupID":25}"#),
            (
                "types",
                588,
                r#"{"typeID":588,"groupID":25,"mass":3,"volume":5}"#,
            ),
            ("types", 3301, r#"{"typeID":3301,"groupID":255}"#),
            ("types", 3300, r#"{"typeID":3300,"groupID":255}"#),
            (
                "dogmaAttributes",
                1290,
                r#"{"attributeID":1290,"name":"requiredSkill6"}"#,
            ),
            (
                "dogmaAttributes",
                1288,
                r#"{"attributeID":1288,"name":"requiredSkill6Level"}"#,
            ),
            (
                "dogmaAttributes",
                275,
                r#"{"attributeID":275,"name":"skillTimeConstant"}"#,
            ),
            (
                "dogmaEffects",
                4,
                r#"{"effectID":4,"name":"shieldBoosting"}"#,
            ),
            (
                "typeDogma",
                587,
                r#"{"typeID":587,"dogmaEffects":[],"dogmaAttributes":[
                {"attributeID":1290,"value":3301},{"attributeID":1288,"value":2}]}"#,
            ),
            (
                "typeDogma",
                3301,
                r#"{"typeID":3301,"dogmaEffects":[],"dogmaAttributes":[
                {"attributeID":1290,"value":3300},{"attributeID":1288,"value":4}]}"#,
            ),
            (
                "typeDogma",
                3300,
                r#"{"typeID":3300,"dogmaEffects":[],"dogmaAttributes":[
                {"attributeID":275,"value":1}]}"#,
            ),
        ]);
        let dogma = DogmaCatalogue::from_synced(&conn).unwrap();
        let sde = Sde::load_bundled().unwrap();
        let result = fit_requirements(&sde, &dogma, &[587]);
        assert!(result.gaps.is_empty(), "{:?}", result.gaps);
        assert_eq!(result.entries, [entry(3300, 4), entry(3301, 2)]);
        assert!(!fit_requirements(&sde, &dogma, &[588]).gaps.is_empty());
    }

    // E1: unmet_lists_both_edges_in_file_order (design section 12.2).
    #[test]
    fn unmet_lists_both_edges_in_file_order() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![(3300, 1)]);
        assert_eq!(
            unmet_prerequisites(&sde, 3304, &trained),
            vec![
                UnmetPrerequisite {
                    skill_id: 3300,
                    required_level: 3,
                    trained_level: 1
                },
                UnmetPrerequisite {
                    skill_id: 3301,
                    required_level: 3,
                    trained_level: 0
                },
            ]
        );
    }

    // E2: met_at_and_above_required_is_empty (design section 12.2).
    #[test]
    fn met_at_and_above_required_is_empty() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![(3300, 3), (3301, 3)]);
        assert_eq!(unmet_prerequisites(&sde, 3304, &trained), Vec::new());
        let trained = trained_map(vec![(3300, 5), (3301, 4)]);
        assert_eq!(unmet_prerequisites(&sde, 3304, &trained), Vec::new());
    }

    // E3: only_the_short_edge_is_reported (design section 12.2).
    #[test]
    fn only_the_short_edge_is_reported() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![(3300, 3), (3301, 2)]);
        assert_eq!(
            unmet_prerequisites(&sde, 3304, &trained),
            vec![UnmetPrerequisite {
                skill_id: 3301,
                required_level: 3,
                trained_level: 2
            }]
        );
    }

    // E4: direct_only_never_descends (design section 12.2).
    #[test]
    fn direct_only_never_descends() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![]);
        let unmet = unmet_prerequisites(&sde, 3344, &trained);
        assert_eq!(
            unmet,
            vec![
                UnmetPrerequisite {
                    skill_id: 20533,
                    required_level: 5,
                    trained_level: 0
                },
                UnmetPrerequisite {
                    skill_id: 3336,
                    required_level: 3,
                    trained_level: 0
                },
                UnmetPrerequisite {
                    skill_id: 3348,
                    required_level: 5,
                    trained_level: 0
                },
            ]
        );
        assert!(unmet.iter().all(|u| u.skill_id != 20342));
    }

    // E5: unknown_and_root_skills_have_no_warnings (design section 12.2).
    #[test]
    fn unknown_and_root_skills_have_no_warnings() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![]);
        assert_eq!(unmet_prerequisites(&sde, 999999, &trained), Vec::new());
        assert_eq!(unmet_prerequisites(&sde, 3300, &trained), Vec::new());
    }

    // E6: trained_level_clamps_and_sp_is_ignored (design section 12.2).
    #[test]
    fn trained_level_clamps_and_sp_is_ignored() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![(3300, 9)]);
        assert_eq!(unmet_prerequisites(&sde, 3301, &trained), Vec::new());
        let trained = trained_map(vec![(3300, -2)]);
        assert_eq!(
            unmet_prerequisites(&sde, 3301, &trained),
            vec![UnmetPrerequisite {
                skill_id: 3300,
                required_level: 1,
                trained_level: 0
            }]
        );
        let mut trained = BTreeMap::new();
        trained.insert(
            3300,
            TrainedSkill {
                trained_level: 0,
                skillpoints_in_skill: 999999,
            },
        );
        assert_eq!(
            unmet_prerequisites(&sde, 3301, &trained),
            vec![UnmetPrerequisite {
                skill_id: 3300,
                required_level: 1,
                trained_level: 0
            }]
        );
    }

    // E7b: earlier plan entries never count as trained (design
    // section 3 trained-only decision; reviewer Finding 1). The
    // prerequisite skill sits EARLIER in the plan at a target that
    // would satisfy the edge, so any plan-order crediting would
    // silence the warning and fail this test.
    #[test]
    fn earlier_plan_entries_never_count_as_trained() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        // Gunnery 3300 to 5 first, then Medium Hybrid Turret 3304
        // (requires Gunnery 3 and Small Hybrid Turret 3301 level 3).
        let plan = plan_with(vec![entry(3300, 5), entry(3304, 3)]);
        let trained = trained_map(vec![]);
        let warnings = plan_prerequisite_warnings(&plan, &sde, Some(&trained));
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0], Vec::new(), "Gunnery is a root skill");
        assert_eq!(
            warnings[1],
            vec![
                UnmetPrerequisite {
                    skill_id: 3300,
                    required_level: 3,
                    trained_level: 0
                },
                UnmetPrerequisite {
                    skill_id: 3301,
                    required_level: 3,
                    trained_level: 0
                },
            ],
            "the earlier Gunnery entry must not count as trained"
        );
    }

    // E7: plan_warnings_parallel_and_none_is_empty (design section 12.2).
    #[test]
    fn plan_warnings_parallel_and_none_is_empty() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let plan = plan_with(vec![entry(3304, 3), entry(3300, 5), entry(999999, 2)]);
        let trained = trained_map(vec![(3300, 1)]);
        assert_eq!(
            plan_prerequisite_warnings(&plan, &sde, Some(&trained)),
            vec![
                vec![
                    UnmetPrerequisite {
                        skill_id: 3300,
                        required_level: 3,
                        trained_level: 1
                    },
                    UnmetPrerequisite {
                        skill_id: 3301,
                        required_level: 3,
                        trained_level: 0
                    },
                ],
                Vec::new(),
                Vec::new(),
            ]
        );
        assert_eq!(
            plan_prerequisite_warnings(&plan, &sde, None),
            vec![Vec::new(), Vec::new(), Vec::new()]
        );
        let empty = plan_with(Vec::new());
        assert_eq!(
            plan_prerequisite_warnings(&empty, &sde, Some(&trained)),
            Vec::<Vec<UnmetPrerequisite>>::new()
        );
        assert_eq!(
            plan_prerequisite_warnings(&empty, &sde, None),
            Vec::<Vec<UnmetPrerequisite>>::new()
        );
    }

    // E8: target_level_does_not_change_warnings (design section 12.2).
    #[test]
    fn target_level_does_not_change_warnings() {
        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let trained = trained_map(vec![(3300, 1)]);
        let expected = vec![vec![
            UnmetPrerequisite {
                skill_id: 3300,
                required_level: 3,
                trained_level: 1,
            },
            UnmetPrerequisite {
                skill_id: 3301,
                required_level: 3,
                trained_level: 0,
            },
        ]];
        let plan_target_1 = plan_with(vec![entry(3304, 1)]);
        let plan_target_5 = plan_with(vec![entry(3304, 5)]);
        assert_eq!(
            plan_prerequisite_warnings(&plan_target_1, &sde, Some(&trained)),
            expected
        );
        assert_eq!(
            plan_prerequisite_warnings(&plan_target_5, &sde, Some(&trained)),
            expected
        );
    }

    // E9: synthetic_bounds_unknown_and_cycles (design section 12.2).
    #[test]
    fn synthetic_bounds_unknown_and_cycles() {
        let json = r#"{"categories":[],"groups":[],"types":[{"typeId":1,"typeName":"Skill One","prerequisites":[{"skillId":2,"level":0},{"skillId":3,"level":6},{"skillId":999999,"level":2}]},{"typeId":2,"typeName":"Skill Two"},{"typeId":3,"typeName":"Skill Three"}]}"#;
        let sde = Sde::from_json(json).expect("synthetic SDE loads");
        let trained = trained_map(vec![(3, 5)]);
        assert_eq!(
            unmet_prerequisites(&sde, 1, &trained),
            vec![
                UnmetPrerequisite {
                    skill_id: 3,
                    required_level: 6,
                    trained_level: 5
                },
                UnmetPrerequisite {
                    skill_id: 999999,
                    required_level: 2,
                    trained_level: 0
                },
            ]
        );
        let trained = trained_map(vec![(3, 5), (999999, 2)]);
        assert_eq!(
            unmet_prerequisites(&sde, 1, &trained),
            vec![UnmetPrerequisite {
                skill_id: 3,
                required_level: 6,
                trained_level: 5
            }]
        );
        let json = r#"{"categories":[],"groups":[],"types":[{"typeId":1,"typeName":"Skill One","prerequisites":[{"skillId":2,"level":1}]},{"typeId":2,"typeName":"Skill Two","prerequisites":[{"skillId":1,"level":1},{"skillId":2,"level":2}]}]}"#;
        let sde = Sde::from_json(json).expect("cycle SDE loads");
        let trained = trained_map(vec![(2, 1)]);
        assert_eq!(
            unmet_prerequisites(&sde, 2, &trained),
            vec![
                UnmetPrerequisite {
                    skill_id: 1,
                    required_level: 1,
                    trained_level: 0
                },
                UnmetPrerequisite {
                    skill_id: 2,
                    required_level: 2,
                    trained_level: 1
                },
            ]
        );
    }
}
