use std::collections::{HashMap, HashSet};

use crate::esi::models::{CharacterFitting, FittingItem};
use crate::fitting::eft::{slot_section, CATEGORY_MODULE, CATEGORY_SHIP, CATEGORY_SUBSYSTEM};
use crate::fitting::{
    evaluate_attributes, fitting_ship_modifiers, parse_dna, parse_eft, DogmaCatalogue, DogmaType,
    EftImportOutcome, ImportSection, SkillContext, ATTR_MAX_VELOCITY, MAX_DNA_EXPANDED_ITEMS,
};
use crate::names::FittingTypes;

use super::{Dependency, Evaluation, Rules};

const LOADED_CHARGE: &str = "LoadedCharge";
const REQUIRED_SKILL: [i64; 6] = [182, 183, 184, 1285, 1289, 1290];
const CPU_OUTPUT: i64 = 48;
const POWER_OUTPUT: i64 = 11;
const CPU_NEED: i64 = 50;
const POWER_NEED: i64 = 30;
const CALIBRATION_OUTPUT: i64 = 1132;
const CALIBRATION_NEED: i64 = 1153;
const MAX_GROUP_FITTED: i64 = 1544;
const SUBSYSTEM_SLOTS: i64 = 1367;

struct Slot {
    prefix: &'static str,
    last_index: u8,
    attribute: i64,
    section: ImportSection,
    label: &'static str,
}

const SLOTS: [Slot; 5] = [
    Slot {
        prefix: "LoSlot",
        last_index: b'7',
        attribute: 12,
        section: ImportSection::Low,
        label: "Low slots",
    },
    Slot {
        prefix: "MedSlot",
        last_index: b'7',
        attribute: 13,
        section: ImportSection::Medium,
        label: "Medium slots",
    },
    Slot {
        prefix: "HiSlot",
        last_index: b'7',
        attribute: 14,
        section: ImportSection::High,
        label: "High slots",
    },
    Slot {
        prefix: "RigSlot",
        last_index: b'2',
        attribute: 1137,
        section: ImportSection::Rig,
        label: "Rig slots",
    },
    Slot {
        prefix: "SubSystemSlot",
        last_index: b'3',
        attribute: SUBSYSTEM_SLOTS,
        section: ImportSection::Subsystem,
        label: "Subsystem slots",
    },
];

// These are raw Dogma units so the comparison keeps all precision from the solver.
const SHIP_ATTRIBUTES: [(i64, &str, &str); 16] = [
    (ATTR_MAX_VELOCITY, "Maximum velocity", "m/s"),
    (263, "Shield capacity", "HP"),
    (265, "Armor hit points", "HP"),
    (9, "Hull hit points", "HP"),
    (482, "Capacitor capacity", "GJ"),
    (479, "Shield recharge time", "ms"),
    (55, "Capacitor recharge time", "ms"),
    (4, "Mass", "kg"),
    (76, "Maximum targeting range", "m"),
    (552, "Signature radius", "m"),
    (CPU_OUTPUT, "CPU output", "tf"),
    (POWER_OUTPUT, "Power grid output", "MW"),
    (CALIBRATION_OUTPUT, "Rig calibration capacity", "points"),
    (101, "Launcher hardpoints", "hardpoints"),
    (102, "Turret hardpoints", "hardpoints"),
    (600, "Warp speed multiplier", "×"),
];

pub(super) fn parse(text: &str, dna: bool, types: &FittingTypes) -> Option<CharacterFitting> {
    let parsed = if dna {
        parse_dna(text, types)
    } else {
        parse_eft(text, types)
    };
    let EftImportOutcome::Imported(import) = parsed else {
        return None;
    };
    if !import.report.issues.is_empty() {
        tracing::debug!(
            issues = import.report.issues.len(),
            "[SDE] refused partial fitting import"
        );
        return None;
    }
    let mut fit = import.to_character_fitting();
    // The renderer's conversion discards loaded charges. Retain them as replay
    // inputs so a removed charge cannot disappear from the dependency graph.
    fit.items.extend(import.items.iter().filter_map(|item| {
        let charge = item.charge.as_ref()?;
        Some(FittingItem {
            flag: LOADED_CHARGE.into(),
            quantity: 1,
            type_id: charge.type_id,
        })
    }));
    Some(fit)
}

