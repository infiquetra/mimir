//! Settings model for the portable archive (#704).
//!
//! The view records what the pilot asked for and the shell runs it within the
//! same frame. There is no worker, so no export or restore can be in flight
//! while demo mode is switched. Demo mode runs against two stores held in
//! memory and never reads or writes a file.
//!
//! Storage is held only while it is read or written. A file is read, written
//! and synced with storage released. What a list or an opened archive shows
//! belongs to the pilots and sign-ins it was read under: when those change it
//! is dropped, and an export reads storage again before it writes anything.

use crate::fitting::variants::Portable as PortableVariant;
use crate::fitting::DogmaCatalogue;
use crate::names::{sde::Sde, FittingTypes};
use crate::skills::plans::{PortablePlan, SkillPlanEntry};
use crate::storage::portable_archive::{
    self as archive, alias, Content, Destination, Fate, Files, Inventory, PortableGoal, Preview,
    Receipt, Refusal, Rejection, Selection, Target,
};
use crate::storage::repositories::{self, CharacterRow, TokenMetaRow};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Read what can be exported.
    List,
    /// Write the ticked items to the chosen file.
    Write,
    /// Read and check the chosen archive file.
    Open,
    /// Work out what a restore would do with the current pilot choices.
    Preview,
    /// Restore exactly what the preview showed.
    Restore,
    /// Put the opened archive away without restoring it.
    Close,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Export,
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub good: bool,
}

fn good(text: impl Into<String>) -> Option<Notice> {
    Some(Notice {
        text: text.into(),
        good: true,
    })
}

fn bad(text: impl Into<String>) -> Option<Notice> {
    Some(Notice {
        text: text.into(),
        good: false,
    })
}

/// One item as the view shows it. No number in it identifies a pilot or a
/// game type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The item's name as typed. It travels exactly as shown.
    pub title: String,
    /// What the item holds, including any other text that travels with it.
    pub detail: String,
    /// Local pilot names on export. Archive positions on restore.
    pub pilots: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    pub plans: Vec<Row>,
    pub variants: Vec<Row>,
    pub goals: Vec<Row>,
}

/// What can be exported, as read from storage when the pilot asked.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listing {
    pub inventory: Inventory,
    pub rows: Rows,
    pub selection: Selection,
}

impl Listing {
    pub fn total(&self) -> usize {
        self.rows.plans.len() + self.rows.variants.len() + self.rows.goals.len()
    }

    pub fn select_all(&mut self) {
        self.selection = Selection {
            plans: (0..self.rows.plans.len()).collect(),
            variants: (0..self.rows.variants.len()).collect(),
            goals: (0..self.rows.goals.len()).collect(),
        };
    }

    /// The local pilot names behind each archive position for the current
    /// ticks, in position order. Shown so the pilot sees what replaces what.
    pub fn replaced(&self, pilots: &[CharacterRow]) -> Vec<(String, String)> {
        archive::pilots_of(&self.inventory, &self.selection)
            .iter()
            .enumerate()
            .map(|(position, &id)| (pilot_name(pilots, id), alias(position)))
            .collect()
    }
}

/// An archive that passed every check, waiting for the pilot's choices.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Opened {
    pub content: Content,
    pub rows: Rows,
    /// One choice per archive pilot. Every one starts unset.
    pub mapping: Vec<Target>,
    pub preview: Option<Preview>,
    pub problem: Option<String>,
}

impl Opened {
    pub fn ready(&self) -> bool {
        !self.mapping.contains(&Target::Unset)
    }

