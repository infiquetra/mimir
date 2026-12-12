use super::{Dependency, Evaluation, Production, Rules};
use crate::names::industry_ref::{IndustryRef, MANUFACTURING_ACTIVITY_ID, REACTION_ACTIVITY_ID};
use crate::production_chain::{
    build_chain_for_plan, build_plan, BuildPlan, ChainNode, ChainNodeKind,
};
use std::collections::{BTreeMap, HashSet};

pub(super) fn evaluate(plan: &Production, data: &Rules<'_>) -> Evaluation {
    tracing::debug!("[SDE] replaying saved production dependencies");
    let mut result = Evaluation::default();
    if plan.product_type_id <= 0
        || plan.quantity <= 0
        || plan.buy_type_ids.iter().any(|&id| id <= 0)
        || plan.buy_type_ids.contains(&plan.product_type_id)
    {
        result.broken("Invalid production target, quantity or purchase selection");
        return result;
    }
    result.depend(Dependency::Type(plan.product_type_id));
    let Some(industry) = data.industry else {
        result.unverified("Production rules unavailable");
        return result;
    };
    let buy_type_ids: HashSet<_> = plan.buy_type_ids.iter().copied().collect();
    let Some(tree) =
        build_chain_for_plan(industry, plan.product_type_id, plan.quantity, &buy_type_ids)
    else {
        result.broken(&format!(
            "Invalid recipe or required quantity exceeds calculator range for {}",
            data.name(plan.product_type_id)
        ));
        return result;
    };
    let mut job_paths = BTreeMap::new();
    inspect_chain(
        &tree,
        industry,
        &buy_type_ids,
        data,
        &mut Vec::new(),
        &mut job_paths,
        &mut result,
    );
    if result.broken.is_some() || result.unverified.is_some() {
        return result;
    }
    let Some(build) = build_plan(industry, &tree, &buy_type_ids) else {
        result.broken("Production totals exceed calculator range");
        return result;
    };
    record_jobs(&build, industry, data, &job_paths, &mut result);
    for (type_id, quantity) in build.purchases {
        result.metric(
            format!("purchase:{type_id}"),
            format!("Purchase {}", data.name(type_id)),
            quantity,
            "units",
        );
    }
    result
}

// A product can appear under more than one parent. Its job totals then
// belong to the product as a whole, so no single path labels the totals.
type JobPaths = BTreeMap<i64, Option<Vec<i64>>>;

fn resolved_path(data: &Rules<'_>, path: &[i64]) -> String {
    path.iter()
        .map(|&type_id| data.name(type_id))
        .collect::<Vec<_>>()
        .join(" / ")
}

fn inspect_chain(
    node: &ChainNode,
    industry: &IndustryRef,
    buy_type_ids: &HashSet<i64>,
    data: &Rules<'_>,
    path: &mut Vec<i64>,
    job_paths: &mut JobPaths,
    result: &mut Evaluation,
) {
    path.push(node.type_id);
    if inspect_node(node, industry, buy_type_ids, data, path, result) {
        job_paths
            .entry(node.type_id)
            .and_modify(|prior| {
                if prior.as_ref() != Some(&*path) {
                    *prior = None;
                }
            })
            .or_insert_with(|| Some(path.clone()));
        for child in &node.dependencies {
            inspect_chain(child, industry, buy_type_ids, data, path, job_paths, result);
        }
    }
    path.pop();
}

// Returns whether this node supplies a verified recipe to walk.
fn inspect_node(
    node: &ChainNode,
    industry: &IndustryRef,
    buy_type_ids: &HashSet<i64>,
    data: &Rules<'_>,
    path: &[i64],
    result: &mut Evaluation,
) -> bool {
    result.depend(Dependency::Type(node.type_id));
    if !data.names.is_empty() && !data.names.contains_key(&node.type_id) {
        result.broken(&format!(
            "Item unavailable for {}",
            resolved_path(data, path)
        ));
        return false;
    }
    if buy_type_ids.contains(&node.type_id) {
        return false;
    }
    let blueprints = industry.blueprints_producing(node.type_id);
    let unusable = industry.unusable_production_blueprints(node.type_id);
    for &blueprint in blueprints.iter().chain(unusable) {
        result.depend(Dependency::Blueprint(blueprint));
        result.depend(Dependency::Type(blueprint));
    }
    if !unusable.is_empty() {
        let reason = format!(
            "Incomplete production recipe for {}",
            resolved_path(data, path)
        );
        if blueprints.is_empty() {
            result.broken(&reason);
        } else {
            result.unverified(&reason);
        }
        return false;
    }
    if industry.has_multiple_production_recipes(node.type_id) {
        result.unverified(&format!(
            "Multiple production recipes for {}",
            resolved_path(data, path)
        ));
        return false;
    }
    match node.kind {
        ChainNodeKind::Produced => return true,
        ChainNodeKind::RawMaterial if path.len() == 1 => result.broken(&format!(
            "No supported production recipe for {}",
            resolved_path(data, path)
        )),
        ChainNodeKind::RawMaterial => {}
        ChainNodeKind::Cycle => result.broken(&format!(
            "Production recipe cycle at {}",
            resolved_path(data, path)
        )),
        ChainNodeKind::MultipleBlueprints => result.unverified(&format!(
            "Multiple production recipes for {}",
            resolved_path(data, path)
        )),
        ChainNodeKind::Truncated => result.unverified(&format!(
            "Production chain exceeds calculator limits at {}",
            resolved_path(data, path)
        )),
    }
    false
}

