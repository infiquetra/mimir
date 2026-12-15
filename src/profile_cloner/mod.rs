//! Whole-file cloning of EVE client profile settings (#707).
//!
//! `core_char_<id>.dat` and `core_user_<id>.dat` are copied byte for byte and
//! never parsed. Every batch refuses to start while an EVE client runs, saves
//! the files it will change into a timestamped backup, replaces each target
//! through a sibling temporary file and a rename, and puts the old bytes back
//! if any write fails. No path, file name, or numeric ID is logged.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

/// Real settings files are a few megabytes at most.
pub const MAX_DAT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MANIFEST: &str = "manifest.json";
const STAMP: &str = "%Y%m%dT%H%M%SZ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    #[error("not found")]
    NotFound,
    #[error("symbolic link")]
    Symlink,
    #[error("not a regular file or folder")]
    NotRegular,
    #[error("already exists")]
    Exists,
    #[error("larger than expected")]
    TooLarge,
    #[error("content changed while it was being checked")]
    Mismatch,
    #[error("not supported on this platform")]
    Unsupported,
    #[error("{0}")]
    Other(std::io::ErrorKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub len: u64,
    /// Unix seconds. Only regular files report one.
    pub modified: Option<i64>,
}

/// The only file operations the cloner performs. Every call names a folder and
/// one entry inside it, and no implementation may follow a symbolic link in
/// any part of the folder path or in the entry itself.
pub trait ProfileFs: Send + Sync {
    fn list(&self, dir: &Path) -> Result<Vec<Entry>, FsError>;
    fn read(&self, dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>, FsError>;
    /// Create a new file that did not exist and flush it to disk.
    fn create(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), FsError>;
    /// Rename inside one folder, replacing any existing entry in one step.
    fn rename(&self, dir: &Path, from: &str, to: &str) -> Result<(), FsError>;
    fn remove(&self, dir: &Path, name: &str) -> Result<(), FsError>;
    /// Create the folder and any missing parents, private to the user.
    fn make_dir(&self, dir: &Path) -> Result<(), FsError>;
    fn remove_dir(&self, parent: &Path, name: &str) -> Result<(), FsError>;
}

/// Reports the process IDs of running EVE clients, or `None` when the check
/// itself is unavailable. An unavailable check refuses every write.
pub trait ClientProbe: Send + Sync {
    fn client_pids(&self) -> Option<Vec<u32>>;
}

/// The same identity test the multibox switcher applies (#709).
pub fn is_eve_client(bundle: Option<&str>, executable: Option<&str>) -> bool {
    bundle.is_some_and(|id| id.eq_ignore_ascii_case("com.ccpgames.eveonline"))
        || executable.is_some_and(|name| name.eq_ignore_ascii_case("exefile"))
}

/// Asks macOS which applications are running. Other platforms cannot tell.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProbe;

impl ClientProbe for SystemProbe {
    #[cfg(target_os = "macos")]
    fn client_pids(&self) -> Option<Vec<u32>> {
        // AppKit documents this list as safe to read from any thread.
        objc2::rc::autoreleasepool(|_| {
            let apps = objc2_app_kit::NSWorkspace::sharedWorkspace().runningApplications();
            let mut pids = Vec::new();
            for app in apps.to_vec() {
                let bundle = app.bundleIdentifier().map(|id| id.to_string());
                let executable = app
                    .executableURL()
                    .and_then(|url| url.lastPathComponent())
                    .map(|name| name.to_string());
                if !app.isTerminated() && is_eve_client(bundle.as_deref(), executable.as_deref()) {
                    pids.push(u32::try_from(app.processIdentifier()).unwrap_or(0));
                }
            }
            Some(pids)
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn client_pids(&self) -> Option<Vec<u32>> {
        None
    }
}

/// A fixed answer for demo mode and tests.
#[derive(Debug, Default, Clone)]
pub struct FixedProbe(pub Option<Vec<u32>>);

impl ClientProbe for FixedProbe {
    fn client_pids(&self) -> Option<Vec<u32>> {
        self.0.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
    #[error("the folder or something in it is a symbolic link")]
    Symlink,
    #[error("the path leaves the selected profile folder")]
    Escapes,
    #[error("the file name is not an EVE character or account settings file")]
    FileName,
    #[error("the folder is not an EVE settings profile")]
    Folder,
    #[error("a settings file is missing or is not a regular file")]
    NotRegular,
    #[error("source and target must be different files of the same kind")]
    Pairing,
    #[error("a settings file is larger than expected")]
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloneError {
    #[error("Quit EVE first. Running clients: {0}")]
    ClientRunning(usize),
    #[error("Could not check for running EVE clients, so nothing was changed")]
    ProbeUnavailable,
    #[error("Refused: {0}")]
    Rejected(Rejection),
    #[error("Could not read the profile folder: {0}")]
    Read(FsError),
    #[error("Backup failed, so no profile file was changed: {0}")]
    Backup(FsError),
    #[error(
        "A write failed ({cause}). Every changed file was put back. Files restored: {restored}"
    )]
    RolledBack { cause: FsError, restored: usize },
    #[error(
        "A write failed ({cause}) and {unrestored} file(s) could not be put back. \
         The backup from before the change is kept"
    )]
    RollbackIncomplete {
        cause: FsError,
        bundle: String,
        unrestored: usize,
    },
    #[error("The backup is damaged or incomplete, so nothing was changed")]
    BadBundle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DatKind {
    Character,
    Account,
}

/// `^core_(char|user)_[0-9]+\.dat$`, returning the kind and the digits.
pub fn dat_kind(name: &str) -> Option<(DatKind, &str)> {
    let stem = name.strip_suffix(".dat")?;
    let (kind, digits) = match stem.strip_prefix("core_char_") {
        Some(digits) => (DatKind::Character, digits),
        None => (DatKind::Account, stem.strip_prefix("core_user_")?),
    };
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some((kind, digits))
}

fn single(name: &str) -> bool {
    !name.contains(['/', '\\', '\0'])
        && matches!(
            Path::new(name).components().collect::<Vec<_>>()[..],
            [Component::Normal(_)]
        )
}

fn checked_name(name: &str) -> Result<DatKind, Rejection> {
    if !name.is_empty() && !single(name) {
        return Err(Rejection::Escapes);
    }
    dat_kind(name)
        .map(|(kind, _)| kind)
        .ok_or(Rejection::FileName)
}

fn checked_folder(dir: &Path) -> Result<&str, Rejection> {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(Rejection::Escapes);
    }
    dir.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("settings_"))
        .filter(|name| !name.is_empty())
        .ok_or(Rejection::Folder)
}

fn rejected(error: FsError) -> CloneError {
    match error {
        FsError::Symlink => CloneError::Rejected(Rejection::Symlink),
        FsError::NotRegular | FsError::NotFound => CloneError::Rejected(Rejection::NotRegular),
        FsError::TooLarge => CloneError::Rejected(Rejection::TooLarge),
        other => CloneError::Read(other),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatFile {
    pub name: String,
    pub kind: DatKind,
    pub len: u64,
    pub modified: Option<i64>,
}

impl DatFile {
    /// The numeric ID in the file name, for name lookup only. Never display it.
    pub fn id(&self) -> Option<i64> {
        dat_kind(&self.name)?.1.parse().ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub dir: PathBuf,
    /// `Default` for `settings_Default`.
    pub name: String,
    /// Position of the client install among those found, starting at one.
    pub install: usize,
    pub files: Vec<DatFile>,
    /// Why this folder cannot be cloned or restored.
    pub blocked: Option<Rejection>,
}

/// The standard macOS location of EVE client settings. Never created here.
pub fn default_root() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    Some(
        directories::BaseDirs::new()?
            .data_dir()
            .join("CCP")
            .join("EVE"),
    )
}

/// Lists the character and account files of one profile folder. The folder is
/// refused if it, a parent, or any entry in it is a symbolic link.
pub fn inspect(fs: &dyn ProfileFs, dir: &Path) -> Result<Vec<DatFile>, CloneError> {
    checked_folder(dir).map_err(CloneError::Rejected)?;
    let mut files = Vec::new();
    for entry in fs.list(dir).map_err(rejected)? {
        if entry.kind == EntryKind::Symlink {
            return Err(CloneError::Rejected(Rejection::Symlink));
        }
        let Some((kind, _)) = dat_kind(&entry.name) else {
            continue;
        };
        if entry.kind != EntryKind::File {
            return Err(CloneError::Rejected(Rejection::NotRegular));
        }
        if entry.len > MAX_DAT_BYTES {
            return Err(CloneError::Rejected(Rejection::TooLarge));
        }
        files.push(DatFile {
            name: entry.name,
            kind,
            len: entry.len,
            modified: entry.modified,
        });
    }
    files.sort_by(|a, b| (a.kind, a.name.len(), &a.name).cmp(&(b.kind, b.name.len(), &b.name)));
    Ok(files)
}

/// Finds `settings_<Profile>` folders under each Tranquility client install.
pub fn discover(fs: &dyn ProfileFs, root: &Path) -> Result<Vec<Profile>, CloneError> {
    let mut installs = match fs.list(root) {
        Ok(entries) => entries,
        Err(FsError::NotFound) => return Ok(Vec::new()),
        Err(error) => return Err(rejected(error)),
    };
    installs.sort_by(|a, b| a.name.cmp(&b.name));
    let mut profiles = Vec::new();
    let mut install = 0;
    for entry in installs {
        if entry.kind != EntryKind::Dir || !entry.name.ends_with("_tranquility") {
            continue;
        }
        install += 1;
        let home = root.join(&entry.name);
        let Ok(mut folders) = fs.list(&home) else {
            continue;
        };
        folders.sort_by(|a, b| a.name.cmp(&b.name));
        for folder in folders {
            let Some(name) = folder
                .name
                .strip_prefix("settings_")
                .filter(|n| !n.is_empty())
            else {
                continue;
            };
            let dir = home.join(&folder.name);
            let (files, blocked) = match folder.kind {
                EntryKind::Dir => match inspect(fs, &dir) {
                    Ok(files) => (files, None),
                    Err(CloneError::Rejected(why)) => (Vec::new(), Some(why)),
                    Err(_) => continue,
                },
                EntryKind::Symlink => (Vec::new(), Some(Rejection::Symlink)),
                _ => continue,
            };
            profiles.push(Profile {
                dir,
                name: name.to_string(),
                install,
                files,
                blocked,
            });
        }
    }
    tracing::debug!(
        installs = install,
        profiles = profiles.len(),
        "[DAEMON] scanned EVE client profile folders"
    );
    Ok(profiles)
}

/// One planned whole-file copy and how the target compares today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    pub source: String,
    pub target: String,
    pub kind: DatKind,
    pub source_len: u64,
    pub target_len: u64,
    pub target_modified: Option<i64>,
    pub identical: bool,
}

fn check_pairs(files: &[DatFile], pairs: &[(String, String)]) -> Result<(), Rejection> {
    let known: BTreeSet<&str> = files.iter().map(|file| file.name.as_str()).collect();
    let mut targets = BTreeSet::new();
    for (source, target) in pairs {
        if checked_name(source)? != checked_name(target)? || source == target {
            return Err(Rejection::Pairing);
        }
        if !known.contains(source.as_str()) || !known.contains(target.as_str()) {
            return Err(Rejection::NotRegular);
        }
        if !targets.insert(target.as_str()) {
            return Err(Rejection::Pairing);
        }
    }
    if pairs
        .iter()
        .any(|(source, _)| targets.contains(source.as_str()))
    {
        return Err(Rejection::Pairing);
    }
    Ok(())
}

fn read_sources(
    fs: &dyn ProfileFs,
    dir: &Path,
    pairs: &[(String, String)],
) -> Result<BTreeMap<String, Vec<u8>>, CloneError> {
    let mut sources = BTreeMap::new();
    for (source, _) in pairs {
        if !sources.contains_key(source) {
            let bytes = fs.read(dir, source, MAX_DAT_BYTES).map_err(rejected)?;
            sources.insert(source.clone(), bytes);
        }
    }
    Ok(sources)
}

/// Compares each source with its target without writing anything.
pub fn preview(
    fs: &dyn ProfileFs,
    dir: &Path,
    pairs: &[(String, String)],
) -> Result<Vec<Replacement>, CloneError> {
    let files = inspect(fs, dir)?;
    check_pairs(&files, pairs).map_err(CloneError::Rejected)?;
    let sources = read_sources(fs, dir, pairs)?;
    let mut rows = Vec::new();
    for (source, target) in pairs {
        let bytes = &sources[source];
        let current = fs.read(dir, target, MAX_DAT_BYTES).map_err(rejected)?;
        let file = files.iter().find(|file| file.name == *target);
        rows.push(Replacement {
            source: source.clone(),
            target: target.clone(),
            kind: checked_name(target).map_err(CloneError::Rejected)?,
            source_len: bytes.len() as u64,
            target_len: current.len() as u64,
            target_modified: file.and_then(|file| file.modified),
            identical: *bytes == current,
        });
    }
    Ok(rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Clone,
    Restore,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    reason: Reason,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    name: String,
    len: u64,
    sha256: String,
}

/// One timestamped backup of the files a batch was about to change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub id: String,
    /// Unix seconds, taken from the bundle name.
    pub created: i64,
    pub reason: Reason,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receipt {
    /// The backup taken before writing. `None` when nothing needed to change.
    pub bundle: Option<Bundle>,
    pub written: usize,
    pub unchanged: usize,
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Backups of one profile live under a name derived from its folder path, so
/// no private path appears in the backup tree.
fn profile_key(dir: &Path) -> String {
    digest(dir.to_string_lossy().as_bytes())[..16].to_string()
}

/// `YYYYMMDDTHHMMSSZ` with an optional `-N` suffix, and nothing else.
fn bundle_time(id: &str) -> Option<i64> {
    let (stamp, serial) = match id.split_once('-') {
        Some((stamp, serial)) => (stamp, Some(serial)),
        None => (id, None),
    };
    if serial.is_some_and(|n| n.is_empty() || n.len() > 3 || !n.bytes().all(|b| b.is_ascii_digit()))
        || stamp.len() != 16
        || !stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'T' || b == b'Z')
    {
        return None;
    }
    let time = NaiveDateTime::parse_from_str(stamp, STAMP).ok()?;
    Some(time.and_utc().timestamp())
}

fn read_manifest(fs: &dyn ProfileFs, bundle: &Path) -> Option<Manifest> {
    let raw = fs.read(bundle, MANIFEST, MAX_MANIFEST_BYTES).ok()?;
    let manifest: Manifest = serde_json::from_slice(&raw).ok()?;
    let mut names = BTreeSet::new();
    (manifest.version == 1
        && manifest
            .files
            .iter()
            .all(|file| checked_name(&file.name).is_ok() && names.insert(file.name.as_str())))
    .then_some(manifest)
}

/// Complete backups of one profile, newest first. Unfinished or unreadable
/// bundle folders are left alone and not listed.
pub fn bundles(fs: &dyn ProfileFs, backups: &Path, dir: &Path) -> Vec<Bundle> {
    let folder = backups.join(profile_key(dir));
    let mut found = Vec::new();
    for entry in fs.list(&folder).unwrap_or_default() {
        let Some(created) = bundle_time(&entry.name).filter(|_| entry.kind == EntryKind::Dir)
        else {
            continue;
        };
        if let Some(manifest) = read_manifest(fs, &folder.join(&entry.name)) {
            found.push(Bundle {
                id: entry.name,
                created,
                reason: manifest.reason,
                files: manifest.files.into_iter().map(|file| file.name).collect(),
            });
        }
    }
    found.sort_by(|a, b| (b.created, &b.id).cmp(&(a.created, &a.id)));
    found
}

/// Reads a backup and checks every file against its recorded size and hash.
fn load(fs: &dyn ProfileFs, folder: &Path, id: &str) -> Result<Vec<(String, Vec<u8>)>, CloneError> {
    bundle_time(id).ok_or(CloneError::BadBundle)?;
    let bundle = folder.join(id);
    let entries = fs.list(&bundle).map_err(|_| CloneError::BadBundle)?;
    let manifest = read_manifest(fs, &bundle).ok_or(CloneError::BadBundle)?;
    let expected: BTreeSet<&str> = manifest
        .files
        .iter()
        .map(|file| file.name.as_str())
        .chain([MANIFEST])
        .collect();
    if entries.len() != expected.len()
        || entries
            .iter()
            .any(|entry| entry.kind != EntryKind::File || !expected.contains(entry.name.as_str()))
    {
        return Err(CloneError::BadBundle);
    }
    let mut files = Vec::new();
    for file in &manifest.files {
        let bytes = fs
            .read(&bundle, &file.name, MAX_DAT_BYTES)
            .map_err(|_| CloneError::BadBundle)?;
        if bytes.len() as u64 != file.len || digest(&bytes) != file.sha256 {
            return Err(CloneError::BadBundle);
        }
        files.push((file.name.clone(), bytes));
    }
    Ok(files)
}

fn refuse_if_running(probe: &dyn ClientProbe) -> Result<(), CloneError> {
    match probe.client_pids() {
        None => Err(CloneError::ProbeUnavailable),
        Some(pids) if !pids.is_empty() => {
            tracing::debug!(
                clients = pids.len(),
                "[DAEMON] profile write refused while EVE runs"
            );
            Err(CloneError::ClientRunning(pids.len()))
        }
        Some(_) => Ok(()),
    }
}

struct Change {
    name: String,
    bytes: Vec<u8>,
    /// The target's bytes before the batch. `None` when it did not exist.
    prior: Option<Vec<u8>>,
}

/// Write beside the target, then rename over it. Readers see the old file or
/// the new one, never part of either.
fn replace(fs: &dyn ProfileFs, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), FsError> {
    let temp = format!(".{name}.{:016x}.vardis-tmp", rand::random::<u64>());
    fs.create(dir, &temp, bytes)?;
    fs.rename(dir, &temp, name).inspect_err(|_| {
        let _ = fs.remove(dir, &temp);
    })
}

/// Put one target back to its state before the batch. Looks at what is on disk
/// now, so it is correct whichever step of the write failed.
fn undo(fs: &dyn ProfileFs, dir: &Path, change: &Change) -> Result<bool, FsError> {
    let current = match fs.read(dir, &change.name, MAX_DAT_BYTES) {
        Ok(bytes) => Some(bytes),
        Err(FsError::NotFound) => None,
        Err(error) => return Err(error),
    };
    if current == change.prior {
        return Ok(false);
    }
    match &change.prior {
        Some(bytes) => replace(fs, dir, &change.name, bytes)?,
        None => fs.remove(dir, &change.name)?,
    }
    Ok(true)
}

fn discard(fs: &dyn ProfileFs, folder: &Path, name: &str, changes: &[Change]) {
    let bundle = folder.join(name);
    for change in changes {
        let _ = fs.remove(&bundle, &change.name);
    }
    let _ = fs.remove(&bundle, MANIFEST);
    let _ = fs.remove_dir(folder, name);
}

/// Saves the current bytes of every file about to change. The bundle is built
/// under a `.partial` name and renamed when complete, so a listed bundle is
/// always a whole one.
fn snapshot(
    fs: &dyn ProfileFs,
    folder: &Path,
    changes: &[Change],
    reason: Reason,
    now: DateTime<Utc>,
) -> Result<Bundle, FsError> {
    fs.make_dir(folder)?;
    let taken: BTreeSet<String> = fs.list(folder)?.into_iter().map(|e| e.name).collect();
    let stamp = now.format(STAMP).to_string();
    let id = (1..1000)
        .map(|n| match n {
            1 => stamp.clone(),
            n => format!("{stamp}-{n}"),
        })
        .find(|id| !taken.contains(id) && !taken.contains(&format!("{id}.partial")))
        .ok_or(FsError::Exists)?;
    let partial = format!("{id}.partial");
    let staging = folder.join(&partial);
    let build = || {
        fs.make_dir(&staging)?;
        let mut files = Vec::new();
        for change in changes {
            let Some(prior) = &change.prior else {
                continue;
            };
            fs.create(&staging, &change.name, prior)?;
            if fs.read(&staging, &change.name, MAX_DAT_BYTES)? != *prior {
                return Err(FsError::Mismatch);
            }
            files.push(ManifestFile {
                name: change.name.clone(),
                len: prior.len() as u64,
                sha256: digest(prior),
            });
        }
        let manifest = Manifest {
            version: 1,
            reason,
            files,
        };
        let json = serde_json::to_vec_pretty(&manifest)
            .map_err(|_| FsError::Other(std::io::ErrorKind::InvalidData))?;
        fs.create(&staging, MANIFEST, &json)?;
        fs.rename(folder, &partial, &id)?;
        Ok(manifest)
    };
    match build() {
        Ok(manifest) => Ok(Bundle {
            created: bundle_time(&id).unwrap_or_else(|| now.timestamp()),
            id,
            reason,
            files: manifest.files.into_iter().map(|file| file.name).collect(),
        }),
        Err(error) => {
            discard(fs, folder, &partial, changes);
            Err(error)
        }
    }
}

/// The one write path for cloning and restoring.
fn apply(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    dir: &Path,
    backups: &Path,
    writes: Vec<(String, Vec<u8>)>,
    reason: Reason,
    now: DateTime<Utc>,
) -> Result<Receipt, CloneError> {
    refuse_if_running(probe)?;
    let mut changes = Vec::new();
    let mut unchanged = 0;
    for (name, bytes) in writes {
        let prior = match fs.read(dir, &name, MAX_DAT_BYTES) {
            Ok(prior) => Some(prior),
            // Only a restore may bring back a file that has since been removed.
            Err(FsError::NotFound) if reason == Reason::Restore => None,
            Err(error) => return Err(rejected(error)),
        };
        if prior.as_deref() == Some(bytes.as_slice()) {
            unchanged += 1;
        } else {
            changes.push(Change { name, bytes, prior });
        }
    }
    if changes.is_empty() {
        return Ok(Receipt {
            bundle: None,
            written: 0,
            unchanged,
        });
    }

    let folder = backups.join(profile_key(dir));
    let bundle = snapshot(fs, &folder, &changes, reason, now).map_err(CloneError::Backup)?;
    // Look again right before the first profile write. EVE rewrites these
    // files when a client exits, which would silently undo the batch.
    if let Err(refusal) = refuse_if_running(probe) {
        discard(fs, &folder, &bundle.id, &changes);
        return Err(refusal);
    }

    let mut failure = changes
        .iter()
        .find_map(|change| replace(fs, dir, &change.name, &change.bytes).err());
    if failure.is_none() {
        failure =
            changes
                .iter()
                .find_map(|change| match fs.read(dir, &change.name, MAX_DAT_BYTES) {
                    Ok(bytes) if bytes == change.bytes => None,
                    Ok(_) => Some(FsError::Mismatch),
                    Err(error) => Some(error),
                });
    }
    if let Some(cause) = failure {
        let (mut restored, mut unrestored) = (0, 0);
        for change in changes.iter().rev() {
            match undo(fs, dir, change) {
                Ok(true) => restored += 1,
                Ok(false) => {}
                Err(_) => unrestored += 1,
            }
        }
        tracing::warn!(
            restored,
            unrestored,
            "[DAEMON] profile write failed and was rolled back"
        );
        return Err(if unrestored == 0 {
            CloneError::RolledBack { cause, restored }
        } else {
            CloneError::RollbackIncomplete {
                cause,
                bundle: bundle.id,
                unrestored,
            }
        });
    }
    tracing::debug!(
        written = changes.len(),
        unchanged,
        "[DAEMON] profile files replaced after backup"
    );
    Ok(Receipt {
        bundle: Some(bundle),
        written: changes.len(),
        unchanged,
    })
}

/// Copies each source over its target. `pairs` holds bare file names inside
/// `dir`. Targets that already match are left untouched and not backed up.
pub fn clone_profile(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    dir: &Path,
    backups: &Path,
    pairs: &[(String, String)],
    now: DateTime<Utc>,
) -> Result<Receipt, CloneError> {
    let files = inspect(fs, dir)?;
    check_pairs(&files, pairs).map_err(CloneError::Rejected)?;
    refuse_if_running(probe)?;
    let sources = read_sources(fs, dir, pairs)?;
    let writes = pairs
        .iter()
        .map(|(source, target)| (target.clone(), sources[source].clone()))
        .collect();
    apply(fs, probe, dir, backups, writes, Reason::Clone, now)
}

/// Puts every file of one backup back, byte for byte. The files it replaces
/// are backed up first, so a restore can itself be undone.
pub fn restore(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    dir: &Path,
    backups: &Path,
    id: &str,
    now: DateTime<Utc>,
) -> Result<Receipt, CloneError> {
    inspect(fs, dir)?;
    refuse_if_running(probe)?;
    let writes = load(fs, &backups.join(profile_key(dir)), id)?;
    apply(fs, probe, dir, backups, writes, Reason::Restore, now)
}

/// The real file system. Every call walks the folder path one part at a time
/// without following links, then works relative to that open folder.
#[derive(Debug, Default, Clone, Copy)]
pub struct DiskFs;

#[cfg(unix)]
mod disk {
    use super::{single, DiskFs, Entry, EntryKind, FsError, ProfileFs};
    use rustix::fd::OwnedFd;
    use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, CWD};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, Path};
    use std::time::UNIX_EPOCH;

    const FOLDER: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    fn convert(error: Errno) -> FsError {
        match error {
            Errno::NOENT => FsError::NotFound,
            Errno::EXIST => FsError::Exists,
            Errno::LOOP | Errno::MLINK => FsError::Symlink,
            Errno::NOTDIR | Errno::ISDIR => FsError::NotRegular,
            other => FsError::Other(std::io::Error::from(other).kind()),
        }
    }

    fn io(error: std::io::Error) -> FsError {
        FsError::Other(error.kind())
    }

    fn kind(dir: &OwnedFd, name: &OsStr) -> Result<EntryKind, Errno> {
        let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => EntryKind::File,
            FileType::Directory => EntryKind::Dir,
            FileType::Symlink => EntryKind::Symlink,
            _ => EntryKind::Other,
        })
    }

    /// Name the reason an open failed without trusting the error number, which
    /// differs between systems for a link opened with `NOFOLLOW`.
    fn explain(dir: &OwnedFd, name: &OsStr, error: Errno) -> FsError {
        match kind(dir, name) {
            Ok(EntryKind::Symlink) => FsError::Symlink,
            Ok(EntryKind::Other) => FsError::NotRegular,
            Err(Errno::NOENT) => FsError::NotFound,
            _ => convert(error),
        }
    }

    fn open_dir(path: &Path, create: bool) -> Result<OwnedFd, FsError> {
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return Err(FsError::NotRegular);
        }
        let mut dir = fs::openat(CWD, "/", FOLDER, Mode::empty()).map_err(convert)?;
        for part in path.components() {
            let Component::Normal(name) = part else {
                continue;
            };
            let next = match fs::openat(&dir, name, FOLDER, Mode::empty()) {
                Err(Errno::NOENT) if create => {
                    match fs::mkdirat(&dir, name, Mode::RWXU) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(convert(error)),
                    }
                    fs::openat(&dir, name, FOLDER, Mode::empty())
                }
                other => other,
            };
            dir = next.map_err(|error| explain(&dir, name, error))?;
        }
        Ok(dir)
    }

    fn open_file(dir: &OwnedFd, name: &str) -> Result<File, FsError> {
        // The entry can change between a check and the open, so refuse links
        // and pipes at the open itself and test the descriptor afterwards.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(
            fs::openat(dir, name, flags, Mode::empty())
                .map_err(|error| explain(dir, OsStr::new(name), error))?,
        );
        if !file.metadata().map_err(io)?.is_file() {
            return Err(FsError::NotRegular);
        }
        Ok(file)
    }

    fn named(name: &str) -> Result<&str, FsError> {
        single(name).then_some(name).ok_or(FsError::NotRegular)
    }

    impl ProfileFs for DiskFs {
        fn list(&self, dir: &Path) -> Result<Vec<Entry>, FsError> {
            let folder = open_dir(dir, false)?;
            let mut entries = Vec::new();
            for entry in Dir::read_from(&folder).map_err(convert)? {
                let entry = entry.map_err(convert)?;
                let raw = entry.file_name().to_bytes();
                if raw == b"." || raw == b".." {
                    continue;
                }
                let name = OsStr::from_bytes(raw);
                let kind = kind(&folder, name).map_err(convert)?;
                let (mut len, mut modified) = (0, None);
                if let (EntryKind::File, Some(name)) = (kind, name.to_str()) {
                    let meta = open_file(&folder, name)?.metadata().map_err(io)?;
                    len = meta.len();
                    modified = meta
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .and_then(|age| i64::try_from(age.as_secs()).ok());
                }
                entries.push(Entry {
                    name: name.to_string_lossy().into_owned(),
                    kind,
                    len,
                    modified,
                });
            }
            Ok(entries)
        }

        fn read(&self, dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>, FsError> {
            let file = open_file(&open_dir(dir, false)?, named(name)?)?;
            if file.metadata().map_err(io)?.len() > limit {
                return Err(FsError::TooLarge);
            }
            let mut bytes = Vec::new();
            file.take(limit + 1).read_to_end(&mut bytes).map_err(io)?;
            if bytes.len() as u64 > limit {
                return Err(FsError::TooLarge);
            }
            Ok(bytes)
        }

        fn create(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), FsError> {
            let name = named(name)?;
            let folder = open_dir(dir, false)?;
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut file = File::from(
                fs::openat(&folder, name, flags, Mode::RUSR | Mode::WUSR).map_err(convert)?,
            );
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| {
                    let _ = fs::unlinkat(&folder, name, AtFlags::empty());
                    io(error)
                })
        }

        fn rename(&self, dir: &Path, from: &str, to: &str) -> Result<(), FsError> {
            let folder = open_dir(dir, false)?;
            fs::renameat(&folder, named(from)?, &folder, named(to)?).map_err(convert)?;
            fs::fsync(&folder).map_err(convert)
        }

        fn remove(&self, dir: &Path, name: &str) -> Result<(), FsError> {
            let folder = open_dir(dir, false)?;
            fs::unlinkat(&folder, named(name)?, AtFlags::empty()).map_err(convert)
        }

        fn make_dir(&self, dir: &Path) -> Result<(), FsError> {
            open_dir(dir, true).map(drop)
        }

        fn remove_dir(&self, parent: &Path, name: &str) -> Result<(), FsError> {
            let folder = open_dir(parent, false)?;
            fs::unlinkat(&folder, named(name)?, AtFlags::REMOVEDIR).map_err(convert)
        }
    }
}