pub(super) fn evaluate(fit: &CharacterFitting, data: &Rules<'_>) -> Evaluation {
    let mut result = Evaluation::default();
    tracing::debug!(
        items = fit.items.len(),
        dogma = data.dogma.is_some(),
        "[SDE] replaying fitting eligibility and attributes"
    );
    if fit.items.len() > MAX_DNA_EXPANDED_ITEMS {
        result.unverified("Fitting exceeds the supported item count");
        return result;
    }
    let known_type = |id| {
        id > 0
            && if data.names.is_empty() {
                data.fittings.lookup_by_id(id).is_some()
            } else {
                data.names.contains_key(&id)
            }
    };
    let mut owners = vec![fit.ship_type_id];
    if !known_type(fit.ship_type_id) {
        result.broken(&format!(
            "{} is unavailable as a hull in this revision",
            data.name(fit.ship_type_id)
        ));
    }
    for item in &fit.items {
        owners.push(item.type_id);
        if !known_type(item.type_id) {
            result.broken(&format!(
                "{} is unavailable in this revision",
                data.name(item.type_id)
            ));
        }
    }
    for &id in &owners {
        result.depend(Dependency::Type(id));
        if known_type(id) {
            let kind = if id == fit.ship_type_id {
                "Hull"
            } else {
                "Fitted item"
            };
            result.metric(format!("owner:{id}"), kind.into(), data.name(id), "");
        }
    }

    let Some(dogma) = data.dogma else {
        result.unverified("Fitting rules are unavailable for this revision");
        return result;
    };
    if !track_dogma(dogma, &owners, &mut result) {
        result.unverified("Fitting dependencies exceed replay limits");
        return result;
    }
    let Some(hull) = dogma.type_by_id(fit.ship_type_id) else {
        result.unverified("The hull has no Dogma data in this revision");
        return result;
    };
    if hull.category_id != CATEGORY_SHIP {
        result.broken("The hull type is ineligible as a ship");
        return result;
    }

    let ship_attributes = SHIP_ATTRIBUTES.into_iter().chain(
        SLOTS
            .iter()
            .map(|slot| (slot.attribute, slot.label, "slots")),
    );
    let mut uncovered = HashSet::new();
    // Repeating a module can multiply the number of modifiers the ship
    // evaluator allocates. Check the complete expansion before constructing it.
    let mut remaining = 16_384usize;
    let mut sources = std::collections::BTreeMap::<i64, std::collections::BTreeSet<String>>::new();
    for (owner, quantity) in std::iter::once((hull, 1)).chain(fit.items.iter().filter_map(|item| {
        let row = dogma.type_by_id(item.type_id)?;
        (SLOTS.iter().any(|slot| item.flag.starts_with(slot.prefix)) || row.category_id == 20)
            .then_some((row, item.quantity.clamp(1, 100) as usize))
    })) {
        for &effect in &owner.effect_ids {
            let Some((name, modifiers)) = dogma.effect_definition(effect) else {
                uncovered.extend(ship_attributes.clone().map(|(id, _, _)| id));
                uncovered.extend([CPU_NEED, POWER_NEED, CALIBRATION_NEED]);
                continue;
            };
            let cost = quantity.saturating_mul(modifiers.len() + 1);
            if cost > remaining {
                result.unverified("Fitting effects exceed replay limits");
                return result;
            }
            remaining -= cost;
            if name.starts_with("overload") {
                continue;
            }
            for modifier in modifiers {
                if modifier.domain != "shipID" || modifier.func != "ItemModifier" {
                    result.unverified(
                        "Some fitting effects target items outside the supported replay",
                    );
                    uncovered.insert(modifier.modified_attribute_id);
                } else {
                    sources
                        .entry(modifier.modified_attribute_id)
                        .or_default()
                        .insert(format!(
                            "{} · {}",
                            data.name(owner.type_id),
                            super::label(name, "Fitting effect")
                        ));
                }
            }
        }
    }
    if hull
        .attribute(SUBSYSTEM_SLOTS)
        .is_some_and(|count| count > 0.0)
    {
        result
            .unverified("Subsystem-defined slots and hardpoints are outside the supported replay");
        uncovered.extend([12, 13, 14, 101, 102]);
    }

    let modifiers = fitting_ship_modifiers(fit, dogma, &SkillContext::BaseOnly, &[]);
    uncovered.extend(
        modifiers
            .unsupported
            .iter()
            .map(|modifier| modifier.attribute_id),
    );
    if modifiers.excluded_modules > 0 {
        result.unverified("A fitted item has no Dogma data in this revision");
        uncovered.extend(ship_attributes.clone().map(|(id, _, _)| id));
    }
    let bases = ship_attributes
        .clone()
        .filter_map(|(id, _, _)| Some((id, hull.attribute(id)?)))
        .collect::<Vec<_>>();
    let (computed, orphans) =
        evaluate_attributes(&bases, &modifiers.modifiers, &SkillContext::BaseOnly);
    if computed.is_empty() || !modifiers.unsupported.is_empty() || !orphans.is_empty() {
        result.unverified("Some fitting effects or attributes are outside the supported replay");
    }
    let values: HashMap<i64, f64> = computed
        .into_iter()
        .filter_map(|(id, entry)| {
            if uncovered.contains(&id) {
                return None;
            }
            if !entry.unapplied_effects.is_empty() || entry.value.is_none() {
                result.unverified("A fitting effect could not be evaluated from this revision");
                return None;
            }
            Some((id, entry.value?))
        })
        .collect();
    for (id, label, unit) in ship_attributes {
        if let Some(value) = values.get(&id) {
            let mut description = label.to_string();
            if let Some(items) = sources.get(&id) {
                for source in items.iter().take(3) {
                    description.push_str(" · ");
                    description.push_str(source);
                }
            }
            result.metric(format!("ship:{id}"), description, value, unit);
        }
    }
    verify_eligibility(fit, data, dogma, &values, &uncovered, &mut result);
    result
}

