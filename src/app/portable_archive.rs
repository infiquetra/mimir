//! Settings model for the portable archive (#704).
//!
//! The view records what the pilot asked for and the shell runs it within the
//! same frame. There is no worker, so no export or restore can be in flight
//! while demo mode is switched. Demo mode runs against two stores held in
//! memory and never reads or writes a file.

use crate::fitting::variants::Portable as PortableVariant;
use crate::fitting::DogmaCatalogue;
use crate::names::{sde::Sde, FittingTypes};
use crate::skills::plans::{PortablePlan, SkillPlanEntry};
use crate::storage::portable_archive::{
    self as archive, alias, Catalogue, Content, Fate, Inventory, PortableGoal, Preview, Receipt,
    Refusal, Selection, Target,
};
use crate::storage::repositories::{self, CharacterRow, TokenMetaRow};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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
    pub title: String,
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
}

impl Catalogue for Env<'_> {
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
                .map(|(_, goal)| {
                    let members: Vec<String> = goal.pilots.keys().map(|&id| name(id)).collect();
                    self.goal_row(
                        goal.hull,
                        goal.parts.len(),
                        goal.station,
                        members.join(", "),
                    )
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
                    let members: Vec<String> = goal.pilots.keys().map(|&p| alias(p)).collect();
                    self.goal_row(
                        goal.hull,
                        goal.parts.len(),
                        goal.station,
                        members.join(", "),
                    )
                })
                .collect(),
        }
    }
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
            for pilot in pilots.iter().take(2) {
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

impl Porter {
    /// Demo mode. Both stores and the archive itself stay in memory.
    pub fn drain_demo(&mut self, env: &Env<'_>) {
        if self.demo.is_none() {
            // Anything left from live mode is dropped with it.
            *self = Self {
                tab: self.tab,
                action: self.action.take(),
                demo: Demo::new(env.pilots),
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
            &demo.here,
            &demo.fresh,
            env,
            Medium::Memory(&mut demo.file),
        );
        self.demo = Some(demo);
    }

    /// Live mode. Returns what a restore added so the shell can reload the
    /// lists that show it.
    pub fn drain_live(&mut self, conn: &Connection, env: &Env<'_>) -> Option<Receipt> {
        if self.demo.is_some() {
            // Demo stores and anything read from them never meet live storage.
            *self = Self {
                tab: self.tab,
                ..Default::default()
            };
            return None;
        }
        let action = self.action.take()?;
        self.step(action, conn, conn, env, Medium::Disk)
    }

    /// Live storage could not be reached. Drop the request and say so.
    pub fn unavailable(&mut self) {
        if self.action.take().is_none() {
            return;
        }
        let notice = bad("Vardis storage is not available. Nothing was changed.");
        match self.tab {
            Tab::Export => self.export_notice = notice,
            Tab::Restore => self.restore_notice = notice,
        }
    }

    fn step(
        &mut self,
        action: Action,
        source: &Connection,
        destination: &Connection,
        env: &Env<'_>,
        medium: Medium<'_>,
    ) -> Option<Receipt> {
        match action {
            Action::List => self.list(source, env),
            Action::Write => self.write(env, medium),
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

    fn list(&mut self, conn: &Connection, env: &Env<'_>) {
        self.export_notice = None;
        let pilots: Vec<i64> = env.pilots.iter().map(|p| p.character_id).collect();
        match archive::inventory(conn, &pilots) {
            Ok(inventory) => {
                let rows = env.export_rows(&inventory);
                if inventory.left_out > 0 {
                    self.export_notice = bad(format!(
                        "{} could not be read and cannot be exported.",
                        counted(inventory.left_out, "saved item")
                    ));
                }
                self.listing = Some(Listing {
                    inventory,
                    rows,
                    selection: Selection::default(),
                });
            }
            Err(error) => {
                tracing::warn!("[DB] portable archive inventory failed: {error}");
                self.listing = None;
                self.export_notice = bad("Your saved items could not be read.");
            }
        }
    }

    fn write(&mut self, env: &Env<'_>, medium: Medium<'_>) {
        let Some(listing) = &self.listing else {
            return;
        };
        // The bytes come from what the list showed, not from a second read.
        let (content, _) = archive::compose(&listing.inventory, &listing.selection);
        let count = content.len();
        let bytes = match archive::encode(&content) {
            Ok(bytes) => bytes,
            Err(reason) => {
                tracing::warn!(?reason, "[DB] portable archive could not be encoded");
                self.export_notice = bad("Tick at least one item to export.");
                return;
            }
        };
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
                    .and_then(|path| archive::write_file(&path, &bytes));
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

    fn open(&mut self, env: &Env<'_>, medium: Medium<'_>) {
        self.opened = None;
        let bytes = match medium {
            Medium::Memory(file) => file
                .clone()
                .ok_or_else(|| "Write a demo archive on the Export tab first.".to_string()),
            Medium::Disk => archive::checked_path(&self.restore_path, env.home)
                .and_then(|path| archive::read_file(&path))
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
            Refusal::Unauthorized(position) => format!(
                "{}'s sign-in does not allow session goals. Choose another pilot or skip {}.",
                chosen(*position),
                alias(*position)
            ),
            Refusal::Changed => {
                "Your saved items changed since this preview. Check it again.".to_string()
            }
            Refusal::Storage(error) => {
                tracing::warn!("[DB] portable restore failed: {error}");
                "The restore failed. Nothing was changed.".to_string()
            }
        }
    }

    fn preview(&mut self, conn: &Connection, env: &Env<'_>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        opened.preview = None;
        opened.problem = None;
        match archive::preview(conn, &opened.content, &opened.mapping, env) {
            Ok(preview) => opened.preview = Some(preview),
            Err(refusal) => opened.problem = Some(Self::refusal(opened, env, &refusal)),
        }
    }

    fn restore(&mut self, conn: &Connection, env: &Env<'_>) -> Option<Receipt> {
        let opened = self.opened.as_mut()?;
        let confirmed = opened.preview.take()?;
        let result = archive::restore(
            conn,
            &opened.content,
            &opened.mapping,
            env,
            &confirmed,
            env.now,
        );
        match result {
            Ok(receipt) => {
                self.opened = None;
                self.restore_notice = good(format!(
                    "Restored {}. Nothing you already had was changed.",
                    counted(receipt.total(), "item")
                ));
                Some(receipt)
            }
            Err(refusal) => {
                opened.problem = Some(Self::refusal(opened, env, &refusal));
                // Show what the same choices mean against storage as it is now.
                if matches!(refusal, Refusal::Changed) {
                    opened.preview =
                        archive::preview(conn, &opened.content, &opened.mapping, env).ok();
                }
                None
            }
        }
    }
}
