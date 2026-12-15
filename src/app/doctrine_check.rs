//! Doctrine self-check (#696). One loaded pack is audited against every
//! linked pilot from evidence already on this machine: station stock (#682),
//! skill sheets and training reads (#683). A check never touches the network.
//! Reading from EVE is its own explicit action, and the only text that can
//! leave is a reply token the pilot previews and copies.
use super::{
    basket::HUBS,
    coverage::complete,
    fit_training::{FitTraining, PilotSnapshot},
    state::AppState,
    station::StationEditor,
};
use crate::{
    esi::models::CharacterFitting,
    fitting::{
        doctrine::{response_key, DoctrinePack, PackError, ReadinessTier, ReplyToken, Tally},
        dogma_catalogue::DogmaCatalogue,
        eft::{ImportSection, ImportedFitting},
        slot_layout::{slot_layout, SlotLayoutOutcome},
    },
    names::{sde::Sde, FittingTypes, NameResolver},
    pantry::readiness::{shortfall_block, verified_station},
    skills::{
        prereqs::FitRequirements,
        training::{fit_timeline, PilotTraining, TrainingState},
    },
    storage::coverage::Source,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
};

/// Bundled sample for the demo and first use. Both hulls and the module are
/// in the bundled catalogue.
pub const EXAMPLE_PACK: &str = "# Doctrine: Frigate screen\n\
# Revision: 1\n\
# Staging: Jita IV - Moon 4 - Caldari Navy Assembly Plant\n\
# Form-up: 2026-11-29T19:00:00Z\n\
# Role: Tackle x3\n\
[Rifter, Tackle]\n\
Damage Control II\n\
\n\
[Slasher, Tackle alternate]\n\
Damage Control II\n\
# Role: Scout x1\n\
[Rifter, Scout]\n";

/// Stations tried per pilot when the pack names no staging station.
const MAX_CANDIDATE_STATIONS: usize = 32;
/// A check older than this is recomputed before it is shown or shared.
pub const MAX_AUDIT_AGE_SECS: i64 = 300;
/// How long a queue and attribute read stays usable, as in the session
/// planner (#688).
pub const TRAINING_READ_SECS: i64 = 300;