    /// What one archive pilot brings, for the mapping row.
    pub fn brings(&self, position: usize) -> String {
        let content = &self.content;
        let plans = content
            .skill_plans
            .iter()
            .filter(|plan| plan.pilot == position);
        let variants = content.fit_variants.iter().filter(|v| v.pilot == position);
        let goals = content
            .session_goals
            .iter()
            .filter(|goal| goal.owner == position || goal.pilots.contains_key(&position));
        [
            (plans.count(), "skill plan"),
            (variants.count(), "fit variant"),
            (goals.count(), "session goal"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, noun)| counted(count, noun))
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

/// Two stores that exist only in memory: the demo installation and a second,
/// nearly empty one to restore into. `file` stands in for the archive file.
#[derive(Debug)]
pub struct Demo {
    pub here: Connection,
    pub fresh: Connection,
    pub file: Option<Vec<u8>>,
}

/// Each pilot in the roster, and whether the game has refused them access to
/// something. A list or an opened archive is only good for the roster and
/// sign-ins it was read under.
pub type Access = Vec<(i64, bool)>;

#[derive(Debug, Default)]
pub struct Porter {
    pub action: Option<Action>,
    pub tab: Tab,
    pub listing: Option<Listing>,
    pub export_path: String,
    pub export_notice: Option<Notice>,
    pub restore_path: String,
    pub opened: Option<Opened>,
    pub restore_notice: Option<Notice>,
    pub demo: Option<Demo>,
    access: Option<Access>,
}

/// The destination's game data and pilots for one run.
pub struct Env<'a> {
    pub pilots: &'a [CharacterRow],
    pub sde: &'a Sde,
    pub types: Option<&'a FittingTypes>,
    pub dogma: Option<&'a DogmaCatalogue>,
    pub now: DateTime<Utc>,
    /// Expands a leading `~/` in a typed path. Unused in demo mode.
    pub home: Option<&'a Path>,
    /// Pilots whose skill queue the game refused during this run.
    pub queue_refused: &'a BTreeSet<i64>,
    /// Where archive files are read and written. Unused in demo mode.
    pub files: &'a dyn Files,
}

impl Destination for Env<'_> {
    fn skill(&self, id: i64) -> bool {
        self.sde.contains(id)
    }

    fn item(&self, id: i64) -> bool {
        self.types
            .is_some_and(|types| types.lookup_by_id(id).is_some())
            || self
                .dogma
                .is_some_and(|dogma| dogma.type_by_id(id).is_some())
    }

    fn roll_attribute(&self, module: i64, attribute: i64) -> bool {
        self.dogma.is_some_and(|dogma| {
            dogma
                .type_by_id(module)
                .is_some_and(|row| row.category_id == 7)
                && dogma.attribute(module, attribute).is_some()
        })
    }

    fn queue_refused(&self, pilot: i64) -> bool {
        self.queue_refused.contains(&pilot)
    }
}

pub fn counted(count: usize, noun: &str) -> String {
    match count {
        1 => format!("1 {noun}"),
        count => format!("{count} {noun}s"),
    }
}