fn track_dogma(dogma: &DogmaCatalogue, owners: &[i64], result: &mut Evaluation) -> bool {
    let mut remaining = 16_384usize;
    let mut pending = owners.to_vec();
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        result.depend(Dependency::Type(id));
        let Some(row) = dogma.type_by_id(id) else {
            continue;
        };
        if row.attributes.len() + row.effect_ids.len() > remaining {
            return false;
        }
        remaining -= row.attributes.len() + row.effect_ids.len();
        for &attribute in row.attributes.keys() {
            result.depend(Dependency::Attribute(attribute));
        }
        pending.extend(REQUIRED_SKILL.into_iter().filter_map(|id| {
            row.attribute(id)
                .filter(|v| *v > 0.0 && v.fract() == 0.0)
                .map(|v| v as i64)
        }));
        for &effect in &row.effect_ids {
            result.depend(Dependency::Effect(effect));
            let Some((_, modifiers)) = dogma.effect_definition(effect) else {
                result.unverified("A fitting effect definition is unavailable for this revision");
                continue;
            };
            if modifiers.len() > remaining {
                return false;
            }
            remaining -= modifiers.len();
            for modifier in modifiers {
                result.depend(Dependency::Attribute(modifier.modified_attribute_id));
                result.depend(Dependency::Attribute(modifier.modifying_attribute_id));
                pending.extend(modifier.skill_type_id);
            }
        }
    }
    true
}