fn record_jobs(
    build: &BuildPlan,
    industry: &IndustryRef,
    data: &Rules<'_>,
    job_paths: &JobPaths,
    result: &mut Evaluation,
) {
    result.metric(
        "total-runs".into(),
        "Total job runs".into(),
        build.total_runs,
        "runs",
    );
    let mut total_time = Some(0_i64);
    for job in &build.jobs {
        let product = job.product_type_id;
        let blueprint = job.blueprint_type_id;
        let activity = job.production_activity_id;
        let path = job_paths
            .get(&product)
            .and_then(Option::as_ref)
            .map_or_else(|| data.name(product), |path| resolved_path(data, path));
        result.metric(
            format!("job:{product}"),
            format!("Job runs for {path}"),
            job.runs,
            "runs",
        );
        result.metric(
            format!("recipe:{product}:{blueprint}"),
            format!("Blueprint for {path}"),
            data.name(blueprint),
            "",
        );
        let activity_name = match activity {
            MANUFACTURING_ACTIVITY_ID => "Manufacturing",
            REACTION_ACTIVITY_ID => "Reaction",
            _ => {
                result.unverified(&format!("Production activity unavailable for {path}"));
                total_time = None;
                continue;
            }
        };
        result.metric(
            format!("activity:{product}"),
            format!("Activity for {path}"),
            activity_name,
            "",
        );
        if let Some(row) = industry.product_row_for(blueprint, product) {
            result.metric(
                format!("batch:{product}"),
                format!("Batch size for {path}"),
                row.quantity,
                "units per run",
            );
        }
        for &(type_id, quantity) in &job.materials {
            result.metric(
                format!("material:{product}:{type_id}"),
                format!("{} for {path}", data.name(type_id)),
                quantity,
                "units",
            );
        }
        let time = industry
            .activity_time_secs(blueprint, activity)
            .and_then(|seconds| seconds.checked_mul(job.runs));
        if let Some(seconds) = time {
            result.metric(
                format!("time:{product}"),
                format!("Job time for {path}"),
                seconds,
                "seconds",
            );
        } else {
            result.unverified(&format!("Job time unavailable for {path}"));
        }
        total_time = total_time
            .zip(time)
            .and_then(|(total, seconds)| total.checked_add(seconds));
    }
    if let Some(seconds) = total_time {
        result.metric(
            "total-time".into(),
            "Total job time".into(),
            seconds,
            "seconds",
        );
    } else {
        result.unverified("Total job time unavailable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::{industry_ref::IndustryRef, FittingTypes};
    use serde_json::json;

    fn catalogue(batch: i64, input: i64, time: i64) -> IndustryRef {
        IndustryRef::from_json(
            &json!({
                "materials": [
                    {"typeId": 100, "activityId": 1, "materialTypeId": 200, "quantity": 2},
                    {"typeId": 100, "activityId": 1, "materialTypeId": 300, "quantity": 5},
                    {"typeId": 101, "activityId": 11, "materialTypeId": 300, "quantity": input}
                ],
                "products": [
                    {"typeId": 100, "activityId": 1, "productTypeId": 400, "quantity": 1},
                    {"typeId": 101, "activityId": 11, "productTypeId": 200, "quantity": batch}
                ],
                "activities": [
                    {"typeId": 100, "activityId": 1, "time": 20},
                    {"typeId": 101, "activityId": 11, "time": time}
                ]
            })
            .to_string(),
        )
        .expect("production fixture loads")
    }

    fn replay(plan: &Production, industry: Option<&IndustryRef>) -> Evaluation {
        let names = [
            (100, "Widget Blueprint"),
            (101, "Component Formula"),
            (200, "Component"),
            (300, "Alloy"),
            (400, "Widget"),
        ]
        .map(|(id, name)| (id, name.into()))
        .into();
        let data = Rules {
            industry,
            dogma: None,
            fittings: &FittingTypes::default(),
            names: &names,
        };
        evaluate(plan, &data)
    }

    fn production(quantity: i64) -> Production {
        Production {
            name: "Widget plan".into(),
            product_type_id: 400,
            quantity,
            buy_type_ids: Default::default(),
        }
    }

    #[test]
    fn saved_plan_impact_production_replays_intermediate_batches_and_times() {
        let plan = production(6);
        let before = replay(&plan, Some(&catalogue(10, 7, 25)));
        let after = replay(&plan, Some(&catalogue(5, 9, 33)));
        assert!(before.broken.is_none() && before.unverified.is_none());
        assert!(after.broken.is_none() && after.unverified.is_none());
        assert_eq!(before.metrics["job:200"].value, "2");
        assert_eq!(after.metrics["job:200"].value, "3");
        assert_eq!(after.metrics["material:200:300"].value, "27");
        assert_eq!(
            after.metrics["material:200:300"].label,
            "Alloy for Widget / Component"
        );
        assert_eq!(before.metrics["purchase:300"].value, "44");
        assert_eq!(after.metrics["purchase:300"].value, "57");
        assert_eq!(before.metrics["total-time"].value, "170");
        assert_eq!(after.metrics["total-time"].value, "219");
        assert_eq!(after.metrics["total-time"].unit, "seconds");
        assert!(after.dependencies.contains(&Dependency::Blueprint(101)));
        assert!(after.dependencies.contains(&Dependency::Type(300)));
    }

    #[test]
    fn saved_plan_impact_production_keeps_explicit_purchases_fixed() {
        let mut plan = production(1);
        let catalogue = catalogue(1, i64::MAX, 10);
        assert!(replay(&plan, Some(&catalogue)).broken.is_some());

        plan.buy_type_ids.insert(200);
        let bought = replay(&plan, Some(&catalogue));
        assert!(bought.broken.is_none() && bought.unverified.is_none());
        assert_eq!(bought.metrics["purchase:200"].value, "2");
        assert_eq!(bought.metrics["purchase:300"].value, "5");
        assert!(!bought.metrics.contains_key("job:200"));
        assert!(!bought.dependencies.contains(&Dependency::Blueprint(101)));
        assert!(bought.dependencies.contains(&Dependency::Type(200)));
    }

    #[test]
    fn saved_plan_impact_production_separates_missing_recipe_and_timing() {
        let mut plan = production(1);
        assert!(replay(&plan, None).unverified.is_some());
        let no_time = catalogue(10, 7, 0);
        let untimed = replay(&plan, Some(&no_time));
        assert!(untimed.broken.is_none() && untimed.unverified.is_some());
        assert_eq!(untimed.metrics["job:200"].value, "1");
        assert!(!untimed.metrics.contains_key("total-time"));

        plan.product_type_id = 300;
        let missing = replay(&plan, Some(&no_time));
        assert_eq!(
            missing.broken.as_deref(),
            Some("No supported production recipe for Alloy")
        );
    }

    #[test]
    fn saved_plan_impact_production_does_not_assume_an_unusable_recipe_is_a_purchase() {
        let plan = production(1);
        let incomplete = replay(&plan, Some(&catalogue(10, -1, 25)));
        assert_eq!(
            incomplete.broken.as_deref(),
            Some("Incomplete production recipe for Widget / Component")
        );
        assert!(incomplete.metrics.is_empty());
        assert!(incomplete
            .dependencies
            .contains(&Dependency::Blueprint(101)));
    }

    #[test]
    fn saved_plan_impact_production_cannot_assume_one_of_two_activities() {
        let industry = IndustryRef::from_json(
            &json!({
                "materials": [
                    {"typeId": 100, "activityId": 1, "materialTypeId": 300, "quantity": 5},
                    {"typeId": 100, "activityId": 11, "materialTypeId": 300, "quantity": 7}
                ],
                "products": [
                    {"typeId": 100, "activityId": 1, "productTypeId": 400, "quantity": 1},
                    {"typeId": 100, "activityId": 11, "productTypeId": 400, "quantity": 2}
                ],
                "activities": [
                    {"typeId": 100, "activityId": 1, "time": 20},
                    {"typeId": 100, "activityId": 11, "time": 25}
                ]
            })
            .to_string(),
        )
        .expect("production fixture loads");
        let ambiguous = replay(&production(1), Some(&industry));
        assert_eq!(
            ambiguous.unverified.as_deref(),
            Some("Multiple production recipes for Widget")
        );
        assert!(ambiguous.broken.is_none());
        assert!(ambiguous.metrics.is_empty());
    }
}
