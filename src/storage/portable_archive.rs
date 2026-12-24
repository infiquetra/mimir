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
//!     "skill_plans":   [{ "pilot": 0, "item": { "name", "entries": [{ "skill", "level" }] } }],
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
//! Text the pilot typed travels exactly as typed: plan names, variant names
//! and the name of the fit a variant was made from. The export and restore
//! previews show every one of them. A variant also carries the game data
//! release it was made against.
//!
//! Left out on purpose: sign-in tokens and granted scopes, character and
//! account numbers, pilot names, plan descriptions, the game's own fitting
//! numbers and fit descriptions, pilot skill snapshots, saved training, stock,
//! price and route results of a session goal, station claims, plan timestamps,
//! and every other table.
//!
//! Unknown fields, a field named twice, a newer `version`, a wrong `sha256`,
//! or any value outside its bounds reject the whole archive before any
//! database write. The checksum is not keyed: it shows the contents match the
//! checksum stored beside them, not who wrote the file.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{repositories, session};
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
    /// An object names one field twice. Readers disagree on which one counts.
    Repeated,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "This file is too large to be a Vardis archive.",
            Self::Damaged => "This file is damaged or incomplete.",
            Self::NotArchive => "This file is not a Vardis archive.",
            Self::Newer => "This archive was made by a newer Vardis. Update Vardis to open it.",
            Self::Contents => "This archive holds contents Vardis does not accept.",
            Self::Checksum => "This archive's checksum does not match its contents.",
            Self::Repeated => "This file names a field twice. Vardis does not read it.",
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

/// The count bound a selection breaks, in words shown to the pilot as
/// written. `None` when every count is within its bound.
pub fn limit_reason(content: &Content) -> Option<String> {
    [
        (content.skill_plans.len(), ITEM_LIMIT, "skill plans"),
        (content.fit_variants.len(), ITEM_LIMIT, "fit variants"),
        (content.session_goals.len(), ITEM_LIMIT, "session goals"),
        (content.pilots.len(), PILOT_LIMIT, "pilots"),
    ]
    .into_iter()
    .find(|(count, limit, _)| count > limit)
    .map(|(_, limit, noun)| format!("One archive holds at most {limit} {noun}."))
}

pub fn decode(bytes: &[u8]) -> Result<Content, Rejection> {
    let result = decode_inner(bytes);
    match &result {
        Ok(content) => tracing::debug!(items = content.len(), "[DB] portable archive accepted"),
        Err(reason) => tracing::debug!(?reason, "[DB] portable archive rejected"),
    }
    result
}

/// Any JSON value, read only to refuse an object that names a field twice.
/// A general JSON reader keeps the last of two equal names, so the checks
/// below would pass contents that another reader sees differently.
struct Distinct;

