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
    evaluate_within(app, p, sde, dogma, names, None)
}

/// Why a step that takes `minutes` is not the answer for `budget`.
fn over_window(minutes: u32, budget: u16) -> String {
    format!("{minutes} min exceeds the {budget} min window")
}

/// [`evaluate`] against `window` minutes in place of the goal's own
/// budget. The session briefing (#712) asks the same planner what
/// fits in 20, 60 or 120 minutes without editing the pilot's goal.
pub fn evaluate_within(
    app: &AppState,
    p: &Planner,
    sde: &Sde,
    dogma: &DogmaCatalogue,
    names: &NameResolver,
    window: Option<u16>,
) -> Report {
    let goal = &p.goal;
    let budget = window.unwrap_or(goal.budget);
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
                if minutes > u32::from(budget) {
                    c.reasons.push(over_window(minutes, budget));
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
                        && e.at <= now + i64::from(budget) * 60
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

// ---- Session briefing digest (#712) ----------------------------------

use crate::ai::session_briefing as brief;

/// Longest name or note a digest field keeps, in characters.
const BRIEF_TEXT: usize = 96;
/// Most blockers one action lists.
const BRIEF_NOTES: usize = 4;
/// Most saved fits the Pantry readiness summary lists.
const BRIEF_FITS: usize = 4;

/// Text that may enter the digest: markup and control characters
/// dropped, clipped, and emptied outright if it could show a raw
/// numeric identifier.
fn brief_text(text: &str) -> String {
    use crate::ui::corporation::{line_exposes_raw_id, sanitize_eve_text};
    let clean = sanitize_eve_text(text);
    if line_exposes_raw_id(&clean) {
        return String::new();
    }
    clean.chars().take(BRIEF_TEXT).collect()
}

fn roman(level: i64) -> &'static str {
    match level {
        1 => "I",
        2 => "II",
        3 => "III",
        4 => "IV",
        5 => "V",
        _ => "",
    }
}

fn evidence_label(app: &AppState, owner: i64, source: Source) -> (&'static str, bool) {
    use crate::storage::coverage::Status;
    if app.demo {
        return ("Demo data", true);
    }
    match app.coverage_status(owner, source) {
        Status::Complete => ("Complete", true),
        Status::GenuineEmpty => ("Confirmed empty", true),
        Status::MissingScope => ("Access not granted", false),
        Status::Revoked => ("Access revoked", false),
        Status::Stale => ("Stale", false),
        Status::Partial => ("Partial", false),
        Status::Offline => ("Offline", false),
        Status::WaitingToRetry => ("Waiting to retry", false),
        Status::Failed => ("Not checked", false),
    }
}

/// The pilots a briefing covers: the ones the pilot chose that
/// are still linked, or the active pilot when none is chosen.
/// Nothing about any other pilot is read.
pub fn briefing_pilots(app: &AppState) -> Vec<i64> {
    let linked = |id: &i64| app.characters.iter().any(|c| c.character_id == *id);
    let chosen: Vec<i64> = app
        .session_briefing
        .pilots
        .iter()
        .copied()
        .filter(linked)
        .collect();
    if chosen.is_empty() {
        app.active_character_id.into_iter().filter(linked).collect()
    } else {
        chosen
    }
}

/// One pilot and the stretch of time a digest covers for them.
#[derive(Clone, Copy)]
struct Span<'a> {
    owner: i64,
    pilot: &'a str,
    now: i64,
    horizon: i64,
}

/// Reminder clocks (#687) for one pilot that fall due inside the
/// window or are already due and not yet acknowledged. Returns the
/// structures whose reported fuel clock a reminder already covers.
fn clock_actions(
    app: &AppState,
    sde: &Sde,
    span: &Span<'_>,
    actions: &mut Vec<brief::Action>,
) -> BTreeSet<i64> {
    let Span {
        owner,
        pilot,
        now,
        horizon,
    } = *span;
    let mut fuelled = BTreeSet::new();
    let Some(ledger) = app.deadlines.pilots.get(&owner) else {
        return fuelled;
    };
    for (key, d) in &ledger.entries {
        if d.cancelled || d.phase == Phase::Acknowledged || d.at > horizon {
            continue;
        }
        let (kind, provenance, subject) = match d.kind {
            Kind::Skill => {
                // The reminder key is `skill:<type>:<level>`. Only the
                // resolved name and the level leave this function.
                let mut parts = key.split(':').skip(1).map(str::parse::<i64>);
                let subject = match (parts.next(), parts.next()) {
                    (Some(Ok(skill)), Some(Ok(level))) if sde.skill(skill).is_some() => {
                        format!("{} {}", sde.skill_name_quiet(skill), roman(level))
                    }
                    _ => String::new(),
                };
                (
                    brief::ActionKind::SkillFinish,
                    brief::Provenance::Confirmed,
                    subject,
                )
            }
            Kind::Queue => (
                brief::ActionKind::QueueEnd,
                brief::Provenance::Confirmed,
                String::new(),
            ),
            Kind::Job => (
                brief::ActionKind::IndustryJob,
                brief::Provenance::Confirmed,
                String::new(),
            ),
            Kind::Colony => (
                brief::ActionKind::ExtractorExpiry,
                brief::Provenance::Confirmed,
                String::new(),
            ),
            Kind::Visit => (
                brief::ActionKind::ColonyVisit,
                brief::Provenance::Probable,
                d.colony_cause()
                    .map(|cause| cause.label().to_string())
                    .unwrap_or_default(),
            ),
            Kind::Reported => {
                if let Some(Ok(structure)) = key.strip_prefix("reported:").map(str::parse::<i64>) {
                    fuelled.insert(structure);
                }
                (
                    brief::ActionKind::FuelReported,
                    brief::Provenance::Confirmed,
                    String::new(),
                )
            }
            Kind::Modeled => (
                brief::ActionKind::FuelModeled,
                brief::Provenance::Probable,
                String::new(),
            ),
        };
        let mut action = brief::Action::new(kind, pilot, brief_text(subject.trim()));
        action.due_at = Some(d.at);
        action.provenance = provenance;
        if d.at <= now {
            action.notes.push("Due now".into());
        }
        actions.push(action);
    }
    for (kind, why) in &ledger.problems {
        let mut action = brief::Action::new(
            brief::ActionKind::EvidenceGap,
            pilot,
            format!("{} reminders", kind.label()),
        );
        action.provenance = brief::Provenance::Unavailable;
        action.notes.push(brief_text(why));
        actions.push(action);
    }
    fuelled
}

