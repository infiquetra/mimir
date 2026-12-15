//! Loss replacement desk (#697): one lost ship, from kill report to buy
//! list and reimbursement request.
//!
//! The desk follows the fight selected in the combat report. The pilot
//! pastes the kill report copied in game, the desk checks it against the
//! fight, and once bound it keeps one record for that fight: the parsed
//! loss, the reship plan, the drops the pilot confirmed recovered and the
//! one request draft. Reopening the fight loads that record. Nothing is
//! duplicated by opening, importing again or repricing.
//!
//! What the desk never does: write to the frozen evidence of a stored
//! report, assume a dropped item was recovered, count hangar stock it
//! cannot vouch for, price an item at nothing, decide whether a loss is
//! eligible for reimbursement, or send the request anywhere. The request
//! leaves only through the clipboard, after the pilot has read the exact
//! text and said so.
//!
//! In demo the record lives in a database that exists only in memory.

use super::basket::{Hub, Pending, HUBS};
use super::state::AppState;
use crate::combat_aar::loss_replacement::{
    compare, market_block, net, parse_kill_report, price, request, Binding, Draft, Fight, FitLine,
    LossReport, Money, Netting, Price, Recovery, Request, Unpriced,
};
use crate::industry_dag::make_vs_buy::basket::{Destination, Snapshot};
use crate::industry_dag::make_vs_buy::station_fill;
use crate::names::{FittingTypes, NameResolver};
use crate::pantry::indexer::StockKey;
use crate::pantry::readiness::{
    build_multibuy_block, free_spares, verified_station, MissingItem, StationDraft, StationPlan,
};
use crate::storage::coverage::Source;
use crate::storage::loss_replacement as store;
use crate::storage::repositories;
use crate::ui::widgets::format_isk;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Most item kinds priced in one refresh. Kinds past this stay unpriced
/// and say so.
pub const MAX_QUOTED_KINDS: usize = 64;

/// What the shell hands the desk each frame.
pub struct World<'a> {
    pub names: &'a NameResolver,
    pub types: &'a FittingTypes,
}

/// What the pilot reships into.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    /// Exactly what the kill report says was on the ship.
    #[default]
    Lost,
    /// A saved local fit variant, by its library number.
    Variant(i64),
}

/// The reship plan kept with a loss.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub target: Target,
    /// The station the pilot reships at. Zero until chosen.
    pub staging: i64,
    /// The trade hub prices are read from when the staging station is
    /// not one. Zero means the first hub.
    pub hub: i64,
    pub skip_cargo: bool,
    /// The station plan that holds this loss's spares, exactly as it was
    /// last reserved. Holding again replaces it and never adds a second.
    pub held: Option<StationPlan>,
}

/// Recoveries the pilot confirmed, by item name.
pub type Recovered = BTreeMap<String, Recovery>;

/// The record of one bound loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    pub report_id: i64,
    pub loss: LossReport,
    pub plan: Plan,
    pub recovered: Recovered,
    pub draft: Draft,
}

/// A kill report that was read but is not bound yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub report: LossReport,
    pub binding: Binding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Fill the paste box with an example for the selected fight (demo).
    Example,
    /// Read the pasted kill report and compare it with the fight.
    Check,
    /// Bind the checked kill report to the fight.
    Bind,
    SavePlan,
    SaveDraft,
    /// Read sell orders for the items of this loss.
    Reprice,
    /// Reserve the free spares for this reship.
    Hold,
    Release,
    /// Drop the loss bound to this fight.
    Forget,
    /// Load the saved fit variants to choose from.
    Variants,
}

/// A saved variant loaded as a reship target.
#[derive(Debug, Clone)]
pub struct VariantFit {
    pub id: i64,
    pub name: String,
    pub hull: i64,
    pub parts: BTreeMap<i64, i64>,
    /// Kinds that carry an abyssal roll in the variant.
    pub rolled: BTreeSet<i64>,
    /// A loaded charge is recorded without a count.
    pub charges_uncounted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    No,
    /// The hold matches the plan as it stands.
    Current,
    /// The hold was made for another fit or station. Holding again
    /// replaces it.
    Outdated,
}

/// One item of the loss or of the reship fit.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub name: String,
    pub kind: Option<i64>,
    pub hull: bool,
    pub destroyed: i64,
    pub dropped: i64,
    pub required: i64,
    pub netting: Netting,
    /// Whether hangar spares were counted for this item at all.
    pub spares_counted: bool,
    /// Why this kind can never carry a market price.
    pub block: Option<Unpriced>,
    pub lost_price: Price,
    pub buy_price: Price,
}

/// Everything the panel shows for a bound loss.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub rows: Vec<Row>,
    /// Why no hangar spare is counted, when none is.
    pub stock_note: Option<&'static str>,
    pub target_note: Option<String>,
    pub loss_value: Money,
    pub outlay: Money,
    pub net_units: i64,
    /// Items with no price: name, units, reason.
    pub unpriced: Vec<(String, i64, Unpriced)>,
    pub multibuy: String,
    pub multibuy_lines: usize,
    /// Items still to buy that the Multibuy text cannot carry.
    pub left_out: usize,
    pub staging_name: String,
    pub hub: Hub,
    pub quote_note: String,
    pub held: Held,
    pub request: Request,
    /// Changes whenever the request text does. Consent is given to one
    /// exact text.
    pub request_key: u64,
    pub stations: Vec<(i64, String)>,
}