const UNKNOWN_ITEMS: &str = "Fit has items missing from the item catalogue";
const BAD_QUANTITIES: &str = "Fit quantities are not usable";
const NO_LAYOUT: &str = "Hull slot layout is unavailable · fit cannot be confirmed";
const SUBSYSTEM_LAYOUT: &str = "Slot layout depends on subsystems · fit cannot be confirmed";
const UNSTATED_CHARGES: &str = "Loaded charges have no stated quantity · stock cannot be confirmed";
const NO_STOCK_READ: &str = "No fresh stock read on this machine · refresh from EVE";
const NO_SKILL_READ: &str = "No fresh skills read on this machine · refresh from EVE";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stock {
    Ready {
        station: i64,
    },
    Missing {
        /// `None`: the pilot holds no part of the fit at any usable station.
        station: Option<i64>,
        units: i64,
        lines: usize,
        multibuy: String,
        /// Shortfall lines kept out of the Multibuy block.
        unlisted: usize,
        /// Loaded charges are listed at one per module, the least needed.
        charge_floor: bool,
    },
    Unknown(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skills {
    Ready,
    Gap { seconds: i64, skills: usize },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FitCheck {
    pub stock: Stock,
    pub skills: Skills,
}

impl FitCheck {
    /// `None` when either half is unknown: no readiness claim is made.
    /// A skill gap outranks missing stock, because buying takes minutes.
    pub fn tier(&self) -> Option<ReadinessTier> {
        match (&self.stock, &self.skills) {
            (Stock::Unknown(_), _) | (_, Skills::Unknown(_)) => None,
            (_, Skills::Gap { .. }) => Some(ReadinessTier::SkillGap),
            (Stock::Missing { .. }, Skills::Ready) => Some(ReadinessTier::MissingStock),
            (Stock::Ready { .. }, Skills::Ready) => Some(ReadinessTier::Ready),
        }
    }

    fn rank(&self) -> (u8, i64, i64) {
        let gap = match self.skills {
            Skills::Gap { seconds, .. } => seconds,
            _ => 0,
        };
        let short = match self.stock {
            Stock::Missing { units, .. } => units,
            _ => 0,
        };
        let tier = match self.tier() {
            Some(ReadinessTier::Ready) => 0,
            Some(ReadinessTier::MissingStock) => 1,
            Some(_) => 2,
            None => 3,
        };
        (tier, gap, short)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleCheck {
    /// Index into the role's fits: 0 is the primary hull.
    pub best: usize,
    pub fits: Vec<FitCheck>,
}

impl RoleCheck {
    pub fn chosen(&self) -> &FitCheck {
        &self.fits[self.best]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Staging {
    /// The pack's staging station, matched to a verified station.
    Named(i64),
    /// The pack names a station no linked pilot holds stock at.
    Unlisted,
    /// No staging in the pack: each pilot's best-stocked station is used.
    PerPilot,
}

/// A verified local check. Indexed by role position and pilot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audit {
    pub revision: String,
    pub at: i64,
    /// `evidence` at the moment of the check.
    pub evidence: u64,
    pub staging: Staging,
    pub pilots: Vec<i64>,
    pub cells: BTreeMap<(usize, i64), RoleCheck>,
}

impl Audit {
    pub fn cell(&self, role: usize, pilot: i64) -> Option<&RoleCheck> {
        self.cells.get(&(role, pilot))
    }

    /// The best tier any linked pilot reaches for a role. This is all a
    /// reply token says: it never says which pilot.
    pub fn best_tier(&self, role: usize) -> Option<ReadinessTier> {
        self.cells
            .iter()
            .filter(|((r, _), _)| *r == role)
            .filter_map(|(_, cell)| cell.chosen().tier())
            .min()
    }

    pub fn count(&self, tier: Option<ReadinessTier>) -> usize {
        self.cells
            .values()
            .filter(|cell| cell.chosen().tier() == tier)
            .count()
    }
}

/// Evidence already on this machine: a completed, authorized read that has
/// not expired. Being offline does not make a fresh local read unknown, and
/// nothing here starts a network read.
pub fn held_locally(app: &AppState, pilot: i64, source: Source, now: i64) -> bool {
    !app.coverage.pending(pilot, source)
        && app
            .coverage
            .records
            .get(&(pilot, source))
            .is_some_and(|record| {
                complete(record.status)
                    && record.observed_at.is_some_and(|at| at <= now)
                    && record.expires_at.is_some_and(|at| at > now)
            })
}

fn recent(at: i64, now: i64) -> bool {
    (0..TRAINING_READ_SECS).contains(&now.saturating_sub(at))
}

/// A digest of everything a check reads that can change while its result is
/// cached: who is linked, which local reads are fresh, the stock snapshot
/// and every reservation in full. A cached result is shown or shared only
/// while this still matches.
pub fn evidence(app: &AppState, now: i64) -> u64 {
    let mut hash = std::hash::DefaultHasher::new();
    app.demo.hash(&mut hash);
    for pilot in &app.characters {
        let id = pilot.character_id;
        id.hash(&mut hash);
        if app.demo {
            continue;
        }
        for source in [Source::Skills, Source::Assets] {
            held_locally(app, id, source, now).hash(&mut hash);
            app.coverage
                .records
                .get(&(id, source))
                .map(|record| (record.observed_at, record.completed_at))
                .hash(&mut hash);
        }
        app.session
            .queues
            .get(&id)
            .map(|read| (read.at, recent(read.at, now)))
            .hash(&mut hash);
    }
    let doctrine = &app.doctrine;
    (doctrine.pilots_at, recent(doctrine.pilots_at, now)).hash(&mut hash);
    doctrine.pilots.keys().for_each(|id| id.hash(&mut hash));
    if let Some(stock) = app.pantry.as_ready() {
        stock.fingerprint.hash(&mut hash);
        stock.revisions.hash(&mut hash);
        stock.step_up_character_ids.hash(&mut hash);
        for (owner, &observed) in &stock.observed {
            (owner, observed).hash(&mut hash);
            // The station planner stops trusting stock after a day.
            (0..86_400)
                .contains(&now.saturating_sub(observed))
                .hash(&mut hash);
        }
    }
    app.station_ledger.is_some().hash(&mut hash);
    for held in app.station_ledger.iter().flatten() {
        let plan = &held.plan;
        (plan.pilot, plan.number, plan.destination).hash(&mut hash);
        (plan.copies, plan.hull).hash(&mut hash);
        plan.per_copy.hash(&mut hash);
        plan.protected.hash(&mut hash);
        for (key, units) in &held.claims {
            (key.kind, key.owner, key.station, units).hash(&mut hash);
        }
    }
    hash.finish()
}

/// What one copy of a fit consumes, counted by the station planner's own
/// `choose_fit` (#682) so both features read a fit the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    pub hull: i64,
    pub per_copy: BTreeMap<i64, i64>,
    /// The planner marks a fit incomplete when a loaded charge has no stack
    /// quantity. Such a charge is required at one unit per loaded module,
    /// the least that can be true. The fit can then show a certain
    /// shortfall, but it is never Ready.
    pub unstated_charges: bool,
}

/// A fit with more modules than the hull has slots or hardpoints cannot be
/// assembled, so holding its parts proves nothing.
fn slot_guard(
    fit: &ImportedFitting,
    saved: &CharacterFitting,
    types: &FittingTypes,
) -> Result<(), &'static str> {
    let SlotLayoutOutcome::Available(layout) = slot_layout(saved, types) else {
        return Err(NO_LAYOUT);
    };
    if layout.subsystem_layout {
        return Err(SUBSYSTEM_LAYOUT);
    }
    let fitted = |section| fit.items.iter().any(|item| item.section == section);
    for (budget, section, over) in [
        (
            layout.high,
            ImportSection::High,
            "Fit uses more high slots than the hull has",
        ),
        (
            layout.medium,
            ImportSection::Medium,
            "Fit uses more medium slots than the hull has",
        ),
        (
            layout.low,
            ImportSection::Low,
            "Fit uses more low slots than the hull has",
        ),
        (
            layout.rig,
            ImportSection::Rig,
            "Fit uses more rig slots than the hull has",
        ),
    ] {
        match budget {
            Some(budget) if budget.is_over() => return Err(over),
            // No usable slot count for a section the fit fills.
            None if fitted(section) => return Err(NO_LAYOUT),
            _ => {}
        }
    }
    if fitted(ImportSection::Subsystem) {
        return Err(SUBSYSTEM_LAYOUT);
    }
    if layout.turret.is_some_and(|budget| budget.is_over()) {
        return Err("Fit uses more turret hardpoints than the hull has");
    }
    if layout.launcher.is_some_and(|budget| budget.is_over()) {
        return Err("Fit uses more launcher hardpoints than the hull has");
    }
    Ok(())
}

/// Build the stock recipe for one fit, or the reason it cannot be checked.
pub fn recipe(fit: &ImportedFitting, types: &FittingTypes) -> Result<Recipe, &'static str> {
    if !fit.report.issues.is_empty() {
        return Err(UNKNOWN_ITEMS);
    }
    let countable = fit.ship_type_id > 0
        && fit
            .items
            .iter()
            .try_fold(1_i64, |sum, item| {
                (item.type_id > 0 && item.quantity > 0).then_some(())?;
                sum.checked_add(item.quantity)
            })
            .is_some();
    if !countable {
        return Err(BAD_QUANTITIES);
    }
    let saved = fit.to_character_fitting();
    slot_guard(fit, &saved, types)?;
    let mut editor = StationEditor::default();
    editor.choose_fit(&saved, Some(fit));
    // Unresolved lines and unusable counts were refused above, so what is
    // left of the planner's incomplete flag is loaded charges.
    let unstated_charges = editor.draft.incomplete;
    let mut per_copy = std::mem::take(&mut editor.draft.plan.per_copy);
    for charge in fit.items.iter().filter_map(|item| item.charge.as_ref()) {
        if charge.type_id <= 0 {
            return Err(BAD_QUANTITIES);
        }
        let count = per_copy.entry(charge.type_id).or_default();
        *count = count.checked_add(1).ok_or(BAD_QUANTITIES)?;
    }
    Ok(Recipe {
        hull: fit.ship_type_id,
        per_copy,
        unstated_charges,
    })
}

/// The station solver only trusts names it was given. Supply the trade
/// hubs, verified stations holding linked stock and the pack's item types.
pub fn audit_names(
    app: &AppState,
    types: &FittingTypes,
    pack: &DoctrinePack,
    resolver: &NameResolver,
) -> NameResolver {
    let mut names = NameResolver::default();
    for hub in HUBS {
        names.insert_with_category(hub.destination.station, hub.name.into(), "station".into());
    }
    if let Some(stock) = app.pantry.as_ready() {
        for &station in &stock.station_stock.stations {
            if verified_station(resolver, station) {
                names.insert_with_category(
                    station,
                    resolver.location_name(station),
                    "station".into(),
                );
            }
        }
    }
    for fit in pack.fits() {
        let items = fit.fit.items.iter();
        let ids = items.flat_map(|item| {
            std::iter::once(item.type_id).chain(item.charge.as_ref().map(|c| c.type_id))
        });
        for id in ids.chain([fit.fit.ship_type_id]) {
            if let Some(row) = types.lookup_by_id(id) {
                names.insert_with_category(id, row.name.clone(), "inventory_type".into());
            }
        }
    }
    names
}

fn staging(app: &AppState, pack: &DoctrinePack, names: &NameResolver) -> Staging {
    let Some(wanted) = pack.staging.as_deref() else {
        return Staging::PerPilot;
    };
    let hubs = HUBS.into_iter().map(|hub| hub.destination.station);
    let held = app
        .pantry
        .as_ready()
        .into_iter()
        .flat_map(|stock| stock.station_stock.stations.iter().copied());
    hubs.chain(held)
        .filter(|&id| verified_station(names, id))
        .find(|&id| {
            let hub = HUBS.into_iter().find(|hub| hub.destination.station == id);
            names
                .cached(id)
                .into_iter()
                .chain(hub.map(|hub| hub.name))
                .any(|name| name.eq_ignore_ascii_case(wanted))
        })
        .map_or(Staging::Unlisted, Staging::Named)
}

fn whole_fit(names: &NameResolver, recipe: &Recipe) -> Stock {
    let (multibuy, unlisted) = shortfall_block(names, &recipe.per_copy);
    Stock::Missing {
        station: None,
        units: recipe
            .per_copy
            .values()
            .fold(0, |sum, n| sum.saturating_add(*n)),
        lines: recipe.per_copy.len(),
        multibuy,
        unlisted,
        charge_floor: recipe.unstated_charges,
    }
}

fn stock_at(
    app: &AppState,
    names: &NameResolver,
    pilot: i64,
    recipe: &Recipe,
    station: i64,
    now: i64,
) -> Stock {
    let (Some(pantry), Some(ledger)) = (app.pantry.as_ready(), app.station_ledger.as_deref())
    else {
        return Stock::Unknown("Stock is unavailable · refresh assets");
    };
    let mut editor = StationEditor::default();
    editor.new_plan(pilot, ledger);
    let plan = &mut editor.draft.plan;
    plan.hull = recipe.hull;
    plan.per_copy.clone_from(&recipe.per_copy);
    plan.destination = station;
    let Some(report) = editor.draft.evaluate(pantry, ledger, names, now) else {
        return Stock::Unknown("Staging station is not verified");
    };
    if report.stale {
        return Stock::Unknown("Stock is older than a day · refresh assets");
    }
    if report.conflict || report.competing_conflict {
        return Stock::Unknown("Reservation conflict · reconcile in Pantry");
    }
    if report.partial {
        return Stock::Unknown("Stock is incomplete · refresh assets");
    }
    match report.local_copies {
        // Every counted unit is held, but the charge count is a floor.
        Some(copies) if copies >= 1 && recipe.unstated_charges => Stock::Unknown(UNSTATED_CHARGES),
        Some(copies) if copies >= 1 => Stock::Ready { station },
        Some(_) => Stock::Missing {
            station: Some(station),
            units: report.missing_units(),
            lines: report.missing_lines(),
            unlisted: report.unresolved,
            multibuy: report.multibuy,
            charge_floor: recipe.unstated_charges,
        },
        None => Stock::Unknown("Stock is incomplete · refresh assets"),
    }
}

fn stock(
    app: &AppState,
    names: &NameResolver,
    pilot: i64,
    recipe: &Result<Recipe, &'static str>,
    staging: Staging,
    now: i64,
) -> Stock {
    let recipe = match recipe {
        Ok(recipe) => recipe,
        Err(reason) => return Stock::Unknown(reason),
    };
    if !app.demo && !held_locally(app, pilot, Source::Assets, now) {
        return Stock::Unknown(NO_STOCK_READ);
    }
    let Some(pantry) = app.pantry.as_ready() else {
        return Stock::Unknown("Stock is unavailable · refresh assets");
    };
    match staging {
        Staging::Named(station) => stock_at(app, names, pilot, recipe, station, now),
        // Stock stations are indexed for every linked pilot. A named
        // station missing from that index holds nothing of theirs.
        Staging::Unlisted => {
            if pantry.observed.contains_key(&pilot) {
                whole_fit(names, recipe)
            } else {
                Stock::Unknown(NO_STOCK_READ)
            }
        }
        Staging::PerPilot => {
            let mut hull_first = BTreeSet::new();
            let mut others = BTreeSet::new();
            for (key, &units) in &pantry.station_stock.units {
                if key.owner == pilot && units > 0 && recipe.per_copy.contains_key(&key.kind) {
                    if key.kind == recipe.hull {
                        hull_first.insert(key.station);
                    } else {
                        others.insert(key.station);
                    }
                }
            }
            let candidates: Vec<i64> = hull_first
                .iter()
                .chain(others.difference(&hull_first))
                .copied()
                .filter(|&id| verified_station(names, id))
                .take(MAX_CANDIDATE_STATIONS)
                .collect();
            let mut best: Option<(Stock, i64)> = None;
            for station in candidates {
                let found = stock_at(app, names, pilot, recipe, station, now);
                let score = match &found {
                    Stock::Ready { .. } => 0,
                    Stock::Missing { units, .. } => (*units).max(1),
                    Stock::Unknown(_) => i64::MAX,
                };
                if best.as_ref().is_none_or(|(_, held)| score < *held) {
                    best = Some((found, score));
                }
            }
            match best {
                Some((found, _)) => found,
                None if pantry.observed.contains_key(&pilot) => whole_fit(names, recipe),
                None => Stock::Unknown(NO_STOCK_READ),
            }
        }
    }
}

/// Skills come only from evidence already here. Demo mode reads the bundled
/// pilots. Live mode needs a fresh local skill sheet, and uses a queue and
/// attribute read only while it is recent: without one a trained fit is
/// still Ready, and an untrained one stays Unknown.
fn skills(app: &AppState, sde: &Sde, needs: &FitRequirements, pilot: i64) -> Skills {
    if !needs.gaps.is_empty() {
        return Skills::Unknown("Fit needs an item or skill that could not be resolved".into());
    }
    let now = app.now_utc();
    let stamp = now.timestamp();
    let doctrine = &app.doctrine;
    let held = doctrine.pilots.get(&pilot);
    let training = if app.demo {
        PilotTraining {
            skills: held.and_then(|p| p.skills.as_ref()),
            queue: held.and_then(|p| p.queue.as_deref()),
            attributes: held.and_then(|p| p.attributes.as_ref()),
            eligible: Some(true),
        }
    } else {
        if !held_locally(app, pilot, Source::Skills, stamp) {
            return Skills::Unknown(NO_SKILL_READ.into());
        }
        let read = held
            .filter(|_| recent(doctrine.pilots_at, stamp))
            .or_else(|| {
                let read = app.session.queues.get(&pilot)?;
                recent(read.at, stamp).then_some(&read.data)
            });
        PilotTraining {
            skills: app.coverage.skills.get(&pilot),
            queue: read.and_then(|p| p.queue.as_deref()),
            attributes: read.and_then(|p| p.attributes.as_ref()),
            // Trained-but-inactive levels are caught from the skill sheet
            // itself. Only the estimate for untrained levels assumes the
            // clone may train them, which the view discloses.
            eligible: Some(true),
        }
    };
    let timeline = fit_timeline(sde, &needs.entries, training, now);
    let open = timeline
        .rows
        .iter()
        .filter(|row| row.state != TrainingState::Trained)
        .count();
    match timeline.ready {
        Some(_) if open == 0 => Skills::Ready,
        Some(ready) => {
            let left = ready - now;
            Skills::Gap {
                seconds: (left.num_seconds() + i64::from(left.subsec_nanos() > 0)).max(1),
                skills: open,
            }
        }
        None => Skills::Unknown(
            timeline
                .gaps
                .into_iter()
                .next()
                .unwrap_or_else(|| "Training time is unknown".into()),
        ),
    }
}

/// Check every role and permitted hull against every linked pilot, from
/// `app` alone: no network read is made or scheduled here.
pub fn audit(
    app: &AppState,
    pack: &DoctrinePack,
    sde: &Sde,
    dogma: &DogmaCatalogue,
    types: &FittingTypes,
    resolver: &NameResolver,
) -> Audit {
    let names = audit_names(app, types, pack, resolver);
    let staging = staging(app, pack, &names);
    let now = app.now_utc().timestamp();
    let roster: Vec<i64> = app.characters.iter().map(|c| c.character_id).collect();
    let mut cells = BTreeMap::new();
    for (index, role) in pack.roles.iter().enumerate() {
        let prepared: Vec<(FitRequirements, Result<Recipe, &'static str>)> = role
            .fits
            .iter()
            .map(|entry| {
                let saved = entry.fit.to_character_fitting();
                let needs = FitTraining::for_fit(&role.name, &saved, Some(&entry.fit), sde, dogma);
                (needs.requirements, recipe(&entry.fit, types))
            })
            .collect();
        for &pilot in &roster {
            let fits: Vec<FitCheck> = prepared
                .iter()
                .map(|(needs, recipe)| FitCheck {
                    stock: stock(app, &names, pilot, recipe, staging, now),
                    skills: skills(app, sde, needs, pilot),
                })
                .collect();
            // Ties keep the primary hull.
            let best = (0..fits.len())
                .min_by_key(|&i| (fits[i].rank(), i))
                .unwrap_or(0);
            cells.insert((index, pilot), RoleCheck { best, fits });
        }
    }
    tracing::debug!(
        "[FITTING] doctrine self-check roles={} pilots={} cells={}",
        pack.roles.len(),
        roster.len(),
        cells.len()
    );
    Audit {
        revision: pack.revision.clone(),
        at: now,
        evidence: evidence(app, now),
        staging,
        pilots: roster,
        cells,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Load the pasted pack and check it against local evidence.
    Check,
    /// Check the loaded pack again against local evidence.
    Recheck,
    /// Read skills, queues and stock from EVE. Only this reaches the network.
    Refresh,
    /// The pilot confirmed the preview and copied a reply.
    Shared,
    Clear,
    Pin,
    SavePlan,
}

const SAVE_REFUSED: &str = "Could not write the plan file.";
const ALREADY_SAVED: &str = "This revision is already saved.";

/// Write the pinned plan beside the app's data as a new private file. An
/// existing file is never replaced and a destination link is never followed.
pub fn save_plan(folder: &std::path::Path, pack: &DoctrinePack) -> Result<String, &'static str> {
    use std::io::Write;
    let name = pack.plan_file_name();
    publish(folder, &name, |file| {
        file.write_all(pack.plan_text().as_bytes())
    })?;
    tracing::debug!("[CORP] doctrine plan file saved");
    Ok(name)
}

/// Write a private temporary file, then give it its final name with a hard
/// link, which fails instead of replacing whatever already holds that name.
/// A failed or interrupted write therefore never leaves a partial file under
/// the final name, and a retry is not refused as already saved.
fn publish(
    folder: &std::path::Path,
    name: &str,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), &'static str> {
    use rand::RngCore;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options.mode(0o600);
    }
    builder.create(folder).map_err(|_| SAVE_REFUSED)?;
    let target = folder.join(name);
    if target.symlink_metadata().is_ok() {
        return Err(ALREADY_SAVED);
    }
    let mut tag = [0_u8; 8];
    rand::thread_rng().fill_bytes(&mut tag);
    let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
    let draft = folder.join(format!(".{name}.{tag}.tmp"));
    let mut file = options.open(&draft).map_err(|_| SAVE_REFUSED)?;
    let written = write(&mut file).and_then(|()| file.sync_all());
    drop(file);
    let published = written.and_then(|()| std::fs::hard_link(&draft, &target));
    if std::fs::remove_file(&draft).is_err() {
        tracing::warn!("[CORP] could not remove a temporary plan file");
    }
    published.map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => ALREADY_SAVED,
        _ => SAVE_REFUSED,
    })
}