impl<'de> Deserialize<'de> for Distinct {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};
        struct Check;
        impl<'de> Visitor<'de> for Check {
            type Value = Distinct;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Distinct, E> {
                Ok(Distinct)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Distinct, E> {
                Ok(Distinct)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Distinct, E> {
                Ok(Distinct)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Distinct, E> {
                Ok(Distinct)
            }
            fn visit_str<E>(self, _: &str) -> Result<Distinct, E> {
                Ok(Distinct)
            }
            fn visit_unit<E>(self) -> Result<Distinct, E> {
                Ok(Distinct)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Distinct, A::Error> {
                while items.next_element::<Distinct>()?.is_some() {}
                Ok(Distinct)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Distinct, A::Error> {
                let mut seen = BTreeSet::new();
                while let Some(name) = fields.next_key::<String>()? {
                    if !seen.insert(name) {
                        return Err(A::Error::custom("a field is named twice"));
                    }
                    fields.next_value::<Distinct>()?;
                }
                Ok(Distinct)
            }
        }
        deserializer.deserialize_any(Check)
    }
}

fn decode_inner(bytes: &[u8]) -> Result<Content, Rejection> {
    if bytes.len() > MAX_BYTES {
        return Err(Rejection::TooLarge);
    }
    // Only the repeated-name check above reports a data error here. Anything
    // else that fails is not well-formed JSON.
    serde_json::from_slice::<Distinct>(bytes).map_err(|error| match error.classify() {
        serde_json::error::Category::Data => Rejection::Repeated,
        _ => Rejection::Damaged,
    })?;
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

/// Reads and writes archive files. The app uses [`Disk`]. A test puts its
/// own in the way to see what is held while a file is read or written.
pub trait Files {
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), FileError>;
    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError>;
}

/// The real file system.
pub struct Disk;

impl Files for Disk {
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), FileError> {
        write_file(path, bytes)
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        read_file(path)
    }
}

#[cfg(unix)]
mod pinned {
    //! A folder held open by descriptor. A path is walked once, one part at
    //! a time, never through a link. Every later step names a file inside
    //! the descriptor, so replacing any part of the path with a link or
    //! another folder afterwards cannot move a read or a write elsewhere.
    use super::{FileError, MAX_BYTES};
    use rustix::fd::OwnedFd;
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, CWD};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::Read;
    use std::path::{Component, Path};

    const FOLDER: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    pub(super) struct Folder(OwnedFd);

    fn kind(dir: &OwnedFd, name: &OsStr) -> Result<FileType, Errno> {
        let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(FileType::from_raw_mode(stat.st_mode))
    }

    /// macOS reaches its temporary folders through two fixed system links.
    /// Start from where they point, so no link is followed for them.
    #[cfg(target_os = "macos")]
    fn start(path: &Path) -> std::borrow::Cow<'_, Path> {
        for linked in ["tmp", "var"] {
            if let Ok(rest) = path.strip_prefix(Path::new("/").join(linked)) {
                return Path::new("/private").join(linked).join(rest).into();
            }
        }
        path.into()
    }

    #[cfg(not(target_os = "macos"))]
    fn start(path: &Path) -> std::borrow::Cow<'_, Path> {
        path.into()
    }

    impl Folder {
        pub(super) fn pin(path: &Path) -> Result<Self, FileError> {
            if !path.is_absolute() {
                return Err(FileError::Path);
            }
            let mut dir = fs::openat(CWD, "/", FOLDER, Mode::empty()).map_err(|_| FileError::Io)?;
            for part in start(path).components() {
                let name = match part {
                    Component::RootDir => continue,
                    Component::Normal(name) => name,
                    _ => return Err(FileError::Path),
                };
                dir = match fs::openat(&dir, name, FOLDER, Mode::empty()) {
                    Ok(next) => next,
                    // Ask what is there instead of trusting the error
                    // number, which differs between systems for a link.
                    Err(_) => {
                        return Err(match kind(&dir, name) {
                            Err(Errno::NOENT) => FileError::NoFolder,
                            Ok(FileType::Directory) | Err(_) => FileError::Io,
                            Ok(_) => FileError::Unsafe,
                        })
                    }
                };
            }
            Ok(Self(dir))
        }

        /// Create a new owner-only file and hand it to `fill`. An existing
        /// name is never opened, link or not.
        ///
        /// When `fill` fails the incomplete file is removed, but only while
        /// the name still leads to the file this call created. The file is
        /// kept open across that check so its number cannot be reused. A
        /// name that now leads elsewhere belongs to someone else and stays.
        pub(super) fn create(
            &self,
            name: &OsStr,
            fill: impl FnOnce(&mut File) -> std::io::Result<()>,
        ) -> Result<(), FileError> {
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut file = match fs::openat(&self.0, name, flags, Mode::RUSR | Mode::WUSR) {
                Ok(file) => File::from(file),
                Err(Errno::EXIST) => {
                    return Err(match kind(&self.0, name) {
                        Ok(FileType::RegularFile) => FileError::Exists,
                        _ => FileError::Unsafe,
                    })
                }
                Err(_) => return Err(FileError::Io),
            };
            let made = fs::fstat(&file).map(|stat| (stat.st_dev, stat.st_ino));
            let filled = fill(&mut file)
                .and_then(|()| file.sync_all())
                // The new name itself must reach the disk too.
                .and_then(|()| fs::fsync(&self.0).map_err(Into::into));
            if filled.is_ok() {
                return Ok(());
            }
            let there = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)
                .map(|stat| (stat.st_dev, stat.st_ino));
            let ours = matches!((&made, &there), (Ok(made), Ok(there)) if made == there);
            if !ours || fs::unlinkat(&self.0, name, AtFlags::empty()).is_err() {
                tracing::warn!("[DB] an incomplete portable archive was not removed");
            }
            Err(FileError::Io)
        }

        /// Read a whole file. A link or a pipe under the name is refused at
        /// the open itself, and the opened file is checked, not the name.
        pub(super) fn read(&self, name: &OsStr) -> Result<Vec<u8>, FileError> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = match fs::openat(&self.0, name, flags, Mode::empty()) {
                Ok(file) => File::from(file),
                Err(_) => {
                    return Err(match kind(&self.0, name) {
                        Err(Errno::NOENT) => FileError::Missing,
                        Ok(FileType::RegularFile) | Err(_) => FileError::Io,
                        Ok(_) => FileError::Unsafe,
                    })
                }
            };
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
            Ok(bytes)
        }
    }
}

