//! Credential-free portable archive of player-authored plans (#704).
//!
//! An archive carries skill plans, local fit variants and session goals from
//! one installation to another. It is built from named fields only. Nothing
//! is copied table by table, so a column added to the database later cannot
//! reach an archive by accident.
//!
//! # Format, version 1
//!
//! One UTF-8 JSON object:
//!
//! ```json
//! {
//!   "format": "vardis-portable-archive",
//!   "version": 1,
//!   "sha256": "<hex SHA-256 of the compact JSON form of `content`>",
//!   "content": {
//!     "pilots": ["Pilot 1", "Pilot 2"],
//!     "skill_plans":   [{ "pilot": 0, "item": { "name", "description", "entries": [{ "skill", "level" }] } }],
//!     "fit_variants":  [{ "pilot": 0, "item": { "name", "revision", "fit_name", "ship", "items", "baseline_charges", "slots", "implant" } }],
//!     "session_goals": [{ "owner": 0, "pilots": { "0": { "origin", "deferred" } }, "hull", "parts", "station", "budget", "preparation", "per_gate", "ceiling", "extractor", "fit_first" }]
//!   }
//! }
//! ```
//!
//! A pilot is written as a position in `pilots`, never as a name or a
//! character number. The person restoring chooses which of their own pilots
//! each position becomes. Numbers inside `content` are public game type and
//! trade hub identifiers.
//!
//! Left out on purpose: sign-in tokens and granted scopes, character and
//! account numbers, pilot names, the game's own fitting numbers and fit
//! descriptions, pilot skill snapshots, saved training, stock, price and route
//! results of a session goal, station claims, plan timestamps, and every
//! other table.
//!
//! Unknown fields, a newer `version`, a wrong `sha256`, or any value outside
//! its bounds reject the whole archive before any database write.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{create_private_file, private_file_exists, repositories, session};
use crate::app::session::{Basis, Checkpoint, Choice, Goal};
use crate::error::{AppError, AppResult};
use crate::fitting::variants::{Portable as PortableVariant, Variant, NAME_LIMIT as VARIANT_NAME};
use crate::skills::plans::PortablePlan;

pub const FORMAT: &str = "vardis-portable-archive";
pub const VERSION: u64 = 1;
/// Larger than any archive this app writes. Bounds reading and parsing.
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
const PILOT_LIMIT: usize = 64;
const ITEM_LIMIT: usize = 500;
const PLAN_NAME: usize = 100;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Content {
    pub pilots: Vec<String>,
    pub skill_plans: Vec<Owned<PortablePlan>>,
    pub fit_variants: Vec<Owned<PortableVariant>>,
    pub session_goals: Vec<PortableGoal>,
}

/// An item and the position of its pilot in [`Content::pilots`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owned<T> {
    pub pilot: usize,
    pub item: T,
}

/// What a pilot asked for. The saved comparison results are not part of it,
/// so the destination works them out again from its own data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableGoal {
    pub owner: usize,
    pub pilots: BTreeMap<usize, PortableChoice>,
    pub hull: i64,
    pub parts: BTreeMap<i64, i64>,
    pub station: i64,
    pub budget: u16,
    pub preparation: u16,
    pub per_gate: u16,
    pub ceiling: Option<u64>,
    pub extractor: u16,
    pub fit_first: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableChoice {
    pub origin: Option<i64>,
    pub deferred: bool,
}

impl PortableGoal {
    /// Naming every field makes a field added to `Goal` later a compile
    /// error here, so it cannot reach an archive without a decision.
    fn from_goal(owner: i64, goal: &Goal, alias: impl Fn(i64) -> usize) -> Self {
        let Goal {
            hull,
            parts,
            pilots,
            station,
            budget,
            preparation,
            per_gate,
            ceiling,
            extractor,
            fit_first,
        } = goal;
        Self {
            owner: alias(owner),
            pilots: pilots
                .iter()
                .map(|(&pilot, Choice { origin, deferred })| {
                    let choice = PortableChoice {
                        origin: *origin,
                        deferred: *deferred,
                    };
                    (alias(pilot), choice)
                })
                .collect(),
            hull: *hull,
            parts: parts.clone(),
            station: *station,
            budget: *budget,
            preparation: *preparation,
            per_gate: *per_gate,
            ceiling: *ceiling,
            extractor: *extractor,
            fit_first: *fit_first,
        }
    }