#[derive(Default)]
pub struct LossDesk {
    pub open: bool,
    /// The kill report as pasted. Cleared the moment it is bound.
    pub paste: String,
    pub checked: Option<Checked>,
    /// The pilot's explicit yes to a kill report that does not match.
    pub confirm: bool,
    /// The fight the desk is showing, by its stable key.
    pub fight: Option<String>,
    pub bound: Option<Bound>,
    pub actions: Vec<Action>,
    pub notice: Option<String>,
    pub quotes: Option<Arc<Snapshot>>,
    pub(crate) pending: Option<Pending>,
    /// A price refresh is waiting for the shell to start it.
    pub requested: bool,
    pub variants: Option<Vec<(i64, String)>>,
    pub variant: Option<VariantFit>,
    /// The request text the pilot said they read.
    pub consent: Option<u64>,
    pub sheet: Option<Arc<Sheet>>,
    pub(crate) demo_db: Option<rusqlite::Connection>,
}

// The app state is debuggable. Pasted text, names and drafts stay out.
impl std::fmt::Debug for LossDesk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LossDesk")
            .field("open", &self.open)
            .field("bound", &self.bound.is_some())
            .finish_non_exhaustive()
    }
}

impl LossDesk {
    /// Drop everything that belongs to one pilot. The demo store stays,
    /// fenced by pilot, so switching back finds the record again.
    pub fn forget_pilot(&mut self) {
        let store = self.demo_db.take();
        *self = Self {
            demo_db: store,
            ..Default::default()
        };
    }

    /// A pilot left the roster: their demo records go with them.
    pub fn remove(&mut self, pilot: i64) {
        self.forget_pilot();
        if let Some(db) = &self.demo_db {
            let _ = db.execute("DELETE FROM aar_reports WHERE character_id = ?1", [pilot]);
            let _ = db.execute("DELETE FROM characters WHERE character_id = ?1", [pilot]);
        }
    }

    pub fn loading(&self) -> bool {
        self.requested || self.pending.is_some()
    }

    /// Whether the pilot said they read exactly this request text.
    pub fn consented(&self, sheet: &Sheet) -> bool {
        !sheet.request.text.is_empty() && self.consent == Some(sheet.request_key)
    }

    fn drop_fight(&mut self) {
        self.paste.clear();
        self.checked = None;
        self.confirm = false;
        self.bound = None;
        self.variant = None;
        self.consent = None;
        self.sheet = None;
        self.quotes = None;
        self.pending = None;
        self.requested = false;
    }

    pub(crate) fn finish_quotes(&mut self, ticket: &Arc<()>, snapshot: Snapshot) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(ticket, &pending.ticket))
        {
            return;
        }
        self.pending = None;
        tracing::debug!("[AAR] loss quotes landed books={}", snapshot.books.len());
        self.quotes = Some(Arc::new(snapshot));
    }
}

/// The fight selected in the combat report: its key and what it vouches
/// for.
struct Selected {
    key: String,
    pilot: Option<String>,
    hull: Option<String>,
    started: Option<i64>,
    duration: i64,
    evidence: String,
}

fn selected(state: &AppState, now: i64) -> Option<Selected> {
    let report = &state.combat_aar;
    let encounter = report.encounters.get(report.selected_encounter)?;
    let key = encounter.stable_key();
    let started = encounter.started_at.as_deref().and_then(|stamp| {
        chrono::NaiveDateTime::parse_from_str(stamp, "%Y.%m.%d %H:%M:%S")
            .ok()
            .map(|time| time.and_utc().timestamp())
    });
    let duration = encounter.duration_seconds();
    // Frozen only when this fight has no stored report yet. Counts and
    // the log's own time, no names.
    let evidence = serde_json::json!({
        "encounter": key,
        "evidenceSummary": format!(
            "Fight read from the combat log: {} damage events over {} s, {} hit points taken and {} dealt.",
            encounter.events.len(),
            duration,
            crate::combat_aar::format_tenths(encounter.total_incoming_tenths()),
            crate::combat_aar::format_tenths(encounter.total_outgoing_tenths()),
        ),
        "generatedAtUnix": now,
        "origin": "loss replacement",
    })
    .to_string();
    Some(Selected {
        key,
        pilot: state.active_character().map(|pilot| pilot.name.clone()),
        hull: report
            .baseline_fit
            .as_ref()
            .map(|fit| fit.hull_name.clone()),
        started,
        duration,
        evidence,
    })
}

impl Selected {
    fn fight(&self) -> Fight<'_> {
        Fight {
            pilot: self.pilot.as_deref(),
            hull: self.hull.as_deref(),
            started: self.started,
            duration_secs: self.duration,
        }
    }
}

/// The catalogue's own spelling of an item name, when it knows the item.
fn kind_of(world: &World<'_>, name: &str) -> Option<(i64, String)> {
    world.names.inventory_type(name, world.types)
}

fn canonical(world: &World<'_>, mut report: LossReport) -> LossReport {
    if let Some((_, name)) = kind_of(world, &report.hull) {
        report.hull = name;
    }
    for line in &mut report.lines {
        if let Some((_, name)) = kind_of(world, &line.name) {
            line.name = name;
        }
    }
    report
}

fn parsed<T: serde::de::DeserializeOwned + Default>(json: &str) -> T {
    if json.is_empty() {
        return T::default();
    }
    serde_json::from_str(json).unwrap_or_else(|_| {
        tracing::warn!("[AAR] stored loss payload unreadable, using defaults");
        T::default()
    })
}

