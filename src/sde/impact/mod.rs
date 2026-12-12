//! Replay the same saved inputs at two calculator revisions. Only rule data
//! can vary. Neither replay reads live skills, inventory or market prices.
use crate::esi::models::CharacterFitting;
use crate::fitting::dogma_catalogue::DogmaCatalogue;
use crate::names::{industry_ref::IndustryRef, FittingTypes};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Production {
    #[serde(default)]
    pub name: String,
    pub product_type_id: i64,
    pub quantity: i64,
    #[serde(default)]
    pub buy_type_ids: BTreeSet<i64>,
}

struct Rules<'a> {
    dogma: Option<&'a DogmaCatalogue>,
    industry: Option<&'a IndustryRef>,
    fittings: &'a FittingTypes,
    names: &'a HashMap<i64, String>,
}

impl Rules<'_> {
    fn name(&self, id: i64) -> String {
        self.names
            .get(&id)
            .map(String::as_str)
            .or_else(|| self.fittings.lookup_by_id(id).map(|r| r.name.as_str()))
            .map(|s| label(s, "Unknown item"))
            .unwrap_or_else(|| "Unknown item".into())
    }
}

fn label(value: &str, fallback: &str) -> String {
    if value.len() <= 192
        && !value.chars().any(char::is_control)
        && crate::names::resolver::is_displayable_name(value)
    {
        value.trim().to_owned()
    } else {
        fallback.to_owned()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
enum Dependency {
    Type(i64),
    Effect(i64),
    Attribute(i64),
    Blueprint(i64),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Metric {
    label: String,
    value: String,
    unit: String,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Evaluation {
    metrics: BTreeMap<String, Metric>,
    dependencies: BTreeSet<Dependency>,
    broken: Option<String>,
    unverified: Option<String>,
}
impl Evaluation {
    // Hundreds of small inputs can all expand to the same large tree.
    // Account for the retained output as well as the input bytes.
    fn within_budget(mut self, remaining: &mut usize) -> Self {
        let cost = self.dependencies.len() * 64
            + self
                .metrics
                .iter()
                .map(|(key, m)| 128 + key.len() + m.label.len() + m.value.len() + m.unit.len())
                .sum::<usize>();
        if cost > *remaining {
            self = Self::default();
            self.unverified("Batch exceeds the saved plan report limit");
            *remaining = 0;
        } else {
            *remaining -= cost;
        }
        self
    }

    fn metric(&mut self, key: String, label: String, value: impl ToString, unit: &str) {
        if self.metrics.len() >= 4096 {
            self.unverified("Detailed calculation exceeds report limits");
            return;
        }
        self.metrics.insert(
            key,
            Metric {
                label,
                value: value.to_string(),
                unit: unit.into(),
            },
        );
    }
    fn depend(&mut self, dep: Dependency) {
        self.dependencies.insert(dep);
    }
    fn broken(&mut self, reason: &str) {
        self.broken.get_or_insert_with(|| reason.into());
    }
    fn unverified(&mut self, reason: &str) {
        self.unverified.get_or_insert_with(|| reason.into());
    }
}

#[cfg(test)]
mod tests;

mod fit;
mod industry;
mod saved;
mod snapshot;
pub(crate) use saved::{load_report, publish, refresh};
pub use snapshot::check_plans;

use std::sync::Arc;

/// The release identifier is independent of the build number. Calculator
/// inputs on a mirror can still be the embedded extracts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub source: String,
    pub release: String,
    pub build_number: i64,
    pub fitting: String,
    pub industry: String,
}

impl Revision {
    fn official(release: String, build_number: i64) -> Self {
        Self {
            source: "CCP".into(),
            fitting: release.clone(),
            industry: release.clone(),
            release,
            build_number,
        }
    }

    fn embedded() -> Self {
        static VERSION: std::sync::OnceLock<Revision> = std::sync::OnceLock::new();
        VERSION
            .get_or_init(|| {
                use sha2::{Digest, Sha256};
                let hash = |parts: &[&[u8]]| {
                    let mut hasher = Sha256::new();
                    for part in parts {
                        hasher.update(part);
                    }
                    format!("embedded-{:x}", hasher.finalize())
                };
                Self {
                    source: "Embedded".into(),
                    release: "Embedded".into(),
                    build_number: 0,
                    fitting: hash(&[
                        include_bytes!("../../../assets/sde/dogma.json"),
                        include_bytes!("../../../assets/sde/effect_modifiers.json"),
                        include_bytes!("../../../assets/sde/fitting_types.json"),
                    ]),
                    industry: hash(&[include_bytes!("../../../assets/sde/industry.json")]),
                }
            })
            .clone()
    }

    pub fn link(&self) -> Option<String> {
        (self.source == "CCP" && snapshot::valid_release(&self.release))
            .then(|| format!("https://sde.evetech.net/tranquility/{}/", self.release))
    }
}

struct Catalogue {
    revision: Revision,
    dogma: Option<Arc<DogmaCatalogue>>,
    industry: Option<Arc<IndustryRef>>,
    fittings: Arc<FittingTypes>,
    names: HashMap<i64, String>,
}
impl Catalogue {
    fn rules(&self) -> Rules<'_> {
        Rules {
            dogma: self.dogma.as_deref(),
            industry: self.industry.as_deref(),
            fittings: &self.fittings,
            names: &self.names,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Plan {
    Fit(CharacterFitting),
    Build(Production),
    Invalid(String),
}

impl Plan {
    fn evaluate(&self, data: &Rules<'_>) -> Evaluation {
        match self {
            Self::Fit(f) => fit::evaluate(f, data),
            Self::Build(b) => industry::evaluate(b, data),
            Self::Invalid(_) => {
                let mut result = Evaluation::default();
                result.broken("Invalid plan or unknown item");
                result
            }
        }
    }
    fn name(&self, data: &Rules<'_>) -> String {
        match self {
            Self::Fit(f) => label(&f.name, &data.name(f.ship_type_id)),
            Self::Build(b) => label(&b.name, &data.name(b.product_type_id)),
            Self::Invalid(s) => s.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Valid,
    Changed,
    Unchanged,
    Broken,
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueChange {
    pub label: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub unit: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanResult {
    pub name: String,
    pub status: Status,
    pub reason: Option<String>,
    pub values: Vec<ValueChange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Replay {
    Baseline,
    Targeted,
    Full,
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub assumptions: String,
    pub previous: Option<Revision>,
    pub revision: Revision,
    pub replay: Replay,
    pub rerun: usize,
    pub plans: Vec<PlanResult>,
}

impl Report {
    pub fn verified(&self) -> bool {
        !self.plans.is_empty()
            && self
                .plans
                .iter()
                .all(|p| !matches!(p.status, Status::Broken | Status::Unverified))
    }

    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("report contains only strings, integers and statuses")
    }

    pub fn text(&self) -> String {
        use std::fmt::Write;
        let mut out = format!(
            "{} → {} · {:?} · {} rerun",
            self.previous
                .as_ref()
                .map_or("Baseline", |r| r.release.as_str()),
            self.revision.release,
            self.replay,
            self.rerun
        );
        let _ = write!(out, "\n{}", self.assumptions);
        for plan in &self.plans {
            let _ = write!(out, "\n{} · {:?}", plan.name, plan.status);
            if let Some(reason) = &plan.reason {
                let _ = write!(out, " · {reason}");
            }
            for v in &plan.values {
                if v.before != v.after {
                    let _ = write!(
                        out,
                        "\n  {} · {} → {} {}",
                        v.label,
                        v.before.as_deref().unwrap_or("—"),
                        v.after.as_deref().unwrap_or("—"),
                        v.unit
                    );
                }
            }
        }
        out
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    plan: Plan,
    evaluation: Evaluation,
    // Keep a lost recipe required on subsequent releases. A new material
    // that was never made by the plan is still a legitimate purchase.
    made: BTreeSet<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct History {
    entries: Vec<Entry>,
    report: Report,
}

fn outcome(name: String, before: Option<&Evaluation>, after: &Evaluation) -> PlanResult {
    let empty = Evaluation::default();
    let old = before.unwrap_or(&empty);
    let keys: BTreeSet<_> = old.metrics.keys().chain(after.metrics.keys()).collect();
    let values: Vec<_> = keys
        .into_iter()
        .map(|key| {
            let a = old.metrics.get(key);
            let b = after.metrics.get(key);
            let m = b.or(a).expect("key from union");
            ValueChange {
                label: m.label.clone(),
                before: a.map(|v| v.value.clone()),
                after: b.map(|v| v.value.clone()),
                unit: m.unit.clone(),
            }
        })
        .collect();
    let (status, reason) = if let Some(reason) = &after.broken {
        // A removed type has no name in the candidate catalogue. Resolve
        // it against the last result without disclosing the internal key.
        let missing = old
            .metrics
            .iter()
            .find(|(key, _)| key.starts_with("owner:") && !after.metrics.contains_key(*key));
        let reason = match missing {
            Some((_, m)) if reason.contains("unavailable") => {
                format!("{} unavailable · {}", m.label, m.value)
            }
            _ => reason.clone(),
        };
        (Status::Broken, Some(reason))
    } else if let Some(reason) = &after.unverified {
        (Status::Unverified, Some(reason.clone()))
    } else if before.is_none() {
        (Status::Valid, None)
    } else if old.unverified.is_some() {
        (
            Status::Unverified,
            Some("Earlier rules unavailable for comparison".into()),
        )
    } else if old.broken.is_some() || old.metrics != after.metrics {
        (
            Status::Changed,
            old.broken.as_ref().map(|_| "Eligibility restored".into()),
        )
    } else {
        (Status::Unchanged, None)
    };
    PlanResult {
        name,
        status,
        reason,
        values,
    }
}

impl History {
    const REPORT_BUDGET: usize = 16 * 1024 * 1024;

    fn baseline(plans: Vec<Plan>, data: &Catalogue) -> Self {
        let rules = data.rules();
        let mut remaining = Self::REPORT_BUDGET;
        let mut report = Report {
            assumptions: "Base skills · Stock, market prices and facility bonuses excluded".into(),
            previous: None,
            revision: data.revision.clone(),
            replay: Replay::Baseline,
            rerun: plans.len(),
            plans: vec![],
        };
        let entries = plans
            .into_iter()
            .map(|plan| {
                let evaluation = plan.evaluate(&rules).within_budget(&mut remaining);
                report
                    .plans
                    .push(outcome(plan.name(&rules), None, &evaluation));
                let made = jobs(&evaluation).collect();
                Entry {
                    plan,
                    evaluation,
                    made,
                }
            })
            .collect();
        Self { entries, report }
    }

    fn compare(&self, data: &Catalogue, changed: Option<&BTreeSet<Dependency>>) -> Self {
        if self.report.revision == data.revision {
            return self.clone();
        }
        let rules = data.rules();
        let mut entries = Vec::with_capacity(self.entries.len());
        let mut plans = Vec::with_capacity(self.entries.len());
        let mut rerun = 0;
        let mut remaining = Self::REPORT_BUDGET;
        for (e, prior) in self.entries.iter().zip(&self.report.plans) {
            let old = &e.evaluation;
            let run = old.dependencies.is_empty()
                || old.unverified.is_some()
                || old.broken.is_some()
                || changed.is_none_or(|set| !set.is_disjoint(&old.dependencies));
            let next = if run {
                rerun += 1;
                e.plan.evaluate(&rules)
            } else {
                old.clone()
            };
            let mut next = next.within_budget(&mut remaining);
            let mut made = e.made.clone();
            made.extend(jobs(&next));
            for id in &made {
                if let Some(purchase) = next.metrics.get(&format!("purchase:{id}")) {
                    next.broken(&format!("Intermediate recipe lost · {}", purchase.label));
                    break;
                }
            }
            let result = outcome(prior.name.clone(), Some(old), &next);
            entries.push(Entry {
                plan: e.plan.clone(),
                evaluation: next,
                made,
            });
            plans.push(result);
        }
        let replay = if changed.is_some() {
            Replay::Targeted
        } else {
            Replay::Full
        };
        tracing::debug!("[SDE] saved plan comparison replay={replay:?} rerun={rerun}");
        Self {
            entries,
            report: Report {
                assumptions: self.report.assumptions.clone(),
                previous: Some(self.report.revision.clone()),
                revision: data.revision.clone(),
                rerun,
                replay,
                plans,
            },
        }
    }
}

fn jobs(evaluation: &Evaluation) -> impl Iterator<Item = String> + '_ {
    evaluation
        .metrics
        .keys()
        .filter_map(|k| k.strip_prefix("job:").map(str::to_owned))
}