    /// `None` when a pilot has no destination or two positions share one.
    fn to_goal(&self, pilot: impl Fn(usize) -> Option<i64>) -> Option<(i64, Goal)> {
        let mut pilots = BTreeMap::new();
        for (&alias, choice) in &self.pilots {
            let choice = Choice {
                origin: choice.origin,
                deferred: choice.deferred,
            };
            if pilots.insert(pilot(alias)?, choice).is_some() {
                return None;
            }
        }
        let goal = Goal {
            hull: self.hull,
            parts: self.parts.clone(),
            pilots,
            station: self.station,
            budget: self.budget,
            preparation: self.preparation,
            per_gate: self.per_gate,
            ceiling: self.ceiling,
            extractor: self.extractor,
            fit_first: self.fit_first,
        };
        Some((pilot(self.owner)?, goal))
    }

    fn types(&self) -> impl Iterator<Item = i64> + '_ {
        std::iter::once(self.hull).chain(self.parts.keys().copied())
    }
}

pub fn alias(position: usize) -> String {
    format!("Pilot {}", position.saturating_add(1))
}

impl Content {
    pub fn len(&self) -> usize {
        self.skill_plans.len() + self.fit_variants.len() + self.session_goals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every bound an archive must meet, checked the same way when writing
    /// and when reading. This app never writes a file it would not accept.
    fn valid(&self) -> bool {
        let count = self.pilots.len();
        let mut used = BTreeSet::new();
        used.extend(self.skill_plans.iter().map(|plan| plan.pilot));
        used.extend(self.fit_variants.iter().map(|variant| variant.pilot));
        for goal in &self.session_goals {
            used.insert(goal.owner);
            used.extend(goal.pilots.keys().copied());
        }
        !self.is_empty()
            && (1..=PILOT_LIMIT).contains(&count)
            && self
                .pilots
                .iter()
                .enumerate()
                .all(|(position, name)| *name == alias(position))
            // Each pilot is used and no item points past the list.
            && used.iter().copied().eq(0..count)
            && self.skill_plans.len() <= ITEM_LIMIT
            && self.fit_variants.len() <= ITEM_LIMIT
            && self.session_goals.len() <= ITEM_LIMIT
            && self.skill_plans.iter().all(|plan| plan.item.valid())
            && self.fit_variants.iter().all(|variant| variant.item.valid())
            && self.session_goals.iter().all(|goal| {
                // Any distinct positive numbers stand in for pilots here.
                goal.to_goal(|alias| i64::try_from(alias).ok()?.checked_add(1))
                    .is_some_and(|(_, goal)| goal.valid())
            })
    }
}

/// Why a file is not an archive this app will restore. The text is shown to
/// the pilot as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    TooLarge,
    Damaged,
    NotArchive,
    Newer,
    Contents,
    Checksum,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "This file is too large to be a Vardis archive.",
            Self::Damaged => "This file is damaged or incomplete.",
            Self::NotArchive => "This file is not a Vardis archive.",
            Self::Newer => "This archive was made by a newer Vardis. Update Vardis to open it.",
            Self::Contents => "This archive holds contents Vardis does not accept.",
            Self::Checksum => "This archive was changed after it was written.",
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: String,
    version: u64,
    sha256: String,
    content: Content,
}