#[cfg(not(unix))]
impl ProfileFs for DiskFs {
    fn list(&self, _: &Path) -> Result<Vec<Entry>, FsError> {
        Err(FsError::Unsupported)
    }
    fn read(&self, _: &Path, _: &str, _: u64) -> Result<Vec<u8>, FsError> {
        Err(FsError::Unsupported)
    }
    fn create(&self, _: &Path, _: &str, _: &[u8]) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
    fn rename(&self, _: &Path, _: &str, _: &str) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
    fn remove(&self, _: &Path, _: &str) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
    fn make_dir(&self, _: &Path) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
    fn remove_dir(&self, _: &Path, _: &str) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Dir,
    File(Vec<u8>, i64),
    Symlink,
}

/// A virtual profile tree held in memory. Demo mode clones and restores here,
/// so it never reads or writes the pilot's real EVE folder.
#[derive(Debug, Default)]
pub struct MemoryFs {
    nodes: Mutex<BTreeMap<PathBuf, Node>>,
    clock: AtomicI64,
}

impl MemoryFs {
    fn nodes(&self) -> std::sync::MutexGuard<'_, BTreeMap<PathBuf, Node>> {
        self.nodes
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn add(&self, path: &Path, node: Node) {
        let mut nodes = self.nodes();
        for parent in path.ancestors().skip(1).filter(|p| p.parent().is_some()) {
            nodes.entry(parent.to_path_buf()).or_insert(Node::Dir);
        }
        nodes.insert(path.to_path_buf(), node);
    }