/// The random local seed behind reply keys. Never shown or logged.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Secret(pub(crate) [u8; 32]);

impl Secret {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Debug, Default)]
pub struct ReplyDraft {
    pub role: Option<String>,
    pub withdraw: bool,
    /// Set by the pilot after reading the preview. Issuing a different
    /// reply clears it.
    pub consent: bool,
    /// The reply as previewed. It stays exactly as issued until what it
    /// says would change or it expires, so a passing second never alters
    /// the text the pilot agreed to.
    pub(crate) issued: Option<ReplyToken>,
}

/// Organizer side: a pinned plan and the self-reported replies to it.
#[derive(Debug, Default)]
pub struct Organizer {
    pub paste: String,
    pub reply: String,
    pub tally: Tally,
    pub notice: Option<String>,
}

impl Organizer {
    pub fn pin(&mut self, types: &FittingTypes) -> Result<usize, PackError> {
        let pack = DoctrinePack::parse(&self.paste, types)?;
        let dropped = self.tally.pin(pack)?;
        self.paste.clear();
        self.reply.clear();
        Ok(dropped)
    }

    /// Validation happens in `Tally::check` before anything is stored.
    pub fn add_reply(&mut self, now: i64) {
        use crate::fitting::doctrine::Accepted;
        self.notice = Some(match self.tally.accept(&self.reply, now) {
            Ok(Accepted::Added) => "Reply counted".into(),
            Ok(Accepted::Replaced) => "Reply updated · earlier answer replaced".into(),
            Err(reason) => reason.message().into(),
        });
        self.reply.clear();
    }
}