fn checksum(content: &Content) -> Option<String> {
    let compact = serde_json::to_vec(content).ok()?;
    Some(
        Sha256::digest(compact)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

pub fn encode(content: &Content) -> Result<Vec<u8>, Rejection> {
    if !content.valid() {
        return Err(Rejection::Contents);
    }
    let envelope = Envelope {
        format: FORMAT.to_string(),
        version: VERSION,
        sha256: checksum(content).ok_or(Rejection::Contents)?,
        content: content.clone(),
    };
    let mut bytes = serde_json::to_vec_pretty(&envelope).map_err(|_| Rejection::Contents)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_BYTES {
        return Err(Rejection::TooLarge);
    }
    tracing::debug!(
        items = content.len(),
        pilots = content.pilots.len(),
        "[DB] portable archive encoded"
    );
    Ok(bytes)
}

pub fn decode(bytes: &[u8]) -> Result<Content, Rejection> {
    let result = decode_inner(bytes);
    match &result {
        Ok(content) => tracing::debug!(items = content.len(), "[DB] portable archive accepted"),
        Err(reason) => tracing::debug!(?reason, "[DB] portable archive rejected"),
    }
    result
}

fn decode_inner(bytes: &[u8]) -> Result<Content, Rejection> {
    if bytes.len() > MAX_BYTES {
        return Err(Rejection::TooLarge);
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| Rejection::Damaged)?;
    let header = value.as_object().ok_or(Rejection::NotArchive)?;
    if header.get("format").and_then(|format| format.as_str()) != Some(FORMAT) {
        return Err(Rejection::NotArchive);
    }
    // Read the version before the strict parse. A newer layout is reported
    // as newer, not as unacceptable contents.
    match header.get("version").and_then(|version| version.as_u64()) {
        Some(VERSION) => {}
        Some(version) if version > VERSION => return Err(Rejection::Newer),
        _ => return Err(Rejection::Contents),
    }
    let envelope: Envelope = serde_json::from_value(value).map_err(|_| Rejection::Contents)?;
    if checksum(&envelope.content).as_deref() != Some(envelope.sha256.as_str()) {
        return Err(Rejection::Checksum);
    }
    if !envelope.content.valid() {
        return Err(Rejection::Contents);
    }
    Ok(envelope.content)
}

// ---------------------------------------------------------------------------
// Files

/// Why an archive file was not read or written. Shown to the pilot as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileError {
    Path,
    Unsafe,
    Exists,
    Missing,
    NoFolder,
    TooLarge,
    Io,
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Path => "Enter the full path of a file whose name ends in .json.",
            Self::Unsafe => "That path is a link or is not a regular file. Vardis does not use it.",
            Self::Exists => "A file already exists there. Choose a new name.",
            Self::Missing => "No file was found at that path.",
            Self::NoFolder => "That folder does not exist.",
            Self::TooLarge => "This file is too large to be a Vardis archive.",
            Self::Io => "The file could not be used. Check the folder and its permissions.",
        })
    }
}

/// Turn what the pilot typed into a path this module will use. The path must
/// be absolute after expanding a leading `~/`, must not step upward, and must
/// name a `.json` file. Nothing on disk is touched.
pub fn checked_path(text: &str, home: Option<&Path>) -> Result<PathBuf, FileError> {
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(FileError::Path);
    }
    let path = match (text.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(text),
    };
    let plain = path.components().all(|part| {
        matches!(
            part,
            Component::Prefix(_) | Component::RootDir | Component::Normal(_)
        )
    });
    let json = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    if !path.is_absolute() || !plain || !json || path.file_stem().is_none() {
        return Err(FileError::Path);
    }
    Ok(path)
}

/// A path this app may not look at is a permission problem. Anything else
/// the check refuses is a link or something that is not a regular file.
fn refused(error: &std::io::Error) -> FileError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => FileError::Io,
        _ => FileError::Unsafe,
    }
}

/// Create a new owner-only file. An existing file is never replaced, and a
/// link anywhere in the path is refused before anything is created.
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    match private_file_exists(path) {
        Ok(false) => {}
        Ok(true) => return Err(FileError::Exists),
        Err(error) => return Err(refused(&error)),
    }
    // A chosen folder is used as it is. Vardis does not create it.
    let folder = path.parent().ok_or(FileError::Path)?;
    if !fs::symlink_metadata(folder).is_ok_and(|meta| meta.is_dir()) {
        return Err(FileError::NoFolder);
    }
    let mut file = match create_private_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(FileError::Exists)
        }
        Err(_) => return Err(FileError::Io),
    };
    if file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        drop(file);
        // The file was created by this call, so removing it loses nothing.
        if fs::remove_file(path).is_err() {
            tracing::warn!("[DB] could not remove an incomplete portable archive");
        }
        return Err(FileError::Io);
    }
    tracing::info!(bytes = bytes.len(), "[DB] portable archive written");
    Ok(())
}