    pub fn add_dir(&self, path: &Path) {
        self.add(path, Node::Dir);
    }

    pub fn add_file(&self, path: &Path, bytes: &[u8], modified: i64) {
        self.add(path, Node::File(bytes.to_vec(), modified));
    }

    pub fn add_symlink(&self, path: &Path) {
        self.add(path, Node::Symlink);
    }

    /// The modified time given to files written from now on.
    pub fn set_clock(&self, now: i64) {
        self.clock.store(now, Ordering::Relaxed);
    }

    pub fn file(&self, path: &Path) -> Option<Vec<u8>> {
        match self.nodes().get(path) {
            Some(Node::File(bytes, _)) => Some(bytes.clone()),
            _ => None,
        }
    }

    fn folder(nodes: &BTreeMap<PathBuf, Node>, dir: &Path) -> Result<(), FsError> {
        if !dir.is_absolute() || dir.components().any(|part| part == Component::ParentDir) {
            return Err(FsError::NotRegular);
        }
        let mut parts: Vec<&Path> = dir.ancestors().filter(|p| p.parent().is_some()).collect();
        parts.reverse();
        for part in parts {
            match nodes.get(part) {
                Some(Node::Dir) => {}
                Some(Node::Symlink) => return Err(FsError::Symlink),
                Some(Node::File(..)) => return Err(FsError::NotRegular),
                None => return Err(FsError::NotFound),
            }
        }
        Ok(())
    }