pub(crate) type Slot = Arc<Mutex<Option<BTreeMap<i64, PilotSnapshot>>>>;

#[derive(Debug, Default)]
pub struct DoctrineCheck {
    pub open: bool,
    pub paste: String,
    pub pack: Option<Arc<DoctrinePack>>,
    pub audit: Option<Arc<Audit>>,
    /// Demo: the bundled pilots. Live: the queue and attribute read from
    /// the last explicit refresh, usable while `pilots_at` is recent.
    pub pilots: BTreeMap<i64, PilotSnapshot>,
    pub pilots_at: i64,
    pub action: Option<Action>,
    pub loading: bool,
    pub notice: Option<String>,
    pub selected: Option<(usize, i64)>,
    pub reply: ReplyDraft,
    pub organizer: Organizer,
    pub secret: Option<Secret>,
    /// Whether the seed is in the system keyring. Until the pilot opts in
    /// by copying a reply it exists only in memory.
    pub secret_kept: bool,
    /// Expiry of the last reply issued per plan revision this session.
    pub(crate) stamped: BTreeMap<String, i64>,
    pub(crate) pending: Option<Slot>,
}

impl DoctrineCheck {
    /// Parse the pasted pack. A malformed pack, or one that reuses the
    /// loaded revision label with different content, changes nothing.
    pub fn import(&mut self, types: &FittingTypes) -> Result<(), PackError> {
        let pack = DoctrinePack::parse(&self.paste, types)?;
        if self
            .pack
            .as_ref()
            .is_some_and(|held| pack.conflicts_with(held))
        {
            return Err(PackError::RevisionConflict);
        }
        tracing::debug!(
            "[FITTING] doctrine pack loaded roles={} unresolved_lines={}",
            pack.roles.len(),
            pack.unresolved_lines()
        );
        self.reply = ReplyDraft {
            role: pack.roles.first().map(|role| role.name.clone()),
            ..Default::default()
        };
        self.pack = Some(Arc::new(pack));
        self.paste.clear();
        self.audit = None;
        self.selected = None;
        self.notice = None;
        Ok(())
    }

    /// Drop the loaded pack and its results. The organizer plan is separate.
    pub fn clear(&mut self) {
        *self = Self {
            open: self.open,
            organizer: std::mem::take(&mut self.organizer),
            secret: self.secret,
            secret_kept: self.secret_kept,
            stamped: std::mem::take(&mut self.stamped),
            ..Default::default()
        };
    }

    /// A removed pilot's skills and results must not outlive the pilot.
    pub fn forget_pilots(&mut self) {
        self.pilots.clear();
        self.pilots_at = 0;
        self.audit = None;
        self.selected = None;
        self.pending = None;
        self.loading = false;
        self.reply.consent = false;
        self.reply.issued = None;
        if self.pack.is_some() {
            self.action = Some(Action::Recheck);
        }
    }

    pub fn busy(&self) -> bool {
        self.action.is_some() || self.loading
    }

    /// The audit, if it belongs to the loaded pack revision. Whether it is
    /// still true to this machine's evidence is `AppState::doctrine_current`.
    pub fn current(&self) -> Option<(&DoctrinePack, &Audit)> {
        let pack = self.pack.as_deref()?;
        let audit = self.audit.as_deref()?;
        (audit.revision == pack.revision).then_some((pack, audit))
    }

    /// What a reply would say right now: the plan, the chosen role and one
    /// tier. A tier needs a check that is still `fresh`; withdrawing needs
    /// only the plan.
    fn reply_claim(&self, fresh: bool) -> Option<(&DoctrinePack, &str, ReadinessTier)> {
        let pack = self.pack.as_deref()?;
        let role = self.reply.role.as_deref()?;
        let index = pack.roles.iter().position(|r| r.name == role)?;
        let tier = if self.reply.withdraw {
            ReadinessTier::Withdrawn
        } else {
            let (_, audit) = self.current().filter(|_| fresh)?;
            audit.best_tier(index)?
        };
        Some((pack, role, tier))
    }

    /// The reply to preview and copy. It is built from the plan, the chosen
    /// role, one tier and the local seed, and nothing else. The issued reply
    /// is kept as it is until its plan, role, tier or key would differ, or
    /// it expires. Only then is a new one issued, and consent is withdrawn.
    pub fn refresh_reply(&mut self, now: i64, fresh: bool) -> Option<ReplyToken> {
        let seed = self.secret.map(|secret| secret.0);
        let claim = seed.and_then(|seed| {
            let (pack, role, tier) = self.reply_claim(fresh)?;
            let unchanged = self.reply.issued.as_ref().is_some_and(|held| {
                held.plan_revision == pack.revision
                    && held.selected_role == role
                    && held.readiness_tier == tier
                    && held.response_key == response_key(&seed, &pack.revision)
                    && held.expires_at > now
            });
            let after = self.stamped.get(&pack.revision).copied();
            let token = (!unchanged)
                .then(|| ReplyToken::issue(pack, role, tier, &seed, now, after))
                .flatten();
            Some((unchanged, token))
        });
        match claim {
            Some((true, _)) => {}
            Some((false, token)) => {
                if let Some(token) = &token {
                    if self.stamped.len() >= 64 {
                        self.stamped.clear();
                    }
                    self.stamped
                        .insert(token.plan_revision.clone(), token.expires_at);
                }
                self.reply.consent = false;
                self.reply.issued = token;
            }
            None => {
                self.reply.consent = false;
                self.reply.issued = None;
            }
        }
        self.reply.issued.clone()
    }
}

impl AppState {
    /// The check result, only while it is still true to what this machine
    /// holds: the same linked pilots, fresh reads, stock and reservations
    /// it was computed from, and no older than five minutes. Anything shown
    /// or shared as checked goes through here.
    pub fn doctrine_current(&self) -> Option<(&DoctrinePack, &Audit)> {
        let (pack, audit) = self.doctrine.current()?;
        let now = self.now_utc().timestamp();
        ((0..MAX_AUDIT_AGE_SECS).contains(&now.saturating_sub(audit.at))
            && audit.evidence == evidence(self, now))
        .then_some((pack, audit))
    }