/// The folder and the file name of a checked path.
#[cfg(unix)]
fn parts(path: &Path) -> Result<(&Path, &std::ffi::OsStr), FileError> {
    path.parent().zip(path.file_name()).ok_or(FileError::Path)
}

/// Create a new owner-only file. An existing file is never replaced, a
/// missing folder is never created, and a link anywhere in the path is
/// refused before anything is created.
#[cfg(unix)]
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    use std::io::Write;
    let (folder, name) = parts(path)?;
    pinned::Folder::pin(folder)?.create(name, |file| file.write_all(bytes))?;
    tracing::info!(bytes = bytes.len(), "[DB] portable archive written");
    Ok(())
}

/// Read a whole archive file once. Every later step works on these bytes, so
/// the file cannot change between the preview and the restore.
#[cfg(unix)]
pub fn read_file(path: &Path) -> Result<Vec<u8>, FileError> {
    let (folder, name) = parts(path)?;
    let bytes = pinned::Folder::pin(folder)?.read(name)?;
    tracing::debug!(bytes = bytes.len(), "[DB] portable archive file read");
    Ok(bytes)
}

/// Refuse a path that passes through a link, or ends at anything but a file
/// or nothing. Windows cannot hold a folder open the way Unix does, so this
/// looks at each part once. Making a link there takes extra rights.
#[cfg(not(unix))]
fn look(path: &Path) -> Result<Option<std::fs::Metadata>, FileError> {
    use std::io::ErrorKind::NotFound;
    let folder = path.parent().ok_or(FileError::Path)?;
    for part in folder.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        match std::fs::symlink_metadata(part) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(FileError::Unsafe),
            Err(error) if error.kind() == NotFound => return Err(FileError::NoFolder),
            Err(_) => return Err(FileError::Io),
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta)),
        Ok(_) => Err(FileError::Unsafe),
        Err(error) if error.kind() == NotFound => Ok(None),
        Err(_) => Err(FileError::Io),
    }
}

/// Create a new file. An existing file is never replaced and a missing folder
/// is never created.
#[cfg(not(unix))]
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    use std::io::Write;
    if look(path)?.is_some() {
        return Err(FileError::Exists);
    }
    let mut file = std::fs::File::create_new(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => FileError::Exists,
        _ => FileError::Io,
    })?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        if std::fs::remove_file(path).is_err() {
            tracing::warn!("[DB] an incomplete portable archive was not removed");
        }
        return Err(FileError::Io);
    }
    tracing::info!(bytes = bytes.len(), "[DB] portable archive written");
    Ok(())
}

/// Read a whole archive file once, up to the size limit.
#[cfg(not(unix))]
pub fn read_file(path: &Path) -> Result<Vec<u8>, FileError> {
    use std::io::Read;
    let meta = look(path)?.ok_or(FileError::Missing)?;
    if meta.len() > MAX_BYTES as u64 {
        return Err(FileError::TooLarge);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes))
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
    /// Pilots asked for whose items are not listed, because they are not
    /// signed in here or their sign-in was revoked.
    pub withheld: usize,
}

/// Where a pilot's sign-in stands on this installation. Read from storage
/// each time, never from what a view remembered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Good,
    /// No pilot row with a sign-in behind it.
    Unlinked,
    /// The game refused this pilot's sign-in for some source (#681). Stored
    /// scopes say nothing once that has happened.
    Revoked,
}