    fn entry(dir: &Path, name: &str) -> Result<PathBuf, FsError> {
        single(name)
            .then(|| dir.join(name))
            .ok_or(FsError::NotRegular)
    }
}

impl ProfileFs for MemoryFs {
    fn list(&self, dir: &Path) -> Result<Vec<Entry>, FsError> {
        let nodes = self.nodes();
        Self::folder(&nodes, dir)?;
        Ok(nodes
            .iter()
            .filter(|(path, _)| path.parent() == Some(dir))
            .filter_map(|(path, node)| {
                let (kind, len, modified) = match node {
                    Node::Dir => (EntryKind::Dir, 0, None),
                    Node::File(bytes, at) => (EntryKind::File, bytes.len() as u64, Some(*at)),
                    Node::Symlink => (EntryKind::Symlink, 0, None),
                };
                Some(Entry {
                    name: path.file_name()?.to_string_lossy().into_owned(),
                    kind,
                    len,
                    modified,
                })
            })
            .collect())
    }

    fn read(&self, dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>, FsError> {
        let nodes = self.nodes();
        Self::folder(&nodes, dir)?;
        match nodes.get(&Self::entry(dir, name)?) {
            Some(Node::File(bytes, _)) if bytes.len() as u64 > limit => Err(FsError::TooLarge),
            Some(Node::File(bytes, _)) => Ok(bytes.clone()),
            Some(Node::Symlink) => Err(FsError::Symlink),
            Some(Node::Dir) => Err(FsError::NotRegular),
            None => Err(FsError::NotFound),
        }
    }

    fn create(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), FsError> {
        let mut nodes = self.nodes();
        Self::folder(&nodes, dir)?;
        let path = Self::entry(dir, name)?;
        if nodes.contains_key(&path) {
            return Err(FsError::Exists);
        }
        let now = self.clock.load(Ordering::Relaxed);
        nodes.insert(path, Node::File(bytes.to_vec(), now));
        Ok(())
    }

    fn rename(&self, dir: &Path, from: &str, to: &str) -> Result<(), FsError> {
        let mut nodes = self.nodes();
        Self::folder(&nodes, dir)?;
        let (from, to) = (Self::entry(dir, from)?, Self::entry(dir, to)?);
        let node = nodes.remove(&from).ok_or(FsError::NotFound)?;
        let moved: Vec<PathBuf> = nodes
            .keys()
            .filter(|path| path.starts_with(&from))
            .cloned()
            .collect();
        for path in moved {
            if let (Some(child), Ok(rest)) = (nodes.remove(&path), path.strip_prefix(&from)) {
                nodes.insert(to.join(rest), child);
            }
        }
        nodes.insert(to, node);
        Ok(())
    }

    fn remove(&self, dir: &Path, name: &str) -> Result<(), FsError> {
        let mut nodes = self.nodes();
        Self::folder(&nodes, dir)?;
        let path = Self::entry(dir, name)?;
        match nodes.get(&path) {
            Some(Node::Dir) => Err(FsError::NotRegular),
            Some(_) => nodes.remove(&path).map(drop).ok_or(FsError::NotFound),
            None => Err(FsError::NotFound),
        }
    }

    fn make_dir(&self, dir: &Path) -> Result<(), FsError> {
        let mut nodes = self.nodes();
        let mut parts: Vec<&Path> = dir.ancestors().filter(|p| p.parent().is_some()).collect();
        parts.reverse();
        for part in parts {
            match nodes.get(part) {
                Some(Node::Dir) => {}
                Some(Node::Symlink) => return Err(FsError::Symlink),
                Some(Node::File(..)) => return Err(FsError::NotRegular),
                None => {
                    nodes.insert(part.to_path_buf(), Node::Dir);
                }
            }
        }
        Ok(())
    }

    fn remove_dir(&self, parent: &Path, name: &str) -> Result<(), FsError> {
        let mut nodes = self.nodes();
        Self::folder(&nodes, parent)?;
        let path = Self::entry(parent, name)?;
        if nodes.get(&path) != Some(&Node::Dir) {
            return Err(FsError::NotFound);
        }
        if nodes.keys().any(|other| other.parent() == Some(&path)) {
            return Err(FsError::Exists);
        }
        nodes.remove(&path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: &str = "/virtual/CCP/EVE/client_tq_tranquility/settings_Default";
    const BACKUPS: &str = "/virtual/backups";

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_904_900, 0).unwrap()
    }

    fn tree() -> MemoryFs {
        let fs = MemoryFs::default();
        let dir = Path::new(DIR);
        for (name, fill, len) in [
            ("core_char_11.dat", 1_u8, 40),
            ("core_char_12.dat", 2, 50),
            ("core_user_7.dat", 3, 60),
            ("core_user_8.dat", 4, 70),
            ("core_char__.dat", 5, 10),
            ("prefs.ini", 6, 10),
        ] {
            fs.add_file(&dir.join(name), &vec![fill; len], 100);
        }
        fs
    }

    fn pair(source: &str, target: &str) -> (String, String) {
        (source.to_string(), target.to_string())
    }

    #[test]
    fn file_names_follow_the_issue_pattern_exactly() {
        assert_eq!(
            dat_kind("core_char_90000001.dat"),
            Some((DatKind::Character, "90000001"))
        );
        assert_eq!(dat_kind("core_user_7.dat"), Some((DatKind::Account, "7")));
        for name in [
            "core_char__.dat",
            "core_char_.dat",
            "core_char_1.dat.bak",
            "Core_char_1.dat",
            "core_char_-1.dat",
            "core_char_1a.dat",
            "core_corp_1.dat",
            " core_char_1.dat",
            "core_char_1.dat ",
            "core_char_١.dat",
        ] {
            assert_eq!(dat_kind(name), None, "{name}");
        }
        assert_eq!(checked_name("../core_char_1.dat"), Err(Rejection::Escapes));
        assert_eq!(checked_name("/core_char_1.dat"), Err(Rejection::Escapes));
        assert_eq!(checked_name("a/core_char_1.dat"), Err(Rejection::Escapes));
        assert_eq!(checked_name(".."), Err(Rejection::Escapes));
        assert_eq!(checked_name("prefs.ini"), Err(Rejection::FileName));
        assert_eq!(checked_name(""), Err(Rejection::FileName));
    }

    #[test]
    fn bundle_names_cannot_carry_a_path() {
        assert_eq!(bundle_time("20261210T121500Z"), Some(1_796_904_900));
        assert!(bundle_time("20261210T121500Z-2").is_some());
        for id in [
            "",
            "..",
            "../20261210T121500Z",
            "20261210T121500Z/..",
            "20261210T121500Z-",
            "20261210T121500Z-1234",
            "20261210T121500Z.partial",
            "+0261210T121500Z",
            "20261310T121500Z",
        ] {
            assert_eq!(bundle_time(id), None, "{id}");
        }
    }

    #[test]
    fn eve_client_identity_matches_the_multibox_rule() {
        assert!(is_eve_client(Some("com.ccpgames.eveonline"), None));
        assert!(is_eve_client(None, Some("exefile")));
        assert!(is_eve_client(Some("COM.CCPGames.EveOnline"), Some("x")));
        assert!(!is_eve_client(
            Some("com.ccpgames.eveonline.launcher"),
            Some("exefile2")
        ));
        assert!(!is_eve_client(None, None));
    }

    /// Test threads are not the main thread, which is how the shell calls it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_probe_answers_off_the_main_thread() {
        assert!(SystemProbe.client_pids().is_some());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_system_probe_cannot_tell_off_macos_so_every_write_is_refused() {
        let fs = tree();
        let before = fs.nodes().clone();
        let pairs = [pair("core_char_11.dat", "core_char_12.dat")];
        let result = clone_profile(
            &fs,
            &SystemProbe,
            Path::new(DIR),
            Path::new(BACKUPS),
            &pairs,
            now(),
        );
        assert_eq!(result, Err(CloneError::ProbeUnavailable));
        assert_eq!(*fs.nodes(), before);
        assert_eq!(default_root(), None);
    }

    #[test]
    fn clone_backs_up_then_replaces_and_restore_returns_every_byte() {
        let fs = tree();
        let (dir, backups) = (Path::new(DIR), Path::new(BACKUPS));
        let pairs = [
            pair("core_char_11.dat", "core_char_12.dat"),
            pair("core_user_7.dat", "core_user_8.dat"),
        ];
        let before = preview(&fs, dir, &pairs).unwrap();
        assert!(before.iter().all(|row| !row.identical));
        assert_eq!((before[0].source_len, before[0].target_len), (40, 50));

        let probe = FixedProbe(Some(Vec::new()));
        let receipt = clone_profile(&fs, &probe, dir, backups, &pairs, now()).unwrap();
        assert_eq!((receipt.written, receipt.unchanged), (2, 0));
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![1; 40]);
        assert_eq!(fs.file(&dir.join("core_user_8.dat")).unwrap(), vec![3; 60]);
        assert!(preview(&fs, dir, &pairs)
            .unwrap()
            .iter()
            .all(|r| r.identical));
        // No temporary file stays behind beside the targets.
        assert_eq!(fs.list(dir).unwrap().len(), 6);

        let saved = bundles(&fs, backups, dir);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, "20261210T121500Z");
        assert_eq!(saved[0].reason, Reason::Clone);
        assert_eq!(saved[0].files, ["core_char_12.dat", "core_user_8.dat"]);