fn bound(stored: store::Stored) -> Option<Bound> {
    let loss = serde_json::from_str(&stored.loss_json).ok()?;
    Some(Bound {
        report_id: stored.report_id,
        loss,
        plan: parsed(&stored.plan_json),
        recovered: parsed(&stored.recovered_json),
        draft: parsed(&stored.draft_json),
    })
}

/// The trade hub prices come from: the staging station when it is one,
/// else the hub the pilot picked, else the first.
pub fn quote_hub(plan: &Plan) -> Hub {
    super::session::hub(plan.staging)
        .or_else(|| super::session::hub(plan.hub))
        .unwrap_or(HUBS[0])
}

fn station_name(names: &NameResolver, station: i64) -> String {
    match names.cached(station) {
        Some(name) => name.to_string(),
        None => super::session::hub(station)
            .map(|hub| hub.name.to_string())
            .unwrap_or_else(|| "Unknown Location".to_string()),
    }
}

/// Why the hangar cannot vouch for a single spare right now.
fn stock_gate(
    state: &AppState,
    names: &NameResolver,
    pilot: i64,
    staging: i64,
    now: i64,
) -> Option<&'static str> {
    if staging <= 0 {
        return Some("Choose where you will reship to count your spares there.");
    }
    let Some(stock) = state.pantry.as_ready() else {
        return Some("Stockpile is not loaded, so no spare is counted.");
    };
    if state.station_ledger.is_none() {
        return Some("Reservations are not loaded, so no spare is counted.");
    }
    if stock.step_up_character_ids.contains(&pilot) {
        return Some("This pilot has not shared their assets, so no spare is counted.");
    }
    let Some(&observed) = stock.observed.get(&pilot) else {
        return Some("This pilot's hangar has not been read yet, so no spare is counted.");
    };
    if !(0..86_400).contains(&now.saturating_sub(observed)) {
        return Some("The hangar reading is over a day old, so no spare is counted.");
    }
    let vouched = (state.demo && state.coverage.records.is_empty())
        || super::doctrine_check::held_locally(state, pilot, Source::Assets, now);
    if !vouched {
        return Some("Hangar coverage is stale or revoked, so no spare is counted.");
    }
    if !verified_station(names, staging) {
        return Some("This place is not a station on record, so no spare is counted.");
    }
    None
}

/// The plan that holds this loss's spares, when the ledger still carries
/// it exactly as it was reserved.
fn own_hold(state: &AppState, plan: &Plan) -> Option<(i64, i64)> {
    let held = plan.held.as_ref()?;
    state
        .station_ledger
        .as_ref()?
        .iter()
        .any(|entry| entry.plan == *held)
        .then(|| held.key())
}

#[derive(Default)]
struct Line {
    name: String,
    kind: Option<i64>,
    hull: bool,
    copy: bool,
    destroyed: i64,
    dropped: i64,
    required: i64,
    rolled: bool,
}

/// Merge the loss and the reship fit into one line per item. Items the
/// catalogue knows are keyed by kind, the rest by the name as pasted.
fn lines(
    world: &World<'_>,
    loss: &LossReport,
    plan: &Plan,
    variant: Option<&VariantFit>,
) -> Vec<Line> {
    let mut known: BTreeMap<i64, Line> = BTreeMap::new();
    let mut unknown: BTreeMap<String, Line> = BTreeMap::new();
    let mut add = |name: &str, copy: bool, hull: bool, destroyed: i64, dropped: i64| {
        let line = match kind_of(world, name) {
            Some((kind, spelled)) => known.entry(kind).or_insert_with(|| Line {
                name: spelled,
                kind: Some(kind),
                ..Default::default()
            }),
            None => unknown.entry(name.to_string()).or_insert_with(|| Line {
                name: name.to_string(),
                ..Default::default()
            }),
        };
        line.hull |= hull;
        line.copy |= copy;
        line.destroyed = line.destroyed.saturating_add(destroyed);
        line.dropped = line.dropped.saturating_add(dropped);
    };
    add(&loss.hull, false, true, 1, 0);
    for item in &loss.lines {
        if plan.skip_cargo && item.bay == crate::combat_aar::loss_replacement::Bay::Cargo {
            continue;
        }
        add(&item.name, item.copy, false, item.destroyed, item.dropped);
    }
    match variant {
        None => {
            for line in known.values_mut().chain(unknown.values_mut()) {
                line.required = line.destroyed.saturating_add(line.dropped);
            }
        }
        Some(fit) => {
            // The reship hull is the variant's, whatever hull was lost.
            for line in known.values_mut().chain(unknown.values_mut()) {
                line.hull = false;
            }
            for (&kind, &units) in &fit.parts {
                let line = known.entry(kind).or_insert_with(|| Line {
                    name: world
                        .types
                        .lookup_by_id(kind)
                        .map(|item| item.name.clone())
                        .unwrap_or_else(|| world.names.name(kind)),
                    kind: Some(kind),
                    ..Default::default()
                });
                line.required = units;
                line.hull |= kind == fit.hull;
                line.rolled = fit.rolled.contains(&kind);
            }
        }
    }
    let mut all: Vec<Line> = known.into_values().chain(unknown.into_values()).collect();
    all.sort_by(|a, b| b.hull.cmp(&a.hull).then_with(|| a.name.cmp(&b.name)));
    all
}