/// Reported structure fuel clocks from the corporation panel the
/// active pilot already loaded, under the same offline lease the
/// reminders use. The structure is named by its type only: its
/// private name never enters the digest.
fn fuel_actions(
    app: &AppState,
    resolver: &NameResolver,
    span: &Span<'_>,
    covered: &BTreeSet<i64>,
    actions: &mut Vec<brief::Action>,
) {
    let Span {
        owner,
        pilot,
        now,
        horizon,
    } = *span;
    use crate::corporation::{
        authority, fuel_clocks::structure_fuel_view, CorpCapability, PanelPayload,
    };
    let Some(panel) = app
        .corporation
        .as_ready()
        .filter(|corp| corp.character_id == owner)
        .and_then(|corp| corp.panel(CorpCapability::CorpStructures))
        .filter(|panel| {
            panel.fetched_at > 0
                && panel.fetched_at <= now
                && authority::lease_valid(panel.fetched_at, now)
        })
    else {
        return;
    };
    let Some(PanelPayload::CorpStructures(rows)) = &panel.payload else {
        return;
    };
    for structure in rows {
        if covered.contains(&structure.structure_id) {
            continue;
        }
        let view = structure_fuel_view(structure, Default::default(), None, now);
        let Some(at) = view.reported_fuel_expires_at.filter(|&at| at <= horizon) else {
            continue;
        };
        let kind = resolver.name(structure.type_id);
        let subject = if kind == "Unknown Item" {
            "Structure".to_string()
        } else {
            brief_text(&kind)
        };
        let mut action = brief::Action::new(brief::ActionKind::FuelReported, pilot, subject);
        action.due_at = Some(at);
        action.notes.push(view.severity.label().to_string());
        actions.push(action);
    }
}

/// The session planner's step (#688) for each covered pilot of
/// the current goal, judged against the briefing window, and the
/// saved goals those pilots take part in.
fn goal_actions(
    app: &AppState,
    sde: &Sde,
    catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
    resolver: &NameResolver,
    covered: &[i64],
    actions: &mut Vec<brief::Action>,
) {
    let Some((types, dogma)) = catalogues else {
        return;
    };
    let p = &app.session;
    let subject = |goal: &Goal| {
        let hull = types
            .lookup_by_id(goal.hull)
            .map(|row| row.name.clone())
            .unwrap_or_default();
        match hub(goal.station) {
            Some(h) if !hull.is_empty() => brief_text(&format!("{hull} at {}", h.name)),
            _ => brief_text(&hull),
        }
    };
    if p.goal.valid() {
        let names = station_names(app, types, &p.goal, resolver);
        let window = Some(app.session_briefing.window_minutes);
        let report = evaluate_within(app, p, sde, dogma, &names, window);
        for (&id, c) in &report.pilots {
            if !covered.contains(&id) {
                continue;
            }
            let mut action = brief::Action::new(
                brief::ActionKind::PrepareFit,
                super::deadlines::name(app, id),
                subject(&p.goal),
            );
            action.minutes = c.minutes;
            // A step that waits on training counts down every minute.
            // Stated as the instant the training ends plus the
            // hands-on minutes after it, it stays put while the
            // clock runs, so a narrative checked against it is not
            // thrown away a minute later.
            let training = c.basis.training.filter(|seconds| *seconds > 0);
            if let (Some(seconds), Some(total)) = (training, c.minutes) {
                let waiting = u32::try_from((seconds + 59) / 60).unwrap_or(u32::MAX);
                action.due_at = Some(report.at.saturating_add(seconds));
                action.minutes = Some(total.saturating_sub(waiting));
            }
            let late = c
                .minutes
                .map(|total| over_window(total, app.session_briefing.window_minutes));
            action.isk = c
                .basis
                .cost
                .filter(|cost| cost.is_finite() && *cost >= 0.0)
                .map(|cost| cost.round() as i64);
            action.shortage_units = c.basis.missing.as_ref().map(|missing| {
                missing
                    .values()
                    .fold(0_i64, |sum, n| sum.saturating_add(*n))
            });
            if c.minutes.is_none() || !c.reasons.is_empty() {
                action.provenance = brief::Provenance::Unavailable;
            }
            action.notes = c
                .reasons
                .iter()
                .map(|reason| {
                    if Some(reason) == late.as_ref() {
                        "Does not fit this window".to_string()
                    } else {
                        brief_text(reason)
                    }
                })
                .filter(|reason| !reason.is_empty())
                .take(BRIEF_NOTES)
                .collect();
            if training.is_some() {
                action.notes.insert(0, "Training ends first".into());
            }
            if report.next == Some(Step::Prepare(id)) {
                action.notes.insert(0, "Planner's next step".into());
            }
            actions.push(action);
        }
    }
    for saved in &p.saved {
        if Some(saved.id) == p.current {
            continue;
        }
        let Some(&id) = saved
            .prior
            .goal
            .pilots
            .keys()
            .find(|id| covered.contains(id))
        else {
            continue;
        };
        let mut action = brief::Action::new(
            brief::ActionKind::SavedGoal,
            super::deadlines::name(app, id),
            subject(&saved.prior.goal),
        );
        action.provenance = brief::Provenance::Unavailable;
        action
            .notes
            .push("Saved checkpoint \u{00b7} reopen to recheck".into());
        actions.push(action);
    }
}