        // A second run has nothing to change and takes no backup.
        let again = clone_profile(&fs, &probe, dir, backups, &pairs, now()).unwrap();
        assert_eq!((again.bundle, again.written, again.unchanged), (None, 0, 2));

        let undone = restore(&fs, &probe, dir, backups, &saved[0].id, now()).unwrap();
        assert_eq!(undone.written, 2);
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![2; 50]);
        assert_eq!(fs.file(&dir.join("core_user_8.dat")).unwrap(), vec![4; 70]);
        // The restore saved the cloned state under the next free name.
        let saved = bundles(&fs, backups, dir);
        assert_eq!(saved[0].id, "20261210T121500Z-2");
        assert_eq!(saved[0].reason, Reason::Restore);
    }

    #[test]
    fn running_or_unknown_clients_refuse_before_any_write() {
        let (dir, backups) = (Path::new(DIR), Path::new(BACKUPS));
        let pairs = [pair("core_char_11.dat", "core_char_12.dat")];
        for (probe, expected) in [
            (FixedProbe(Some(vec![4242])), CloneError::ClientRunning(1)),
            (FixedProbe(None), CloneError::ProbeUnavailable),
        ] {
            let fs = tree();
            let before = fs.nodes().clone();
            assert_eq!(
                clone_profile(&fs, &probe, dir, backups, &pairs, now()),
                Err(expected.clone())
            );
            assert_eq!(
                restore(&fs, &probe, dir, backups, "20261210T121500Z", now()),
                Err(expected)
            );
            assert_eq!(*fs.nodes(), before);
        }
    }

    #[test]
    fn unsafe_folders_names_and_pairings_are_rejected() {
        let (dir, backups) = (Path::new(DIR), Path::new(BACKUPS));
        let probe = FixedProbe(Some(Vec::new()));
        let run = |fs: &MemoryFs, dir: &Path, source: &str, target: &str| {
            let before = fs.nodes().clone();
            let result = clone_profile(fs, &probe, dir, backups, &[pair(source, target)], now());
            assert_eq!(*fs.nodes(), before);
            match result {
                Err(CloneError::Rejected(why)) => why,
                other => panic!("expected a rejection, got {other:?}"),
            }
        };
        let (a, b) = ("core_char_11.dat", "core_char_12.dat");

        let fs = tree();
        assert_eq!(run(&fs, dir, a, "../core_char_12.dat"), Rejection::Escapes);
        assert_eq!(run(&fs, dir, a, "prefs.ini"), Rejection::FileName);
        assert_eq!(run(&fs, dir, a, "core_char__.dat"), Rejection::FileName);
        assert_eq!(run(&fs, dir, a, a), Rejection::Pairing);
        assert_eq!(run(&fs, dir, a, "core_user_8.dat"), Rejection::Pairing);
        assert_eq!(run(&fs, dir, a, "core_char_99.dat"), Rejection::NotRegular);
        assert_eq!(
            run(&fs, &Path::new(DIR).join(".."), a, b),
            Rejection::Escapes
        );
        assert_eq!(
            run(&fs, Path::new("/virtual/CCP/EVE"), a, b),
            Rejection::Folder
        );

        // Any link inside the folder blocks the whole folder.
        let fs = tree();
        fs.add_symlink(&dir.join("core_char_13.dat"));
        assert_eq!(run(&fs, dir, a, b), Rejection::Symlink);
        let fs = tree();
        fs.add_symlink(&dir.join("notes.txt"));
        assert_eq!(run(&fs, dir, a, b), Rejection::Symlink);

        // So does a link anywhere above it.
        let fs = MemoryFs::default();
        fs.add_symlink(Path::new("/virtual/CCP/EVE/client_tq_tranquility"));
        assert_eq!(run(&fs, dir, a, b), Rejection::Symlink);

        let fs = tree();
        fs.add_dir(&dir.join("core_char_14.dat"));
        assert_eq!(run(&fs, dir, a, b), Rejection::NotRegular);
    }

    #[test]
    fn discovery_lists_profiles_and_marks_linked_folders_blocked() {
        let fs = tree();
        let root = Path::new("/virtual/CCP/EVE");
        let home = root.join("client_tq_tranquility");
        fs.add_file(&home.join("settings_Fleet/core_char_21.dat"), b"x", 5);
        fs.add_symlink(&home.join("settings_Linked"));
        fs.add_file(&home.join("cache/core_char_31.dat"), b"x", 5);
        fs.add_file(
            &root.join("client_sisi_singularity/settings_Default/core_char_41.dat"),
            b"x",
            5,
        );
        let found = discover(&fs, root).unwrap();
        let names: Vec<_> = found
            .iter()
            .map(|p| (p.name.as_str(), p.files.len(), p.blocked))
            .collect();
        assert_eq!(
            names,
            [
                ("Default", 4, None),
                ("Fleet", 1, None),
                ("Linked", 0, Some(Rejection::Symlink)),
            ]
        );
        assert_eq!(found[0].files[0].name, "core_char_11.dat");
        assert_eq!(found[0].files[0].id(), Some(11));
        assert_eq!(discover(&fs, Path::new("/missing")).unwrap(), Vec::new());
    }

    #[test]
    fn a_damaged_backup_restores_nothing() {
        let fs = tree();
        let (dir, backups) = (Path::new(DIR), Path::new(BACKUPS));
        let probe = FixedProbe(Some(Vec::new()));
        let pairs = [pair("core_char_11.dat", "core_char_12.dat")];
        let receipt = clone_profile(&fs, &probe, dir, backups, &pairs, now()).unwrap();
        let id = receipt.bundle.unwrap().id;
        let bundle = backups.join(profile_key(dir)).join(&id);
        let cloned = fs.nodes().clone();

        fs.add_file(&bundle.join("core_char_12.dat"), &[9; 50], 0);
        let tampered = fs.nodes().clone();
        assert_eq!(
            restore(&fs, &probe, dir, backups, &id, now()),
            Err(CloneError::BadBundle)
        );
        assert_eq!(*fs.nodes(), tampered);

        *fs.nodes() = cloned;
        fs.add_file(&bundle.join("core_char_11.dat"), &[9; 40], 0);
        assert_eq!(
            restore(&fs, &probe, dir, backups, &id, now()),
            Err(CloneError::BadBundle)
        );
        assert_eq!(
            restore(&fs, &probe, dir, backups, "../../settings_Default", now()),
            Err(CloneError::BadBundle)
        );
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![1; 40]);
    }
}