#[cfg(unix)]
fn open_without_following(path: &Path) -> std::io::Result<File> {
    use rustix::fs::OFlags;
    use std::os::unix::fs::OpenOptionsExt;
    // A link swapped in after the check fails to open. A pipe cannot hang the read.
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
}

#[cfg(not(unix))]
fn open_without_following(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Read a whole archive file once. Every later step works on these bytes, so
/// the file cannot change between the preview and the restore.
pub fn read_file(path: &Path) -> Result<Vec<u8>, FileError> {
    match private_file_exists(path) {
        Ok(true) => {}
        Ok(false) => return Err(FileError::Missing),
        Err(error) => return Err(refused(&error)),
    }
    let file = open_without_following(path).map_err(|_| FileError::Unsafe)?;
    let meta = file.metadata().map_err(|_| FileError::Io)?;
    if !meta.is_file() {
        return Err(FileError::Unsafe);
    }
    if meta.len() > MAX_BYTES as u64 {
        return Err(FileError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FileError::Io)?;
    if bytes.len() > MAX_BYTES {
        return Err(FileError::TooLarge);
    }
    tracing::debug!(bytes = bytes.len(), "[DB] portable archive file read");
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Export

/// Everything that can be exported, read in one database snapshot. Pilots are
/// still local character numbers here. [`compose`] replaces them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inventory {
    pub plans: Vec<(i64, PortablePlan)>,
    pub variants: Vec<(i64, PortableVariant)>,
    /// Owner, then the goal with its local pilots.
    pub goals: Vec<(i64, Goal)>,
    /// Stored rows that could not be read back as a valid item.
    pub left_out: usize,
}

/// Positions in an [`Inventory`] the pilot ticked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub plans: BTreeSet<usize>,
    pub variants: BTreeSet<usize>,
    pub goals: BTreeSet<usize>,
}

impl Selection {
    pub fn len(&self) -> usize {
        self.plans.len() + self.variants.len() + self.goals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn stored_variants(
    conn: &Connection,
    pilot: i64,
) -> AppResult<Vec<(String, Option<PortableVariant>)>> {
    let mut query = conn.prepare(
        "SELECT name, payload FROM local_fit_variants WHERE character_id = ?1
         ORDER BY variant_id DESC",
    )?;
    let rows = query.query_map([pilot], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut variants = Vec::new();
    for row in rows {
        let (name, payload) = row?;
        // The name column is the trimmed name every list shows.
        let portable = serde_json::from_str::<Variant>(&payload)
            .ok()
            .map(|variant| PortableVariant {
                name: name.clone(),
                ..variant.portable()
            })
            .filter(PortableVariant::valid);
        variants.push((name, portable));
    }
    Ok(variants)
}

/// A stored goal with its pilots, or `None` for a row that cannot be read back.
type StoredGoal = Option<(BTreeSet<i64>, Goal)>;

fn stored_goals(conn: &Connection, owner: i64) -> AppResult<Vec<StoredGoal>> {
    Ok(session::list(conn, owner)?
        .into_iter()
        .map(|saved| {
            let goal = serde_json::from_str::<Checkpoint>(&saved.payload)
                .ok()?
                .goal;
            (goal.valid() && goal.pilots.keys().eq(saved.pilots.iter()))
                .then_some((saved.pilots, goal))
        })
        .collect())
}

/// List what `pilots` own, in the order each list shows it.
pub fn inventory(conn: &Connection, pilots: &[i64]) -> AppResult<Inventory> {
    // One read snapshot. Dropping it writes nothing.
    let snapshot = conn.unchecked_transaction()?;
    let known: BTreeSet<i64> = pilots.iter().copied().collect();
    let mut found = Inventory::default();
    for &pilot in pilots {
        for plan in repositories::list_skill_plans(&snapshot, pilot)? {
            let plan = plan.portable();
            if plan.valid() {
                found.plans.push((pilot, plan));
            } else {
                found.left_out += 1;
            }
        }
        for (_, variant) in stored_variants(&snapshot, pilot)? {
            match variant {
                Some(variant) => found.variants.push((pilot, variant)),
                None => found.left_out += 1,
            }
        }
        for goal in stored_goals(&snapshot, pilot)? {
            match goal.filter(|(members, _)| members.is_subset(&known)) {
                Some((_, goal)) => found.goals.push((pilot, goal)),
                None => found.left_out += 1,
            }
        }
    }
    tracing::debug!(
        plans = found.plans.len(),
        variants = found.variants.len(),
        goals = found.goals.len(),
        left_out = found.left_out,
        "[DB] portable archive inventory read"
    );
    Ok(found)
}

/// The local pilots a selection involves, in the order they take their
/// archive positions: by first appearance through plans, variants, then
/// goals (owner before members).
pub fn pilots_of(inventory: &Inventory, selection: &Selection) -> Vec<i64> {
    let picked = |set: &BTreeSet<usize>, index: usize| set.contains(&index);
    let plans = inventory.plans.iter().enumerate();
    let variants = inventory.variants.iter().enumerate();
    let goals = inventory.goals.iter().enumerate();
    let mut locals: Vec<i64> = Vec::new();
    let owners = plans
        .filter(|(index, _)| picked(&selection.plans, *index))
        .map(|(_, (pilot, _))| *pilot)
        .chain(
            variants
                .filter(|(index, _)| picked(&selection.variants, *index))
                .map(|(_, (pilot, _))| *pilot),
        );
    let members = goals
        .filter(|(index, _)| picked(&selection.goals, *index))
        .flat_map(|(_, (owner, goal))| std::iter::once(*owner).chain(goal.pilots.keys().copied()));
    for pilot in owners.chain(members) {
        if !locals.contains(&pilot) {
            locals.push(pilot);
        }
    }
    locals
}

/// Build the archive contents for a selection. The second value is the local
/// pilot behind each archive position, for the preview only. It is never
/// written.
pub fn compose(inventory: &Inventory, selection: &Selection) -> (Content, Vec<i64>) {
    let locals = pilots_of(inventory, selection);
    // Every pilot of a selected item is in `locals` by construction.
    let position = |pilot: i64| locals.iter().position(|&p| p == pilot).unwrap_or(0);
    let mut content = Content::default();
    for (index, (pilot, plan)) in inventory.plans.iter().enumerate() {
        if selection.plans.contains(&index) {
            content.skill_plans.push(Owned {
                pilot: position(*pilot),
                item: plan.clone(),
            });
        }
    }
    for (index, (pilot, variant)) in inventory.variants.iter().enumerate() {
        if selection.variants.contains(&index) {
            content.fit_variants.push(Owned {
                pilot: position(*pilot),
                item: variant.clone(),
            });
        }
    }
    for (index, (owner, goal)) in inventory.goals.iter().enumerate() {
        if selection.goals.contains(&index) {
            content
                .session_goals
                .push(PortableGoal::from_goal(*owner, goal, position));
        }
    }
    content.pilots = (0..locals.len()).map(alias).collect();
    (content, locals)
}

// ---------------------------------------------------------------------------
// Restore

/// The pilot's choice for one archive position. Nothing is restored while
/// any position is still `Unset`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Unset,
    Skip,
    Pilot(i64),
}

/// The destination's own game data. An item naming a type it does not know
/// is held back, never stored half understood.
pub trait Catalogue {
    fn skill(&self, id: i64) -> bool;
    fn item(&self, id: i64) -> bool;
    /// Whether a rolled attribute exists on the module in this game data.
    fn roll_attribute(&self, module: i64, attribute: i64) -> bool;
}

/// What a restore does with one archive item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    Add,
    /// The name is taken by a different item, so this one arrives under the
    /// given name. The existing item is not touched.
    Rename(String),
    /// The same item is already stored for this pilot.
    Duplicate,
    /// It names a game type this installation does not know.
    HeldBack,
    /// One of its pilots was skipped.
    Skipped,
}

impl Fate {
    pub fn adds(&self) -> bool {
        matches!(self, Self::Add | Self::Rename(_))
    }
}

/// One fate per archive item, in archive order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    pub plans: Vec<Fate>,
    pub variants: Vec<Fate>,
    pub goals: Vec<Fate>,
}

impl Preview {
    pub fn all(&self) -> impl Iterator<Item = &Fate> {
        self.plans.iter().chain(&self.variants).chain(&self.goals)
    }

    pub fn adding(&self) -> usize {
        self.all().filter(|fate| fate.adds()).count()
    }
}

#[derive(Debug)]
pub enum Refusal {
    /// A position has no choice yet.
    Unmapped,
    /// Two positions were given the same pilot.
    Shared,
    /// The chosen pilot is not signed in on this installation.
    Unlinked(usize),
    /// The chosen pilot's sign-in does not allow session goals.
    Unauthorized(usize),
    /// Storage no longer matches the preview the pilot confirmed.
    Changed,
    Storage(AppError),
}

impl From<AppError> for Refusal {
    fn from(error: AppError) -> Self {
        Self::Storage(error)
    }
}

impl From<rusqlite::Error> for Refusal {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.into())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Receipt {
    pub plans: usize,
    pub variants: usize,
    pub goals: usize,
}

impl Receipt {
    pub fn total(&self) -> usize {
        self.plans + self.variants + self.goals
    }
}

fn pilot_of(mapping: &[Target], position: usize) -> Option<i64> {
    match mapping.get(position) {
        Some(Target::Pilot(pilot)) => Some(*pilot),
        _ => None,
    }
}

/// Read-only. Every mapped pilot must be a signed-in pilot of this
/// installation, and a pilot taking part in a session goal must hold the
/// permissions a saved goal needs.
fn authorize(conn: &Connection, content: &Content, mapping: &[Target]) -> Result<(), Refusal> {
    if mapping.len() != content.pilots.len() || mapping.contains(&Target::Unset) {
        return Err(Refusal::Unmapped);
    }
    let mut chosen = BTreeSet::new();
    for (position, target) in mapping.iter().enumerate() {
        let Target::Pilot(pilot) = *target else {
            continue;
        };
        if !chosen.insert(pilot) {
            return Err(Refusal::Shared);
        }
        let linked: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM characters JOIN token_meta USING (character_id)
             WHERE character_id = ?1 AND character_id > 0)",
            [pilot],
            |row| row.get(0),
        )?;
        if !linked {
            return Err(Refusal::Unlinked(position));
        }
    }
    for goal in &content.session_goals {
        if goal
            .to_goal(|position| pilot_of(mapping, position))
            .is_none()
        {
            continue;
        }
        for &position in goal.pilots.keys() {
            let allowed = match pilot_of(mapping, position) {
                Some(pilot) => session::allowed(conn, pilot)?,
                None => false,
            };
            if !allowed {
                return Err(Refusal::Unauthorized(position));
            }
        }
    }
    Ok(())
}