fn fill(
    quotes: Option<&Snapshot>,
    destination: Destination,
    kind: i64,
    units: i64,
    now: i64,
) -> Result<(i64, f64), Unpriced> {
    let snapshot = quotes.ok_or(Unpriced::NoQuote)?;
    if !snapshot.books.contains_key(&kind) || snapshot.destination != destination {
        return Err(Unpriced::NoQuote);
    }
    let book = snapshot
        .book(destination, kind, now)
        .map_err(|_| Unpriced::StaleQuote)?;
    let walked = station_fill(&book.orders, destination.station, kind, units, false);
    Ok((walked.filled, walked.total_cost))
}

fn money_text(total: &Money, hub: Hub) -> Option<String> {
    if total.priced <= 0.0 {
        return None;
    }
    Some(if total.complete() {
        format!("{} at {} sell orders", format_isk(total.priced), hub.system)
    } else {
        format!(
            "at least {} at {} sell orders, {} not priced",
            format_isk(total.priced),
            hub.system,
            plural(total.unpriced_lines, "item")
        )
    })
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("1 {word}")
    } else {
        format!("{count} {word}s")
    }
}

/// Where a pilot can reship: verified stations where they hold stock,
/// and the trade hubs.
fn stations(state: &AppState, names: &NameResolver, pilot: i64) -> Vec<(i64, String)> {
    let mut ids: BTreeSet<i64> = HUBS.iter().map(|hub| hub.destination.station).collect();
    if let Some(stock) = state.pantry.as_ready() {
        ids.extend(
            stock
                .station_stock
                .units
                .keys()
                .filter(|key| key.owner == pilot && verified_station(names, key.station))
                .map(|key| key.station),
        );
    }
    let mut listed: Vec<_> = ids
        .into_iter()
        .map(|id| (id, station_name(names, id)))
        .collect();
    listed.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    listed
}

/// Work out everything the panel shows for a bound loss.
pub fn sheet(state: &AppState, world: &World<'_>, record: &Bound, now: i64) -> Sheet {
    let desk = &state.loss;
    let pilot = state.active_character_id.unwrap_or_default();
    let plan = &record.plan;
    let variant = match plan.target {
        Target::Lost => None,
        Target::Variant(id) => desk.variant.as_ref().filter(|fit| fit.id == id),
    };
    let target_note = match (plan.target, variant) {
        (Target::Variant(_), None) => Some(
            "The saved variant is not loaded, so the exact lost fit is listed instead.".to_string(),
        ),
        (_, Some(fit)) if fit.charges_uncounted => Some(format!(
            "{} · loaded charges carry no count and are not listed.",
            fit.name
        )),
        (_, Some(fit)) => Some(fit.name.clone()),
        _ => None,
    };
    let hub = quote_hub(plan);
    let destination = hub.destination;
    let quotes = desk.quotes.as_deref();
    let stock_note = stock_gate(state, world.names, pilot, plan.staging, now);
    let own = own_hold(state, plan);
    let stock = state.pantry.as_ready();
    let stock_seen = stock.and_then(|stock| stock.observed.get(&pilot).copied());
    let ledger = state.station_ledger.as_deref().unwrap_or_default();

    let mut rows = Vec::new();
    let (mut loss_value, mut outlay) = (Money::default(), Money::default());
    let mut unpriced: BTreeMap<String, (i64, Unpriced)> = BTreeMap::new();
    let mut buy = Vec::new();
    let (mut net_units, mut left_out) = (0_i64, 0_usize);
    for line in lines(world, &record.loss, plan, variant) {
        let block = match line.kind {
            None => Some(Unpriced::Unrecognised),
            Some(_) if line.rolled => Some(Unpriced::Abyssal),
            Some(_) => market_block(&line.name, line.copy),
        };
        // A blocked item is one of a kind or unknown, so a hangar stack
        // of the same name does not stand in for it.
        let spares = match (line.kind, block, stock, stock_note) {
            (Some(kind), None, Some(stock), None) => free_spares(
                stock,
                ledger,
                StockKey {
                    kind,
                    owner: pilot,
                    station: plan.staging,
                },
                own,
            ),
            _ => None,
        };
        let recovery = record
            .recovered
            .get(&line.name)
            .copied()
            .unwrap_or_default();
        let netting = net(line.required, line.dropped, recovery, stock_seen, spares);
        let quote = |units: i64| match (block, line.kind) {
            (Some(why), _) => Price::None(why),
            (None, None) => Price::None(Unpriced::Unrecognised),
            (None, Some(kind)) => price(units, fill(quotes, destination, kind, units, now)),
        };
        let lost = line.destroyed.saturating_add(line.dropped);
        let (lost_price, buy_price) = (quote(lost), quote(netting.net_to_buy));
        loss_value.add(lost, lost_price);
        outlay.add(netting.net_to_buy, buy_price);
        for (units, found) in [(lost, lost_price), (netting.net_to_buy, buy_price)] {
            let (short, why) = match found {
                Price::None(why) => (units, why),
                Price::Part { units: covered, .. } => (units - covered, Unpriced::Short),
                Price::Full(_) => continue,
            };
            if short > 0 {
                let entry = unpriced.entry(line.name.clone()).or_insert((0, why));
                entry.0 = entry.0.max(short);
            }
        }
        if netting.net_to_buy > 0 {
            net_units = net_units.saturating_add(netting.net_to_buy);
            match (line.kind, block) {
                (Some(kind), None) => buy.push(MissingItem {
                    type_id: kind,
                    type_name: line.name.clone(),
                    quantity: netting.net_to_buy,
                }),
                _ => left_out += 1,
            }
        }
        rows.push(Row {
            name: line.name,
            kind: line.kind,
            hull: line.hull,
            destroyed: line.destroyed,
            dropped: line.dropped,
            required: line.required,
            netting,
            spares_counted: spares.is_some(),
            block,
            lost_price,
            buy_price,
        });
    }
    let multibuy = build_multibuy_block(&buy);
    let multibuy_lines = multibuy.lines().count();
    left_out += buy.len().saturating_sub(multibuy_lines);

    let quote_note = match quotes.filter(|snapshot| snapshot.destination == destination) {
        None => format!("No prices read yet for {}.", hub.system),
        Some(snapshot) => {
            let read = snapshot
                .books
                .values()
                .map(|book| book.observed_at)
                .filter(|at| *at > 0)
                .min();
            match read {
                Some(at) if now >= at => format!(
                    "{} sell orders · read {} min ago",
                    hub.system,
                    (now - at) / 60
                ),
                _ => format!("{} sell orders", hub.system),
            }
        }
    };

    let held = match (&plan.held, own) {
        (Some(held), Some(_)) => {
            let wanted: BTreeMap<i64, i64> = rows
                .iter()
                .filter(|row| row.block.is_none() && row.required > 0)
                .filter_map(|row| Some((row.kind?, row.required)))
                .collect();
            if held.destination == plan.staging && held.per_copy == wanted {
                Held::Current
            } else {
                Held::Outdated
            }
        }
        _ => Held::No,
    };

    let fit: Vec<FitLine> = record
        .loss
        .lines
        .iter()
        .map(|line| (line.name.clone(), line.destroyed, line.dropped))
        .collect();
    let unpriced: Vec<(String, i64, Unpriced)> = unpriced
        .into_iter()
        .map(|(name, (units, why))| (name, units, why))
        .collect();
    let unpriced_names: Vec<String> = unpriced
        .iter()
        .map(|(name, units, _)| format!("{name} x{units}"))
        .collect();
    let private_names: Vec<String> = state
        .characters
        .iter()
        .map(|pilot| pilot.name.clone())
        .filter(|name| !name.trim().eq_ignore_ascii_case(record.loss.victim.trim()))
        .collect();
    let loss_text = money_text(&loss_value, hub);
    let outlay_text = if net_units == 0 {
        Some("nothing left to buy".to_string())
    } else {
        money_text(&outlay, hub)
    };
    let time = record.loss.time_text();
    let request = request(
        &record.draft,
        &crate::combat_aar::loss_replacement::Facts {
            pilot: &record.loss.victim,
            hull: &record.loss.hull,
            time: &time,
            system: record.loss.system.as_deref(),
            fit: &fit,
            loss_value: loss_text.as_deref(),
            outlay: outlay_text.as_deref(),
            unpriced: &unpriced_names,
            private_names: &private_names,
        },
    );
    let mut hasher = std::hash::DefaultHasher::new();
    request.text.hash(&mut hasher);
    Sheet {
        rows,
        stock_note,
        target_note,
        loss_value,
        outlay,
        net_units,
        unpriced,
        multibuy,
        multibuy_lines,
        left_out,
        staging_name: if plan.staging > 0 {
            station_name(world.names, plan.staging)
        } else {
            "Not chosen".to_string()
        },
        hub,
        quote_note,
        held,
        request_key: hasher.finish(),
        request,
        stations: stations(state, world.names, pilot),
    }
}