fn pilot_name(pilots: &[CharacterRow], id: i64) -> String {
    pilots
        .iter()
        .find(|pilot| pilot.character_id == id)
        .map(|pilot| pilot.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Unnamed pilot".to_string())
}

impl Env<'_> {
    fn item_name(&self, id: i64) -> String {
        self.types
            .and_then(|types| types.lookup_by_id(id))
            .map(|row| row.name.clone())
            .unwrap_or_else(|| "Unknown Item".to_string())
    }

    fn plan_row(&self, plan: &PortablePlan, pilots: String) -> Row {
        Row {
            title: plan.name.clone(),
            detail: counted(plan.entries.len(), "skill"),
            pilots,
        }
    }

    /// A variant carries two more pieces of text besides its name: the name
    /// of the fit it was made from and the game data release. Both are shown
    /// in full, so nothing typed leaves or arrives unseen.
    fn variant_row(&self, variant: &PortableVariant, pilots: String) -> Row {
        let rolled = variant
            .slots
            .values()
            .filter(|slot| slot.roll.is_some())
            .count();
        let mut detail = format!(
            "{} · {}",
            self.item_name(variant.ship),
            counted(variant.slots.len(), "slot")
        );
        if rolled > 0 {
            detail.push_str(&format!(" · {rolled} rolled"));
        }
        if !variant.fit_name.is_empty() {
            detail.push_str(&format!(" · from fit {}", variant.fit_name));
        }
        if !variant.revision.is_empty() {
            detail.push_str(&format!(" · game data {}", variant.revision));
        }
        Row {
            title: variant.name.clone(),
            detail,
            pilots,
        }
    }

    fn goal_row(&self, hull: i64, parts: usize, station: i64, pilots: String) -> Row {
        let hub = super::session::hub(station)
            .map(|hub| hub.system)
            .unwrap_or("Unknown Location");
        Row {
            title: format!("{} session goal", self.item_name(hull)),
            detail: format!("{} · {hub}", counted(parts, "item type")),
            pilots,
        }
    }

    fn export_rows(&self, inventory: &Inventory) -> Rows {
        let name = |id: i64| pilot_name(self.pilots, id);
        Rows {
            plans: inventory
                .plans
                .iter()
                .map(|(pilot, plan)| self.plan_row(plan, name(*pilot)))
                .collect(),
            variants: inventory
                .variants
                .iter()
                .map(|(pilot, variant)| self.variant_row(variant, name(*pilot)))
                .collect(),
            goals: inventory
                .goals
                .iter()
                .map(|(owner, goal)| {
                    let members = goal.pilots.keys().map(|&id| name(id)).collect();
                    let pilots = goal_pilots(name(*owner), members);
                    self.goal_row(goal.hull, goal.parts.len(), goal.station, pilots)
                })
                .collect(),
        }
    }

    fn restore_rows(&self, content: &Content) -> Rows {
        Rows {
            plans: content
                .skill_plans
                .iter()
                .map(|plan| self.plan_row(&plan.item, alias(plan.pilot)))
                .collect(),
            variants: content
                .fit_variants
                .iter()
                .map(|variant| self.variant_row(&variant.item, alias(variant.pilot)))
                .collect(),
            goals: content
                .session_goals
                .iter()
                .map(|goal: &PortableGoal| {
                    let members = goal.pilots.keys().map(|&p| alias(p)).collect();
                    let pilots = goal_pilots(alias(goal.owner), members);
                    self.goal_row(goal.hull, goal.parts.len(), goal.station, pilots)
                })
                .collect(),
        }
    }
}

/// Who a session goal involves. The pilot who saved it owns it and need not
/// be one of the pilots it compares, so the owner is named apart from them
/// unless the goal is the owner's alone.
pub(crate) fn goal_pilots(owner: String, members: Vec<String>) -> String {
    if members == [owner.clone()] {
        return owner;
    }
    format!("Owner {owner} · pilots {}", members.join(", "))
}

/// The words shown beside one item once a restore has been previewed.
pub fn fate_text(fate: &Fate) -> String {
    match fate {
        Fate::Add => "Will be added".to_string(),
        Fate::Rename(name) => format!("Name in use · will be added as {name}"),
        Fate::Duplicate => "Already here".to_string(),
        Fate::HeldBack => "Held back · not in this game data".to_string(),
        Fate::Skipped => "Skipped with its pilot".to_string(),
    }
}

