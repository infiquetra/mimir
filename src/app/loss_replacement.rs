//! Loss replacement desk (#697): one lost ship, from kill report to buy
//! list and reimbursement request.
//!
//! The pilot pastes the kill report copied in game. The desk checks it
//! against the fight selected in the combat report, and once bound it
//! keeps one record for that fight: the parsed loss, the reship plan, the
//! drops the pilot confirmed recovered and the one request draft.
//!
//! A bound loss is reached by its stored report, not by the fight list.
//! The fight list is rebuilt from the last hundred log events of the
//! session, so a fight leaves it as play goes on and is gone after a
//! restart. The stored losses of the pilot are listed from storage and
//! any of them can be opened, repriced and held without its fight.
//!
//! Everything the pilot asks for is queued with the pilot and the fight
//! or loss that was on screen when they asked. A request that no longer
//! matches what the desk holds is dropped, so a click can never land on
//! another loss.
//!
//! What the desk never does: write to the frozen evidence of a stored
//! report, assume a dropped item was recovered, count hangar stock it
//! cannot vouch for, price an item at nothing, store text that holds
//! something private, decide whether a loss is eligible for
//! reimbursement, or send the request anywhere. The request leaves only
//! through the clipboard, after the pilot has read the exact text and
//! said so.
//!
//! In demo the record lives in a database that exists only in memory.

use super::basket::{Hub, Pending, HUBS};
use super::state::AppState;
use crate::combat_aar::loss_replacement::{
    compare, market_block, net, numbered, parse_kill_report, price, request, vet, Bay, Binding,
    Draft, Field, Fight, FitLine, LossReport, Money, Netting, Price, Recovery, Request, Seen,
    Unpriced, Unsafe, MAX_NAME_CHARS, UNKNOWN_ITEM,
};
use crate::industry_dag::make_vs_buy::basket::{Destination, Snapshot};
use crate::industry_dag::make_vs_buy::station_fill;
use crate::names::{FittingTypes, NameResolver};
use crate::pantry::indexer::StockKey;
use crate::pantry::readiness::{
    build_multibuy_block, free_spares, verified_station, MissingItem, Reservation, StationDraft,
    StationPlan,
};
use crate::storage::coverage::Source;
use crate::storage::loss_replacement as store;
use crate::storage::repositories;
use crate::ui::widgets::format_isk;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// Leave cargo out of what is bought. The loss itself keeps it.
    pub skip_cargo: bool,
}

/// Recoveries the pilot confirmed, by the item's row name.
pub type Recovered = BTreeMap<String, Recovery>;

/// The record of one bound loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    pub report_id: i64,
    /// The fight it was bound to, by its stable key.
    pub fight: String,
    pub loss: LossReport,
    pub plan: Plan,
    pub recovered: Recovered,
    pub draft: Draft,
    /// The number of the Stockpile plan that holds this loss's spares,
    /// as storage's ownership row had it when last asked.
    pub hold: Option<i64>,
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
    /// Open one of the pilot's stored losses, by its report.
    Open(i64),
    SavePlan,
    SaveDraft,
    /// Read sell orders for the items of this loss.
    Reprice,
    /// Reserve the free spares for this reship.
    Hold,
    Release,
    /// Drop the loss on the desk.
    Forget,
}

/// What a queued request is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// The desk itself: opening one of the stored losses.
    Desk,
    /// The fight that was selected, by its stable key.
    Fight(String),
    /// The stored loss that was on screen, by its report.
    Loss(i64),
}

/// One thing the pilot asked for, tied to who asked and about what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub action: Action,
    pub pilot: i64,
    pub subject: Subject,
}

/// One part of a saved variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Part {
    pub kind: i64,
    /// This unit carries an abyssal roll. Another unit of the same kind
    /// in the same fit may not.
    pub rolled: bool,
    pub cargo: bool,
}

/// A saved variant loaded as a reship target.
#[derive(Debug, Clone)]
pub struct VariantFit {
    pub id: i64,
    pub name: String,
    pub hull: i64,
    pub parts: BTreeMap<Part, i64>,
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
    /// Why this item can never carry a market price.
    pub block: Option<Unpriced>,
    pub lost_price: Price,
    pub buy_price: Price,
}