/// The name an item arrives under on the given attempt, kept within `limit`
/// characters.
fn candidate(name: &str, attempt: usize, limit: usize) -> String {
    let suffix = match attempt {
        0 => return name.to_string(),
        1 => " (imported)".to_string(),
        n => format!(" (imported {n})"),
    };
    let keep = limit.saturating_sub(suffix.chars().count());
    let base: String = name.chars().take(keep).collect();
    format!("{}{suffix}", base.trim_end())
}

/// Find the first free name. `taken` answers for one name: `None` when it is
/// free, otherwise whether an item of that name has identical contents.
fn settle(
    name: &str,
    limit: usize,
    taken: impl Fn(&str) -> Option<bool>,
) -> AppResult<(Fate, String)> {
    for attempt in 0..100 {
        let name = candidate(name, attempt, limit);
        match taken(&name) {
            None if attempt == 0 => return Ok((Fate::Add, name)),
            None => return Ok((Fate::Rename(name.clone()), name)),
            Some(true) => return Ok((Fate::Duplicate, name)),
            Some(false) => {}
        }
    }
    Err(AppError::Message(
        "Too many stored items share one name.".into(),
    ))
}

fn same_name<'a, T: 'a>(
    stored: impl IntoIterator<Item = (&'a str, Option<&'a T>)>,
    name: &str,
    identical: impl Fn(&T) -> bool,
) -> Option<bool> {
    let mut found = None;
    for (_, item) in stored.into_iter().filter(|(stored, _)| *stored == name) {
        // An unreadable row still holds its name.
        found = Some(found == Some(true) || item.is_some_and(&identical));
    }
    found
}