fn standing(conn: &Connection, pilot: i64) -> AppResult<Standing> {
    let (linked, revoked): (bool, bool) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM characters JOIN token_meta USING (character_id)
                        WHERE character_id = ?1 AND character_id > 0),
                EXISTS (SELECT 1 FROM decision_coverage
                        WHERE character_id = ?1 AND status = 'revoked')",
        [pilot],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(match (linked, revoked) {
        (false, _) => Standing::Unlinked,
        (true, true) => Standing::Revoked,
        (true, false) => Standing::Good,
    })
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

/// List what `pilots` own, in the order each list shows it. A pilot who is
/// not signed in here, or whose sign-in was revoked, contributes nothing: not
/// as an owner and not as a member of someone else's goal.
pub fn inventory(conn: &Connection, pilots: &[i64]) -> AppResult<Inventory> {
    // One read snapshot. Dropping it writes nothing.
    let snapshot = conn.unchecked_transaction()?;
    let mut found = Inventory::default();
    let mut known = BTreeSet::new();
    for &pilot in pilots {
        match standing(&snapshot, pilot)? {
            Standing::Good => known.insert(pilot),
            Standing::Unlinked | Standing::Revoked => {
                found.withheld += 1;
                false
            }
        };
    }
    for &pilot in pilots.iter().filter(|pilot| known.contains(pilot)) {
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
            match goal {
                // A goal that involves a withheld pilot is withheld with them.
                Some((members, goal)) if members.is_subset(&known) => {
                    found.goals.push((pilot, goal));
                }
                Some(_) => {}
                None => found.left_out += 1,
            }
        }
    }
    tracing::debug!(
        plans = found.plans.len(),
        variants = found.variants.len(),
        goals = found.goals.len(),
        left_out = found.left_out,
        withheld = found.withheld,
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

/// What the destination knows that its storage does not hold: its game data,
/// and what the game has refused its pilots during this run.
pub trait Destination {
    /// An item naming a type this game data does not know is held back,
    /// never stored half understood.
    fn skill(&self, id: i64) -> bool;
    fn item(&self, id: i64) -> bool;
    /// Whether a rolled attribute exists on the module in this game data.
    fn roll_attribute(&self, module: i64, attribute: i64) -> bool;
    /// The game refused this pilot's skill queue during this run. An
    /// ordinary session goal cannot be saved for such a pilot, whatever
    /// scopes are still stored, so a restored one is refused the same way.
    fn queue_refused(&self, pilot: i64) -> bool;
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

/// One fate per archive item, in archive order, for one archive and one set
/// of pilot choices. Only [`preview`] makes one that a restore accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    pub plans: Vec<Fate>,
    pub variants: Vec<Fate>,
    pub goals: Vec<Fate>,
    /// Ties the fates to the exact contents and the exact pilot choices they
    /// were worked out for. Equal fates for other contents or other choices
    /// make a different preview.
    seal: String,
}

fn seal(content: &Content, mapping: &[Target]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"vardis-restore-confirmation-1\n");
    hash.update(checksum(content).unwrap_or_default());
    for target in mapping {
        hash.update(match target {
            Target::Unset => "\nunset".to_string(),
            Target::Skip => "\nskip".to_string(),
            Target::Pilot(pilot) => format!("\npilot {pilot}"),
        });
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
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
    /// The chosen pilot's sign-in was revoked. Nothing is restored to them.
    Revoked(usize),
    /// The chosen pilot's sign-in does not allow session goals.
    Unauthorized(usize),
    /// The contents break a bound of the format.
    Invalid,
    /// The contents, the pilot choices or storage no longer match the
    /// preview the pilot confirmed.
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

/// Read-only. The contents must be within the format's bounds. Every
/// mapped pilot must be signed in here with a sign-in that was not revoked,
/// whatever they receive. A pilot taking part in a session goal must also
/// hold the permissions a saved goal needs and must not have had their skill
/// queue refused.
fn authorize(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    destination: &dyn Destination,
) -> Result<(), Refusal> {
    if !content.valid() {
        return Err(Refusal::Invalid);
    }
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
        match standing(conn, pilot)? {
            Standing::Good => {}
            Standing::Unlinked => return Err(Refusal::Unlinked(position)),
            Standing::Revoked => return Err(Refusal::Revoked(position)),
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
                Some(pilot) => session::allowed(conn, pilot)? && !destination.queue_refused(pilot),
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
    destination: &dyn Destination,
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
            .all(|entry| destination.skill(entry.skill))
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
                |plan| plan.entries == item.entries,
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
                    .all(|&attribute| destination.roll_attribute(slot.type_id, attribute))
            })
        });
        if !rolls_fit || !item.types().all(|id| destination.item(id)) {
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
        if !item.types().all(|id| destination.item(id)) {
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
        seal: seal(content, mapping),
    };
    Ok((preview, steps))
}