/// The item kinds a price refresh asks for: what must be bought first,
/// then the rest of the loss, up to [`MAX_QUOTED_KINDS`].
pub fn quote_kinds(sheet: &Sheet) -> Vec<i64> {
    let mut kinds = Vec::new();
    for buying in [true, false] {
        for row in &sheet.rows {
            let Some(kind) = row.kind.filter(|_| row.block.is_none()) else {
                continue;
            };
            if (row.netting.net_to_buy > 0) == buying && !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
    }
    kinds.truncate(MAX_QUOTED_KINDS);
    kinds
}

/// Sell orders for the demo, so the bundled example prices offline. The
/// kinds outside this table stay unpriced, as they would with no quote.
fn demo_quotes(kinds: &[i64], hub: Hub, now: i64) -> Snapshot {
    use crate::esi::endpoints::basket::Book;
    use crate::esi::models::RegionalOrder;
    // (kind, price, units on sale)
    const ASKS: [(i64, f64, i64); 8] = [
        (587, 612_000.0, 40),
        (2889, 1_180_000.0, 60),
        (2048, 498_000.0, 200),
        (438, 1_420_000.0, 90),
        (527, 1_050_000.0, 75),
        (21898, 310.0, 250_000),
        (28668, 27_500.0, 9_000),
        (2488, 402_000.0, 1),
    ];
    let books = kinds
        .iter()
        .filter_map(|kind| ASKS.iter().find(|ask| ask.0 == *kind))
        .map(|&(kind, price, units)| {
            let order = RegionalOrder {
                order_id: 7_000_000 + kind,
                type_id: kind,
                location_id: hub.destination.station,
                price,
                volume_remain: units,
                volume_total: units,
                min_volume: 1,
                is_buy_order: false,
                range: "station".into(),
                ..Default::default()
            };
            (
                kind,
                Book {
                    orders: vec![order],
                    observed_at: now,
                    expires_at: now + 300,
                    pages: 1,
                    expected: 1,
                    issue: None,
                },
            )
        })
        .collect();
    Snapshot {
        destination: hub.destination,
        books,
    }
}

/// An example kill report for the selected fight, for the demo.
fn example(fight: &Selected) -> String {
    let at = fight.started.unwrap_or_default() + fight.duration;
    let time = chrono::DateTime::from_timestamp(at, 0)
        .map(|time| time.format("%Y.%m.%d %H:%M:%S").to_string())
        .unwrap_or_default();
    format!(
        "{time}\n\nVictim: {}\nCorp: Example Corporation\nDestroyed: {}\nSystem: Tama\nSecurity: 0.3\n\n\
         Involved parties:\n\nName: Example Attacker (laid the final blow)\nShip: Condor\n\n\
         Destroyed items:\n\n200mm AutoCannon II\n200mm AutoCannon II\nDamage Control II\n\
         Republic Fleet EMP S, Qty: 480 (Cargo)\n\n\
         Dropped items:\n\n200mm AutoCannon II\n200mm AutoCannon II\n1MN Afterburner II\n\
         Abyssal Stasis Webifier\nNanite Repair Paste, Qty: 12 (Cargo)\nWarrior II, Qty: 2 (Drone Bay)\n",
        fight.pilot.as_deref().unwrap_or("Example Pilot"),
        fight.hull.as_deref().unwrap_or("Rifter"),
    )
}

fn load_variant(db: &rusqlite::Connection, pilot: i64, id: i64) -> Option<VariantFit> {
    let variant = repositories::variants::open(db, pilot, id).ok()?;
    let fit = variant.selected();
    if fit.ship_type_id <= 0 {
        return None;
    }
    let mut parts = BTreeMap::from([(fit.ship_type_id, 1_i64)]);
    for item in &fit.items {
        if item.type_id <= 0 || item.quantity <= 0 {
            continue;
        }
        let count = parts.entry(item.type_id).or_default();
        *count = count.saturating_add(item.quantity);
    }
    Some(VariantFit {
        id,
        name: variant.name.clone(),
        hull: fit.ship_type_id,
        parts,
        rolled: variant
            .slots
            .values()
            .filter(|slot| slot.roll.is_some())
            .map(|slot| slot.type_id)
            .collect(),
        charges_uncounted: variant.slots.values().any(|slot| slot.charge.is_some()),
    })
}

/// Reserve the free spares for this reship, replacing the hold this loss
/// already has. Returns the message to show.
fn hold(
    state: &mut AppState,
    world: &World<'_>,
    db: &rusqlite::Connection,
    sheet: &Sheet,
    pilot: i64,
    now: i64,
) -> &'static str {
    let Some(record) = state.loss.bound.as_ref() else {
        return "Bind a kill report first.";
    };
    if let Some(reason) = sheet.stock_note {
        return reason;
    }
    let Some(hull) = sheet
        .rows
        .iter()
        .find(|row| row.hull)
        .and_then(|row| row.kind)
    else {
        return "The hull is not recognised, so its spares cannot be held.";
    };
    let per_copy: BTreeMap<i64, i64> = sheet
        .rows
        .iter()
        .filter(|row| row.block.is_none() && row.required > 0)
        .filter_map(|row| Some((row.kind?, row.required)))
        .collect();
    let own = own_hold(state, &record.plan);
    let Some(ledger) = state.station_ledger.as_ref() else {
        return "Reservations are not loaded.";
    };
    let number = match own {
        Some((_, number)) => number,
        None => ledger
            .iter()
            .filter(|entry| entry.plan.pilot == pilot)
            .map(|entry| entry.plan.number)
            .max()
            .unwrap_or(0)
            .saturating_add(1),
    };
    let draft = StationDraft {
        plan: StationPlan {
            pilot,
            number,
            destination: record.plan.staging,
            copies: 1,
            hull,
            per_copy,
            protected: BTreeMap::new(),
        },
        owners: BTreeSet::from([pilot]),
        ..Default::default()
    };
    let Some(stock) = state.pantry.as_ready() else {
        return "Stockpile is not loaded.";
    };
    let changed = "Stock or reservations changed. Review the plan again.";
    let Some(report) = draft
        .evaluate(stock, ledger, world.names, now)
        .filter(|report| report.reservable(false))
    else {
        return changed;
    };
    if report.reservation.claims.is_empty() {
        return "There are no free spares here to hold.";
    }
    // The plan is written to the loss before the reservation is made. A
    // plan saved with no reservation behind it is ignored, while a
    // reservation the loss does not know would be taken for another
    // plan's and a second one could be made beside it.
    let before = record.plan.held.clone();
    let reservation = report.reservation;
    let (stock, ledger) = (stock.clone(), ledger.clone());
    let keep = |state: &mut AppState, held: Option<StationPlan>| {
        if let Some(record) = state.loss.bound.as_mut() {
            record.plan.held = held;
        }
        state.demo || save_plan(state, db, pilot, now)
    };
    if !keep(state, Some(draft.plan.clone())) {
        keep(state, before);
        return "Could not save. Try again.";
    }
    let updated = if state.demo {
        let mut ledger = ledger;
        ledger.retain(|entry| entry.plan.key() != draft.plan.key());
        ledger.push(reservation);
        ledger
    } else {
        match repositories::reserve_station_plan(db, &draft, &stock, &ledger, world.names, false) {
            Ok(ledger) => ledger,
            Err(_) => {
                tracing::warn!("[PANTRY] loss reship hold refused");
                keep(state, before);
                state.station_ledger = repositories::station_reservations(db).ok();
                return changed;
            }
        }
    };
    state.station_ledger = Some(updated);
    tracing::debug!("[PANTRY] loss reship spares held in one plan");
    "Spares held in Stockpile"
}