/// One step of a restore, with the name and pilots already settled.
enum Step {
    Plan(i64, PortablePlan),
    Variant(i64, PortableVariant),
    Goal(i64, Goal),
}

/// Work out every fate against what is stored now, and the writes that
/// follow from it. Items are settled last to first because each list shows
/// its newest row first. Writing in that order keeps the archive's order.
fn settle_all(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    catalogue: &dyn Catalogue,
) -> AppResult<(Preview, Vec<Step>)> {
    let mut steps = Vec::new();

    let mut plans: BTreeMap<i64, Vec<PortablePlan>> = BTreeMap::new();
    let mut plan_fates = vec![Fate::Skipped; content.skill_plans.len()];
    for (index, Owned { pilot, item }) in content.skill_plans.iter().enumerate().rev() {
        let Some(pilot) = pilot_of(mapping, *pilot) else {
            continue;
        };
        if !item
            .entries
            .iter()
            .all(|entry| catalogue.skill(entry.skill))
        {
            plan_fates[index] = Fate::HeldBack;
            continue;
        }
        let stored = match plans.entry(pilot) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(slot) => {
                let stored = repositories::list_skill_plans(conn, pilot)?;
                slot.insert(stored.iter().map(|plan| plan.portable()).collect())
            }
        };
        let (fate, name) = settle(&item.name, PLAN_NAME, |name| {
            same_name(
                stored.iter().map(|plan| (plan.name.as_str(), Some(plan))),
                name,
                |plan| plan.description == item.description && plan.entries == item.entries,
            )
        })?;
        if fate.adds() {
            let plan = PortablePlan {
                name,
                ..item.clone()
            };
            stored.push(plan.clone());
            steps.push(Step::Plan(pilot, plan));
        }
        plan_fates[index] = fate;
    }

    let mut variants: BTreeMap<i64, Vec<(String, Option<PortableVariant>)>> = BTreeMap::new();
    let mut variant_fates = vec![Fate::Skipped; content.fit_variants.len()];
    for (index, Owned { pilot, item }) in content.fit_variants.iter().enumerate().rev() {
        let Some(pilot) = pilot_of(mapping, *pilot) else {
            continue;
        };
        let rolls_fit = item.slots.values().all(|slot| {
            slot.roll.as_ref().is_none_or(|roll| {
                roll.attributes
                    .keys()
                    .all(|&attribute| catalogue.roll_attribute(slot.type_id, attribute))
            })
        });
        if !rolls_fit || !item.types().all(|id| catalogue.item(id)) {
            variant_fates[index] = Fate::HeldBack;
            continue;
        }
        let stored = match variants.entry(pilot) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(slot) => slot.insert(stored_variants(conn, pilot)?),
        };
        let (fate, name) = settle(&item.name, VARIANT_NAME, |name| {
            let renamed = PortableVariant {
                name: name.to_string(),
                ..item.clone()
            };
            same_name(
                stored
                    .iter()
                    .map(|(name, variant)| (name.as_str(), variant.as_ref())),
                name,
                |variant| *variant == renamed,
            )
        })?;
        if fate.adds() {
            let variant = PortableVariant {
                name: name.clone(),
                ..item.clone()
            };
            stored.push((name, Some(variant.clone())));
            steps.push(Step::Variant(pilot, variant));
        }
        variant_fates[index] = fate;
    }

    let mut goals: BTreeMap<i64, Vec<Goal>> = BTreeMap::new();
    let mut goal_fates = vec![Fate::Skipped; content.session_goals.len()];
    for (index, item) in content.session_goals.iter().enumerate().rev() {
        let Some((owner, goal)) = item.to_goal(|position| pilot_of(mapping, position)) else {
            continue;
        };
        if !item.types().all(|id| catalogue.item(id)) {
            goal_fates[index] = Fate::HeldBack;
            continue;
        }
        let stored = match goals.entry(owner) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(slot) => {
                let stored = stored_goals(conn, owner)?;
                slot.insert(stored.into_iter().flatten().map(|(_, goal)| goal).collect())
            }
        };
        // The pilots are part of the goal, so equal goals have equal pilots.
        if stored.contains(&goal) {
            goal_fates[index] = Fate::Duplicate;
        } else {
            stored.push(goal.clone());
            steps.push(Step::Goal(owner, goal));
            goal_fates[index] = Fate::Add;
        }
    }

    let preview = Preview {
        plans: plan_fates,
        variants: variant_fates,
        goals: goal_fates,
    };
    Ok((preview, steps))
}