    /// The reply to preview, refused a tier once the check behind it is no
    /// longer current.
    pub fn doctrine_reply(&mut self) -> Option<ReplyToken> {
        let now = self.now_utc().timestamp();
        let fresh = self.doctrine_current().is_some();
        self.doctrine.refresh_reply(now, fresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::state::LoadState,
        esi::models::{CharacterAttributes, CharacterSkills, Skill},
        fitting::{doctrine::Rejection, dogma_catalogue::shared_bundled_dogma},
        pantry::{
            indexer::{PantryItem, StockKey},
            readiness::{Reservation, StationPlan},
            PantrySnapshot,
        },
        skills::training::cumulative_sp,
        storage::{
            coverage::{Record, Status},
            repositories::CharacterRow,
        },
    };

    const JITA: i64 = 60003760;
    const AMARR: i64 = 60008494;
    const RIFTER: i64 = 587;
    const SLASHER: i64 = 585;
    const MODULE: i64 = 2048;
    const GUN: i64 = 484;
    const AMMO: i64 = 185;
    const SECRET: Secret = Secret([9; 32]);
    /// Strings that must never reach a reply token or a shared summary.
    const CANARIES: [&str; 7] = [
        "Canary Alt One",
        "Canary Alt Two",
        "Canary Alt Three",
        "Canary Private Hangar",
        "9000000",
        "refresh-token-canary",
        "123456789",
    ];

    struct Bench {
        app: AppState,
        sde: Sde,
        dogma: Arc<DogmaCatalogue>,
        types: Arc<FittingTypes>,
        names: NameResolver,
    }

    fn pack(text: &str) -> DoctrinePack {
        DoctrinePack::parse(text, &FittingTypes::shared_bundled().unwrap()).unwrap()
    }

    fn item(owner: i64, id: i64, kind: i64, station: i64, quantity: i64) -> PantryItem {
        PantryItem {
            character_id: owner,
            item_id: id,
            type_id: kind,
            location_id: station,
            quantity,
            location_type: "station".into(),
            location_flag: "Hangar".into(),
            ..Default::default()
        }
    }

    /// Three linked pilots. One holds the whole fit at Jita with the skills
    /// trained, two lacks the module, three has the stock but not the
    /// skills. Every private string is a canary.
    fn bench(text: &str) -> (Bench, DoctrinePack) {
        let types = FittingTypes::shared_bundled().unwrap();
        let dogma = shared_bundled_dogma().unwrap();
        let sde = Sde::load_bundled().unwrap();
        let plan = pack(text);
        let module = types
            .lookup_by_id(2048)
            .map(|row| row.type_id)
            .expect("Damage Control II is bundled");
        let mut app = AppState::new(true);
        for (id, name) in [(1, CANARIES[0]), (2, CANARIES[1]), (3, CANARIES[2])] {
            app.characters.push(CharacterRow {
                character_id: 9_000_000 + id,
                name: name.into(),
                is_active: id == 1,
                ..Default::default()
            });
        }
        let ids: Vec<i64> = app.characters.iter().map(|c| c.character_id).collect();
        app.active_character_id = Some(ids[0]);
        let mut snapshot = PantrySnapshot::new(
            vec![
                item(ids[0], 101, RIFTER, JITA, 1),
                item(ids[0], 102, module, JITA, 1),
                item(ids[1], 201, RIFTER, JITA, 1),
                item(ids[1], 202, SLASHER, AMARR, 1),
                item(ids[1], 203, module, AMARR, 1),
                item(ids[2], 301, RIFTER, JITA, 1),
                item(ids[2], 302, module, JITA, 4),
            ],
            vec![],
        );
        let now = app.now_utc().timestamp();
        snapshot
            .observed
            .extend(ids.iter().map(|id| (*id, now - 60)));
        app.pantry = LoadState::Ready(snapshot);
        app.station_ledger = Some(Vec::new());
        // Wallet and location canaries live in state the audit never reads
        // into a token: prove that by scanning the output below.
        app.status_message = format!("{} {} 123456789", CANARIES[3], CANARIES[5]);
        let mut names = NameResolver::new();
        names.insert_with_category(JITA, "Jita IV - Moon 4".into(), "station".into());
        names.insert_with_category(AMARR, CANARIES[3].into(), "station".into());

        // Everything the plan's fits require, fully trained.
        let mut wanted = BTreeMap::new();
        for entry in plan.fits() {
            let saved = entry.fit.to_character_fitting();
            let needs = FitTraining::for_fit("x", &saved, Some(&entry.fit), &sde, &dogma);
            for skill in needs.requirements.entries {
                let level = wanted.entry(skill.skill_id).or_insert(0);
                *level = (*level).max(skill.target_level);
            }
        }
        let sheet = |short: bool| CharacterSkills {
            skills: wanted
                .iter()
                .map(|(&skill_id, &level)| {
                    let level = if short { level - 1 } else { level };
                    let rank = sde.skill(skill_id).map_or(1, |s| s.rank);
                    Skill {
                        skill_id,
                        trained_skill_level: level,
                        active_skill_level: level,
                        skillpoints_in_skill: cumulative_sp(rank, level).unwrap_or(0),
                    }
                })
                .collect(),
            ..Default::default()
        };
        let mut pilots = BTreeMap::new();
        for (index, id) in ids.iter().enumerate() {
            pilots.insert(
                *id,
                PilotSnapshot {
                    skills: Some(sheet(index == 2)),
                    queue: Some(vec![]),
                    attributes: Some(CharacterAttributes {
                        intelligence: 20,
                        memory: 20,
                        perception: 20,
                        willpower: 20,
                        charisma: 20,
                        ..Default::default()
                    }),
                },
            );
        }
        app.doctrine.pilots = pilots;
        app.doctrine.pilots_at = now;
        (
            Bench {
                app,
                sde,
                dogma,
                types,
                names,
            },
            plan,
        )
    }

    fn record(owner: i64, source: Source, now: i64) -> Record {
        Record {
            owner,
            source,
            status: Status::Complete,
            requested_at: now - 60,
            completed_at: now - 60,
            observed_at: Some(now - 60),
            expires_at: Some(now + 120),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        }
    }

    impl Bench {
        fn audit(&self, plan: &DoctrinePack) -> Audit {
            audit(
                &self.app,
                plan,
                &self.sde,
                &self.dogma,
                &self.types,
                &self.names,
            )
        }
        fn id(&self, index: usize) -> i64 {
            self.app.characters[index].character_id
        }
        fn now(&self) -> i64 {
            self.app.now_utc().timestamp()
        }
        fn hold(&mut self, owner: usize, kind: i64, quantity: i64) {
            let owner = self.id(owner);
            let LoadState::Ready(held) = &self.app.pantry else {
                panic!("stock is loaded");
            };
            let mut items = held.items.clone();
            let observed = held.observed.clone();
            let id = 9_000 + items.len() as i64;
            items.push(item(owner, id, kind, JITA, quantity));
            let mut stock = PantrySnapshot::new(items, vec![]);
            stock.observed = observed;
            self.app.pantry = LoadState::Ready(stock);
        }
        /// Leave demo mode with every pilot's skill sheet and stock held as
        /// a completed, unexpired local read, and no queue read at all.
        fn go_live(&mut self, offline: bool) {
            let now = self.now();
            self.app.scout.clock = Some(now);
            self.app.demo = false;
            self.app.offline = offline;
            self.app.doctrine.pilots_at = 0;
            for (id, pilot) in std::mem::take(&mut self.app.doctrine.pilots) {
                for source in [Source::Skills, Source::Assets] {
                    let held = record(id, source, now);
                    self.app.coverage.records.insert((id, source), held);
                }
                self.app.coverage.skills.insert(id, pilot.skills.unwrap());
            }
        }
        fn load(&mut self, plan: &DoctrinePack) {
            let result = self.audit(plan);
            self.app.doctrine.audit = Some(Arc::new(result));
            self.app.doctrine.pack = Some(Arc::new(plan.clone()));
            self.app.doctrine.secret = Some(SECRET);
            self.app.doctrine.reply.role = Some(plan.roles[0].name.clone());
        }
    }

    const PACK: &str = "# Doctrine: Shield brawl\n# Revision: 3\n\
        # Staging: Jita IV - Moon 4\n# Role: Tackle x3\n\
        [Rifter, Tackle]\nDamage Control II\n";

    #[test]
    fn fleet_fit_check_three_pilots_ready_missing_stock_and_skill_gap() {
        let (bench, plan) = bench(PACK);
        let result = bench.audit(&plan);
        assert_eq!(result.staging, Staging::Named(JITA));
        assert_eq!(result.pilots.len(), 3);

        let ready = result.cell(0, bench.id(0)).unwrap().chosen();
        assert_eq!(ready.stock, Stock::Ready { station: JITA });
        assert_eq!(ready.skills, Skills::Ready);
        assert_eq!(ready.tier(), Some(ReadinessTier::Ready));

        let short = result.cell(0, bench.id(1)).unwrap().chosen();
        assert_eq!(
            short.stock,
            Stock::Missing {
                station: Some(JITA),
                units: 1,
                lines: 1,
                multibuy: "Damage Control II x1".into(),
                unlisted: 0,
                charge_floor: false,
            }
        );
        assert_eq!(short.tier(), Some(ReadinessTier::MissingStock));

        let training = result.cell(0, bench.id(2)).unwrap().chosen();
        assert_eq!(training.stock, Stock::Ready { station: JITA });
        let Skills::Gap { seconds, skills } = training.skills else {
            panic!("expected a skill gap, got {:?}", training.skills);
        };
        assert!(seconds > 0 && skills > 0);
        assert_eq!(training.tier(), Some(ReadinessTier::SkillGap));

        assert_eq!(result.count(Some(ReadinessTier::Ready)), 1);
        assert_eq!(result.count(Some(ReadinessTier::MissingStock)), 1);
        assert_eq!(result.count(Some(ReadinessTier::SkillGap)), 1);
        assert_eq!(result.best_tier(0), Some(ReadinessTier::Ready));
    }

    #[test]
    fn fleet_fit_check_permitted_alternate_hull_fills_the_role() {
        let text = "# Role: Tackle x2\n[Rifter, Tackle]\nDamage Control II\n\n\
            [Slasher, Tackle alternate]\nDamage Control II\n";
        let (bench, plan) = bench(text);
        let result = bench.audit(&plan);
        assert_eq!(result.staging, Staging::PerPilot);
        // Pilot two lacks the module beside the Rifter, but holds a whole
        // Slasher fit at another station: the alternate hull is chosen.
        let cell = result.cell(0, bench.id(1)).unwrap();
        assert_eq!(cell.best, 1);
        assert_eq!(cell.chosen().stock, Stock::Ready { station: AMARR });
        assert!(matches!(
            cell.fits[0].stock,
            Stock::Missing { units: 1, .. }
        ));
        // Pilot one is ready in the primary hull, and a tie keeps it.
        assert_eq!(result.cell(0, bench.id(0)).unwrap().best, 0);
    }

    #[test]
    fn fleet_fit_check_staging_without_linked_stock_lists_the_whole_fit() {
        let (bench, plan) = bench(&PACK.replace("Jita IV - Moon 4", "Unheld Station"));
        let result = bench.audit(&plan);
        assert_eq!(result.staging, Staging::Unlisted);
        let Stock::Missing {
            station,
            units,
            multibuy,
            ..
        } = &result.cell(0, bench.id(0)).unwrap().chosen().stock
        else {
            panic!("expected a whole-fit shortfall");
        };
        assert_eq!((*station, *units), (None, 2));
        assert_eq!(multibuy, "Damage Control II x1\nRifter x1");
    }

    #[test]
    fn fleet_fit_check_unresolved_item_or_skill_never_claims_readiness() {
        let (mut bench, plan) = bench(&PACK.replace("Damage Control II", "No Such Module"));
        assert_eq!(plan.unresolved_lines(), 1);
        let result = bench.audit(&plan);
        for index in 0..3 {
            let check = result.cell(0, bench.id(index)).unwrap().chosen();
            assert!(matches!(check.stock, Stock::Unknown(_)));
            assert!(matches!(check.skills, Skills::Unknown(_)));
            assert_eq!(check.tier(), None);
        }
        assert_eq!(result.best_tier(0), None);
        assert_eq!(result.count(None), 3);

        // An unknown skill on the pilot's side is also not a claim.
        let (other, plan) = self::bench(PACK);
        bench = other;
        let id = bench.id(0);
        bench.app.doctrine.pilots.get_mut(&id).unwrap().skills = None;
        let result = bench.audit(&plan);
        let check = result.cell(0, id).unwrap().chosen();
        assert!(matches!(check.skills, Skills::Unknown(_)));
        assert_eq!(check.tier(), None);

        // A requirement the skill catalogue cannot name is not a claim
        // either, whether the fit or the catalogue is the unknown side.
        use crate::skills::plans::SkillPlanEntry;
        let (bench, _) = self::bench(PACK);
        let id = bench.id(0);
        for needs in [
            FitRequirements {
                entries: vec![],
                gaps: vec!["The fit requires an unknown skill.".into()],
            },
            FitRequirements {
                entries: vec![SkillPlanEntry {
                    skill_id: 2_000_000_000,
                    target_level: 1,
                }],
                gaps: vec![],
            },
        ] {
            let found = skills(&bench.app, &bench.sde, &needs, id);
            assert!(matches!(found, Skills::Unknown(_)), "{found:?}");
        }

        // No token can be issued from an unknown result.
        let mut state = DoctrineCheck {
            secret: Some(SECRET),
            ..Default::default()
        };
        let (bench, plan) = self::bench(&PACK.replace("Damage Control II", "No Such Module"));
        state.audit = Some(Arc::new(bench.audit(&plan)));
        state.reply.role = Some("Tackle".into());
        state.pack = Some(Arc::new(plan));
        assert!(state.refresh_reply(0, true).is_none());
        state.reply.withdraw = true;
        assert!(state.refresh_reply(0, true).is_some());
    }

    #[test]
    fn fleet_fit_check_reply_tokens_leak_no_private_field() {
        let (bench, plan) = bench(PACK);
        let now = bench.app.now_utc().timestamp();
        let mut state = DoctrineCheck {
            secret: Some(SECRET),
            audit: Some(Arc::new(bench.audit(&plan))),
            pack: Some(Arc::new(plan.clone())),
            ..Default::default()
        };
        state.reply.role = Some("Tackle".into());
        let mut texts = Vec::new();
        for withdraw in [false, true] {
            state.reply.withdraw = withdraw;
            texts.push(state.refresh_reply(now, true).unwrap().render());
        }
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        tally.accept(&texts[0], now).unwrap();
        texts.push(plan.summary(Some(&tally.seats(now))));
        texts.push(plan.plan_text());
        let secret: String = SECRET.0.iter().map(|b| format!("{b:02x}")).collect();
        for text in &texts {
            for canary in CANARIES {
                assert!(!text.contains(canary), "{canary} leaked into {text}");
            }
            for id in &bench.app.characters {
                assert!(!text.contains(&id.character_id.to_string()));
            }
            for station in [JITA, AMARR] {
                assert!(!text.contains(&station.to_string()));
            }
            assert!(!text.contains(&secret));
            assert!(!text.to_lowercase().contains("isk"));
        }
        // The token is the allowlisted struct and nothing more.
        let value: serde_json::Value = serde_json::from_str(&texts[0]).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 5);
        assert_eq!(value["readiness_tier"], "ready");
        assert_eq!(value["selected_role"], "Tackle");
        // The same reply for every linked pilot: the key names no one.
        assert!(!format!("{state:?}").contains(&secret));
    }