fn release(state: &mut AppState, db: &rusqlite::Connection) -> &'static str {
    let Some(record) = state.loss.bound.as_ref() else {
        return "Bind a kill report first.";
    };
    let Some((pilot, number)) = own_hold(state, &record.plan) else {
        if let Some(record) = state.loss.bound.as_mut() {
            record.plan.held = None;
        }
        return "Nothing is held for this loss.";
    };
    let Some(ledger) = state.station_ledger.as_ref() else {
        return "Reservations are not loaded.";
    };
    let updated = if state.demo {
        let mut ledger = ledger.clone();
        ledger.retain(|entry| entry.plan.key() != (pilot, number));
        ledger
    } else {
        match repositories::release_station_plan(db, pilot, number, ledger) {
            Ok(ledger) => ledger,
            Err(_) => {
                state.station_ledger = repositories::station_reservations(db).ok();
                return "Stock or reservations changed. Review the plan again.";
            }
        }
    };
    state.station_ledger = Some(updated);
    if let Some(record) = state.loss.bound.as_mut() {
        record.plan.held = None;
    }
    tracing::debug!("[PANTRY] loss reship hold released");
    "Hold released"
}

fn save_plan(state: &AppState, db: &rusqlite::Connection, pilot: i64, now: i64) -> bool {
    let Some(record) = &state.loss.bound else {
        return true;
    };
    let (Ok(plan), Ok(recovered)) = (
        serde_json::to_string(&record.plan),
        serde_json::to_string(&record.recovered),
    ) else {
        return false;
    };
    store::save_plan(db, pilot, record.report_id, &plan, &recovered, now).is_ok()
}