/// Every check a restore depends on, against storage as `conn` sees it now.
fn checked(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    destination: &dyn Destination,
) -> Result<(Preview, Vec<Step>), Refusal> {
    authorize(conn, content, mapping, destination)?;
    Ok(settle_all(conn, content, mapping, destination)?)
}

/// Say what a restore would do. Reads only.
pub fn preview(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    destination: &dyn Destination,
) -> Result<Preview, Refusal> {
    // One read snapshot. Dropping it writes nothing.
    let snapshot = conn.unchecked_transaction()?;
    let (preview, _) = checked(&snapshot, content, mapping, destination)?;
    tracing::debug!(adding = preview.adding(), "[DB] portable restore previewed");
    Ok(preview)
}

/// Restore exactly what `confirmed` showed, or nothing.
///
/// `confirmed` belongs to one archive and one set of pilot choices. Before
/// the write lock is asked for, the contents are checked, every chosen pilot
/// is checked, and the preview is worked out again from the contents, the
/// choices and storage: it must equal `confirmed`. All of that is then done a
/// second time inside one `BEGIN IMMEDIATE` transaction, and only then are
/// rows inserted. Existing rows are never updated or deleted. Any error drops
/// the transaction, which rolls every insert back.
pub fn restore(
    conn: &Connection,
    content: &Content,
    mapping: &[Target],
    destination: &dyn Destination,
    confirmed: &Preview,
    now: DateTime<Utc>,
) -> Result<Receipt, Refusal> {
    let stale = || {
        tracing::debug!("[DB] portable restore refused: not what the preview showed");
        Refusal::Changed
    };
    {
        let snapshot = conn.unchecked_transaction()?;
        let (current, _) = checked(&snapshot, content, mapping, destination)?;
        if current != *confirmed {
            return Err(stale());
        }
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (current, steps) = checked(&tx, content, mapping, destination)?;
    if current != *confirmed {
        return Err(stale());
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
                    // A plan description never travels (see the module text).
                    "",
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
                let refused = |pilot| destination.queue_refused(pilot);
                session::insert_in(&tx, owner, &members, &payload, &refused)?;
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

#[cfg(all(test, unix))]
mod tests {
    use super::pinned::Folder;
    use super::{read_file, write_file, FileError};
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{Error, Write};
    use std::os::unix::fs::symlink;

    fn name(text: &str) -> &OsStr {
        OsStr::new(text)
    }

    /// A folder is walked to once. Changing what its path leads to after
    /// that moves nothing: the file is created in, and read from, the folder
    /// that was walked to.
    #[test]
    fn portable_plan_restore_files_stay_in_the_folder_first_reached_when_its_path_is_swapped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (chosen, moved, elsewhere) = (
            root.join("chosen"),
            root.join("moved"),
            root.join("elsewhere"),
        );
        fs::create_dir(&chosen).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("plans.json"), b"theirs").unwrap();
        let folder = Folder::pin(&chosen).unwrap();

        // The path becomes a link to another folder.
        fs::rename(&chosen, &moved).unwrap();
        symlink(&elsewhere, &chosen).unwrap();
        folder
            .create(name("new.json"), |file| file.write_all(b"mine"))
            .unwrap();
        assert_eq!(fs::read(moved.join("new.json")).unwrap(), b"mine");
        assert!(!elsewhere.join("new.json").exists());
        fs::write(moved.join("plans.json"), b"ours").unwrap();
        assert_eq!(folder.read(name("plans.json")).unwrap(), b"ours");
        // Walking the same path again meets the link and stops.
        assert_eq!(
            write_file(&chosen.join("again.json"), b"x"),
            Err(FileError::Unsafe)
        );
        assert_eq!(
            read_file(&chosen.join("plans.json")),
            Err(FileError::Unsafe)
        );
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 1);

        // The path becomes a different real folder.
        fs::remove_file(&chosen).unwrap();
        fs::create_dir(&chosen).unwrap();
        folder
            .create(name("third.json"), |file| file.write_all(b"mine"))
            .unwrap();
        assert!(moved.join("third.json").exists());
        assert_eq!(fs::read_dir(&chosen).unwrap().count(), 0);

        // A link higher up the path is refused as well as one at its end.
        fs::create_dir(moved.join("inner")).unwrap();
        symlink(&moved, root.join("alias")).unwrap();
        let through = root.join("alias").join("inner");
        assert!(matches!(Folder::pin(&through), Err(FileError::Unsafe)));
        assert_eq!(
            write_file(&through.join("plans.json"), b"x"),
            Err(FileError::Unsafe)
        );
        assert_eq!(fs::read_dir(moved.join("inner")).unwrap().count(), 0);
        assert!(matches!(
            Folder::pin(&root.join("absent").join("inner")),
            Err(FileError::NoFolder)
        ));
        assert!(matches!(
            Folder::pin(std::path::Path::new("relative")),
            Err(FileError::Path)
        ));
    }

    /// A write that fails removes the incomplete file, and only that file.
    /// Whatever else has taken the name in the meantime is left alone.
    #[test]
    fn portable_plan_restore_failed_write_removes_only_the_file_it_created() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = Folder::pin(&root).unwrap();
        let full = || Err(Error::other("disk full"));

        // Nothing else happened: the half-written file is removed.
        let result = folder.create(name("a.json"), |file| {
            file.write_all(b"half")?;
            assert!(root.join("a.json").exists());
            full()
        });
        assert_eq!(result, Err(FileError::Io));
        assert!(!root.join("a.json").exists());

        // The name was taken by a new file before the write failed.
        let result = folder.create(name("b.json"), |file| {
            file.write_all(b"half")?;
            fs::remove_file(root.join("b.json"))?;
            fs::write(root.join("b.json"), b"someone else's")?;
            full()
        });
        assert_eq!(result, Err(FileError::Io));
        assert_eq!(fs::read(root.join("b.json")).unwrap(), b"someone else's");

        // Another file was moved over the name.
        let result = folder.create(name("c.json"), |file| {
            file.write_all(b"half")?;
            fs::write(root.join("staged"), b"moved in")?;
            fs::rename(root.join("staged"), root.join("c.json"))?;
            full()
        });
        assert_eq!(result, Err(FileError::Io));
        assert_eq!(fs::read(root.join("c.json")).unwrap(), b"moved in");

        // The name became a link to a file somewhere else. Neither the link
        // nor what it points to is removed.
        fs::write(root.join("kept"), b"kept").unwrap();
        let result = folder.create(name("d.json"), |file| {
            file.write_all(b"half")?;
            fs::remove_file(root.join("d.json"))?;
            symlink(root.join("kept"), root.join("d.json"))?;
            full()
        });
        assert_eq!(result, Err(FileError::Io));
        assert!(fs::symlink_metadata(root.join("d.json"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(root.join("kept")).unwrap(), b"kept");

        // The name is simply gone: there is nothing to remove.
        let result = folder.create(name("e.json"), |_| {
            fs::remove_file(root.join("e.json"))?;
            full()
        });
        assert_eq!(result, Err(FileError::Io));

        let mut left: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["b.json", "c.json", "d.json", "kept"]);

        // A write that succeeds leaves a complete owner-only file.
        use std::os::unix::fs::PermissionsExt;
        folder
            .create(name("f.json"), |file| file.write_all(b"whole"))
            .unwrap();
        assert_eq!(fs::read(root.join("f.json")).unwrap(), b"whole");
        let mode = fs::metadata(root.join("f.json")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
}