/// Everything the panel shows for a bound loss.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    /// The stored loss this was worked out for.
    pub report_id: i64,
    /// What it was worked out from. See [`basis`].
    pub basis: u64,
    /// The hangar reading in use.
    pub seen: Option<Seen>,
    pub rows: Vec<Row>,
    /// Why no hangar spare is counted, when none is.
    pub stock_note: Option<&'static str>,
    pub target_note: Option<String>,
    pub loss_value: Money,
    pub outlay: Money,
    pub net_units: i64,
    /// Items with no price: name, units, reason. Shown on the panel
    /// only. The request carries counts, never these names.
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
    /// Typed lines that are neither stored nor shared, ticked or not,
    /// and why.
    pub refused: Vec<(Field, Unsafe)>,
    /// Changes whenever the request text does. Consent is given to one
    /// exact text.
    pub request_key: u64,
    pub stations: Vec<(i64, String)>,
}

/// One stored loss in the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub report_id: i64,
    pub label: String,
}

pub struct LossDesk {
    pub open: bool,
    /// The kill report as pasted. Never stored. Cleared the moment it
    /// is bound.
    pub paste: String,
    pub checked: Option<Checked>,
    /// The pilot's explicit yes to a kill report that does not match.
    pub confirm: bool,
    /// The fight selected in the combat report when the desk last ran,
    /// by its stable key.
    pub fight: Option<String>,
    /// Whether the selected fight's stored loss was looked for.
    looked: bool,
    pub bound: Option<Bound>,
    /// The pilot's stored losses, from storage. `None` until read.
    pub saved: Option<Vec<Listing>>,
    pub actions: Vec<Queued>,
    pub notice: Option<String>,
    pub quotes: Option<Arc<Snapshot>>,
    pub(crate) pending: Option<Pending>,
    /// A price refresh is waiting for the shell to start it.
    pub requested: bool,
    pub variants: Option<Vec<(i64, String)>>,
    pub variant: Option<VariantFit>,
    /// The variant library may have changed since it was read.
    pub variants_stale: bool,
    /// The request text the pilot said they read.
    pub consent: Option<u64>,
    pub sheet: Option<Arc<Sheet>>,
    /// The fight the comparison fit was attached under. Only then does
    /// that fit vouch for the ship flown in the fight.
    pub baseline_fight: Option<String>,
    baseline_seeded: bool,
    /// Never used twice in one run of the app. The panel's text boxes
    /// carry it in their identity, so what was typed for one pilot,
    /// mode or loss cannot be brought back by undo under another.
    pub scope: u64,
    /// The reservations as they were when holds were last verified.
    ledger_seen: Option<Vec<Reservation>>,
    pub(crate) demo_db: Option<rusqlite::Connection>,
}