fn save_draft(state: &AppState, db: &rusqlite::Connection, pilot: i64, now: i64) -> bool {
    let Some(record) = &state.loss.bound else {
        return true;
    };
    let Ok(draft) = serde_json::to_string(&record.draft) else {
        return false;
    };
    store::save_draft(db, pilot, record.report_id, &draft, now).is_ok()
}

fn apply(
    state: &mut AppState,
    world: &World<'_>,
    db: &rusqlite::Connection,
    fight: &Selected,
    pilot: i64,
    action: Action,
    now: i64,
) {
    const STORAGE: &str = "Could not save. Try again.";
    match action {
        Action::Example => {
            if state.demo {
                state.loss.paste = example(fight);
                state.loss.checked = None;
            }
        }
        Action::Check => {
            state.loss.confirm = false;
            state.loss.checked = None;
            match parse_kill_report(&state.loss.paste) {
                Ok(report) => {
                    let report = canonical(world, report);
                    let binding = compare(&report, &fight.fight());
                    tracing::debug!(
                        "[AAR] kill report read lines={} unambiguous={}",
                        report.lines.len(),
                        binding.unambiguous()
                    );
                    state.loss.checked = Some(Checked { report, binding });
                }
                Err(error) => {
                    tracing::debug!("[AAR] pasted text refused as a kill report");
                    state.loss.notice = Some(error.label());
                }
            }
        }
        Action::Bind => {
            let Some(checked) = state.loss.checked.clone() else {
                return;
            };
            // Compared again against the fight as it is now, never the
            // comparison made when the text was checked.
            let binding = compare(&checked.report, &fight.fight());
            if !binding.unambiguous() && !state.loss.confirm {
                state.loss.checked = Some(Checked {
                    report: checked.report,
                    binding,
                });
                state.loss.notice =
                    Some("Confirm that this kill report belongs to this fight first.".to_string());
                return;
            }
            let Ok(loss) = serde_json::to_string(&checked.report) else {
                return;
            };
            match store::bind(db, pilot, &fight.key, &fight.evidence, &loss, now) {
                Ok(stored) => {
                    state.loss.bound = bound(stored);
                    state.loss.paste.clear();
                    state.loss.checked = None;
                    state.loss.confirm = false;
                    state.loss.consent = None;
                    state.loss.notice = Some("Kill report bound to this fight".to_string());
                    tracing::info!("[AAR] loss bound to the selected fight");
                }
                Err(_) => state.loss.notice = Some(STORAGE.to_string()),
            }
        }
        Action::SavePlan => {
            let target = state.loss.bound.as_ref().map(|record| record.plan.target);
            if let Some(Target::Variant(id)) = target {
                if state.loss.variant.as_ref().is_none_or(|fit| fit.id != id) {
                    state.loss.variant =
                        variant_db(state, db, |library| load_variant(library, pilot, id));
                    if state.loss.variant.is_none() {
                        if let Some(record) = state.loss.bound.as_mut() {
                            record.plan.target = Target::Lost;
                        }
                        state.loss.notice = Some(
                            "That variant is no longer saved. The exact lost fit is used."
                                .to_string(),
                        );
                    }
                }
            }
            if !save_plan(state, db, pilot, now) {
                state.loss.notice = Some(STORAGE.to_string());
            }
        }
        Action::SaveDraft => {
            if !save_draft(state, db, pilot, now) {
                state.loss.notice = Some(STORAGE.to_string());
            }
        }
        Action::Reprice => {
            if state.loss.bound.is_some() && !state.loss.loading() {
                state.loss.requested = true;
                tracing::debug!("[AAR] loss price refresh requested");
            }
        }
        Action::Hold => {
            let Some(record) = state.loss.bound.clone() else {
                return;
            };
            let current = sheet(state, world, &record, now);
            let message = hold(state, world, db, &current, pilot, now);
            if !save_plan(state, db, pilot, now) {
                state.loss.notice = Some(STORAGE.to_string());
                return;
            }
            state.loss.notice = Some(message.to_string());
        }
        Action::Release => {
            let message = release(state, db);
            if !save_plan(state, db, pilot, now) {
                state.loss.notice = Some(STORAGE.to_string());
                return;
            }
            state.loss.notice = Some(message.to_string());
        }
        Action::Forget => {
            let Some(record) = state.loss.bound.as_ref() else {
                return;
            };
            if own_hold(state, &record.plan).is_some() {
                state.loss.notice = Some("Release the held spares first.".to_string());
                return;
            }
            match store::forget(db, pilot, record.report_id) {
                Ok(()) => {
                    state.loss.drop_fight();
                    state.loss.notice = Some("Loss removed from this fight".to_string());
                }
                Err(_) => state.loss.notice = Some(STORAGE.to_string()),
            }
        }
        Action::Variants => {
            let listed = variant_db(state, db, |library| {
                repositories::variants::list(library, pilot).ok()
            });
            state.loss.variants = Some(listed.unwrap_or_default());
        }
    }
}