fn verify_eligibility(
    fit: &CharacterFitting,
    data: &Rules<'_>,
    dogma: &DogmaCatalogue,
    values: &HashMap<i64, f64>,
    uncovered: &HashSet<i64>,
    result: &mut Evaluation,
) {
    let mut occupied = HashSet::new();
    let mut fitted = Vec::new();
    let mut group_counts = HashMap::<i64, usize>::new();
    let mut hardpoints = [0, 0];
    let mut position = [0; SLOTS.len()];
    for item in &fit.items {
        if item.quantity <= 0 {
            result.broken("A fitting item has an invalid quantity");
            continue;
        }
        let Some((slot_index, suffix)) = SLOTS
            .iter()
            .enumerate()
            .find_map(|(index, slot)| Some((index, item.flag.strip_prefix(slot.prefix)?)))
        else {
            result.unverified(match item.flag.as_str() {
                LOADED_CHARGE => "Loaded charge compatibility is outside the supported replay",
                "Cargo" | "DroneBay" | "FighterBay" => {
                    "Bay and cargo limits are outside the supported replay"
                }
                _ => "A fitting location is outside the supported replay",
            });
            continue;
        };
        let slot = &SLOTS[slot_index];
        let [index @ b'0'..=b'7'] = suffix.as_bytes() else {
            result.broken("A fitted item has an invalid slot position");
            continue;
        };
        if *index > slot.last_index || item.quantity != 1 || !occupied.insert(&item.flag) {
            result.broken("A fitted item exceeds its slot or shares a slot with another item");
            continue;
        }
        position[slot_index] = position[slot_index].max(usize::from(*index - b'0') + 1);
        let Some(row) = dogma.type_by_id(item.type_id) else {
            result.unverified("A fitted item has no Dogma data in this revision");
            continue;
        };
        if !matches!(row.category_id, CATEGORY_MODULE | CATEGORY_SUBSYSTEM)
            || slot_section(&row.effect_ids) != Some(slot.section)
        {
            result.broken(&format!(
                "{} is ineligible for its saved slot",
                data.name(item.type_id)
            ));
            continue;
        }
        if slot.section == ImportSection::High {
            hardpoints[0] += usize::from(row.effect_ids.contains(&40));
            hardpoints[1] += usize::from(row.effect_ids.contains(&42));
        }
        *group_counts.entry(row.group_id).or_default() += 1;
        fitted.push((slot.section, row));
    }

    for (slot, used) in SLOTS.iter().zip(position) {
        verify_budget(
            result,
            values,
            slot.attribute,
            slot.label,
            Some(used as f64),
        );
    }
    for (attribute, name, used) in [
        (101, "Launcher hardpoints", hardpoints[0]),
        (102, "Turret hardpoints", hardpoints[1]),
    ] {
        verify_budget(result, values, attribute, name, Some(used as f64));
    }

    let consuming = |section| {
        matches!(
            section,
            ImportSection::High | ImportSection::Medium | ImportSection::Low
        )
    };
    for (output, input, name, unit, uses_resource) in [
        (
            CPU_OUTPUT,
            CPU_NEED,
            "CPU",
            "tf",
            consuming as fn(ImportSection) -> bool,
        ),
        (POWER_OUTPUT, POWER_NEED, "Power grid", "MW", consuming),
        (
            CALIBRATION_OUTPUT,
            CALIBRATION_NEED,
            "Rig calibration",
            "points",
            |section| section == ImportSection::Rig,
        ),
    ] {
        let used = fitted
            .iter()
            .filter(|(section, _)| uses_resource(*section))
            .map(|(_, row)| {
                (!uncovered.contains(&input))
                    .then(|| usable_attribute(row, input))
                    .flatten()
            })
            .sum::<Option<f64>>();
        if let Some(used) = used {
            result.metric(format!("used:{input}"), format!("{name} used"), used, unit);
        }
        verify_budget(result, values, output, name, used);
    }

    for (_, row) in fitted {
        if let Some(limit) = usable_attribute(row, MAX_GROUP_FITTED).filter(|limit| *limit > 0.0) {
            let name = data.name(row.type_id);
            result.metric(
                format!("limit:{}", row.type_id),
                format!("{name} group limit"),
                limit,
                "modules",
            );
            if (group_counts[&row.group_id] as f64) > limit {
                result.broken(&format!("{name} exceeds its fitted group limit"));
            }
        }
    }
}

fn usable_attribute(row: &DogmaType, id: i64) -> Option<f64> {
    row.attribute(id).filter(|v| v.is_finite() && *v >= 0.0)
}

