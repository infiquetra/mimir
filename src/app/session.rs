//! Personal preparation is evaluated only from explicit assumptions and dated
//! observations. Saved checkpoints are for comparison, never for authorization.
mod example;
pub use example::example;
pub mod pricing;
#[cfg(test)]
mod tests;

use super::{
    basket::{Hub, HUBS},
    deadlines::{Cause, Kind, Phase},
    fit_training::PilotSnapshot,
    state::AppState,
    station::StationEditor,
};
use crate::{
    fitting::{eft::EftImportOutcome, parse_import, DogmaCatalogue},
    industry_dag::make_vs_buy::basket::Snapshot,
    names::{sde::Sde, FittingTypes, NameResolver},
    pantry::readiness::{StationDraft, StationReport},
    skills::{
        prereqs::{fit_requirements, FitRequirements},
        training::{fit_timeline, PilotTraining},
    },
    storage::coverage::Source,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
use example::{SOL, VALE};

pub use crate::storage::coverage::QUEUE_SCOPE;

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Choice {
    /// Explicit departure hub. Matching the destination means already docked.
    pub origin: Option<i64>,
    pub deferred: bool,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Goal {
    pub hull: i64,
    pub parts: BTreeMap<i64, i64>,
    pub pilots: BTreeMap<i64, Choice>,
    pub station: i64,
    pub budget: u16,
    pub preparation: u16,
    pub per_gate: u16,
    pub ceiling: Option<u64>,
    /// Zero leaves colony reminders outside this objective.
    pub extractor: u16,
    pub fit_first: bool,
}

pub fn hub(station: i64) -> Option<Hub> {
    HUBS.into_iter().find(|h| h.destination.station == station)
}

impl Goal {
    pub fn valid(&self) -> bool {
        self.hull > 0
            && self.parts.get(&self.hull) == Some(&1)
            && self.parts.len() <= 1001
            && self
                .parts
                .iter()
                .all(|(&kind, &n)| kind > 0 && n > 0 && n <= i64::from(i32::MAX))
            && hub(self.station).is_some()
            && (1..=1440).contains(&self.budget)
            && (1..=1440).contains(&self.preparation)
            && self.extractor <= 1440
            && self.per_gate <= 1440
            && self.ceiling.is_none_or(|v| v <= 1_000_000_000_000_000)
            && !self.pilots.is_empty()
            && self.pilots.len() <= 32
            && self
                .pilots
                .iter()
                .all(|(&id, p)| id > 0 && p.origin.is_none_or(|o| hub(o).is_some()))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Basis {
    pub training: Option<i64>,
    pub training_at: Option<i64>,
    pub stock_at: Option<i64>,
    pub missing: Option<BTreeMap<i64, i64>>,
    pub cost: Option<f64>,
    pub price_at: Option<i64>,
    pub gates: Option<u32>,
}

impl Basis {
    pub fn changes(
        &self,
        now: &Self,
        same_station: bool,
        name: impl Fn(i64) -> String,
    ) -> Vec<String> {
        let mut notes = Vec::new();
        if let (Some(old), Some(new)) = (self.training, now.training) {
            if old > 0 && new == 0 {
                notes.push("Training finished since save".into());
            } else if (old / 60) != (new / 60) {
                notes.push(format!("Training · {} → {} min", old / 60, new / 60));
            }
        }
        if !same_station {
            notes.push("Destination changed · stock and costs are not comparable".into());
            return notes;
        }
        if let (Some(before), Some(after)) = (&self.missing, &now.missing) {
            for id in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
                let old = before.get(id).copied().unwrap_or_default();
                let new = after.get(id).copied().unwrap_or_default();
                if old != new {
                    notes.push(format!(
                        "{} shortage · {} → {}",
                        name(*id),
                        crate::ui::widgets::format_count(old),
                        crate::ui::widgets::format_count(new)
                    ));
                }
            }
        }
        if let Some(old) = self.cost.filter(|&old| Some(old) != now.cost) {
            let cost = now
                .cost
                .map(crate::ui::widgets::format_isk)
                .unwrap_or_else(|| "unverified".into());
            notes.push(format!(
                "Purchase cost · {} → {cost}",
                crate::ui::widgets::format_isk(old)
            ));
        }
        notes
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub goal: Goal,
    pub at: i64,
    pub basis: BTreeMap<i64, Basis>,
}

#[derive(Debug, Clone)]
pub struct SavedGoal {
    pub id: i64,
    pub claim: Option<(i64, i64)>,
    pub prior: Checkpoint,
}

#[derive(Debug)]
pub struct Training {
    pub at: i64,
    pub data: PilotSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    List,
    Check,
    Prices,
    Save { reserve: bool },
    Delete(i64),
    SignIn,
}

#[derive(Default)]
pub struct Planner {
    pub open: bool,
    pub paste: String,
    pub goal: Goal,
    pub saved: Vec<SavedGoal>,
    pub current: Option<i64>,
    pub action: Option<Action>,
    pub notice: Option<&'static str>,
    pub confirmed: BTreeSet<i64>,
    pub queues: BTreeMap<i64, Training>,
    pub queue_denied: BTreeSet<i64>,
    pub quotes: Option<Snapshot>,
    pub(crate) pending: Option<super::basket::Pending>,
    pub detail: Option<Step>,
    // A separate, offline state. Neither drafts nor fixture ids enter live data.
    pub example: Option<Box<AppState>>,
    pub hide_quotes: bool,
}

impl std::fmt::Debug for Planner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Planner")
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

impl Planner {
    pub(crate) fn revoke_queue(&mut self, id: i64, owner: Option<i64>) {
        self.revoke(id);
        if Some(id) == owner {
            self.saved.clear();
            if self.current.take().is_some() {
                self.goal = Goal::default();
                self.reset_inputs();
            }
        }
    }

    pub(crate) fn revoke(&mut self, id: i64) {
        let was_saved = self
            .previous()
            .is_some_and(|saved| saved.prior.goal.pilots.contains_key(&id));
        self.saved
            .retain(|s| !s.prior.goal.pilots.contains_key(&id));
        if was_saved || self.goal.pilots.contains_key(&id) {
            if was_saved {
                self.goal = Goal::default();
                self.paste.clear();
            }
            self.current = None;
            self.reset_inputs();
            self.notice = Some("Access changed · recheck pilots before planning");
        }
    }

    pub fn open(&mut self) {
        self.open = true;
        self.action = Some(Action::List);
        tracing::debug!("[UI] opened session planner");
    }

    pub fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn previous(&self) -> Option<&SavedGoal> {
        self.saved.iter().find(|s| Some(s.id) == self.current)
    }

    pub fn reset_inputs(&mut self) {
        self.pending = None;
        self.queues.clear();
        self.quotes = None;
        self.confirmed.clear();
        self.detail = None;
        self.notice = None;
        self.action = None;
    }

    pub fn reopen(&mut self, id: i64) {
        let Some(saved) = self.saved.iter().find(|s| s.id == id) else {
            return;
        };
        self.goal = saved.prior.goal.clone();
        self.current = Some(id);
        self.paste.clear();
        self.reset_inputs();
        tracing::debug!("[UI] reopened a session goal for review");
    }

    pub fn import(&mut self, types: &FittingTypes) -> Result<(), &'static str> {
        self.reset_inputs();
        self.current = None;
        self.goal.hull = 0;
        self.goal.parts.clear();
        if self.paste.len() > 65536 {
            return Err("Paste a fit of at most 64 KiB.");
        }
        let fit = match parse_import(&self.paste, types) {
            EftImportOutcome::Imported(f) => f,
            EftImportOutcome::Failed(e) => return Err(e.message()),
        };
        let mut editor = StationEditor::default();
        editor.choose_fit(&fit.to_character_fitting(), Some(&fit));
        if editor.draft.incomplete {
            return Err("Check unresolved lines and list loaded charges as separate stacks.");
        }
        self.goal.hull = editor.draft.plan.hull;
        self.goal.parts = editor.draft.plan.per_copy;
        self.paste.clear();
        tracing::debug!("[UI] inspected session fit locally");
        Ok(())
    }

    pub fn draft(&self, app: &AppState, pilot: i64) -> StationDraft {
        let mut editor = StationEditor::default();
        let ledger = app.station_ledger.as_deref().unwrap_or_default();
        editor.new_plan(pilot, ledger);
        let plan = &mut editor.draft.plan;
        plan.hull = self.goal.hull;
        plan.per_copy.clone_from(&self.goal.parts);
        plan.destination = self.goal.station;
        if let Some((id, n)) = self.previous().and_then(|s| s.claim) {
            if id == pilot
                && ledger.iter().any(|r| {
                    r.plan.key() == (id, n)
                        && r.plan.destination == plan.destination
                        && r.plan.per_copy == plan.per_copy
                })
            {
                plan.number = n;
            }
        }
        editor.draft
    }
}

#[derive(Debug, Default)]
pub struct Candidate {
    pub basis: Basis,
    pub minutes: Option<u32>,
    pub reasons: Vec<String>,
    pub quote: Option<pricing::Quote>,
    pub station: Option<StationReport>,
    pub extractor: Option<i64>,
    /// What the colony review at `extractor` is for: an extractor
    /// expiry, or the first cause of a forecast colony visit (#694).
    pub cause: Option<Cause>,
    pub route_source: Option<String>,
    pub appended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Prepare(i64),
    ReviewExtractor(i64, i64),
}
impl Step {
    pub fn pilot(self) -> i64 {
        match self {
            Self::Prepare(i) | Self::ReviewExtractor(i, _) => i,
        }
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub at: i64,
    pub pilots: BTreeMap<i64, Candidate>,
    pub skills: FitRequirements,
    pub next: Option<Step>,
}

impl Report {
    pub fn checkpoint(&self, goal: &Goal) -> Checkpoint {
        Checkpoint {
            goal: goal.clone(),
            at: self.at,
            basis: self
                .pilots
                .iter()
                .map(|(&id, c)| (id, c.basis.clone()))
                .collect(),
        }
    }
    pub fn shortages(&self) -> BTreeSet<i64> {
        self.pilots
            .values()
            .filter(|c| c.basis.training.is_some())
            .filter_map(|c| c.basis.missing.as_ref())
            .flat_map(|m| m.keys().copied())
            .collect()
    }
}

/// The station solver verifies names even for the remote stock it excludes.
/// Use only the known hub catalogue and resolved inventory types.
pub fn station_names(
    app: &AppState,
    types: &FittingTypes,
    goal: &Goal,
    resolver: &NameResolver,
) -> NameResolver {
    let mut names = NameResolver::default();
    for h in HUBS {
        names.insert_with_category(h.destination.station, h.name.into(), "station".into());
    }
    for &id in goal.parts.keys() {
        if let Some(row) = types.lookup_by_id(id) {
            names.insert_with_category(id, row.name.clone(), "inventory_type".into());
        }
    }
    if let Some(stock) = app.pantry.as_ready() {
        for &station in &stock.station_stock.stations {
            if crate::pantry::readiness::verified_station(resolver, station)
                && hub(station).is_none()
            {
                names.insert_with_category(
                    station,
                    resolver.location_name(station),
                    "station".into(),
                );
            }
        }
    }
    names
}

fn training(
    app: &AppState,
    p: &Planner,
    id: i64,
    skills: &FitRequirements,
    sde: &Sde,
    row: &mut Candidate,
) {
    let now = app.now_utc();
    if !skills.gaps.is_empty() {
        row.reasons
            .push("Incomplete skill catalogue · check fit requirements".into());
        return;
    }
    if !p.confirmed.contains(&id) {
        row.reasons
            .push("Confirm clone eligibility and departure".into());
        return;
    }
    if !app.demo && !app.source_current(id, Source::Skills) {
        row.reasons
            .push("Skills unverified · check pilot access and refresh".into());
        return;
    }
    let Some(queue) = p
        .queues
        .get(&id)
        .filter(|q| (0..300).contains(&now.timestamp().saturating_sub(q.at)))
    else {
        row.reasons
            .push("Queue unknown or stale · check pilots".into());
        return;
    };
    let skill_at = if app.demo {
        Some(queue.at)
    } else {
        app.coverage
            .records
            .get(&(id, Source::Skills))
            .and_then(|r| r.observed_at)
    };
    let Some(at) = skill_at.filter(|&at| at <= now.timestamp() && at > 0) else {
        row.reasons.push("Skills undated · check pilots".into());
        return;
    };
    let data = &queue.data;
    let pilot = PilotTraining {
        skills: if app.demo {
            data.skills.as_ref()
        } else {
            app.coverage.skills.get(&id)
        },
        queue: data.queue.as_deref(),
        attributes: data.attributes.as_ref(),
        eligible: Some(true),
    };
    let timeline = fit_timeline(sde, &skills.entries, pilot, now);
    row.basis.training_at = Some(at.min(queue.at));
    row.appended = !timeline.remaining.is_empty();
    if let Some(ready) = timeline.ready {
        // Ceil, including fractional seconds, before comparing with a hard window.
        let elapsed = ready - now;
        row.basis.training = Some(elapsed.num_seconds() + i64::from(elapsed.subsec_nanos() > 0));
    } else {
        row.reasons.extend(timeline.gaps);
    }
}

fn stock(
    app: &AppState,
    p: &Planner,
    id: i64,
    names: &NameResolver,
    now: i64,
    row: &mut Candidate,
) -> Result<(), &'static str> {
    if !app.demo && !app.source_current(id, Source::Assets) {
        return Err("Stock unverified · check asset access and refresh");
    }
    let pantry = app
        .pantry
        .as_ready()
        .ok_or("Stock unavailable · check pilots")?;
    let ledger = app
        .station_ledger
        .as_deref()
        .ok_or("Reservations unavailable · reload goals")?;
    let report = p
        .draft(app, id)
        .evaluate(pantry, ledger, names, now)
        .ok_or("Station unknown · choose a destination")?;
    if report.conflict {
        return Err("Reservation conflict · reconcile in Pantry");
    }
    if !report.reservable(false) || report.unresolved != 0 {
        return Err("Incomplete or stale inventory · refresh assets and check station names");
    }
    let at = pantry
        .observed
        .get(&id)
        .copied()
        .ok_or("Stock undated · check pilots")?;
    if !app.demo
        && app
            .coverage
            .records
            .get(&(id, Source::Assets))
            .and_then(|r| r.observed_at)
            != Some(at)
    {
        return Err("Stock changed · check pilots");
    }
    let missing: BTreeMap<_, _> = report
        .lines
        .iter()
        .filter(|(_, l)| l.missing > 0)
        .map(|(&k, l)| (k, l.missing))
        .collect();
    row.station = Some(report);
    row.basis.stock_at = Some(at);
    row.basis.missing = Some(missing.clone());
    row.basis.cost = Some(if missing.is_empty() {
        0.0
    } else {
        let h = hub(p.goal.station).ok_or("Choose a destination")?;
        let snapshot = p.quotes.as_ref().filter(|_| !p.hide_quotes);
        let quote = pricing::quote(snapshot, h, &missing, now)?;
        row.quote = Some(quote);
        row.basis.price_at = Some(quote.observed_at);
        quote.total
    });
    if p.goal
        .ceiling
        .is_some_and(|limit| row.basis.cost.is_some_and(|v| v > limit as f64))
    {
        return Err("Over the spending limit · check the shortage");
    }
    Ok(())
}

// Distances over the same public, versioned gate graph as Exploration. No
// private shortcuts and no inferred departure from the selected character.
fn distances(app: &AppState, goal: &Goal) -> Option<(String, BTreeMap<i64, u32>)> {
    if goal
        .pilots
        .values()
        .all(|c| c.origin.is_none_or(|o| o == goal.station))
    {
        return None;
    }
    let graph = app.gate_graph()?;
    let start = graph.index_of(graph.resolve_system(hub(goal.station)?.system)?)?;
    let mut hops = vec![u32::MAX; graph.nodes().len()];
    let mut frontier = std::collections::VecDeque::from([start]);
    hops[start as usize] = 0;
    while let Some(i) = frontier.pop_front() {
        for &j in graph.gate_neighbors(i) {
            if hops[j as usize] == u32::MAX {
                hops[j as usize] = hops[i as usize] + 1;
                frontier.push_back(j);
            }
        }
    }
    Some((
        graph.source_label(),
        HUBS.iter()
            .filter_map(|h| {
                let d = hops[graph.index_of(graph.resolve_system(h.system)?)? as usize];
                (d != u32::MAX).then_some((h.destination.station, d))
            })
            .collect(),
    ))
}

#[cfg(test)]
pub fn assess(
    app: &AppState,
    p: &Planner,
    types: &FittingTypes,
    sde: &Sde,
    dogma: &DogmaCatalogue,
) -> Report {
    let names = station_names(app, types, &p.goal, &NameResolver::default());
    evaluate(app, p, sde, dogma, &names)
}

pub fn evaluate(
    app: &AppState,
    p: &Planner,
    sde: &Sde,
    dogma: &DogmaCatalogue,
    names: &NameResolver,
) -> Report {
    let goal = &p.goal;
    let now = app.now_utc().timestamp();
    let mut r = Report {
        at: now,
        skills: fit_requirements(sde, dogma, &goal.parts.keys().copied().collect::<Vec<_>>()),
        ..Default::default()
    };
    if !goal.valid() {
        return r;
    }
    let routes = distances(app, goal);
    let mut fits = Vec::new();
    let mut urgent = Vec::new();
    for (&id, choice) in &goal.pilots {
        let c = r.pilots.entry(id).or_default();
        if !app.characters.iter().any(|a| a.character_id == id) {
            c.reasons
                .push("Pilot unavailable · choose a linked pilot".into());
            continue;
        }
        if choice.deferred {
            c.reasons.push("Deferred for this session".into());
            continue;
        }
        training(app, p, id, &r.skills, sde, c);
        if let Err(why) = stock(app, p, id, names, now, c) {
            c.reasons.push(why.into())
        }
        match choice.origin {
            Some(o) if o == goal.station => c.basis.gates = Some(0),
            Some(o) => {
                if let Some((src, hops)) = &routes {
                    c.route_source = Some(src.clone());
                    c.basis.gates = hops.get(&o).copied();
                }
                if c.basis.gates.is_none() {
                    c.reasons
                        .push("No verified gate route · check Exploration".into())
                }
                if goal.per_gate == 0 {
                    c.reasons.push("Enter minutes per gate".into())
                }
            }
            None => c.reasons.push("Choose a departure station".into()),
        }
        if let (Some(t), Some(n)) = (c.basis.training, c.basis.gates) {
            if n == 0 || goal.per_gate > 0 {
                let minutes = u32::try_from((t + 59) / 60)
                    .unwrap_or(u32::MAX)
                    .saturating_add(u32::from(goal.preparation))
                    .saturating_add(n.saturating_mul(u32::from(goal.per_gate)));
                c.minutes = Some(minutes);
                if minutes > u32::from(goal.budget) {
                    c.reasons.push(format!(
                        "{minutes} min exceeds the {} min window",
                        goal.budget
                    ));
                }
                if let Some(price) = c.basis.cost.filter(|_| c.reasons.is_empty()) {
                    fits.push((minutes, price, id));
                }
            }
        }
        if goal.extractor > 0 && !app.offline {
            let earliest = now + i64::from(goal.extractor) * 60;
            let review = app
                .deadlines
                .pilots
                .get(&id)
                .filter(|d| {
                    d.enabled.contains(&Kind::Colony) && !d.problems.contains_key(&Kind::Colony)
                })
                .into_iter()
                .flat_map(|d| d.entries.values())
                .filter(|e| {
                    // The colony subscription carries extractor expiries and
                    // forecast colony visits (#694); either can be urgent.
                    e.kind.subscription() == Kind::Colony
                        && !e.cancelled
                        && !matches!(e.phase, Phase::Acknowledged | Phase::Snoozed(_))
                        && e.at > now
                        && e.at <= now + i64::from(goal.budget) * 60
                })
                .min_by_key(|e| (e.at < earliest, e.at));
            c.extractor = review.map(|e| e.at);
            c.cause = review.and_then(|e| e.colony_cause());
            if let Some(cause) = c.cause {
                tracing::debug!("[PI] session colony review found cause={cause:?}");
            }
            if let Some(at) = c.extractor.filter(|&at| earliest <= at) {
                urgent.push((at, id));
            }
        }
    }
    fits.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.total_cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    let fit = fits.first().map(|f| Step::Prepare(f.2));
    let reminder = urgent
        .into_iter()
        .min()
        .map(|(at, id)| Step::ReviewExtractor(id, at));
    r.next = if goal.fit_first {
        fit.or(reminder)
    } else {
        reminder.or(fit)
    };
    r
}