/// Saved variants live in the main store, or in the variant library's own
/// memory store in demo.
fn variant_db<T>(
    state: &AppState,
    db: &rusqlite::Connection,
    read: impl FnOnce(&rusqlite::Connection) -> Option<T>,
) -> Option<T> {
    if state.demo {
        read(state.demo_variants.0.as_ref()?)
    } else {
        read(db)
    }
}

/// Run the desk for one frame: follow the selected fight, carry out what
/// the pilot asked, and work out the sheet.
///
/// `live` is the local database. In demo it is ignored, whatever was
/// passed, and a store that exists only in memory is used instead.
pub fn drain(state: &mut AppState, world: &World<'_>, live: Option<&rusqlite::Connection>) {
    if !state.loss.open && state.loss.actions.is_empty() {
        return;
    }
    let now = state.now_utc().timestamp();
    let (Some(pilot), Some(fight)) = (state.active_character_id, selected(state, now)) else {
        state.loss.actions.clear();
        state.loss.drop_fight();
        state.loss.fight = None;
        return;
    };
    if wants_store(state) {
        let memory = if state.demo {
            let opened = state.loss.demo_db.take().or_else(|| {
                tracing::debug!("[DEMO] loss replacement store opened in memory");
                crate::storage::db::open_in_memory().ok()
            });
            if let Some(db) = &opened {
                let _ = db.execute(
                    "INSERT OR IGNORE INTO characters(character_id) VALUES (?1)",
                    [pilot],
                );
            }
            opened
        } else {
            None
        };
        match if state.demo { memory.as_ref() } else { live } {
            Some(db) => follow(state, world, db, &fight, pilot, now),
            None => state.loss.notice = Some("Storage busy. Try again.".to_string()),
        }
        if state.demo {
            state.loss.demo_db = memory;
        }
    }
    let record = state.loss.bound.clone();
    state.loss.sheet = record
        .as_ref()
        .map(|record| Arc::new(sheet(state, world, record, now)));
    if state.demo && state.loss.requested {
        state.loss.requested = false;
        if let (Some(current), Some(record)) = (state.loss.sheet.clone(), record.as_ref()) {
            let hub = quote_hub(&record.plan);
            state.loss.quotes = Some(Arc::new(demo_quotes(&quote_kinds(&current), hub, now)));
            state.loss.sheet = Some(Arc::new(sheet(state, world, record, now)));
            tracing::debug!("[DEMO] loss priced from bundled demo sell orders");
        }
    }
}

/// Whether this frame has to read or write the loss record: the pilot
/// asked for something, or the selected fight is not the one on the desk.
/// A frame that only redraws never opens the store.
pub fn wants_store(state: &AppState) -> bool {
    if !state.loss.actions.is_empty() {
        return true;
    }
    let report = &state.combat_aar;
    let key = report
        .encounters
        .get(report.selected_encounter)
        .map(|encounter| encounter.stable_key());
    state.loss.open && key.is_some() && state.loss.fight != key
}

fn follow(
    state: &mut AppState,
    world: &World<'_>,
    db: &rusqlite::Connection,
    fight: &Selected,
    pilot: i64,
    now: i64,
) {
    if state.loss.fight.as_deref() != Some(fight.key.as_str()) {
        // Moving to another fight drops what was typed for the last
        // one. Text typed before any fight was on the desk is kept.
        let typed = std::mem::take(&mut state.loss.paste);
        let first = state.loss.fight.is_none();
        state.loss.drop_fight();
        if first {
            state.loss.paste = typed;
        }
        state.loss.bound = store::load(db, pilot, &fight.key)
            .ok()
            .flatten()
            .and_then(bound);
        state.loss.fight = Some(fight.key.clone());
        if let Some(Target::Variant(id)) = state.loss.bound.as_ref().map(|r| r.plan.target) {
            state.loss.variant = variant_db(state, db, |library| load_variant(library, pilot, id));
        }
        tracing::debug!(
            "[AAR] loss desk follows the selected fight bound={}",
            state.loss.bound.is_some()
        );
    }
    let actions = std::mem::take(&mut state.loss.actions);
    if !actions.is_empty() {
        state.loss.notice = None;
    }
    for action in actions {
        apply(state, world, db, fight, pilot, action, now);
    }
}