fn verify_budget(
    result: &mut Evaluation,
    values: &HashMap<i64, f64>,
    attribute: i64,
    label: &str,
    used: Option<f64>,
) {
    if used == Some(0.0) {
        return;
    }
    match (used, values.get(&attribute)) {
        (Some(used), Some(&capacity)) if capacity >= 0.0 && used > capacity => {
            result.broken(&format!(
                "{label} capacity exceeded ({used} used, {capacity} available)"
            ));
        }
        (Some(_), Some(&capacity)) if capacity >= 0.0 => {}
        _ => result.unverified(&format!("{label} budget is incomplete in this revision")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitting::dogma_catalogue::DogmaCatalogue;
    use crate::sde::impact::Dependency;
    use std::collections::HashMap;

    fn fitting_types() -> FittingTypes {
        FittingTypes::from_json(
            r#"{"types":[
            {"typeId":1,"typeName":"Test Frigate","categoryId":6},
            {"typeId":2,"typeName":"Speed Control","categoryId":7,"slotEffects":[11]},
            {"typeId":3,"typeName":"Practice Charge","categoryId":8}
        ]}"#,
        )
        .expect("fixture fitting types")
    }

    fn dogma(operator: i32) -> DogmaCatalogue {
        DogmaCatalogue::from_json(
            r#"{
            "groups":[{"groupId":1,"categoryId":6},{"groupId":2,"categoryId":7}],
            "types":[
                {"typeId":1,"groupId":1,"dogmaAttributes":[
                    {"attributeId":37,"value":200},{"attributeId":12,"value":1},
                    {"attributeId":48,"value":100},{"attributeId":11,"value":100}]},
                {"typeId":2,"groupId":2,"dogmaAttributes":[
                    {"attributeId":20,"value":25},{"attributeId":50,"value":1},
                    {"attributeId":30,"value":1}],
                    "dogmaEffects":[{"effectId":11},{"effectId":1000}]}
            ]
        }"#,
            &serde_json::json!({
                "11": {"name": "loPower"},
                "1000": {"name":"moduleVelocity", "modifiers":[{
                    "func":"ItemModifier", "domain":"shipID", "operator":operator,
                    "modifiedAttributeId":37, "modifyingAttributeId":20
                }]}
            })
            .to_string(),
        )
        .expect("fixture Dogma")
    }

    #[test]
    fn saved_plan_impact_fit_import_rejects_partials_and_retains_loaded_charges() {
        let types = fitting_types();
        assert!(parse(
            "[Test Frigate, fixture]\nSpeed Control\nUnknown",
            false,
            &types
        )
        .is_none());
        assert!(parse("1:2:999::", true, &types).is_none());
        assert!(parse(&"x".repeat(65_537), true, &types).is_none());
        assert!(parse("1:2;4097::", true, &types).is_none());
        assert!(parse("1:2::", true, &types).is_some());
        let fit = parse(
            "[Test Frigate, fixture]\nSpeed Control, Practice Charge",
            false,
            &types,
        )
        .expect("complete fitting");
        assert_eq!(fit.items.len(), 2);
        assert_eq!(fit.items[1].type_id, 3);
    }

    #[test]
    fn saved_plan_impact_fit_replays_shared_effect_and_detects_removed_type() {
        let types = fitting_types();
        let before = dogma(2);
        let after = dogma(6);
        let names = HashMap::from([(1, "Test Frigate".into()), (2, "Speed Control".into())]);
        for heading in ["first fixture", "second fixture"] {
            let fit = parse(
                &format!("[Test Frigate, {heading}]\nSpeed Control"),
                false,
                &types,
            )
            .expect("complete fitting");
            let rules = |dogma| Rules {
                dogma: Some(dogma),
                fittings: &types,
                names: &names,
                industry: None,
            };
            let old = evaluate(&fit, &rules(&before));
            let new = evaluate(&fit, &rules(&after));
            assert!(old.dependencies.contains(&Dependency::Effect(1000)));
            assert!(old.broken.is_none() && old.unverified.is_none());
            assert!(new.broken.is_none() && new.unverified.is_none());
            assert_eq!(old.metrics["ship:37"].value, "225");
            assert_eq!(new.metrics["ship:37"].value, "250");
            let removed = HashMap::from([(1, "Test Frigate".into())]);
            let removed = evaluate(
                &fit,
                &Rules {
                    names: &removed,
                    ..rules(&after)
                },
            );
            assert!(removed.broken.is_some());
        }
    }

    #[test]
    fn saved_plan_impact_fit_uses_release_slots_and_discloses_unsupported_effects() {
        let dogma = dogma(3);
        let names = HashMap::from([(1, "Renamed Frigate".into()), (2, "Renamed Module".into())]);
        let types = FittingTypes::for_impact(&dogma, &names);
        let mut fit = parse("[Renamed Frigate, fixture]\nRenamed Module", false, &types)
            .expect("complete fitting with release names");
        let rules = Rules {
            dogma: Some(&dogma),
            fittings: &types,
            names: &names,
            industry: None,
        };
        let unsupported = evaluate(&fit, &rules);
        assert!(unsupported.broken.is_none());
        assert!(unsupported.unverified.is_some());
        assert!(!unsupported.metrics.contains_key("ship:37"));

        fit.items[0].flag = "HiSlot0".into();
        let misplaced = evaluate(&fit, &rules);
        assert!(misplaced
            .broken
            .as_deref()
            .is_some_and(|reason| reason.contains("ineligible for its saved slot")));
    }
}