/// Say what a restore would do. Reads only.
pub fn preview(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    catalogue: &dyn Catalogue,
) -> Result<Preview, Refusal> {
    // One read snapshot. Dropping it writes nothing.
    let snapshot = conn.unchecked_transaction()?;
    authorize(&snapshot, content, mapping)?;
    let (preview, _) = settle_all(&snapshot, content, mapping, catalogue)?;
    tracing::debug!(adding = preview.adding(), "[DB] portable restore previewed");
    Ok(preview)
}

/// Restore exactly what `confirmed` showed, or nothing.
///
/// The mapping is checked before the write lock is taken. Everything after
/// that happens in one `BEGIN IMMEDIATE` transaction: the mapping is checked
/// again, the preview is worked out again and must equal `confirmed`, and
/// only then are rows inserted. Existing rows are never updated or deleted.
/// Any error drops the transaction, which rolls every insert back.
pub fn restore(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    catalogue: &dyn Catalogue,
    confirmed: &Preview,
    now: DateTime<Utc>,
) -> Result<Receipt, Refusal> {
    authorize(conn, content, mapping)?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    authorize(&tx, content, mapping)?;
    let (current, steps) = settle_all(&tx, content, mapping, catalogue)?;
    if current != *confirmed {
        tracing::debug!("[DB] portable restore refused: storage changed since preview");
        return Err(Refusal::Changed);
    }
    let stamp = now.to_rfc3339();
    let mut receipt = Receipt::default();
    for step in steps {
        match step {
            Step::Plan(pilot, plan) => {
                repositories::insert_skill_plan_in(
                    &tx,
                    pilot,
                    &plan.name,
                    &plan.description,
                    &plan.entries(),
                    &stamp,
                )?;
                receipt.plans += 1;
            }
            Step::Variant(pilot, portable) => {
                let variant = Variant::from_portable(&portable)
                    .ok_or_else(|| AppError::Message("Variant could not be rebuilt.".into()))?;
                repositories::variants::save(&tx, pilot, None, &variant)?;
                receipt.variants += 1;
            }
            Step::Goal(owner, goal) => {
                let members: BTreeSet<i64> = goal.pilots.keys().copied().collect();
                // No saved results travel. The destination compares against
                // its own data from the first check onward.
                let checkpoint = Checkpoint {
                    basis: members
                        .iter()
                        .map(|&pilot| (pilot, Basis::default()))
                        .collect(),
                    at: now.timestamp().max(1),
                    goal,
                };
                let payload = serde_json::to_string(&checkpoint).map_err(AppError::from)?;
                session::insert_in(&tx, owner, &members, &payload)?;
                receipt.goals += 1;
            }
        }
    }
    tx.commit()?;
    tracing::info!(
        plans = receipt.plans,
        variants = receipt.variants,
        goals = receipt.goals,
        "[DB] portable archive restored"
    );
    Ok(receipt)
}