fn next_scope() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Default for LossDesk {
    fn default() -> Self {
        Self {
            open: false,
            paste: String::new(),
            checked: None,
            confirm: false,
            fight: None,
            looked: false,
            bound: None,
            saved: None,
            actions: Vec::new(),
            notice: None,
            quotes: None,
            pending: None,
            requested: false,
            variants: None,
            variant: None,
            variants_stale: false,
            consent: None,
            sheet: None,
            baseline_fight: None,
            baseline_seeded: false,
            scope: next_scope(),
            ledger_seen: None,
            demo_db: None,
        }
    }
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
            let _ = db.execute("DELETE FROM characters WHERE character_id = ?1", [pilot]);
        }
    }

    /// Show the desk for the fight selected in the combat report.
    pub fn open_for_selected(&mut self) {
        self.close_loss();
        self.looked = false;
        self.variants_stale = true;
        self.open = true;
    }

    pub fn loading(&self) -> bool {
        self.requested || self.pending.is_some()
    }

    /// Whether the pilot said they read exactly this request text.
    pub fn consented(&self, sheet: &Sheet) -> bool {
        !sheet.request.text.is_empty() && self.consent == Some(sheet.request_key)
    }

    /// Take the loss off the desk, with everything typed or worked out
    /// for it.
    fn close_loss(&mut self) {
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
        self.scope = next_scope();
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

impl AppState {
    /// Queue something the pilot asked of the loss desk. It is tied to
    /// the active pilot and to the fight or the loss the desk holds
    /// right now, which is what the panel was drawn from. Nothing is
    /// queued when there is no such fight or loss.
    pub fn ask_loss(&mut self, action: Action) {
        let Some(pilot) = self.active_character_id else {
            return;
        };
        let desk = &mut self.loss;
        let subject = match action {
            Action::Example | Action::Check | Action::Bind => match &desk.fight {
                Some(key) => Subject::Fight(key.clone()),
                None => return,
            },
            Action::Open(_) => Subject::Desk,
            _ => match &desk.bound {
                Some(record) => Subject::Loss(record.report_id),
                None => return,
            },
        };
        desk.actions.push(Queued {
            action,
            pilot,
            subject,
        });
    }
}

fn fight_key(state: &AppState) -> Option<String> {
    let report = &state.combat_aar;
    report
        .encounters
        .get(report.selected_encounter)
        .map(|encounter| encounter.stable_key())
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
    // The comparison fit says what was flown only in the fight it was
    // attached under. The combat log names no ship of the pilot's own,
    // so a fit attached under another fight, or under none, vouches for
    // nothing here.
    let hull = report
        .baseline_fit
        .as_ref()
        .filter(|_| state.loss.baseline_fight.as_deref() == Some(key.as_str()))
        .map(|fit| fit.hull_name.clone());
    Some(Selected {
        key,
        pilot: state.active_character().map(|pilot| pilot.name.clone()),
        hull,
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

/// The name of an item kind, only when it is known to be an item. A
/// number that resolves to a pilot, a station or anything else that is
/// not an item gets no name here.
fn item_name(world: &World<'_>, kind: i64) -> Option<String> {
    if let Some(item) = world.types.lookup_by_id(kind) {
        return Some(item.name.clone());
    }
    (world.names.category(kind) == Some("inventory_type")).then(|| world.names.name(kind))
}

fn canonical(world: &World<'_>, mut report: LossReport) -> LossReport {
    // A name the catalogue does not know and that carries a number of
    // its own reads as an identifier. It is shown as an unknown item.
    report.mask(|name| numbered(name) && kind_of(world, name).is_none());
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
    let loss: LossReport = serde_json::from_str(&stored.loss_json).ok()?;
    // A stored loss is checked again on the way out, like one on the
    // way in.
    if !loss.storable() {
        tracing::warn!("[AAR] stored loss refused on load");
        return None;
    }
    Some(Bound {
        report_id: stored.report_id,
        fight: stored.encounter_key,
        loss,
        plan: parsed(&stored.plan_json),
        recovered: parsed(&stored.recovered_json),
        draft: parsed(&stored.draft_json),
        hold: stored.held,
    })
}

/// Every linked pilot other than the one who lost the ship. None of
/// them may be named in what is stored or shared for this loss.
fn private_names(state: &AppState, victim: &str) -> Vec<String> {
    state
        .characters
        .iter()
        .map(|pilot| pilot.name.clone())
        .filter(|name| !name.trim().eq_ignore_ascii_case(victim.trim()))
        .collect()
}

/// The hangar reading in use for a pilot.
pub fn reading(state: &AppState, pilot: i64) -> Option<Seen> {
    let stock = state.pantry.as_ready()?;
    Some(Seen {
        revision: stock.revisions.get(&pilot).copied(),
        observed: *stock.observed.get(&pilot)?,
    })
}

/// What a sheet is worked out from: the plan, the recoveries and the
/// hangar reading. A sheet whose basis is not the record's own is from
/// before an edit and nothing may be copied from it.
pub fn basis(record: &Bound, seen: Option<Seen>) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    record.report_id.hash(&mut hasher);
    serde_json::to_string(&record.plan)
        .unwrap_or_default()
        .hash(&mut hasher);
    serde_json::to_string(&record.recovered)
        .unwrap_or_default()
        .hash(&mut hasher);
    seen.map(|seen| (seen.revision, seen.observed))
        .hash(&mut hasher);
    hasher.finish()
}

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

/// The plan that holds this loss's spares, when storage's ownership row
/// named it and the reservations still carry it.
fn own_hold(state: &AppState, record: &Bound, pilot: i64) -> Option<(i64, i64)> {
    let number = record.hold?;
    state
        .station_ledger
        .as_ref()?
        .iter()
        .any(|entry| entry.plan.key() == (pilot, number))
        .then_some((pilot, number))
}

#[derive(Default)]
struct Line {
    /// The item's own name, without the tag a rolled unit gets on
    /// screen.
    name: String,
    kind: Option<i64>,
    hull: bool,
    copy: bool,
    rolled: bool,
    destroyed: i64,
    dropped: i64,
    required: i64,
}

impl Line {
    fn label(&self) -> String {
        if self.rolled {
            format!("{} (abyssal roll)", self.name)
        } else {
            self.name.clone()
        }
    }
}

/// What makes two units the same line. A rolled unit and an ordinary
/// unit of one kind are different lines: one has a market price and the
/// other has not.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum LineKey {
    /// An item the catalogue knows, and whether this unit is rolled.
    Kind(i64, bool),
    /// Anything else, by the name as pasted.
    Name(String),
}

/// Merge the loss and the reship fit into lines. What was lost always
/// comes from the kill report, cargo included. What is needed comes from
/// the reship target, and only there is cargo left out when asked.
fn lines(
    world: &World<'_>,
    loss: &LossReport,
    plan: &Plan,
    variant: Option<&VariantFit>,
) -> Vec<Line> {
    let mut all: BTreeMap<LineKey, Line> = BTreeMap::new();
    let mut add =
        |name: &str, copy: bool, hull: bool, destroyed: i64, dropped: i64, reship: bool| {
            let (key, fresh) = match kind_of(world, name) {
                Some((kind, spelled)) => (
                    LineKey::Kind(kind, false),
                    Line {
                        name: spelled,
                        kind: Some(kind),
                        ..Default::default()
                    },
                ),
                None => (
                    LineKey::Name(name.to_string()),
                    Line {
                        name: name.to_string(),
                        ..Default::default()
                    },
                ),
            };
            let line = all.entry(key).or_insert(fresh);
            line.hull |= hull;
            line.copy |= copy;
            line.destroyed = line.destroyed.saturating_add(destroyed);
            line.dropped = line.dropped.saturating_add(dropped);
            if reship {
                line.required = line
                    .required
                    .saturating_add(destroyed.saturating_add(dropped));
            }
        };
    add(&loss.hull, false, true, 1, 0, true);
    for item in &loss.lines {
        let reship = !(plan.skip_cargo && item.bay == Bay::Cargo);
        add(
            &item.name,
            item.copy,
            false,
            item.destroyed,
            item.dropped,
            reship,
        );
    }
    if let Some(fit) = variant {
        // The reship fit and its hull are the variant's, whatever was
        // lost. The loss keeps its own lines and its own value.
        for line in all.values_mut() {
            line.hull = false;
            line.required = 0;
        }
        for (part, &units) in &fit.parts {
            if plan.skip_cargo && part.cargo {
                continue;
            }
            let (key, fresh) = match item_name(world, part.kind) {
                Some(name) => (
                    LineKey::Kind(part.kind, part.rolled),
                    Line {
                        name,
                        kind: Some(part.kind),
                        rolled: part.rolled,
                        ..Default::default()
                    },
                ),
                // Not known to be an item: no name, no price, no stock.
                None => (
                    LineKey::Name(UNKNOWN_ITEM.to_string()),
                    Line {
                        name: UNKNOWN_ITEM.to_string(),
                        ..Default::default()
                    },
                ),
            };
            let line = all.entry(key).or_insert(fresh);
            line.required = line.required.saturating_add(units);
            line.hull |= part.kind == fit.hull && !part.rolled && !part.cargo;
        }
    }
    let mut all: Vec<Line> = all.into_values().collect();
    all.sort_by(|a, b| {
        b.hull
            .cmp(&a.hull)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.rolled.cmp(&b.rolled))
    });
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

/// A total for the request: an amount and a count of what it leaves
/// out. It names no item, ship or place.
fn money_text(total: &Money) -> Option<String> {
    if total.priced <= 0.0 {
        return None;
    }
    Some(if total.complete() {
        format_isk(total.priced)
    } else {
        format!(
            "at least {}, {} not priced",
            format_isk(total.priced),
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
    let own = own_hold(state, record, pilot);
    let stock = state.pantry.as_ready();
    let seen = reading(state, pilot);
    let ledger = state.station_ledger.as_deref().unwrap_or_default();

    let mut rows = Vec::new();
    let (mut loss_value, mut outlay) = (Money::default(), Money::default());
    let mut unpriced: BTreeMap<String, (i64, Unpriced)> = BTreeMap::new();
    let mut buy = Vec::new();
    let (mut net_units, mut left_out) = (0_i64, 0_usize);
    for line in lines(world, &record.loss, plan, variant) {
        let label = line.label();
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
        let recovery = record.recovered.get(&label).copied().unwrap_or_default();
        let netting = net(line.required, line.dropped, recovery, seen, spares);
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
                let entry = unpriced.entry(label.clone()).or_insert((0, why));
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
            name: label,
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
    // A buy list is for one station. Without one there is none.
    let multibuy = if plan.staging > 0 {
        build_multibuy_block(&buy)
    } else {
        String::new()
    };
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

    let held = match own.and_then(|key| ledger.iter().find(|entry| entry.plan.key() == key)) {
        Some(entry) => {
            let wanted = hold_recipe(&rows);
            if entry.plan.destination == plan.staging && entry.plan.per_copy == wanted {
                Held::Current
            } else {
                Held::Outdated
            }
        }
        None => Held::No,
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
    let private = private_names(state, &record.loss.victim);
    let loss_text = money_text(&loss_value);
    let outlay_text = if net_units == 0 {
        Some("nothing left to buy".to_string())
    } else {
        money_text(&outlay)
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
            private_names: &private,
        },
    );
    let refused = [
        (Field::Insurance, &record.draft.insurance),
        (Field::Note, &record.draft.note),
    ]
    .into_iter()
    .filter_map(|(field, typed)| Some((field, vet(typed, &private).err()?)))
    .collect();
    let mut hasher = std::hash::DefaultHasher::new();
    request.text.hash(&mut hasher);
    Sheet {
        report_id: record.report_id,
        basis: basis(record, seen),
        seen,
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
        refused,
        stations: stations(state, world.names, pilot),
    }
}

/// What a hold reserves: every ordinary part the reship needs.
fn hold_recipe(rows: &[Row]) -> BTreeMap<i64, i64> {
    let mut recipe = BTreeMap::new();
    for row in rows
        .iter()
        .filter(|row| row.block.is_none() && row.required > 0)
    {
        if let Some(kind) = row.kind {
            let units: &mut i64 = recipe.entry(kind).or_default();
            *units = units.saturating_add(row.required);
        }
    }
    recipe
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
    let mut parts = BTreeMap::from([(
        Part {
            kind: fit.ship_type_id,
            rolled: false,
            cargo: false,
        },
        1_i64,
    )]);
    for item in &fit.items {
        if item.type_id <= 0 || item.quantity <= 0 {
            continue;
        }
        // A roll belongs to one slot. Another slot with the same module
        // is an ordinary one.
        let part = Part {
            kind: item.type_id,
            rolled: variant
                .slots
                .get(&item.flag)
                .is_some_and(|slot| slot.roll.is_some()),
            cargo: item.flag == "Cargo",
        };
        let count = parts.entry(part).or_default();
        *count = count.saturating_add(item.quantity);
    }
    Some(VariantFit {
        id,
        name: variant.name.clone(),
        hull: fit.ship_type_id,
        parts,
        charges_uncounted: variant.slots.values().any(|slot| slot.charge.is_some()),
    })
}

const STORAGE: &str = "Could not save. Try again.";
const CHANGED: &str = "Stock or reservations changed. Review the plan again.";

/// The loss's plan and recoveries as they may be stored.
fn plan_payload(state: &AppState, record: &Bound) -> Option<(String, String)> {
    let private = private_names(state, &record.loss.victim);
    // Recoveries are kept by item name. A key that could not be shown
    // is not stored either.
    let recovered: Recovered = record
        .recovered
        .iter()
        .filter(|(name, _)| {
            name.chars().count() <= MAX_NAME_CHARS + 20 && vet(name, &private).is_ok()
        })
        .map(|(name, recovery)| (name.clone(), *recovery))
        .collect();
    Some((
        serde_json::to_string(&record.plan).ok()?,
        serde_json::to_string(&recovered).ok()?,
    ))
}

/// Ask storage again which plan, if any, holds the loss on the desk.
fn verify_hold(state: &mut AppState, db: &rusqlite::Connection, pilot: i64) {
    if state.demo {
        if let Some(ledger) = state.station_ledger.as_deref() {
            let _ = store::demo_sync(db, ledger);
        }
    }
    if let Some(record) = state.loss.bound.as_mut() {
        record.hold = store::held(db, pilot, record.report_id).ok().flatten();
    }
    state.loss.ledger_seen = state.station_ledger.clone();
}

/// Reserve the free spares for this reship, replacing the hold this loss
/// already has. The reservation, the row that says this loss owns it and
/// the loss's plan are written together or not at all. Returns the
/// message to show.
fn hold(
    state: &mut AppState,
    world: &World<'_>,
    db: &rusqlite::Connection,
    sheet: &Sheet,
    pilot: i64,
    now: i64,
) -> &'static str {
    verify_hold(state, db, pilot);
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
    let (Some(ledger), Some(stock)) = (state.station_ledger.as_ref(), state.pantry.as_ready())
    else {
        return "Reservations are not loaded.";
    };
    let Ok(number) = store::hold_number(db, pilot, record.report_id) else {
        return STORAGE;
    };
    let draft = StationDraft {
        plan: StationPlan {
            pilot,
            number,
            destination: record.plan.staging,
            copies: 1,
            hull,
            per_copy: hold_recipe(&sheet.rows),
            protected: BTreeMap::new(),
        },
        owners: BTreeSet::from([pilot]),
        ..Default::default()
    };
    let Some(report) = draft
        .evaluate(stock, ledger, world.names, now)
        .filter(|report| report.reservable(false))
    else {
        return CHANGED;
    };
    if report.reservation.claims.is_empty() {
        return "There are no free spares here to hold.";
    }
    let Some((plan_json, recovered_json)) = plan_payload(state, record) else {
        return STORAGE;
    };
    let saved = store::Saved {
        plan: &plan_json,
        recovered: &recovered_json,
        now,
    };
    let report_id = record.report_id;
    let updated = if state.demo {
        if store::demo_hold(db, pilot, report_id, &draft.plan, saved).is_err() {
            return CHANGED;
        }
        let mut ledger = ledger.clone();
        ledger.retain(|entry| entry.plan.key() != draft.plan.key());
        ledger.push(report.reservation);
        Some(ledger)
    } else {
        store::hold(
            db,
            pilot,
            report_id,
            &draft,
            stock,
            ledger,
            world.names,
            saved,
        )
        .ok()
    };
    let Some(updated) = updated else {
        tracing::warn!("[PANTRY] loss reship hold refused");
        state.station_ledger = repositories::station_reservations(db).ok();
        verify_hold(state, db, pilot);
        return CHANGED;
    };
    state.station_ledger = Some(updated);
    verify_hold(state, db, pilot);
    tracing::debug!("[PANTRY] loss reship spares held in one plan");
    "Spares held in Stockpile"
}

/// Release the plan this loss owns. A loss that owns none, by storage's
/// ownership row, releases nothing.
fn release(state: &mut AppState, db: &rusqlite::Connection, pilot: i64) -> &'static str {
    verify_hold(state, db, pilot);
    let Some(report_id) = state.loss.bound.as_ref().map(|record| record.report_id) else {
        return "Bind a kill report first.";
    };
    let Some(ledger) = state.station_ledger.as_ref() else {
        return "Reservations are not loaded.";
    };
    let updated = if state.demo {
        match store::demo_release(db, pilot, report_id) {
            Ok(Some(number)) => {
                let mut ledger = ledger.clone();
                ledger.retain(|entry| entry.plan.key() != (pilot, number));
                Ok(Some(ledger))
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        }
    } else {
        store::release(db, pilot, report_id, ledger)
    };
    let message = match updated {
        Ok(Some(ledger)) => {
            state.station_ledger = Some(ledger);
            tracing::debug!("[PANTRY] loss reship hold released");
            "Hold released"
        }
        Ok(None) => "Nothing is held for this loss.",
        Err(_) => {
            if !state.demo {
                state.station_ledger = repositories::station_reservations(db).ok();
            }
            CHANGED
        }
    };
    verify_hold(state, db, pilot);
    message
}

fn save_plan(state: &AppState, db: &rusqlite::Connection, pilot: i64, now: i64) -> bool {
    let Some(record) = &state.loss.bound else {
        return true;
    };
    let Some((plan, recovered)) = plan_payload(state, record) else {
        return false;
    };
    store::save_plan(db, pilot, record.report_id, &plan, &recovered, now).is_ok()
}

/// Store the request draft. A typed line that holds something private
/// is not written, ticked or not. It stays in the editor only.
fn save_draft(state: &AppState, db: &rusqlite::Connection, pilot: i64, now: i64) -> bool {
    let Some(record) = &state.loss.bound else {
        return true;
    };
    let kept = record
        .draft
        .storable(&private_names(state, &record.loss.victim));
    let Ok(draft) = serde_json::to_string(&kept) else {
        return false;
    };
    store::save_draft(db, pilot, record.report_id, &draft, now).is_ok()
}

fn listings(db: &rusqlite::Connection, pilot: i64) -> Vec<Listing> {
    store::list(db, pilot)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(report_id, loss)| {
            let loss: LossReport = serde_json::from_str(&loss).ok()?;
            loss.storable().then(|| Listing {
                report_id,
                label: format!("{} · {}", loss.hull, loss.time_text()),
            })
        })
        .collect()
}

/// Put a stored loss on the desk.
fn show_stored(
    state: &mut AppState,
    db: &rusqlite::Connection,
    pilot: i64,
    stored: Option<store::Stored>,
) -> bool {
    let Some(record) = stored.and_then(bound) else {
        return false;
    };
    state.loss.close_loss();
    if let Target::Variant(id) = record.plan.target {
        state.loss.variant = variant_db(state, db, |library| load_variant(library, pilot, id));
    }
    state.loss.bound = Some(record);
    verify_hold(state, db, pilot);
    true
}

fn apply(
    state: &mut AppState,
    world: &World<'_>,
    db: &rusqlite::Connection,
    fight: Option<&Selected>,
    pilot: i64,
    action: Action,
    now: i64,
) {
    match (action, fight) {
        (Action::Example, Some(fight)) => {
            if state.demo {
                state.loss.paste = example(fight);
                state.loss.checked = None;
            }
        }
        (Action::Check, Some(fight)) => {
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
        (Action::Bind, Some(fight)) => {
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
            // Nothing is written that could not be shown.
            if !checked.report.storable() {
                state.loss.notice =
                    Some("This kill report holds text that cannot be kept.".to_string());
                return;
            }
            let Ok(loss) = serde_json::to_string(&checked.report) else {
                return;
            };
            match store::bind(db, pilot, &fight.key, &fight.evidence, &loss, now) {
                Ok(stored) => {
                    if show_stored(state, db, pilot, Some(stored)) {
                        state.loss.saved = None;
                        state.loss.notice = Some("Kill report bound to this fight".to_string());
                        tracing::info!("[AAR] loss bound to the selected fight");
                    }
                }
                Err(_) => state.loss.notice = Some(STORAGE.to_string()),
            }
        }
        (Action::Example | Action::Check | Action::Bind, None) => {}
        (Action::Open(report_id), _) => {
            let stored = store::open(db, pilot, report_id).ok().flatten();
            if show_stored(state, db, pilot, stored) {
                tracing::debug!("[AAR] stored loss opened from the list");
            } else {
                state.loss.saved = None;
                state.loss.notice = Some("That loss is no longer on record.".to_string());
            }
        }
        (Action::SavePlan, _) => {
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
        (Action::SaveDraft, _) => {
            if !save_draft(state, db, pilot, now) {
                state.loss.notice = Some(STORAGE.to_string());
            }
        }
        (Action::Reprice, _) => {
            if state.loss.bound.is_some() && !state.loss.loading() {
                state.loss.requested = true;
                tracing::debug!("[AAR] loss price refresh requested");
            }
        }
        (Action::Hold, _) => {
            let Some(record) = state.loss.bound.clone() else {
                return;
            };
            let current = sheet(state, world, &record, now);
            let message = hold(state, world, db, &current, pilot, now);
            state.loss.notice = Some(message.to_string());
        }
        (Action::Release, _) => {
            let message = release(state, db, pilot);
            state.loss.notice = Some(message.to_string());
        }
        (Action::Forget, _) => {
            verify_hold(state, db, pilot);
            let Some(record) = state.loss.bound.as_ref() else {
                return;
            };
            if record.hold.is_some() {
                state.loss.notice = Some("Release the held spares first.".to_string());
                return;
            }
            match store::forget(db, pilot, record.report_id) {
                Ok(()) => {
                    state.loss.close_loss();
                    state.loss.saved = None;
                    // The fight may still be selected. Its loss is gone,
                    // so there is nothing to look for.
                    state.loss.looked = true;
                    state.loss.notice = Some("Loss removed".to_string());
                }
                Err(_) => state.loss.notice = Some(STORAGE.to_string()),
            }
        }
    }
}

/// Read the variant library again: the list, and the variant this loss
/// reships into. A variant that was deleted falls back to the exact
/// lost fit, and says so.
fn reload_variants(state: &mut AppState, db: &rusqlite::Connection, pilot: i64, now: i64) {
    let listed = variant_db(state, db, |library| {
        repositories::variants::list(library, pilot).ok()
    });
    state.loss.variants = Some(listed.unwrap_or_default());
    state.loss.variants_stale = false;
    let target = state.loss.bound.as_ref().map(|record| record.plan.target);
    if let Some(Target::Variant(id)) = target {
        state.loss.variant = variant_db(state, db, |library| load_variant(library, pilot, id));
        if state.loss.variant.is_none() {
            if let Some(record) = state.loss.bound.as_mut() {
                record.plan.target = Target::Lost;
            }
            state.loss.notice =
                Some("That variant is no longer saved. The exact lost fit is used.".to_string());
            if !save_plan(state, db, pilot, now) {
                state.loss.notice = Some(STORAGE.to_string());
            }
        }
    }
    tracing::debug!("[AAR] variant library read for the loss desk");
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

/// Note that the variant library is about to change. Called before the
/// library's own upkeep carries out a save or a delete, so the desk
/// reads it again afterwards.
pub fn watch_library(state: &mut AppState) {
    use super::variants::Action as Library;
    if matches!(
        state.variants.action,
        Some(Library::Save | Library::Delete(_))
    ) {
        state.loss.variants_stale = true;
    }
}

/// The variant list has to be read: never read for this loss, or the
/// library changed since. Waits for the library's own upkeep to finish.
fn variants_due(state: &AppState) -> bool {
    let desk = &state.loss;
    desk.bound.is_some()
        && (desk.variants.is_none() || desk.variants_stale)
        && state.variants.action.is_none()
}

fn ledger_moved(state: &AppState) -> bool {
    state.loss.ledger_seen != state.station_ledger
}

/// Nothing for the desk to do this frame.
pub fn idle(state: &AppState) -> bool {
    !state.loss.open
        && state.loss.actions.is_empty()
        && !(state.demo && state.loss.demo_db.is_some() && ledger_moved(state))
}

/// Whether this frame has to read or write storage. A frame that only
/// redraws never opens the store.
pub fn wants_store(state: &AppState) -> bool {
    let desk = &state.loss;
    if !desk.actions.is_empty() {
        return true;
    }
    if state.demo && desk.demo_db.is_some() && ledger_moved(state) {
        return true;
    }
    desk.open
        && ((desk.bound.is_none() && desk.fight != fight_key(state))
            || (desk.bound.is_none() && !desk.looked && desk.fight.is_some())
            || desk.saved.is_none()
            || variants_due(state)
            || (desk.bound.is_some() && ledger_moved(state)))
}

/// Run the desk for one frame: follow the selected fight, carry out what
/// the pilot asked, and work out the sheet.
///
/// `live` is the local database. In demo it is ignored, whatever was
/// passed, and a store that exists only in memory is used instead.
pub fn drain(state: &mut AppState, world: &World<'_>, live: Option<&rusqlite::Connection>) {
    if idle(state) {
        return;
    }
    let now = state.now_utc().timestamp();
    let Some(pilot) = state.active_character_id else {
        state.loss.actions.clear();
        state.loss.close_loss();
        return;
    };
    if state.demo && !state.loss.baseline_seeded && !state.combat_aar.encounters.is_empty() {
        // The demo bundle ships one fight and the fit flown in it.
        state.loss.baseline_seeded = true;
        if state.combat_aar.encounters.len() == 1 && state.combat_aar.baseline_fit.is_some() {
            state.loss.baseline_fight = fight_key(state);
        }
    }
    let fight = selected(state, now);
    let key = fight.as_ref().map(|fight| fight.key.clone());
    if state.loss.fight != key {
        // Another fight is selected, or the fight list moved under the
        // selection. A check made against the old fight says nothing
        // about this one, and neither does a confirmation.
        state.loss.checked = None;
        state.loss.confirm = false;
        state.loss.fight = key;
        state.loss.looked = false;
        tracing::debug!("[AAR] loss desk sees another selected fight");
    }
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
            Some(db) => follow(state, world, db, fight.as_ref(), pilot, now),
            None => state.loss.notice = Some("Storage busy. Try again.".to_string()),
        }
        if state.demo {
            state.loss.demo_db = memory;
        }
    }
    if !state.loss.open {
        return;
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

fn follow(
    state: &mut AppState,
    world: &World<'_>,
    db: &rusqlite::Connection,
    fight: Option<&Selected>,
    pilot: i64,
    now: i64,
) {
    if ledger_moved(state) {
        // A plan may have been released or reused elsewhere.
        verify_hold(state, db, pilot);
    }
    if state.loss.open && state.loss.bound.is_none() && !state.loss.looked {
        if let Some(fight) = fight {
            let stored = store::load(db, pilot, &fight.key).ok().flatten();
            let found = show_stored(state, db, pilot, stored);
            tracing::debug!("[AAR] loss desk looked up the selected fight bound={found}");
        }
        state.loss.looked = true;
    }
    let actions = std::mem::take(&mut state.loss.actions);
    if !actions.is_empty() {
        state.loss.notice = None;
    }
    for queued in actions {
        // Judged one at a time: an earlier request in the same batch may
        // have changed what the desk holds.
        let current = match &queued.subject {
            Subject::Desk => true,
            Subject::Fight(key) => state.loss.fight.as_ref() == Some(key),
            Subject::Loss(report) => state
                .loss
                .bound
                .as_ref()
                .is_some_and(|record| record.report_id == *report),
        };
        if queued.pilot != pilot || !current {
            tracing::debug!("[AAR] loss request dropped: the desk moved on");
            state.loss.notice =
                Some("The fight or loss on screen changed. Nothing was done.".to_string());
            continue;
        }
        apply(state, world, db, fight, pilot, queued.action, now);
    }
    if state.loss.open {
        // After the requests, so a frame that binds or forgets a loss
        // leaves nothing to read on the next one.
        if state.loss.saved.is_none() {
            state.loss.saved = Some(listings(db, pilot));
        }
        if variants_due(state) {
            reload_variants(state, db, pilot, now);
        }
    }
}