    #[test]
    fn fleet_fit_check_conflicting_pack_is_refused_before_any_change() {
        let types = FittingTypes::shared_bundled().unwrap();
        let mut state = DoctrineCheck {
            paste: PACK.into(),
            ..Default::default()
        };
        state.import(&types).unwrap();
        let held = state.pack.clone().unwrap();
        state.selected = Some((0, 1));
        let mut organizer = Organizer::default();
        for text in [
            PACK.replace("Damage Control II", "Damage Control I"),
            "# Role: Tackle x0\n[Rifter, Tackle]".to_string(),
            "# Role: Tackle x-2\n[Rifter, Tackle]".to_string(),
            PACK.replace("Damage Control II", "Damage Control II\nRifter x0"),
            PACK.replace("Damage Control II", "Damage Control II x-1"),
            "not a pack".to_string(),
        ] {
            state.paste.clone_from(&text);
            assert!(state.import(&types).is_err());
            assert!(Arc::ptr_eq(state.pack.as_ref().unwrap(), &held));
            assert_eq!(state.selected, Some((0, 1)));
            assert_eq!(state.paste, text);
            // The organizer side refuses the same text before pinning.
            organizer.paste.clone_from(&text);
            if text.contains("Damage Control I\n") {
                continue;
            }
            assert!(organizer.pin(&types).is_err(), "{text}");
            assert!(organizer.tally.plan().is_none());
            assert_eq!(organizer.paste, text);
        }
        // A bumped label is a new revision and loads normally.
        state.paste = PACK.replace(": 3", ": 4");
        state.import(&types).unwrap();
        assert_ne!(state.pack.as_ref().unwrap().revision, held.revision);

        let mut organizer = Organizer {
            paste: PACK.into(),
            ..Default::default()
        };
        assert_eq!(organizer.pin(&types), Ok(0));
        organizer.reply = "junk".into();
        organizer.add_reply(0);
        assert_eq!(
            organizer.notice.as_deref(),
            Some(Rejection::Invalid.message())
        );
        assert_eq!(organizer.tally.replies(), 0);
    }

