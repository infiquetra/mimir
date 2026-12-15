//! Doctrine self-check (#696). One loaded pack is audited against every
//! linked pilot from data already on this machine: station stock (#682) and
//! skill timelines (#683). Nothing here sends anything anywhere. The only
//! text that can leave is a reply token the pilot previews and copies.
use super::{
    basket::HUBS,
    fit_training::{FitTraining, PilotSnapshot},
    state::AppState,
    station::StationEditor,
};
use crate::{
    fitting::{
        doctrine::{DoctrinePack, PackError, ReadinessTier, ReplyToken, Tally},
        dogma_catalogue::DogmaCatalogue,
        eft::ImportedFitting,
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

/// Units one copy of a fit consumes. A loaded charge has no stack quantity
/// in EFT, so it is checked for skills but not counted as stock.
pub fn parts(fit: &ImportedFitting) -> Option<BTreeMap<i64, i64>> {
    let mut parts = BTreeMap::from([(fit.ship_type_id, 1_i64)]);
    for item in &fit.items {
        if item.type_id <= 0 || item.quantity <= 0 {
            return None;
        }
        let count = parts.entry(item.type_id).or_default();
        *count = count.checked_add(item.quantity)?;
    }
    (fit.ship_type_id > 0).then_some(parts)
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
        for id in parts(&fit.fit).unwrap_or_default().into_keys() {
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

fn whole_fit(names: &NameResolver, parts: &BTreeMap<i64, i64>) -> Stock {
    let (multibuy, unlisted) = shortfall_block(names, parts);
    Stock::Missing {
        station: None,
        units: parts.values().fold(0, |sum, n| sum.saturating_add(*n)),
        lines: parts.len(),
        multibuy,
        unlisted,
    }
}

fn stock_at(
    app: &AppState,
    names: &NameResolver,
    pilot: i64,
    hull: i64,
    parts: &BTreeMap<i64, i64>,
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
    plan.hull = hull;
    plan.per_copy.clone_from(parts);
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
        Some(copies) if copies >= 1 => Stock::Ready { station },
        Some(_) => Stock::Missing {
            station: Some(station),
            units: report.missing_units(),
            lines: report.missing_lines(),
            unlisted: report.unresolved,
            multibuy: report.multibuy,
        },
        None => Stock::Unknown("Stock is incomplete · refresh assets"),
    }
}

fn stock(
    app: &AppState,
    names: &NameResolver,
    pilot: i64,
    fit: &ImportedFitting,
    staging: Staging,
    now: i64,
) -> Stock {
    if !fit.report.issues.is_empty() {
        return Stock::Unknown("Fit has lines that could not be resolved");
    }
    let Some(parts) = parts(fit) else {
        return Stock::Unknown("Fit quantities are not usable");
    };
    if !app.demo && !app.source_current(pilot, Source::Assets) {
        return Stock::Unknown("Stock is unverified · refresh assets");
    }
    let Some(pantry) = app.pantry.as_ready() else {
        return Stock::Unknown("Stock is unavailable · refresh assets");
    };
    match staging {
        Staging::Named(station) => {
            stock_at(app, names, pilot, fit.ship_type_id, &parts, station, now)
        }
        // Stock stations are indexed for every linked pilot. A named
        // station missing from that index holds nothing of theirs.
        Staging::Unlisted => {
            if pantry.observed.contains_key(&pilot) {
                whole_fit(names, &parts)
            } else {
                Stock::Unknown("Stock is unverified · refresh assets")
            }
        }
        Staging::PerPilot => {
            let mut hull_first = BTreeSet::new();
            let mut others = BTreeSet::new();
            for (key, &units) in &pantry.station_stock.units {
                if key.owner == pilot && units > 0 && parts.contains_key(&key.kind) {
                    if key.kind == fit.ship_type_id {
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
                let found = stock_at(app, names, pilot, fit.ship_type_id, &parts, station, now);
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
                None if pantry.observed.contains_key(&pilot) => whole_fit(names, &parts),
                None => Stock::Unknown("Stock is unverified · refresh assets"),
            }
        }
    }
}

fn skills(
    app: &AppState,
    sde: &Sde,
    needs: &FitRequirements,
    pilot: i64,
    data: Option<&PilotSnapshot>,
) -> Skills {
    if !needs.gaps.is_empty() {
        return Skills::Unknown("Fit needs an item or skill that could not be resolved".into());
    }
    if !app.demo && !app.source_current(pilot, Source::Skills) {
        return Skills::Unknown("Skills are unverified · refresh pilots".into());
    }
    let now = app.now_utc();
    let timeline = fit_timeline(
        sde,
        &needs.entries,
        PilotTraining {
            skills: data.and_then(|p| p.skills.as_ref()),
            queue: data.and_then(|p| p.queue.as_deref()),
            attributes: data.and_then(|p| p.attributes.as_ref()),
            // Trained-but-inactive levels are caught from the skill sheet
            // itself. Only the estimate for untrained levels assumes the
            // clone may train them, which the view discloses.
            eligible: Some(true),
        },
        now,
    );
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

/// Check every role and permitted hull against every linked pilot.
pub fn audit(
    app: &AppState,
    pack: &DoctrinePack,
    pilots: &BTreeMap<i64, PilotSnapshot>,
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
        let needs: Vec<FitRequirements> = role
            .fits
            .iter()
            .map(|entry| {
                let saved = entry.fit.to_character_fitting();
                FitTraining::for_fit(&role.name, &saved, Some(&entry.fit), sde, dogma).requirements
            })
            .collect();
        for &pilot in &roster {
            let fits: Vec<FitCheck> = role
                .fits
                .iter()
                .zip(&needs)
                .map(|(entry, needs)| FitCheck {
                    stock: stock(app, &names, pilot, &entry.fit, staging, now),
                    skills: skills(app, sde, needs, pilot, pilots.get(&pilot)),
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
        staging,
        pilots: roster,
        cells,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Check,
    Recheck,
    Clear,
    Pin,
    SavePlan,
}

/// Write the pinned plan beside the app's data as a new private file. An
/// existing file is never replaced and a destination link is never followed.
pub fn save_plan(folder: &std::path::Path, pack: &DoctrinePack) -> Result<String, &'static str> {
    use std::io::Write;
    const REFUSED: &str = "Could not write the plan file.";
    let name = pack.plan_file_name();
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
    builder.create(folder).map_err(|_| REFUSED)?;
    let mut file = options
        .open(folder.join(&name))
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => "This revision is already saved.",
            _ => REFUSED,
        })?;
    file.write_all(pack.plan_text().as_bytes())
        .map_err(|_| REFUSED)?;
    tracing::debug!("[CORP] doctrine plan file saved");
    Ok(name)
}

/// The random local secret behind reply keys. Never shown or logged.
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
    /// Set by the pilot after reading the preview. Any change to what
    /// would be copied clears it.
    pub consent: bool,
    pub(crate) shown: String,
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
    pub pilots: BTreeMap<i64, PilotSnapshot>,
    pub action: Option<Action>,
    pub loading: bool,
    pub notice: Option<String>,
    pub selected: Option<(usize, i64)>,
    pub reply: ReplyDraft,
    pub organizer: Organizer,
    pub secret: Option<Secret>,
    pub(crate) pending: Option<Slot>,
    pub(crate) inputs: u64,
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
        let organizer = std::mem::take(&mut self.organizer);
        let secret = self.secret;
        *self = Self {
            open: self.open,
            organizer,
            secret,
            ..Default::default()
        };
    }

    /// A removed pilot's skills and results must not outlive the pilot.
    pub fn forget_pilots(&mut self) {
        self.pilots.clear();
        self.audit = None;
        self.selected = None;
        self.pending = None;
        self.loading = false;
        self.reply.consent = false;
        if self.pack.is_some() {
            self.action = Some(Action::Recheck);
        }
    }

    pub fn busy(&self) -> bool {
        self.action.is_some() || self.loading
    }

    /// The audit, if it belongs to the loaded pack revision.
    pub fn current(&self) -> Option<(&DoctrinePack, &Audit)> {
        let pack = self.pack.as_deref()?;
        let audit = self.audit.as_deref()?;
        (audit.revision == pack.revision).then_some((pack, audit))
    }

    /// The reply that would be copied right now. Built from the plan, the
    /// chosen role, one tier and the local secret, and nothing else.
    pub fn reply_token(&self, now: i64) -> Option<ReplyToken> {
        let (pack, audit) = self.current()?;
        let role = self.reply.role.as_deref()?;
        let index = pack.roles.iter().position(|r| r.name == role)?;
        let tier = if self.reply.withdraw {
            ReadinessTier::Withdrawn
        } else {
            audit.best_tier(index)?
        };
        ReplyToken::issue(pack, role, tier, &self.secret?.0, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::state::LoadState,
        esi::models::{CharacterAttributes, CharacterSkills, Skill},
        fitting::{doctrine::Rejection, dogma_catalogue::shared_bundled_dogma},
        pantry::{indexer::PantryItem, PantrySnapshot},
        skills::training::cumulative_sp,
        storage::repositories::CharacterRow,
    };

    const JITA: i64 = 60003760;
    const AMARR: i64 = 60008494;
    const RIFTER: i64 = 587;
    const SLASHER: i64 = 585;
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
        pilots: BTreeMap<i64, PilotSnapshot>,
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
        (
            Bench {
                app,
                sde,
                dogma,
                types,
                names,
                pilots,
            },
            plan,
        )
    }

    impl Bench {
        fn audit(&self, plan: &DoctrinePack) -> Audit {
            audit(
                &self.app,
                plan,
                &self.pilots,
                &self.sde,
                &self.dogma,
                &self.types,
                &self.names,
            )
        }
        fn id(&self, index: usize) -> i64 {
            self.app.characters[index].character_id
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
        bench.pilots.get_mut(&id).unwrap().skills = None;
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
            let found = skills(&bench.app, &bench.sde, &needs, id, bench.pilots.get(&id));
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
        assert!(state.reply_token(0).is_none());
        state.reply.withdraw = true;
        assert!(state.reply_token(0).is_some());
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
            texts.push(state.reply_token(now).unwrap().render());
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
        for text in [
            PACK.replace("Damage Control II", "Damage Control I"),
            "# Role: Tackle x0\n[Rifter, Tackle]".to_string(),
            "not a pack".to_string(),
        ] {
            state.paste.clone_from(&text);
            assert!(state.import(&types).is_err());
            assert!(Arc::ptr_eq(state.pack.as_ref().unwrap(), &held));
            assert_eq!(state.selected, Some((0, 1)));
            assert_eq!(state.paste, text);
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
        assert_eq!(
            save_plan(&target, &plan),
            Err("This revision is already saved.")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(target.join(&name)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn fleet_fit_check_removed_pilot_and_mode_switch_drop_private_results() {
        let (bench, plan) = bench(PACK);
        let removed = bench.id(2);
        let audit = bench.audit(&plan);
        let mut app = bench.app;
        app.doctrine.pilots = bench.pilots;
        app.doctrine.audit = Some(Arc::new(audit));
        app.doctrine.pack = Some(Arc::new(plan));
        app.doctrine.secret = Some(SECRET);
        app.doctrine.reply.consent = true;
        app.remove_character(removed);
        assert!(app.doctrine.audit.is_none() && app.doctrine.pilots.is_empty());
        assert!(!app.doctrine.reply.consent);
        assert_eq!(app.doctrine.action, Some(Action::Recheck));
        assert!(app.doctrine.pack.is_some());
        app.clear_for_demo_exit();
        assert!(app.doctrine.pack.is_none() && app.doctrine.secret.is_none());
        assert!(app.doctrine.organizer.tally.plan().is_none());
    }
}