/// Pantry readiness for the active pilot's saved fits: whether the
/// pilot's available stock builds one copy, and how many units one
/// copy is short. It uses the Pantry solver's own definition of
/// available stock and of a shortfall.
fn readiness_actions(
    app: &AppState,
    types: Option<&FittingTypes>,
    owner: i64,
    pilot: &str,
    actions: &mut Vec<brief::Action>,
) {
    use crate::pantry::{
        indexer::is_available_stock,
        readiness::{compute_readiness, FitRequirement},
    };
    let (Some(fits), Some(pantry)) = (
        app.fittings
            .as_ready()
            .and_then(|data| data.fittings.as_ref().ok()),
        app.pantry.as_ready(),
    ) else {
        return;
    };
    if fits.is_empty() || pantry.step_up_character_ids.contains(&owner) {
        return;
    }
    // One pass over the stock, keeping only the types a fit names.
    let needed: BTreeSet<i64> = fits
        .iter()
        .flat_map(|fit| {
            std::iter::once(fit.ship_type_id).chain(fit.items.iter().map(|i| i.type_id))
        })
        .collect();
    let mut stock = std::collections::HashMap::new();
    for item in &pantry.items {
        if item.character_id == owner && needed.contains(&item.type_id) && is_available_stock(item)
        {
            let have: &mut i64 = stock.entry(item.type_id).or_insert(0);
            *have = have.saturating_add(item.quantity);
        }
    }
    let confirmed = app.demo || pantry.observed.contains_key(&owner);
    let mut rows = Vec::new();
    for fit in fits {
        let requirement = |type_id: i64, quantity: i64| FitRequirement {
            type_id,
            type_name: String::new(),
            quantity_per_copy: quantity,
        };
        let mut requirements = vec![requirement(fit.ship_type_id, 1)];
        requirements.extend(fit.items.iter().map(|i| requirement(i.type_id, i.quantity)));
        requirements.retain(|r| r.type_id > 0 && r.quantity_per_copy > 0);
        if requirements.is_empty() {
            continue;
        }
        let readiness = compute_readiness(&requirements, &stock);
        let short = if readiness.buildable_copies > 0 {
            0
        } else {
            readiness
                .missing_for_next_copy
                .iter()
                .fold(0_i64, |sum, m| sum.saturating_add(m.quantity))
        };
        let mut subject = brief_text(&fit.name);
        if subject.is_empty() {
            subject = types
                .and_then(|types| types.lookup_by_id(fit.ship_type_id))
                .map(|row| brief_text(&row.name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Saved fit".to_string());
        }
        rows.push((short, subject));
    }
    rows.sort();
    rows.dedup();
    for (short, subject) in rows.into_iter().take(BRIEF_FITS) {
        let mut action = brief::Action::new(brief::ActionKind::FitReadiness, pilot, subject);
        action.shortage_units = Some(short);
        action.notes.push(
            if short == 0 {
                "One copy in stock"
            } else {
                "Stock short for one copy"
            }
            .to_string(),
        );
        if !confirmed {
            action.provenance = brief::Provenance::Probable;
            action
                .notes
                .push("Stock not confirmed complete".to_string());
        }
        actions.push(action);
    }
}

/// Compile the deterministic session digest for the chosen window
/// and pilots. Reads state already in memory: evidence coverage
/// (#681), reminder clocks (#687), the session planner and its
/// station stock check (#688, #682), Pantry readiness for saved
/// fits and reported structure fuel.
/// It starts no request and reads no storage.
pub fn briefing_digest(
    app: &AppState,
    sde: &Sde,
    catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
    resolver: &NameResolver,
) -> brief::SessionDigest {
    let now = app.now_utc().timestamp();
    let window = app.session_briefing.window_minutes;
    let horizon = now + i64::from(window) * 60;
    let covered = briefing_pilots(app);
    let mut pilots = Vec::new();
    let mut actions = Vec::new();
    for &id in &covered {
        let pilot = super::deadlines::name(app, id);
        let mut labels = [""; 3];
        for (slot, (source, what)) in [
            (Source::Skills, "Skills"),
            (Source::Assets, "Assets"),
            (Source::Jobs, "Industry jobs"),
        ]
        .into_iter()
        .enumerate()
        {
            let (label, current) = evidence_label(app, id, source);
            labels[slot] = label;
            if !current {
                let mut action = brief::Action::new(
                    brief::ActionKind::EvidenceGap,
                    pilot.clone(),
                    format!("{what} evidence"),
                );
                action.provenance = brief::Provenance::Unavailable;
                action.notes.push(label.to_string());
                actions.push(action);
            }
        }
        pilots.push(brief::PilotEvidence {
            pilot: pilot.clone(),
            skills: labels[0].to_string(),
            assets: labels[1].to_string(),
            jobs: labels[2].to_string(),
        });
        let span = Span {
            owner: id,
            pilot: &pilot,
            now,
            horizon,
        };
        let fuelled = clock_actions(app, sde, &span, &mut actions);
        if app.active_character_id == Some(id) {
            fuel_actions(app, resolver, &span, &fuelled, &mut actions);
            readiness_actions(
                app,
                catalogues.map(|(types, _)| types),
                id,
                &pilot,
                &mut actions,
            );
        }
    }
    goal_actions(app, sde, catalogues, resolver, &covered, &mut actions);
    brief::SessionDigest::compile(window, now, pilots, actions)
}

/// Recompile the digest and keep the stored copy in step. When
/// its hash moves, the narrative and any in-flight answer belonged
/// to other facts, so both are dropped. Returns whether it moved.
pub fn refresh_briefing(
    app: &mut AppState,
    sde: &Sde,
    catalogues: Option<(&FittingTypes, &DogmaCatalogue)>,
    resolver: &NameResolver,
) -> bool {
    let digest = briefing_digest(app, sde, catalogues, resolver);
    let hash = digest.sha256_hex();
    let b = &mut app.session_briefing;
    if b.digest_sha256.as_deref() == Some(hash.as_str()) {
        return false;
    }
    if b.digest_sha256.is_some() {
        let waiting = b.in_flight;
        b.invalidate();
        if waiting {
            b.error = Some(
                "The facts changed while the briefing was generating. Generate again for the \
                 current digest."
                    .into(),
            );
        }
    }
    tracing::debug!(
        "[AI] session digest changed actions={}",
        digest.actions.len()
    );
    b.digest = Some(digest);
    b.digest_sha256 = Some(hash);
    true
}

#[cfg(test)]
mod session_briefing_tests {
    use super::*;
    use crate::ai::session_briefing::{ActionKind, Briefing, Provenance, SessionDigest};
    use crate::ai::{AiConfig, AiMode};
    use crate::app::deadlines::Action as Reminder;
    use crate::app::state::{LoadState, SkillsData};
    use crate::esi::models::SkillQueueItem;
    use crate::fitting::dogma_catalogue::shared_bundled_dogma;
    use crate::storage::repositories::CharacterRow;
    use std::sync::Arc;

    /// A third linked pilot the briefing never covers.
    const HIDDEN: i64 = 2_112_345_678;
    const SKILL: i64 = 3300;

    struct Fixture {
        app: AppState,
        sde: Sde,
        dogma: Arc<DogmaCatalogue>,
        types: FittingTypes,
        names: NameResolver,
    }

    impl Fixture {
        fn digest(&self) -> SessionDigest {
            briefing_digest(
                &self.app,
                &self.sde,
                Some((&self.types, &self.dogma)),
                &self.names,
            )
        }

        fn refresh(&mut self) -> bool {
            refresh_briefing(
                &mut self.app,
                &self.sde,
                Some((&self.types, &self.dogma)),
                &self.names,
            )
        }

        fn windowed(&mut self, minutes: u16) -> SessionDigest {
            self.app.session_briefing.choose_window(minutes);
            self.digest()
        }
    }

    fn at(app: &AppState, minutes: i64) -> String {
        (app.now_utc() + chrono::Duration::minutes(minutes)).to_rfc3339()
    }

    /// The planner's fictional session (Sol can prepare a Rifter at
    /// Jita in 12 minutes for 65 ISK with one unit short; Vale is
    /// two hours of training away), with Sol active and two of
    /// Sol's reminder clocks on: one skill level in 10 minutes and
    /// the end of the queue in 90.
    fn fixture() -> Fixture {
        let types = FittingTypes::load_bundled().unwrap();
        let sde = Sde::load_bundled().unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        let mut app = example(&types, &sde, &dogma).unwrap();
        app.active_character_id = Some(SOL);
        app.session_briefing.pilots = [SOL, VALE].into();
        app.skills = LoadState::Ready(SkillsData {
            skills: Default::default(),
            queue: vec![
                SkillQueueItem {
                    skill_id: SKILL,
                    finished_level: 4,
                    queue_position: 0,
                    finish_date: Some(at(&app, 10)),
                    ..Default::default()
                },
                SkillQueueItem {
                    skill_id: SKILL,
                    finished_level: 5,
                    queue_position: 1,
                    finish_date: Some(at(&app, 90)),
                    ..Default::default()
                },
            ],
        });
        let ctx = egui::Context::default();
        for kind in [Kind::Skill, Kind::Queue] {
            app.deadlines.action = Some(Reminder::Toggle(SOL, kind, true));
            app.update_deadlines(None, false, &ctx);
        }
        Fixture {
            app,
            sde,
            dogma,
            types,
            names: NameResolver::default(),
        }
    }

    fn rows(digest: &SessionDigest) -> Vec<(ActionKind, &str, Provenance)> {
        digest
            .actions
            .iter()
            .map(|a| (a.kind, a.pilot.as_str(), a.provenance))
            .collect()
    }

    #[test]
    fn offline_digest_is_complete_for_each_window() {
        let mut f = fixture();
        let now = f.app.now_utc().timestamp();
        let skill = f.sde.skill_name_quiet(SKILL);
        assert_ne!(skill, "Unknown Skill");

        // 20 minutes: the skill level, then Sol's ready fit, then
        // Vale, whose training does not fit.
        let twenty = f.windowed(20);
        assert_eq!(twenty.window_minutes, 20);
        assert_eq!(
            rows(&twenty),
            vec![
                (ActionKind::SkillFinish, "Sol", Provenance::Confirmed),
                (ActionKind::PrepareFit, "Sol", Provenance::Confirmed),
                (ActionKind::PrepareFit, "Vale", Provenance::Unavailable),
            ]
        );
        let level = &twenty.actions[0];
        assert_eq!(level.key, "A01");
        assert_eq!(level.subject, format!("{skill} IV"));
        assert_eq!(level.due_at, Some(now + 600));
        let fit = &twenty.actions[1];
        assert_eq!(
            fit.subject,
            "Rifter at Jita IV-4 \u{00b7} Caldari Navy Assembly Plant"
        );
        assert_eq!(
            (fit.minutes, fit.isk, fit.shortage_units),
            (Some(12), Some(65), Some(1))
        );
        assert_eq!(fit.notes, vec!["Planner's next step".to_string()]);
        // Vale's step waits on two hours of training, then takes
        // twelve minutes. It is stated as that instant and those
        // minutes, neither of which moves as the clock runs.
        let vale = &twenty.actions[2];
        assert_eq!((vale.due_at, vale.minutes), (Some(now + 7_200), Some(12)));
        let late = vec![
            "Training ends first".to_string(),
            "Does not fit this window".to_string(),
        ];
        assert_eq!(vale.notes, late);
        assert_eq!(
            twenty
                .pilots
                .iter()
                .map(|p| (p.pilot.as_str(), p.skills.as_str()))
                .collect::<Vec<_>>(),
            vec![("Vale", "Demo data"), ("Sol", "Demo data")]
        );

        // 60 minutes: the same clocks; Vale is judged against 60.
        let sixty = f.windowed(60);
        assert_eq!(rows(&sixty), rows(&twenty));
        assert_eq!(sixty.actions[2].notes, late);

        // 120 minutes: the second level and the end of the queue
        // come into the window, both at 90 minutes.
        let long = f.windowed(120);
        assert_eq!(
            rows(&long),
            vec![
                (ActionKind::SkillFinish, "Sol", Provenance::Confirmed),
                (ActionKind::SkillFinish, "Sol", Provenance::Confirmed),
                (ActionKind::QueueEnd, "Sol", Provenance::Confirmed),
                (ActionKind::PrepareFit, "Sol", Provenance::Confirmed),
                (ActionKind::PrepareFit, "Vale", Provenance::Unavailable),
            ]
        );
        assert_eq!(long.actions[1].subject, format!("{skill} V"));
        assert_eq!(long.actions[2].due_at, Some(now + 5_400));
        assert_eq!(long.actions[4].notes, late, "132 minutes is over 120 too");
        // The planner's own 20-minute goal was not edited.
        assert_eq!(f.app.session.goal.budget, 20);
        assert!(f.app.session.action.is_none() && !f.app.session.loading());
    }

    #[test]
    fn digest_without_fitting_data_or_a_goal_still_lists_clocks() {
        let mut f = fixture();
        let bare = briefing_digest(&f.app, &f.sde, None, &f.names);
        assert_eq!(
            rows(&bare),
            vec![(ActionKind::SkillFinish, "Sol", Provenance::Confirmed)]
        );
        f.app.session.goal = Goal::default();
        assert_eq!(rows(&f.digest()), rows(&bare));
    }

    #[test]
    fn pantry_readiness_counts_the_active_pilots_available_stock_only() {
        use crate::app::state::FittingsData;
        use crate::esi::models::{CharacterFitting, FittingItem};
        let module = |quantity: i64| FittingItem {
            flag: "LoSlot0".into(),
            quantity,
            type_id: 2048,
        };
        let fit = |name: &str, items: Vec<FittingItem>| CharacterFitting {
            fitting_id: 9_876_543,
            name: name.into(),
            ship_type_id: 587,
            items,
            ..Default::default()
        };
        let mut f = fixture();
        f.app.session.goal = Goal::default();
        f.app.fittings = LoadState::Ready(FittingsData {
            fittings: Ok(vec![
                fit("Twin module", vec![module(3)]),
                fit("Scout Rifter", vec![module(1)]),
                // A name that could be an identifier falls back to the hull.
                fit("Fit 1234567890", vec![]),
            ]),
        });
        let ready = |f: &Fixture| -> Vec<(String, Option<i64>, Provenance, Vec<String>)> {
            f.digest()
                .actions
                .iter()
                .filter(|a| a.kind == ActionKind::FitReadiness)
                .map(|a| {
                    assert_eq!(a.pilot, "Sol");
                    assert_eq!((a.due_at, a.minutes, a.isk), (None, None, None));
                    (
                        a.subject.clone(),
                        a.shortage_units,
                        a.provenance,
                        a.notes.clone(),
                    )
                })
                .collect()
        };
        let stocked = vec!["One copy in stock".to_string()];
        let short = vec!["Stock short for one copy".to_string()];
        // Sol holds one hull and one module: two fits build, and
        // the three-module fit is two units short.
        assert_eq!(
            ready(&f),
            vec![
                (
                    "Rifter".into(),
                    Some(0),
                    Provenance::Confirmed,
                    stocked.clone()
                ),
                (
                    "Scout Rifter".into(),
                    Some(0),
                    Provenance::Confirmed,
                    stocked.clone()
                ),
                (
                    "Twin module".into(),
                    Some(2),
                    Provenance::Confirmed,
                    short.clone()
                ),
            ]
        );
        assert!(!f.digest().canonical_json().contains("9876543"));

        // A module already fitted to a hull is not stock.
        let LoadState::Ready(pantry) = &mut f.app.pantry else {
            panic!("the fixture has a Pantry snapshot");
        };
        let fitted = pantry
            .items
            .iter_mut()
            .find(|item| item.character_id == SOL && item.type_id == 2048)
            .unwrap();
        fitted.location_flag = "LoSlot0".into();
        assert_eq!(
            ready(&f)[1],
            (
                "Scout Rifter".into(),
                Some(1),
                Provenance::Confirmed,
                short.clone()
            )
        );

        // Another pilot's stock never fills the gap.
        let LoadState::Ready(pantry) = &mut f.app.pantry else {
            unreachable!()
        };
        pantry.items.retain(|item| item.character_id != SOL);
        assert_eq!(
            ready(&f)[0],
            (
                "Rifter".into(),
                Some(1),
                Provenance::Confirmed,
                short.clone()
            )
        );
        assert_eq!(ready(&f)[2].1, Some(4));

        // Stock that was never confirmed complete is only probable.
        f.app.demo = false;
        let LoadState::Ready(pantry) = &mut f.app.pantry else {
            unreachable!()
        };
        pantry.observed.remove(&SOL);
        let unconfirmed = ready(&f);
        assert_eq!(unconfirmed[0].2, Provenance::Probable);
        assert_eq!(unconfirmed[0].3[1], "Stock not confirmed complete");
        // Without the asset grant there is no readiness to state.
        let LoadState::Ready(pantry) = &mut f.app.pantry else {
            unreachable!()
        };
        pantry.step_up_character_ids = vec![SOL];
        assert!(ready(&f).is_empty());
    }

    #[test]
    fn evaluate_within_judges_another_window_and_leaves_evaluate_alone() {
        let f = fixture();
        let names = station_names(&f.app, &f.types, &f.app.session.goal, &f.names);
        let own = evaluate(&f.app, &f.app.session, &f.sde, &f.dogma, &names);
        assert_eq!(
            own.pilots[&VALE].reasons,
            vec!["132 min exceeds the 20 min window"]
        );
        let wide = evaluate_within(&f.app, &f.app.session, &f.sde, &f.dogma, &names, Some(180));
        assert!(wide.pilots[&VALE].reasons.is_empty());
        assert_eq!(wide.pilots[&VALE].minutes, Some(132));
        let narrow = evaluate_within(&f.app, &f.app.session, &f.sde, &f.dogma, &names, Some(10));
        assert_eq!(
            narrow.pilots[&SOL].reasons,
            vec!["12 min exceeds the 10 min window"]
        );
    }

    #[test]
    fn acknowledged_and_cancelled_clocks_leave_the_digest_and_due_ones_lead() {
        let mut f = fixture();
        // Ten minutes later the first level is due.
        let later = f.app.now_utc().timestamp() + 660;
        f.app.scout.clock = Some(later);
        let due = f.digest();
        assert_eq!(due.actions[0].kind, ActionKind::SkillFinish);
        assert_eq!(due.actions[0].notes, vec!["Due now"]);
        assert_eq!(due.actions[0].due_at, Some(later - 60));
        let ledger = f.app.deadlines.pilots.get_mut(&SOL).unwrap();
        for d in ledger.entries.values_mut() {
            d.phase = Phase::Acknowledged;
        }
        assert!(f
            .digest()
            .actions
            .iter()
            .all(|a| a.kind == ActionKind::PrepareFit));
    }

    /// Everything the pilot did not choose, and every identifier,
    /// stays out of the digest and so out of the prompt.
    #[test]
    fn prompt_holds_no_unchosen_pilot_identifier_or_private_row() {
        use crate::corporation::{
            authority::AccessDecision, CorpCapability, CorpPanelState, CorpWorkspaceData,
            PanelPayload,
        };
        use crate::esi::models::CorpStructure;
        let mut f = fixture();
        let now = f.app.now_utc().timestamp();
        // A linked pilot who is not chosen, with clocks of their own.
        f.app.characters.push(CharacterRow {
            character_id: HIDDEN,
            name: "Hidden Alt".into(),
            corporation_id: 98_765_432,
            ..Default::default()
        });
        let ledger: crate::app::deadlines::Pilot = serde_json::from_value(serde_json::json!({
            "enabled": ["Job"],
            "entries": {"job:7654321": {
                "kind": "Job", "at": now + 300, "observed": null, "phase": "Pending",
                "cancelled": false, "sequence": 0, "attempt": 0
            }},
            "namespace": "n", "grant": 0
        }))
        .unwrap();
        f.app.deadlines.pilots.insert(HIDDEN, ledger);
        // Sol's own job reminder carries a job number in its key.
        let job: crate::app::deadlines::Deadline = serde_json::from_value(serde_json::json!({
            "kind": "Job", "at": now + 900, "observed": null, "phase": "Pending",
            "cancelled": false, "sequence": 0, "attempt": 0
        }))
        .unwrap();
        let sol = f.app.deadlines.pilots.get_mut(&SOL).unwrap();
        sol.entries.insert("job:8765432".into(), job);
        // A corporation structure with a private name and a fuel
        // clock inside the window, beside a member roster.
        f.app.corporation = LoadState::Ready(CorpWorkspaceData {
            character_id: SOL,
            panels: vec![
                CorpPanelState {
                    capability: CorpCapability::CorpStructures,
                    access: AccessDecision::Allowed {
                        lease_expires_at: now + 3_600,
                    },
                    payload: Some(PanelPayload::CorpStructures(vec![CorpStructure {
                        structure_id: 1_034_567_890_123,
                        type_id: 35_832,
                        system_id: 30_000_142,
                        name: Some("Secret Fortress".into()),
                        fuel_expires: Some(at(&f.app, 15)),
                        ..Default::default()
                    }])),
                    fetched_at: now,
                    from_cache: false,
                    error: None,
                },
                CorpPanelState {
                    capability: CorpCapability::Membership,
                    access: AccessDecision::Allowed {
                        lease_expires_at: now + 3_600,
                    },
                    payload: Some(PanelPayload::Membership(vec![90_000_001, 90_000_002])),
                    fetched_at: now,
                    from_cache: false,
                    error: None,
                },
            ],
            skyhooks: Vec::new(),
        });
        f.names
            .insert_with_category(35_832, "Astrahus".into(), "inventory_type".into());
        // Recent log lines and a status line are app state too.
        f.app.status_message = "wallet-journal-sentinel".into();

        let digest = f.digest();
        let fuel = digest
            .actions
            .iter()
            .find(|a| a.kind == ActionKind::FuelReported)
            .expect("the structure fuel clock is in the digest");
        assert_eq!(fuel.subject, "Astrahus");
        assert_eq!(fuel.due_at, Some(now + 900));
        assert_eq!(fuel.pilot, "Sol");
        assert!(digest
            .actions
            .iter()
            .any(|a| a.kind == ActionKind::IndustryJob && a.pilot == "Sol"));

        let config = AiConfig {
            mode: AiMode::Byok,
            base_url: "https://api.example.com/v1".into(),
            model: "test-model".into(),
            timeout_seconds: 5,
        };
        let body =
            crate::ai::session_briefing::build_briefing_request_body(&config, &digest).unwrap();
        for text in [body.as_str(), &digest.canonical_json()] {
            for forbidden in [
                "Hidden Alt",
                "Secret Fortress",
                "wallet-journal-sentinel",
                "2112345678",
                "98765432",
                "7654321",
                "8765432",
                "1034567890123",
                "30000142",
                "35832",
                "90000001",
                "job:",
                "skill:",
                "reported:",
                "character_id",
                "type_id",
                "structure_id",
                "token",
                "scope",
                "refresh",
            ] {
                assert!(!text.contains(forbidden), "{forbidden} reached the prompt");
            }
        }
        // No run of six digits in what is sent: a clock there is
        // a calendar time, whose longest run is the four-digit year.
        // (The hashed copy keeps the clock in seconds; it is never
        // sent.)
        let longest = body
            .split(|ch: char| !ch.is_ascii_digit())
            .map(str::len)
            .max()
            .unwrap_or(0);
        assert!(longest < 6, "a {longest}-digit run reached the prompt");
        assert!(body.contains("Sol") && body.contains("Vale") && body.contains("Astrahus"));

        // Unchoosing Vale removes Vale; nobody else appears.
        f.app.session_briefing.choose_pilots([SOL].into());
        let alone = f.digest();
        assert!(!alone.canonical_json().contains("Vale"));
        assert!(alone.actions.iter().all(|a| a.pilot == "Sol"));
        // With nobody chosen, only the active pilot is read.
        f.app.session_briefing.choose_pilots(Default::default());
        assert_eq!(briefing_pilots(&f.app), vec![SOL]);
        f.app.active_character_id = None;
        assert!(f.digest().pilots.is_empty() && f.digest().actions.is_empty());
    }

    #[test]
    fn a_name_that_could_be_an_identifier_never_enters_the_digest() {
        let mut f = fixture();
        f.app.characters[1].name = "Pilot 123456789".into();
        let digest = f.digest();
        assert!(digest.pilots.iter().any(|p| p.pilot == "Linked pilot"));
        assert!(!digest.canonical_json().contains("123456789"));
        assert_eq!(brief_text("structure 1034567890123"), "");
        assert_eq!(brief_text("<b>Jita</b>\u{7}"), "Jita");
        assert_eq!(brief_text(&"x".repeat(500)).len(), BRIEF_TEXT);
    }

    fn narrative(digest_sha256: &str) -> Briefing {
        Briefing {
            summary: "Ranked.".into(),
            bullets: Vec::new(),
            digest_sha256: digest_sha256.into(),
            model_id: "m".into(),
        }
    }

    fn seed_narrative(f: &mut Fixture) -> u64 {
        f.refresh();
        let b = &mut f.app.session_briefing;
        b.open = true;
        b.briefing = Some(narrative(b.digest_sha256.as_deref().unwrap()));
        b.rejections = vec!["reason".into()];
        b.in_flight = true;
        b.request_sha256 = b.digest_sha256.clone();
        b.generate_requested = true;
        b.generation
    }

    fn assert_narrative_gone(app: &AppState, before: u64) {
        let b = &app.session_briefing;
        assert!(b.briefing.is_none() && b.rejections.is_empty());
        assert!(!b.in_flight && !b.generate_requested && b.request_sha256.is_none());
        assert!(b.generation > before, "the generation must fence a landing");
    }

    #[test]
    fn refresh_keeps_a_narrative_until_the_digest_moves() {
        let mut f = fixture();
        assert!(f.refresh(), "the first compile stores a digest");
        let stored = f.app.session_briefing.digest_sha256.clone().unwrap();
        assert_eq!(stored, f.digest().sha256_hex());
        let before = seed_narrative(&mut f);
        // Painting again changes nothing, and neither do five
        // minutes in which no clock falls due, even with one pilot
        // counting down a training queue.
        assert!(!f.refresh());
        let start = f.app.now_utc().timestamp();
        for seconds in [1, 59, 61, 299] {
            f.app.scout.clock = Some(start + seconds);
            assert!(!f.refresh(), "the digest moved after {seconds} s");
        }
        assert_eq!(f.app.session_briefing.generation, before);
        assert!(f.app.session_briefing.briefing.is_some());

        // A clock falling due moves the digest: the narrative and
        // the in-flight answer belonged to the old facts.
        f.app.scout.clock = Some(start + 700);
        assert!(f.refresh());
        assert_narrative_gone(&f.app, before);
        assert!(f.app.session_briefing.error.is_some());
        assert_ne!(f.app.session_briefing.digest_sha256.unwrap(), stored);
    }

    #[test]
    fn window_and_pilot_choices_drop_the_narrative() {
        let mut f = fixture();
        let before = seed_narrative(&mut f);
        // Choosing the window already shown, or one that is not
        // offered, is not a change.
        f.app.session_briefing.choose_window(60);
        f.app.session_briefing.choose_window(45);
        assert_eq!(f.app.session_briefing.generation, before);
        assert!(f.app.session_briefing.briefing.is_some());
        for minutes in [20, 120, 60] {
            let before = seed_narrative(&mut f);
            f.app.session_briefing.choose_window(minutes);
            assert_narrative_gone(&f.app, before);
            assert!(f.app.session_briefing.digest.is_none());
            assert_eq!(f.app.session_briefing.window_minutes, minutes);
            assert!(f.app.session_briefing.open, "the panel stays open");
        }

        let before = seed_narrative(&mut f);
        f.app.session_briefing.choose_pilots([SOL].into());
        assert_narrative_gone(&f.app, before);
    }

    #[test]
    fn pilot_switch_removal_and_mode_switch_clear_everything() {
        type Change = fn(&mut AppState);
        let changes: [(&str, Change); 4] = [
            ("switch", |app| app.set_active_character(VALE)),
            ("remove the active pilot", |app| app.remove_character(SOL)),
            ("remove another pilot", |app| app.remove_character(VALE)),
            ("mode switch", |app| app.reset_for_mode_switch()),
        ];
        for (name, change) in changes {
            let mut f = fixture();
            let before = seed_narrative(&mut f);
            f.app.session_briefing.choose_window(120);
            let before = before.max(f.app.session_briefing.generation);
            f.app.session_briefing.briefing = Some(narrative("x"));
            change(&mut f.app);
            let b = &f.app.session_briefing;
            assert_narrative_gone(&f.app, before);
            assert!(!b.open, "{name}");
            assert!(b.digest.is_none() && b.digest_sha256.is_none(), "{name}");
            assert!(b.pilots.is_empty(), "{name}");
            assert_eq!(
                b.window_minutes,
                crate::ai::session_briefing::DEFAULT_WINDOW,
                "{name}"
            );
        }
        // Selecting the pilot who is already active is not a switch.
        let mut f = fixture();
        let before = seed_narrative(&mut f);
        f.app.set_active_character(SOL);
        assert_eq!(f.app.session_briefing.generation, before);
        assert!(f.app.session_briefing.briefing.is_some());
    }
}