    #[test]
    fn fleet_fit_check_plan_file_saves_once_and_reloads_to_the_same_revision() {
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("doctrine-plans");
        let plan = pack(PACK);
        let name = save_plan(&target, &plan).unwrap();
        let text = std::fs::read_to_string(target.join(&name)).unwrap();
        assert_eq!(pack(&text).revision, plan.revision);
        assert_eq!(save_plan(&target, &plan), Err(ALREADY_SAVED));
        assert_eq!(std::fs::read_to_string(target.join(&name)).unwrap(), text);
        // Only the finished file is left in the folder.
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(target.join(&name)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn fleet_fit_check_failed_plan_write_leaves_nothing_behind_and_can_be_retried() {
        use std::io::Write;
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("doctrine-plans");
        let plan = pack(PACK);
        let name = plan.plan_file_name();
        // The write stops part-way, as a full disk would stop it.
        let failed = publish(&target, &name, |file| {
            file.write_all(b"# Doctrine: Shield")?;
            Err(std::io::Error::other("disk full"))
        });
        assert_eq!(failed, Err(SAVE_REFUSED));
        assert!(!target.join(&name).exists());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        // The retry is not refused as already saved, and writes it whole.
        assert_eq!(save_plan(&target, &plan), Ok(name.clone()));
        let text = std::fs::read_to_string(target.join(&name)).unwrap();
        assert_eq!(text, plan.plan_text());
        // An existing file is never replaced, even by a writer that would
        // have succeeded, and its temporary file is removed.
        let again = publish(&target, &name, |file| file.write_all(b"other"));
        assert_eq!(again, Err(ALREADY_SAVED));
        assert_eq!(std::fs::read_to_string(target.join(&name)).unwrap(), text);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        // A link waiting under the final name is not followed either.
        #[cfg(unix)]
        {
            let elsewhere = folder.path().join("elsewhere.txt");
            let linked = "linked.txt";
            std::os::unix::fs::symlink(&elsewhere, target.join(linked)).unwrap();
            let refused = publish(&target, linked, |file| file.write_all(b"x"));
            assert_eq!(refused, Err(ALREADY_SAVED));
            assert!(!elsewhere.exists());
        }
    }

    #[test]
    fn fleet_fit_check_previewed_reply_does_not_move_with_the_clock() {
        let text = format!("{PACK}# Role: Scout\n[Rifter, Scout]\n");
        let (mut bench, plan) = bench(&text);
        assert_eq!(plan.form_up, None);
        bench.load(&plan);
        let now = bench.now();
        let state = &mut bench.app.doctrine;
        let first = state.refresh_reply(now, true).unwrap();
        assert_eq!(first.expires_at, now + 86_400);
        state.reply.consent = true;
        // Seconds and hours pass: the text agreed to is the text kept.
        for later in [now + 1, now + 2, now + 3_600, now + 86_399] {
            assert_eq!(state.refresh_reply(later, true), Some(first.clone()));
            assert!(state.reply.consent, "{later}");
        }
        // At expiry a new reply is issued and has to be agreed to again.
        let renewed = state.refresh_reply(now + 86_400, true).unwrap();
        assert_eq!(renewed.expires_at, now + 2 * 86_400);
        assert!(!state.reply.consent);
        // A change of what would be said does the same, at once.
        state.reply.consent = true;
        state.reply.role = Some("Scout".into());
        let scout = state.refresh_reply(now + 86_400, true).unwrap();
        assert_eq!(scout.selected_role, "Scout");
        assert!(!state.reply.consent);
        // Issued in the same second, it still expires later than the last.
        assert_eq!(scout.expires_at, renewed.expires_at + 1);
        state.reply.role = Some("Tackle".into());
        let back = state.refresh_reply(now + 86_400, true).unwrap();
        assert_eq!(back.expires_at, renewed.expires_at + 2);
        let mut tally = Tally::default();
        tally.pin(plan.clone()).unwrap();
        for reply in [&renewed, &scout, &back] {
            tally.accept(&reply.render(), now + 86_400).unwrap();
        }
        assert_eq!(
            tally.accept(&renewed.render(), now + 86_400),
            Err(Rejection::Superseded)
        );
        // A check that is no longer current says no tier, and withdrawing
        // needs none.
        state.reply.consent = true;
        assert_eq!(state.refresh_reply(now + 86_400, false), None);
        assert!(!state.reply.consent);
        state.reply.withdraw = true;
        let leave = state.refresh_reply(now + 86_400, false).unwrap();
        assert_eq!(leave.readiness_tier, ReadinessTier::Withdrawn);
        // Clearing the pack keeps the last expiry, so a reload cannot
        // reissue an earlier reply.
        state.clear();
        assert_eq!(state.stamped.get(&plan.revision), Some(&leave.expires_at));
    }

    #[test]
    fn fleet_fit_check_fresh_local_snapshots_are_used_offline() {
        let (mut bench, plan) = bench(PACK);
        bench.go_live(true);
        let now = bench.now();
        let ids = [bench.id(0), bench.id(1), bench.id(2)];
        // The shared coverage gate calls every source unknown offline.
        assert!(ids
            .iter()
            .all(|&id| !bench.app.source_current(id, Source::Skills)
                && !bench.app.source_current(id, Source::Assets)));
        let result = bench.audit(&plan);
        let ready = result.cell(0, ids[0]).unwrap().chosen();
        assert_eq!(ready.stock, Stock::Ready { station: JITA });
        assert_eq!(ready.skills, Skills::Ready);
        let short = result.cell(0, ids[1]).unwrap().chosen();
        assert_eq!(short.tier(), Some(ReadinessTier::MissingStock));
        // Pilot three lacks levels, and no queue read is on this machine:
        // the stock is known, the training time is not.
        let training = result.cell(0, ids[2]).unwrap().chosen();
        assert_eq!(training.stock, Stock::Ready { station: JITA });
        assert_eq!(
            training.skills,
            Skills::Unknown("Training queue is unavailable.".into())
        );
        assert_eq!(training.tier(), None);
        assert_eq!(result.best_tier(0), Some(ReadinessTier::Ready));

        // A recent queue and attribute read turns that into a dated gap,
        // whether the doctrine refresh or the session planner made it.
        let read = || PilotSnapshot {
            skills: None,
            queue: Some(vec![]),
            attributes: Some(CharacterAttributes {
                intelligence: 20,
                memory: 20,
                perception: 20,
                willpower: 20,
                charisma: 20,
                ..Default::default()
            }),
        };
        let gap = |bench: &Bench| {
            let result = bench.audit(&plan);
            matches!(
                result.cell(0, ids[2]).unwrap().chosen().skills,
                Skills::Gap { .. }
            )
        };
        bench.app.doctrine.pilots.insert(ids[2], read());
        bench.app.doctrine.pilots_at = now - 299;
        assert!(gap(&bench));
        bench.app.doctrine.pilots_at = now - 300;
        assert!(!gap(&bench));
        bench.app.session.queues.insert(
            ids[2],
            crate::app::session::Training {
                at: now - 10,
                data: read(),
            },
        );
        assert!(gap(&bench));
        bench.app.session.queues.get_mut(&ids[2]).unwrap().at = now - 300;
        assert!(!gap(&bench));
    }

    #[test]
    fn fleet_fit_check_missing_or_expired_local_evidence_stays_unknown() {
        let (mut bench, plan) = bench(PACK);
        bench.go_live(false);
        let now = bench.now();
        let id = bench.id(0);
        let ready = |bench: &Bench| bench.audit(&plan).cell(0, id).unwrap().chosen().clone();
        assert_eq!(ready(&bench).tier(), Some(ReadinessTier::Ready));

        // Each way a local read can be absent, unfinished, unauthorized or
        // out of date. None of them is ever filled in by a guess.
        type Spoil = fn(&mut Record, i64);
        let spoils: [Spoil; 6] = [
            |r, now| r.expires_at = Some(now),
            |r, _| r.expires_at = None,
            |r, _| r.observed_at = None,
            |r, now| r.observed_at = Some(now + 1),
            |r, _| r.status = Status::MissingScope,
            |r, _| r.status = Status::Partial,
        ];
        for source in [Source::Skills, Source::Assets] {
            let good = bench.app.coverage.records[&(id, source)].clone();
            let unknown = |bench: &Bench| {
                let check = ready(bench);
                assert_eq!(check.tier(), None);
                match source {
                    Source::Skills => {
                        assert_eq!(check.skills, Skills::Unknown(NO_SKILL_READ.into()));
                        assert!(matches!(check.stock, Stock::Ready { .. }));
                    }
                    _ => {
                        assert_eq!(check.stock, Stock::Unknown(NO_STOCK_READ));
                        assert_eq!(check.skills, Skills::Ready);
                    }
                }
            };
            for spoil in spoils {
                let held = bench.app.coverage.records.get_mut(&(id, source)).unwrap();
                spoil(held, now);
                unknown(&bench);
                bench
                    .app
                    .coverage
                    .records
                    .insert((id, source), good.clone());
            }
            bench.app.coverage.records.remove(&(id, source));
            unknown(&bench);
            bench.app.coverage.records.insert((id, source), good);
            // A read in flight is not evidence until it lands.
            let ticket = bench.app.coverage.begin(id, source, now + 121, 1).unwrap();
            unknown(&bench);
            bench.app.coverage.finish(&ticket);
            assert_eq!(ready(&bench).tier(), Some(ReadinessTier::Ready));
        }
        // The other pilots are judged on their own evidence throughout.
        bench.app.coverage.records.remove(&(id, Source::Skills));
        let result = bench.audit(&plan);
        assert_eq!(
            result.cell(0, bench.id(1)).unwrap().chosen().tier(),
            Some(ReadinessTier::MissingStock)
        );
        assert_eq!(result.best_tier(0), Some(ReadinessTier::MissingStock));
    }

    #[test]
    fn fleet_fit_check_five_low_slot_modules_on_a_four_slot_rifter_are_never_ready() {
        let lows = |count: usize| {
            let modules = vec!["Damage Control II"; count].join("\n");
            PACK.replace("Damage Control II", &modules)
        };
        let types = FittingTypes::shared_bundled().unwrap();
        assert_eq!(types.lookup_by_id(RIFTER).unwrap().low_slots, Some(4.0));
        let (mut bench, plan) = bench(&lows(5));
        assert_eq!(plan.unresolved_lines(), 0);
        // Pilot one holds every part the overfilled fit lists.
        bench.hold(0, MODULE, 4);
        const OVER: &str = "Fit uses more low slots than the hull has";
        assert_eq!(recipe(&plan.roles[0].fits[0].fit, &types), Err(OVER));
        let result = bench.audit(&plan);
        for index in 0..3 {
            let check = result.cell(0, bench.id(index)).unwrap().chosen();
            assert_eq!(check.stock, Stock::Unknown(OVER));
            assert_eq!(check.tier(), None);
        }
        assert_eq!(result.best_tier(0), None);
        bench.load(&plan);
        assert_eq!(bench.app.doctrine_reply(), None);

        // Four modules fill the four slots, and the same stock is Ready.
        let (mut bench, plan) = self::bench(&lows(4));
        bench.hold(0, MODULE, 3);
        let result = bench.audit(&plan);
        let check = result.cell(0, bench.id(0)).unwrap().chosen();
        assert_eq!(check.stock, Stock::Ready { station: JITA });

        // A hull whose slots come from subsystems cannot be confirmed here.
        let loki = pack("[Loki, Fleet]\n");
        assert_eq!(
            recipe(&loki.roles[0].fits[0].fit, &types),
            Err(SUBSYSTEM_LAYOUT)
        );
    }

    #[test]
    fn fleet_fit_check_loaded_charge_without_a_quantity_is_never_ready() {
        let loaded = PACK.replace(
            "Damage Control II",
            "Damage Control II\n125mm Gatling AutoCannon I, EMP S",
        );
        let types = FittingTypes::shared_bundled().unwrap();
        let (mut bench, plan) = bench(&loaded);
        assert_eq!(plan.unresolved_lines(), 0);
        let built = recipe(&plan.roles[0].fits[0].fit, &types).unwrap();
        // The charge is part of the recipe at one per loaded module.
        assert!(built.unstated_charges);
        assert_eq!(
            built.per_copy,
            BTreeMap::from([(AMMO, 1), (GUN, 1), (RIFTER, 1), (MODULE, 1)])
        );
        // Pilot one holds the hull, both modules and plenty of the charge:
        // how many rounds the fit wants is not stated, so not Ready.
        bench.hold(0, GUN, 1);
        bench.hold(0, AMMO, 5_000);
        // Pilot three holds everything but the charge.
        bench.hold(2, GUN, 1);
        let result = bench.audit(&plan);
        let full = result.cell(0, bench.id(0)).unwrap().chosen();
        assert_eq!(full.stock, Stock::Unknown(UNSTATED_CHARGES));
        assert_eq!(full.tier(), None);
        let Stock::Missing {
            multibuy,
            units,
            charge_floor,
            ..
        } = &result.cell(0, bench.id(2)).unwrap().chosen().stock
        else {
            panic!("a pilot without the charge has a certain shortfall");
        };
        assert_eq!(
            (multibuy.as_str(), *units, *charge_floor),
            ("EMP S x1", 1, true)
        );
        assert_eq!(result.count(Some(ReadinessTier::Ready)), 0);

        // A stated quantity is counted exactly: short is Missing, full is
        // Ready.
        let stated = PACK.replace(
            "Damage Control II",
            "Damage Control II\n125mm Gatling AutoCannon I\nEMP S x200",
        );
        let (mut bench, plan) = self::bench(&stated);
        bench.hold(0, GUN, 1);
        bench.hold(0, AMMO, 199);
        let short = bench.audit(&plan);
        assert!(matches!(
            &short.cell(0, bench.id(0)).unwrap().chosen().stock,
            Stock::Missing { multibuy, charge_floor: false, .. } if multibuy == "EMP S x1"
        ));
        bench.hold(0, AMMO, 1);
        let result = bench.audit(&plan);
        let check = result.cell(0, bench.id(0)).unwrap().chosen();
        assert_eq!(check.stock, Stock::Ready { station: JITA });
        assert_eq!(check.tier(), Some(ReadinessTier::Ready));
    }

    #[test]
    fn fleet_fit_check_cached_result_is_not_current_after_coverage_expires() {
        let (mut bench, plan) = bench(PACK);
        bench.go_live(false);
        bench.load(&plan);
        let now = bench.now();
        // The panel is closed: nothing recomputes the cached result.
        assert!(!bench.app.doctrine.open);
        let (_, cached) = bench.app.doctrine_current().unwrap();
        assert_eq!(cached.count(Some(ReadinessTier::Ready)), 1);
        let reply = bench.app.doctrine_reply().unwrap();
        assert_eq!(reply.readiness_tier, ReadinessTier::Ready);
        bench.app.doctrine.reply.consent = true;

        // Two minutes later the reads have expired. The cached Ready count
        // is still in memory, and is neither shown nor shared.
        bench.app.scout.clock = Some(now + 120);
        assert!(bench.app.doctrine.current().is_some());
        assert!(bench.app.doctrine_current().is_none());
        assert_eq!(bench.app.doctrine_reply(), None);
        assert!(!bench.app.doctrine.reply.consent);
        let fresh = bench.audit(&plan);
        assert_eq!(fresh.count(None), 3);

        // An unexpired result still stops being current after five minutes.
        bench.app.scout.clock = Some(now);
        assert!(bench.app.doctrine_current().is_some());
        for record in bench.app.coverage.records.values_mut() {
            record.expires_at = Some(now + 3_600);
        }
        bench.load(&plan);
        bench.app.scout.clock = Some(now + MAX_AUDIT_AGE_SECS - 1);
        assert!(bench.app.doctrine_current().is_some());
        bench.app.scout.clock = Some(now + MAX_AUDIT_AGE_SECS);
        assert!(bench.app.doctrine_current().is_none());
        // A read that lands, or a pilot change, also ends it.
        bench.app.scout.clock = Some(now);
        let id = bench.id(1);
        bench
            .app
            .coverage
            .records
            .get_mut(&(id, Source::Assets))
            .unwrap()
            .observed_at = Some(now - 1);
        assert!(bench.app.doctrine_current().is_none());
    }

    #[test]
    fn fleet_fit_check_same_length_reservation_edit_invalidates_the_result() {
        let (mut bench, plan) = bench(PACK);
        let pilot = bench.id(0);
        let claim = |kind| Reservation {
            plan: StationPlan {
                pilot,
                number: 1,
                destination: JITA,
                copies: 1,
                hull: SLASHER,
                per_copy: BTreeMap::from([(SLASHER, 1), (kind, 1)]),
                ..Default::default()
            },
            claims: BTreeMap::from([(
                StockKey {
                    kind,
                    owner: pilot,
                    station: JITA,
                },
                1,
            )]),
        };
        // Another plan holds a part this fit does not use.
        bench.app.station_ledger = Some(vec![claim(AMMO)]);
        bench.load(&plan);
        let (_, cached) = bench.app.doctrine_current().unwrap();
        assert_eq!(cached.best_tier(0), Some(ReadinessTier::Ready));
        assert_eq!(
            bench.app.doctrine_reply().unwrap().readiness_tier,
            ReadinessTier::Ready
        );
        // The same one reservation now holds the pilot's only module.
        bench.app.station_ledger = Some(vec![claim(MODULE)]);
        assert_eq!(bench.app.station_ledger.as_ref().unwrap().len(), 1);
        assert!(bench.app.doctrine_current().is_none());
        assert_eq!(bench.app.doctrine_reply(), None);
        let fresh = bench.audit(&plan);
        assert_ne!(fresh.evidence, cached_evidence(&bench));
        assert_eq!(
            fresh.cell(0, pilot).unwrap().chosen().tier(),
            Some(ReadinessTier::MissingStock)
        );
        // Every field of a reservation counts, not only how many there are.
        let base = evidence(&bench.app, bench.now());
        let mut edits: Vec<Reservation> = Vec::new();
        for edit in 0..5 {
            let mut held = claim(MODULE);
            match edit {
                0 => held.plan.copies = 2,
                1 => held.plan.destination = AMARR,
                2 => *held.claims.values_mut().next().unwrap() = 2,
                3 => drop(held.plan.protected.insert(MODULE, 1)),
                _ => held.plan.number = 2,
            }
            edits.push(held);
        }
        for held in edits {
            bench.app.station_ledger = Some(vec![held]);
            assert_ne!(evidence(&bench.app, bench.now()), base);
        }
    }

    fn cached_evidence(bench: &Bench) -> u64 {
        bench.app.doctrine.audit.as_deref().unwrap().evidence
    }

    #[test]
    fn fleet_fit_check_removed_pilot_and_mode_switch_drop_private_results() {
        let (bench, plan) = bench(PACK);
        let removed = bench.id(2);
        let audit = bench.audit(&plan);
        let mut app = bench.app;
        app.doctrine.audit = Some(Arc::new(audit));
        app.doctrine.pack = Some(Arc::new(plan));
        app.doctrine.secret = Some(SECRET);
        app.doctrine.reply.role = Some("Tackle".into());
        assert!(app.doctrine_reply().is_some());
        app.doctrine.reply.consent = true;
        app.remove_character(removed);
        assert!(app.doctrine.audit.is_none() && app.doctrine.pilots.is_empty());
        assert!(!app.doctrine.reply.consent && app.doctrine.reply.issued.is_none());
        assert_eq!(app.doctrine.action, Some(Action::Recheck));
        assert!(app.doctrine.pack.is_some());
        app.clear_for_demo_exit();
        assert!(app.doctrine.pack.is_none() && app.doctrine.secret.is_none());
        assert!(app.doctrine.organizer.tally.plan().is_none());
    }
}