/// One line that counts every outcome of a preview.
pub fn summary(preview: &Preview) -> String {
    let count = |want: fn(&Fate) -> bool| preview.all().filter(|fate| want(fate)).count();
    [
        (count(|f| matches!(f, Fate::Add)), "to add"),
        (
            count(|f| matches!(f, Fate::Rename(_))),
            "to add under a new name",
        ),
        (count(|f| matches!(f, Fate::Duplicate)), "already here"),
        (count(|f| matches!(f, Fate::HeldBack)), "held back"),
        (count(|f| matches!(f, Fate::Skipped)), "skipped"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| format!("{count} {what}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

const DEMO_SCOPES: &str =
    "publicData esi-skills.read_skills.v1 esi-skills.read_skillqueue.v1 esi-assets.read_assets.v1";

impl Demo {
    /// Sample plans for the first two demo pilots. Every row is invented and
    /// lives in memory only.
    fn new(pilots: &[CharacterRow]) -> Option<Self> {
        use crate::app::session::{Checkpoint, Goal};
        let (first, second) = (pilots.first()?, pilots.get(1));
        let open = || -> Option<Connection> {
            let conn = crate::storage::db::open_in_memory().ok()?;
            for pilot in pilots {
                repositories::upsert_character(&conn, pilot).ok()?;
                let meta = TokenMetaRow {
                    character_id: pilot.character_id,
                    scopes: DEMO_SCOPES.to_string(),
                    ..Default::default()
                };
                repositories::set_token_meta(&conn, &meta).ok()?;
            }
            Some(conn)
        };
        let plan = |conn: &Connection,
                    owner: i64,
                    name: &str,
                    text: &str,
                    day: u8,
                    levels: &[(i64, i32)]| {
            let stamp = format!("2026-11-{day:02}T12:00:00+00:00");
            let entries: Vec<SkillPlanEntry> = levels
                .iter()
                .map(|&(skill_id, target_level)| SkillPlanEntry {
                    skill_id,
                    target_level,
                })
                .collect();
            let id = repositories::create_skill_plan(conn, owner, name, text, &stamp).ok()?;
            repositories::replace_skill_plan_entries(conn, owner, id, &entries, &stamp).ok()
        };
        let (here, fresh) = (open()?, open()?);
        let owner = first.character_id;
        plan(
            &here,
            owner,
            "Frigate gunnery",
            "Small guns first",
            20,
            &[(3300, 5), (3392, 3)],
        )?;
        plan(
            &here,
            owner,
            "Tackle basics",
            "",
            22,
            &[(3449, 4), (3300, 2)],
        )?;
        let variant = PortableVariant {
            name: "Rifter long web".to_string(),
            revision: String::new(),
            fit_name: "Rifter fleet".to_string(),
            ship: 587,
            items: [("HiSlot0", 484), ("MedSlot0", 526)]
                .map(|(flag, type_id)| crate::fitting::variants::PortableItem {
                    flag: flag.to_string(),
                    type_id,
                    quantity: 1,
                })
                .to_vec(),
            baseline_charges: BTreeMap::new(),
            slots: [("HiSlot0", 484, None), ("MedSlot0", 526, Some(13_500.0))]
                .into_iter()
                .map(|(flag, type_id, range)| {
                    let roll = range.map(|range| crate::fitting::variants::PortableRoll {
                        attributes: BTreeMap::from([(54, range)]),
                        public_item: false,
                    });
                    let slot = crate::fitting::variants::PortableSlot {
                        type_id,
                        state: crate::fitting::ModuleState::Online,
                        charge: None,
                        roll,
                    };
                    (flag.to_string(), slot)
                })
                .collect(),
            implant: None,
        };
        let variant = crate::fitting::variants::Variant::from_portable(&variant)?;
        repositories::variants::save(&here, owner, None, &variant).ok()?;
        if let Some(second) = second {
            let other = second.character_id;
            plan(&here, other, "Hauler basics", "", 24, &[(3392, 4)])?;
            let goal = Goal {
                hull: 587,
                parts: BTreeMap::from([(587, 1), (484, 3)]),
                pilots: BTreeMap::from([(owner, Default::default()), (other, Default::default())]),
                station: 60003760,
                budget: 120,
                preparation: 45,
                ..Default::default()
            };
            let checkpoint = Checkpoint {
                basis: goal
                    .pilots
                    .keys()
                    .map(|&id| (id, Default::default()))
                    .collect(),
                at: 1,
                goal,
            };
            let members: BTreeSet<i64> = [owner, other].into();
            let payload = serde_json::to_string(&checkpoint).ok()?;
            crate::storage::session::save(&here, owner, &members, &payload, None).ok()?;
        }
        // The second store already holds a different plan under one of the names.
        plan(
            &fresh,
            owner,
            "Tackle basics",
            "Older copy",
            2,
            &[(3449, 2)],
        )?;
        tracing::debug!("[DEMO] portable archive demo stores seeded in memory");
        Some(Self {
            here,
            fresh,
            file: None,
        })
    }
}

/// Where archive bytes go and come from for one run.
enum Medium<'a> {
    Disk,
    Memory(&'a mut Option<Vec<u8>>),
}

/// Storage for one run. Live storage is shared with the rest of the app, so
/// it is held only for the length of one read or one transaction.
#[derive(Clone, Copy)]
enum Store<'a> {
    Live(&'a Mutex<Connection>),
    Memory(&'a Connection),
}

impl Store<'_> {
    /// `None` when live storage cannot be reached.
    fn with<R>(&self, work: impl FnOnce(&Connection) -> R) -> Option<R> {
        match self {
            Self::Memory(conn) => Some(work(conn)),
            Self::Live(shared) => shared.lock().ok().map(|conn| work(&conn)),
        }
    }
}

const UNAVAILABLE: &str = "Vardis storage is not available. Nothing was changed.";

impl Porter {
    /// Whether anything read from storage or from a file is being shown.
    pub fn holding(&self) -> bool {
        self.listing.is_some() || self.opened.is_some()
    }

    /// Drop everything read from storage or from a file, and anything asked
    /// for but not yet run. Called when a pilot is removed.
    pub fn forget(&mut self) {
        let held = self.holding();
        self.action = None;
        self.listing = None;
        self.opened = None;
        self.export_notice = None;
        self.restore_notice = None;
        if held {
            tracing::debug!("[UI] portable archive list and opened archive dropped");
            let notice = bad("Your pilots or their sign-ins changed. Start again.");
            match self.tab {
                Tab::Export => self.export_notice = notice,
                Tab::Restore => self.restore_notice = notice,
            }
        }
    }

    /// Record the roster and its sign-ins as they are this frame. Whatever
    /// is being shown was read under the last ones recorded. If they differ
    /// it is dropped, together with any request made against it.
    pub fn observe(&mut self, access: Access) {
        if self.holding() && self.access.as_ref() != Some(&access) {
            self.forget();
        }
        self.access = Some(access);
    }

    /// Demo mode. Both stores and the archive itself stay in memory.
    pub fn drain_demo(&mut self, env: &Env<'_>) {
        if self.demo.is_none() {
            // Anything left from live mode is dropped with it.
            *self = Self {
                tab: self.tab,
                action: self.action.take(),
                demo: Demo::new(env.pilots),
                access: self.access.take(),
                ..Default::default()
            };
        }
        // Take the stores only when there is work, so an idle frame keeps them.
        let Some(action) = self.action.take() else {
            return;
        };
        let Some(mut demo) = self.demo.take() else {
            return;
        };
        self.step(
            action,
            Store::Memory(&demo.here),
            Store::Memory(&demo.fresh),
            env,
            Medium::Memory(&mut demo.file),
        );
        self.demo = Some(demo);
    }

    /// Live mode. Returns what a restore added so the shell can reload the
    /// lists that show it. `storage` is locked only inside each step that
    /// reads or writes it, never across a file read, write or sync.
    pub fn drain_live(&mut self, storage: &Mutex<Connection>, env: &Env<'_>) -> Option<Receipt> {
        if self.demo.is_some() {
            // Demo stores and anything read from them never meet live storage.
            *self = Self {
                tab: self.tab,
                ..Default::default()
            };
            return None;
        }
        let action = self.action.take()?;
        let storage = Store::Live(storage);
        self.step(action, storage, storage, env, Medium::Disk)
    }

    /// Live storage could not be reached. Drop the request and say so.
    pub fn unavailable(&mut self) {
        if self.action.take().is_none() {
            return;
        }
        self.say_unavailable();
    }

    fn say_unavailable(&mut self) {
        match self.tab {
            Tab::Export => self.export_notice = bad(UNAVAILABLE),
            Tab::Restore => self.restore_notice = bad(UNAVAILABLE),
        }
    }

    fn step(
        &mut self,
        action: Action,
        source: Store<'_>,
        destination: Store<'_>,
        env: &Env<'_>,
        medium: Medium<'_>,
    ) -> Option<Receipt> {
        match action {
            Action::List => self.list(source, env),
            Action::Write => self.write(source, env, medium),
            Action::Open => self.open(env, medium),
            Action::Preview => self.preview(destination, env),
            Action::Restore => return self.restore(destination, env),
            Action::Close => {
                self.opened = None;
                self.restore_notice = None;
            }
        }
        None
    }

    /// Read what the roster's pilots have saved. `None` means the read
    /// failed and the reason is already on screen.
    fn inventory(&mut self, source: Store<'_>, env: &Env<'_>) -> Option<Inventory> {
        let pilots: Vec<i64> = env.pilots.iter().map(|p| p.character_id).collect();
        match source.with(|conn| archive::inventory(conn, &pilots)) {
            Some(Ok(inventory)) => Some(inventory),
            Some(Err(error)) => {
                tracing::warn!("[DB] portable archive inventory failed: {error}");
                self.listing = None;
                self.export_notice = bad("Your saved items could not be read.");
                None
            }
            None => {
                self.listing = None;
                self.export_notice = bad(UNAVAILABLE);
                None
            }
        }
    }

    /// Show an inventory with nothing ticked.
    fn show(&mut self, inventory: Inventory, env: &Env<'_>) {
        let mut problems = Vec::new();
        if inventory.left_out > 0 {
            problems.push(format!(
                "{} could not be read and cannot be exported.",
                counted(inventory.left_out, "saved item")
            ));
        }
        if inventory.withheld > 0 {
            problems.push(format!(
                "{} must sign in again before their items can be exported.",
                counted(inventory.withheld, "pilot")
            ));
        }
        self.export_notice = (!problems.is_empty())
            .then(|| bad(problems.join(" ")))
            .flatten();
        self.listing = Some(Listing {
            rows: env.export_rows(&inventory),
            inventory,
            selection: Selection::default(),
        });
    }

    fn list(&mut self, source: Store<'_>, env: &Env<'_>) {
        self.export_notice = None;
        if let Some(inventory) = self.inventory(source, env) {
            self.show(inventory, env);
        }
    }

    fn write(&mut self, source: Store<'_>, env: &Env<'_>, medium: Medium<'_>) {
        let Some(selection) = self.listing.as_ref().map(|l| l.selection.clone()) else {
            return;
        };
        if selection.is_empty() {
            self.export_notice = bad("Tick at least one item to export.");
            return;
        }
        // The list on screen is only what storage held when it was read. A
        // pilot may have been removed or lost access since, and an item may
        // have been edited or deleted. Read again now, and write only if
        // nothing differs from what the pilot ticked against.
        let Some(current) = self.inventory(source, env) else {
            return;
        };
        if self.listing.as_ref().map(|l| &l.inventory) != Some(&current) {
            tracing::info!("[DB] portable archive write refused: storage changed since the list");
            self.show(current, env);
            self.export_notice = bad(
                "Your saved items or pilots changed since this list was read. \
                 Tick what you want again. Nothing was written.",
            );
            return;
        }
        let (content, _) = archive::compose(&current, &selection);
        let count = content.len();
        if let Some(reason) = archive::limit_reason(&content) {
            self.export_notice = bad(format!("{reason} Untick some items. Nothing was written."));
            return;
        }
        let bytes = match archive::encode(&content) {
            Ok(bytes) => bytes,
            Err(reason) => {
                tracing::warn!(?reason, "[DB] portable archive could not be encoded");
                self.export_notice = bad(match reason {
                    Rejection::TooLarge => {
                        "These items make a file larger than 4 MB. Untick some items. \
                         Nothing was written."
                    }
                    _ => "These items could not be written as an archive. Nothing was written.",
                });
                return;
            }
        };
        // Storage is not held from here on: writing and syncing a file can
        // take as long as the disk likes.
        self.export_notice = match medium {
            Medium::Memory(file) => {
                *file = Some(bytes);
                good(format!(
                    "Demo archive kept in memory · {}. No file was written.",
                    counted(count, "item")
                ))
            }
            Medium::Disk => {
                let written = archive::checked_path(&self.export_path, env.home)
                    .and_then(|path| env.files.write(&path, &bytes));
                match written {
                    Ok(()) => good(format!(
                        "Archive written · {}. Only you can read the file.",
                        counted(count, "item")
                    )),
                    Err(error) => bad(format!("{error} Nothing was written.")),
                }
            }
        };
    }

    /// Storage is not touched: an archive is read and checked on its own.
    fn open(&mut self, env: &Env<'_>, medium: Medium<'_>) {
        self.opened = None;
        let bytes = match medium {
            Medium::Memory(file) => file
                .clone()
                .ok_or_else(|| "Write a demo archive on the Export tab first.".to_string()),
            Medium::Disk => archive::checked_path(&self.restore_path, env.home)
                .and_then(|path| env.files.read(&path))
                .map_err(|error| error.to_string()),
        };
        self.open_bytes(bytes, env);
    }

    /// Check archive bytes and show them, or say why they were refused.
    pub fn open_bytes(&mut self, bytes: Result<Vec<u8>, String>, env: &Env<'_>) {
        self.opened = None;
        let content = bytes.and_then(|bytes| archive::decode(&bytes).map_err(|r| r.to_string()));
        match content {
            Ok(content) => {
                self.restore_notice = None;
                self.opened = Some(Opened {
                    rows: env.restore_rows(&content),
                    mapping: vec![Target::Unset; content.pilots.len()],
                    content,
                    preview: None,
                    problem: None,
                });
            }
            Err(reason) => {
                self.restore_notice = bad(format!("{reason} Nothing was restored."));
            }
        }
    }

    fn refusal(opened: &Opened, env: &Env<'_>, refusal: &Refusal) -> String {
        let chosen = |position: usize| match opened.mapping.get(position) {
            Some(Target::Pilot(id)) => pilot_name(env.pilots, *id),
            _ => alias(position),
        };
        match refusal {
            Refusal::Unmapped => "Choose a pilot or Skip for every archive pilot.".to_string(),
            Refusal::Shared => "Give each archive pilot a different pilot.".to_string(),
            Refusal::Unlinked(position) => {
                format!("{} is not signed in here.", chosen(*position))
            }
            Refusal::Revoked(position) => format!(
                "{}'s sign-in was revoked. Sign in again, choose another pilot or skip {}.",
                chosen(*position),
                alias(*position)
            ),
            Refusal::Unauthorized(position) => format!(
                "{}'s sign-in does not allow session goals. Choose another pilot or skip {}.",
                chosen(*position),
                alias(*position)
            ),
            Refusal::Invalid => Rejection::Contents.to_string(),
            Refusal::Changed => {
                "Your saved items changed since this preview. Check it again.".to_string()
            }
            Refusal::Storage(error) => {
                tracing::warn!("[DB] portable restore failed: {error}");
                "The restore failed. Nothing was changed.".to_string()
            }
        }
    }

    fn preview(&mut self, destination: Store<'_>, env: &Env<'_>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        opened.preview = None;
        opened.problem = None;
        let result =
            destination.with(|conn| archive::preview(conn, &opened.content, &opened.mapping, env));
        match result {
            Some(Ok(preview)) => opened.preview = Some(preview),
            Some(Err(refusal)) => opened.problem = Some(Self::refusal(opened, env, &refusal)),
            None => opened.problem = Some(UNAVAILABLE.to_string()),
        }
    }

    fn restore(&mut self, destination: Store<'_>, env: &Env<'_>) -> Option<Receipt> {
        let opened = self.opened.as_mut()?;
        let confirmed = opened.preview.take()?;
        let (content, mapping) = (&opened.content, &opened.mapping);
        // One hold on storage for the restore and, if it was refused as
        // stale, for the preview that replaces the stale one.
        let result = destination.with(|conn| {
            let done = archive::restore(conn, content, mapping, env, &confirmed, env.now);
            let again = match &done {
                Err(Refusal::Changed) => archive::preview(conn, content, mapping, env).ok(),
                _ => None,
            };
            (done, again)
        });
        match result {
            Some((Ok(receipt), _)) => {
                self.opened = None;
                self.restore_notice = good(format!(
                    "Restored {}. Nothing you already had was changed.",
                    counted(receipt.total(), "item")
                ));
                Some(receipt)
            }
            Some((Err(refusal), again)) => {
                opened.problem = Some(Self::refusal(opened, env, &refusal));
                // Show what the same choices mean against storage as it is now.
                opened.preview = again;
                None
            }
            None => {
                opened.problem = Some(UNAVAILABLE.to_string());
                None
            }
        }
    }
}
