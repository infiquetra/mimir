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
        "A write failed ({cause}) and {unrestored} file(s) were not put back. \
         The backup from before the change is kept"
    )]
    RollbackIncomplete {
        cause: FsError,
        bundle: String,
        unrestored: usize,
    },
    #[error("Files changed since the preview, so nothing was written. Check again")]
    Changed,
    #[error("Could not prepare the change, so no profile file was changed: {0}")]
    Prepare(FsError),
    #[error(
        "Stopped part way because an EVE client may be running. Files replaced: {written}. \
         Files left alone: {remaining}. The backup from before the change is kept. \
         Quit EVE, then roll back or clone again"
    )]
    Interrupted {
        written: usize,
        remaining: usize,
        bundle: String,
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

/// A profile folder is exactly `<root>/<install>_tranquility/settings_<name>`.
/// Anything else, however it is spelled, is outside the root the pilot chose.
fn checked_folder<'a>(root: &Path, dir: &'a Path) -> Result<&'a str, Rejection> {
    let plain = |path: &Path| {
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    };
    if !plain(root) || !plain(dir) {
        return Err(Rejection::Escapes);
    }
    let inside = dir.strip_prefix(root).map_err(|_| Rejection::Escapes)?;
    match inside.components().collect::<Vec<_>>()[..] {
        [Component::Normal(install), Component::Normal(folder)]
            if install
                .to_str()
                .is_some_and(|name| name.ends_with("_tranquility")) =>
        {
            folder
                .to_str()
                .and_then(|name| name.strip_prefix("settings_"))
                .filter(|name| !name.is_empty())
                .ok_or(Rejection::Folder)
        }
        _ => Err(Rejection::Folder),
    }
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
pub fn inspect(fs: &dyn ProfileFs, root: &Path, dir: &Path) -> Result<Vec<DatFile>, CloneError> {
    checked_folder(root, dir).map_err(CloneError::Rejected)?;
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
                EntryKind::Dir => match inspect(fs, root, &dir) {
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
    pub source_sha256: String,
    pub target_sha256: String,
}

/// One copy the pilot saw as a difference and asked for, with the content
/// hashes of both files as they were shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmed {
    pub source: String,
    pub target: String,
    pub source_sha256: String,
    pub target_sha256: String,
}

/// The rows of a preview that would change a file. Identical targets are
/// never part of a clone.
pub fn confirm(rows: &[Replacement]) -> Vec<Confirmed> {
    rows.iter()
        .filter(|row| !row.identical)
        .map(|row| Confirmed {
            source: row.source.clone(),
            target: row.target.clone(),
            source_sha256: row.source_sha256.clone(),
            target_sha256: row.target_sha256.clone(),
        })
        .collect()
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
    root: &Path,
    dir: &Path,
    pairs: &[(String, String)],
) -> Result<Vec<Replacement>, CloneError> {
    let files = inspect(fs, root, dir)?;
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
            source_sha256: digest(bytes),
            target_sha256: digest(&current),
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
    /// Files that did not exist before the batch. Restoring removes them.
    #[serde(default)]
    absent: Vec<String>,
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
    /// Files the batch created. Restoring this backup removes them again.
    pub absent: Vec<String>,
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

/// `YYYYMMDDTHHMMSSZ` with an optional `-N` suffix, and nothing else. Returns
/// the time and the serial within that second, where no suffix is serial one.
fn bundle_order(id: &str) -> Option<(i64, u32)> {
    let (stamp, serial) = match id.split_once('-') {
        Some((stamp, serial)) => (stamp, Some(serial)),
        None => (id, None),
    };
    let serial = match serial {
        None => 1,
        Some(n) if n.len() <= 3 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()) => {
            n.parse().ok().filter(|n| *n > 1)?
        }
        Some(_) => return None,
    };
    if stamp.len() != 16
        || !stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'T' || b == b'Z')
    {
        return None;
    }
    let time = NaiveDateTime::parse_from_str(stamp, STAMP).ok()?;
    Some((time.and_utc().timestamp(), serial))
}

fn read_manifest(fs: &dyn ProfileFs, bundle: &Path) -> Option<Manifest> {
    let raw = fs.read(bundle, MANIFEST, MAX_MANIFEST_BYTES).ok()?;
    let manifest: Manifest = serde_json::from_slice(&raw).ok()?;
    let mut names = BTreeSet::new();
    let listed = manifest
        .files
        .iter()
        .map(|file| &file.name)
        .chain(&manifest.absent);
    (manifest.version == 1
        && listed
            .into_iter()
            .all(|name| checked_name(name).is_ok() && names.insert(name.as_str())))
    .then_some(manifest)
}

/// Complete backups of one profile, newest first. Unfinished or unreadable
/// bundle folders are left alone and not listed.
pub fn bundles(fs: &dyn ProfileFs, backups: &Path, dir: &Path) -> Vec<Bundle> {
    let folder = backups.join(profile_key(dir));
    let mut found = Vec::new();
    for entry in fs.list(&folder).unwrap_or_default() {
        let Some(order) = bundle_order(&entry.name).filter(|_| entry.kind == EntryKind::Dir) else {
            continue;
        };
        if let Some(manifest) = read_manifest(fs, &folder.join(&entry.name)) {
            let bundle = Bundle {
                id: entry.name,
                created: order.0,
                reason: manifest.reason,
                files: manifest.files.into_iter().map(|file| file.name).collect(),
                absent: manifest.absent,
            };
            found.push((order, bundle));
        }
    }
    // By time, then by the serial as a number, so `-10` follows `-9`.
    found.sort_by_key(|(order, _)| std::cmp::Reverse(*order));
    found.into_iter().map(|(_, bundle)| bundle).collect()
}

/// One file a batch should end up with.
struct Write {
    name: String,
    /// The bytes to end with. `None` removes the file.
    want: Option<Vec<u8>>,
    /// The hash the target must have right now for the batch to go ahead.
    expect: Option<String>,
}

/// Reads a backup and checks every file against its recorded size and hash.
fn load(fs: &dyn ProfileFs, folder: &Path, id: &str) -> Result<Vec<Write>, CloneError> {
    bundle_order(id).ok_or(CloneError::BadBundle)?;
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
    let mut writes = Vec::new();
    for file in &manifest.files {
        let bytes = fs
            .read(&bundle, &file.name, MAX_DAT_BYTES)
            .map_err(|_| CloneError::BadBundle)?;
        if bytes.len() as u64 != file.len || digest(&bytes) != file.sha256 {
            return Err(CloneError::BadBundle);
        }
        writes.push(Write {
            name: file.name.clone(),
            want: Some(bytes),
            expect: None,
        });
    }
    writes.extend(manifest.absent.into_iter().map(|name| Write {
        name,
        want: None,
        expect: None,
    }));
    Ok(writes)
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

/// A missing file reads as `None`.
fn read_opt(fs: &dyn ProfileFs, dir: &Path, name: &str) -> Result<Option<Vec<u8>>, FsError> {
    match fs.read(dir, name, MAX_DAT_BYTES) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(FsError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

struct Change {
    name: String,
    /// The bytes to end with. `None` removes the file.
    want: Option<Vec<u8>>,
    /// The target's bytes before the batch. `None` when it did not exist.
    prior: Option<Vec<u8>>,
    /// Sibling files holding `want` and `prior`, written before any target
    /// changes so that neither the batch nor its rollback needs new space.
    staged_new: String,
    staged_old: String,
}

impl Change {
    fn new(write: Write, prior: Option<Vec<u8>>) -> Self {
        let nonce = rand::random::<u64>();
        Self {
            staged_new: format!(".{}.{nonce:016x}.vardis-new", write.name),
            staged_old: format!(".{}.{nonce:016x}.vardis-old", write.name),
            name: write.name,
            want: write.want,
            prior,
        }
    }
}

enum Undo {
    Restored,
    /// The target already holds what it held before the batch.
    Untouched,
    /// The target holds bytes this batch did not write, so it is left alone.
    Foreign,
    /// An EVE client is running or cannot be ruled out, so nothing is written.
    Blocked,
}

/// Put one target back, by rename or removal only, and only if it still holds
/// exactly what this batch wrote.
fn undo(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    dir: &Path,
    change: &Change,
) -> Result<Undo, FsError> {
    let current = read_opt(fs, dir, &change.name)?;
    if current == change.prior {
        return Ok(Undo::Untouched);
    }
    if current != change.want {
        return Ok(Undo::Foreign);
    }
    if refuse_if_running(probe).is_err() {
        return Ok(Undo::Blocked);
    }
    match change.prior {
        Some(_) => fs.rename(dir, &change.staged_old, &change.name)?,
        None => fs.remove(dir, &change.name)?,
    }
    Ok(Undo::Restored)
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
        let (mut files, mut absent) = (Vec::new(), Vec::new());
        for change in changes {
            let Some(prior) = &change.prior else {
                absent.push(change.name.clone());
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
            absent,
        };
        let json = serde_json::to_vec_pretty(&manifest)
            .map_err(|_| FsError::Other(std::io::ErrorKind::InvalidData))?;
        fs.create(&staging, MANIFEST, &json)?;
        fs.rename(folder, &partial, &id)?;
        Ok(manifest)
    };
    match build() {
        Ok(manifest) => Ok(Bundle {
            created: bundle_order(&id).map_or_else(|| now.timestamp(), |order| order.0),
            id,
            reason,
            files: manifest.files.into_iter().map(|file| file.name).collect(),
            absent: manifest.absent,
        }),
        Err(error) => {
            discard(fs, folder, &partial, changes);
            Err(error)
        }
    }
}

enum Outcome {
    Done,
    /// Stopped before any target changed.
    Untouched(CloneError),
    /// A client appeared after this many targets were replaced. Nothing more
    /// was written, not even to undo, because EVE may be using the files.
    Interrupted(usize),
    Failed {
        cause: FsError,
        restored: usize,
        unrestored: usize,
    },
}

/// Stage, replace, verify, and on failure put back what this batch changed.
fn commit(fs: &dyn ProfileFs, probe: &dyn ClientProbe, dir: &Path, changes: &[Change]) -> Outcome {
    if let Err(refusal) = refuse_if_running(probe) {
        return Outcome::Untouched(refusal);
    }
    // Every byte the batch or its rollback can need goes to disk first. After
    // this point a full disk cannot leave the folder half changed, because
    // replacing and restoring are renames and removals only.
    for change in changes {
        let staged = [
            (&change.staged_new, &change.want),
            (&change.staged_old, &change.prior),
        ];
        for (name, bytes) in staged {
            if let Some(bytes) = bytes {
                if let Err(error) = fs.create(dir, name, bytes) {
                    return Outcome::Untouched(CloneError::Prepare(error));
                }
            }
        }
    }

    let mut attempted = 0;
    let mut failure = None;
    for (index, change) in changes.iter().enumerate() {
        // EVE rewrites these files when a client exits, which would silently
        // undo the batch, so look again before every single replacement.
        if let Err(refusal) = refuse_if_running(probe) {
            return match index {
                0 => Outcome::Untouched(refusal),
                written => Outcome::Interrupted(written),
            };
        }
        // The target must still hold the bytes that were backed up.
        match read_opt(fs, dir, &change.name) {
            Ok(current) if current == change.prior => {}
            Ok(_) if index == 0 => return Outcome::Untouched(CloneError::Changed),
            Ok(_) => failure = Some(FsError::Mismatch),
            Err(error) => failure = Some(error),
        }
        if failure.is_some() {
            break;
        }
        attempted = index + 1;
        let step = match change.want {
            Some(_) => fs.rename(dir, &change.staged_new, &change.name),
            None => fs.remove(dir, &change.name),
        };
        if let Err(error) = step {
            failure = Some(error);
            break;
        }
    }
    if failure.is_none() {
        failure = changes
            .iter()
            .find_map(|change| match read_opt(fs, dir, &change.name) {
                Ok(current) if current == change.want => None,
                Ok(_) => Some(FsError::Mismatch),
                Err(error) => Some(error),
            });
    }
    let Some(cause) = failure else {
        return Outcome::Done;
    };
    // Only targets this batch tried to replace are candidates, and each is
    // put back only if it still holds exactly what the batch wrote.
    let (mut restored, mut unrestored) = (0, 0);
    for change in changes[..attempted].iter().rev() {
        match undo(fs, probe, dir, change) {
            Ok(Undo::Restored) => restored += 1,
            Ok(Undo::Untouched) => {}
            Ok(Undo::Foreign | Undo::Blocked) | Err(_) => unrestored += 1,
        }
    }
    Outcome::Failed {
        cause,
        restored,
        unrestored,
    }
}

/// The one write path for cloning and restoring.
fn apply(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    dir: &Path,
    backups: &Path,
    writes: Vec<Write>,
    reason: Reason,
    now: DateTime<Utc>,
) -> Result<Receipt, CloneError> {
    refuse_if_running(probe)?;
    let mut changes = Vec::new();
    let mut unchanged = 0;
    for write in writes {
        let prior = read_opt(fs, dir, &write.name).map_err(rejected)?;
        if let Some(expected) = &write.expect {
            // The pilot confirmed a specific difference. Anything else on disk
            // now is a file they have not seen.
            if prior.as_deref().map(digest).as_ref() != Some(expected) {
                return Err(CloneError::Changed);
            }
        }
        if prior == write.want {
            unchanged += 1;
        } else {
            changes.push(Change::new(write, prior));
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
    refuse_if_running(probe)?;
    let bundle = snapshot(fs, &folder, &changes, reason, now).map_err(CloneError::Backup)?;
    let outcome = commit(fs, probe, dir, &changes);
    for change in &changes {
        let _ = fs.remove(dir, &change.staged_new);
        let _ = fs.remove(dir, &change.staged_old);
    }
    match outcome {
        Outcome::Done => {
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
        Outcome::Untouched(error) => {
            // No target changed, so there is nothing this backup could undo.
            discard(fs, &folder, &bundle.id, &changes);
            Err(error)
        }
        Outcome::Interrupted(written) => {
            tracing::warn!(written, "[DAEMON] profile batch halted for an EVE client");
            Err(CloneError::Interrupted {
                written,
                remaining: changes.len() - written,
                bundle: bundle.id,
            })
        }
        Outcome::Failed {
            cause,
            restored,
            unrestored,
        } => {
            tracing::warn!(
                restored,
                unrestored,
                "[DAEMON] profile write failed and was rolled back"
            );
            Err(if unrestored == 0 {
                CloneError::RolledBack { cause, restored }
            } else {
                CloneError::RollbackIncomplete {
                    cause,
                    bundle: bundle.id,
                    unrestored,
                }
            })
        }
    }
}

/// Copies each confirmed source over its target. Both files must still have
/// the content the pilot was shown, or nothing is written.
pub fn clone_profile(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    root: &Path,
    dir: &Path,
    backups: &Path,
    plan: &[Confirmed],
    now: DateTime<Utc>,
) -> Result<Receipt, CloneError> {
    let files = inspect(fs, root, dir)?;
    let pairs: Vec<(String, String)> = plan
        .iter()
        .map(|item| (item.source.clone(), item.target.clone()))
        .collect();
    check_pairs(&files, &pairs).map_err(CloneError::Rejected)?;
    refuse_if_running(probe)?;
    let sources = read_sources(fs, dir, &pairs)?;
    let mut writes = Vec::new();
    for item in plan {
        let bytes = &sources[&item.source];
        if digest(bytes) != item.source_sha256 {
            return Err(CloneError::Changed);
        }
        writes.push(Write {
            name: item.target.clone(),
            want: Some(bytes.clone()),
            expect: Some(item.target_sha256.clone()),
        });
    }
    apply(fs, probe, dir, backups, writes, Reason::Clone, now)
}

/// Puts the profile back to the state one backup recorded, byte for byte:
/// saved files return and files that did not exist then are removed. What it
/// replaces is backed up first, so a restore can itself be undone.
pub fn restore(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    root: &Path,
    dir: &Path,
    backups: &Path,
    id: &str,
    now: DateTime<Utc>,
) -> Result<Receipt, CloneError> {
    inspect(fs, root, dir)?;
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

    /// Every regular file in the tree with its bytes, for whole-tree checks.
    pub fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        self.nodes()
            .iter()
            .filter_map(|(path, node)| match node {
                Node::File(bytes, _) => Some((path.clone(), bytes.clone())),
                _ => None,
            })
            .collect()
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

    /// An absolute path on this system. Windows needs a drive letter.
    macro_rules! at {
        ($path:literal) => {
            if cfg!(windows) {
                concat!("C:", $path)
            } else {
                $path
            }
        };
    }

    const ROOT: &str = at!("/virtual/CCP/EVE");
    const DIR: &str = at!("/virtual/CCP/EVE/client_tq_tranquility/settings_Default");
    const BACKUPS: &str = at!("/virtual/backups");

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

    fn closed() -> FixedProbe {
        FixedProbe(Some(Vec::new()))
    }

    /// What the pilot would confirm after previewing these pairs right now.
    fn plan(fs: &MemoryFs, pairs: &[(String, String)]) -> Vec<Confirmed> {
        confirm(&preview(fs, Path::new(ROOT), Path::new(DIR), pairs).unwrap())
    }

    /// A request that names files without having previewed them.
    fn unseen(source: &str, target: &str) -> Vec<Confirmed> {
        vec![Confirmed {
            source: source.to_string(),
            target: target.to_string(),
            source_sha256: String::new(),
            target_sha256: String::new(),
        }]
    }

    fn clone_in(
        fs: &MemoryFs,
        probe: &dyn ClientProbe,
        dir: &Path,
        plan: &[Confirmed],
    ) -> Result<Receipt, CloneError> {
        let (root, backups) = (Path::new(ROOT), Path::new(BACKUPS));
        clone_profile(fs, probe, root, dir, backups, plan, now())
    }

    fn restore_in(fs: &MemoryFs, probe: &dyn ClientProbe, id: &str) -> Result<Receipt, CloneError> {
        let (root, dir, backups) = (Path::new(ROOT), Path::new(DIR), Path::new(BACKUPS));
        restore(fs, probe, root, dir, backups, id, now())
    }

    fn saved(fs: &MemoryFs) -> Vec<Bundle> {
        bundles(fs, Path::new(BACKUPS), Path::new(DIR))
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
        assert_eq!(bundle_order("20261210T121500Z"), Some((1_796_904_900, 1)));
        assert_eq!(bundle_order("20261210T121500Z-2"), Some((1_796_904_900, 2)));
        assert!(bundle_order("20261210T121500Z-10") > bundle_order("20261210T121500Z-9"));
        for id in [
            "",
            "..",
            "../20261210T121500Z",
            "20261210T121500Z/..",
            "20261210T121500Z-",
            "20261210T121500Z-1",
            "20261210T121500Z-02",
            "20261210T121500Z-1234",
            "20261210T121500Z.partial",
            "+0261210T121500Z",
            "20261310T121500Z",
        ] {
            assert_eq!(bundle_order(id), None, "{id}");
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
        let plan = plan(&fs, &[pair("core_char_11.dat", "core_char_12.dat")]);
        let result = clone_in(&fs, &SystemProbe, Path::new(DIR), &plan);
        assert_eq!(result, Err(CloneError::ProbeUnavailable));
        assert_eq!(*fs.nodes(), before);
        assert_eq!(default_root(), None);
    }

    #[test]
    fn clone_backs_up_then_replaces_and_restore_returns_every_byte() {
        let fs = tree();
        let dir = Path::new(DIR);
        let pairs = [
            pair("core_char_11.dat", "core_char_12.dat"),
            pair("core_user_7.dat", "core_user_8.dat"),
        ];
        let before = preview(&fs, Path::new(ROOT), dir, &pairs).unwrap();
        assert!(before.iter().all(|row| !row.identical));
        assert_eq!((before[0].source_len, before[0].target_len), (40, 50));
        assert_eq!(before[0].source_sha256, digest(&[1; 40]));
        assert_eq!(before[0].target_sha256, digest(&[2; 50]));

        let receipt = clone_in(&fs, &closed(), dir, &confirm(&before)).unwrap();
        assert_eq!((receipt.written, receipt.unchanged), (2, 0));
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![1; 40]);
        assert_eq!(fs.file(&dir.join("core_user_8.dat")).unwrap(), vec![3; 60]);
        // No staged file stays behind beside the targets.
        assert_eq!(fs.list(dir).unwrap().len(), 6);

        let kept = saved(&fs);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "20261210T121500Z");
        assert_eq!(kept[0].reason, Reason::Clone);
        assert_eq!(kept[0].files, ["core_char_12.dat", "core_user_8.dat"]);
        assert!(kept[0].absent.is_empty());

        // A second preview finds nothing to confirm, so nothing is submitted.
        let after = preview(&fs, Path::new(ROOT), dir, &pairs).unwrap();
        assert!(after.iter().all(|row| row.identical));
        assert!(confirm(&after).is_empty());
        let again = clone_in(&fs, &closed(), dir, &[]).unwrap();
        assert_eq!(again, Receipt::default());

        let undone = restore_in(&fs, &closed(), &kept[0].id).unwrap();
        assert_eq!(undone.written, 2);
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![2; 50]);
        assert_eq!(fs.file(&dir.join("core_user_8.dat")).unwrap(), vec![4; 70]);
        // The restore saved the cloned state under the next free name.
        let kept = saved(&fs);
        assert_eq!(kept[0].id, "20261210T121500Z-2");
        assert_eq!(kept[0].reason, Reason::Restore);
    }

    #[test]
    fn only_the_confirmed_content_is_ever_replaced() {
        let dir = Path::new(DIR);
        let pairs = [
            pair("core_char_11.dat", "core_char_12.dat"),
            pair("core_user_7.dat", "core_user_8.dat"),
        ];
        // The source, or either target, changes after the pilot confirmed.
        for (name, bytes) in [
            ("core_char_11.dat", vec![9_u8; 40]),
            ("core_char_12.dat", vec![9; 50]),
            // Even a change that makes the target match the source.
            ("core_user_8.dat", vec![3; 60]),
        ] {
            let fs = tree();
            let confirmed = plan(&fs, &pairs);
            assert_eq!(confirmed.len(), 2);
            fs.add_file(&dir.join(name), &bytes, 200);
            let changed = fs.nodes().clone();
            assert_eq!(
                clone_in(&fs, &closed(), dir, &confirmed),
                Err(CloneError::Changed),
                "{name}"
            );
            assert_eq!(*fs.nodes(), changed, "nothing written, no backup");
        }

        // A target that already matched is not in the plan, so an edit made to
        // it afterwards is not this batch's to overwrite.
        let fs = tree();
        fs.add_file(&dir.join("core_user_8.dat"), &[3; 60], 100);
        let confirmed = plan(&fs, &pairs);
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].target, "core_char_12.dat");
        fs.add_file(&dir.join("core_user_8.dat"), b"edited elsewhere", 300);
        let receipt = clone_in(&fs, &closed(), dir, &confirmed).unwrap();
        assert_eq!(receipt.written, 1);
        assert_eq!(
            fs.file(&dir.join("core_user_8.dat")).unwrap(),
            b"edited elsewhere"
        );
        assert_eq!(saved(&fs)[0].files, ["core_char_12.dat"]);
    }

    #[test]
    fn running_or_unknown_clients_refuse_before_any_write() {
        let pairs = [pair("core_char_11.dat", "core_char_12.dat")];
        for (probe, expected) in [
            (FixedProbe(Some(vec![4242])), CloneError::ClientRunning(1)),
            (FixedProbe(None), CloneError::ProbeUnavailable),
        ] {
            let fs = tree();
            let confirmed = plan(&fs, &pairs);
            let before = fs.nodes().clone();
            assert_eq!(
                clone_in(&fs, &probe, Path::new(DIR), &confirmed),
                Err(expected.clone())
            );
            assert_eq!(restore_in(&fs, &probe, "20261210T121500Z"), Err(expected));
            assert_eq!(*fs.nodes(), before);
        }
    }

    #[test]
    fn unsafe_folders_names_and_pairings_are_rejected() {
        let dir = Path::new(DIR);
        let run = |fs: &MemoryFs, dir: &Path, source: &str, target: &str| {
            let before = fs.nodes().clone();
            let result = clone_in(fs, &closed(), dir, &unseen(source, target));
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
        assert_eq!(run(&fs, Path::new(ROOT), a, b), Rejection::Folder);

        // Any link inside the folder blocks the whole folder.
        let fs = tree();
        fs.add_symlink(&dir.join("core_char_13.dat"));
        assert_eq!(run(&fs, dir, a, b), Rejection::Symlink);
        let fs = tree();
        fs.add_symlink(&dir.join("notes.txt"));
        assert_eq!(run(&fs, dir, a, b), Rejection::Symlink);

        // So does a link anywhere above it.
        let fs = MemoryFs::default();
        fs.add_symlink(Path::new(at!("/virtual/CCP/EVE/client_tq_tranquility")));
        assert_eq!(run(&fs, dir, a, b), Rejection::Symlink);

        let fs = tree();
        fs.add_dir(&dir.join("core_char_14.dat"));
        assert_eq!(run(&fs, dir, a, b), Rejection::NotRegular);
    }

    #[test]
    fn a_settings_folder_must_sit_exactly_under_the_selected_root() {
        let fs = tree();
        let (a, b) = ("core_char_11.dat", "core_char_12.dat");
        // Real folders with real settings files, in every wrong place.
        let wrong = [
            (
                at!("/elsewhere/CCP/EVE/client_tq_tranquility/settings_Default"),
                Rejection::Escapes,
            ),
            (
                at!("/virtual/CCP/client_tq_tranquility/settings_Default"),
                Rejection::Escapes,
            ),
            (at!("/virtual/CCP/EVE/settings_Default"), Rejection::Folder),
            (
                at!("/virtual/CCP/EVE/client_tq_tranquility/deep/settings_Default"),
                Rejection::Folder,
            ),
            (
                at!("/virtual/CCP/EVE/client_sisi_singularity/settings_Default"),
                Rejection::Folder,
            ),
            (
                at!("/virtual/CCP/EVE/client_tq_tranquility/profile_Default"),
                Rejection::Folder,
            ),
            (
                at!("/virtual/CCP/EVE/client_tq_tranquility/settings_"),
                Rejection::Folder,
            ),
        ];
        for (path, _) in wrong {
            fs.add_file(&Path::new(path).join(a), &[1; 40], 100);
            fs.add_file(&Path::new(path).join(b), &[2; 50], 100);
        }
        let before = fs.nodes().clone();
        let (root, backups) = (Path::new(ROOT), Path::new(BACKUPS));
        for (path, why) in wrong {
            let dir = Path::new(path);
            let refused = Err(CloneError::Rejected(why));
            assert_eq!(
                inspect(&fs, root, dir),
                refused.clone().map(|_: ()| vec![]),
                "{path}"
            );
            assert_eq!(
                preview(&fs, root, dir, &[pair(a, b)]),
                refused.clone().map(|_: ()| vec![])
            );
            assert_eq!(
                clone_in(&fs, &closed(), dir, &unseen(a, b)),
                refused.clone().map(|_: ()| Receipt::default())
            );
            assert_eq!(
                restore(
                    &fs,
                    &closed(),
                    root,
                    dir,
                    backups,
                    "20261210T121500Z",
                    now()
                ),
                refused.map(|_: ()| Receipt::default())
            );
        }
        assert_eq!(*fs.nodes(), before);
        // Discovery under the root never offers any of them.
        let found = discover(&fs, root).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].dir, Path::new(DIR));
        // A root that is not a plain absolute path binds nothing.
        assert_eq!(
            inspect(&fs, Path::new("virtual/CCP/EVE"), Path::new(DIR)),
            Err(CloneError::Rejected(Rejection::Escapes))
        );
    }

    #[test]
    fn discovery_lists_profiles_and_marks_linked_folders_blocked() {
        let fs = tree();
        let root = Path::new(ROOT);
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
        assert_eq!(
            discover(&fs, Path::new(at!("/missing"))).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn a_damaged_backup_restores_nothing() {
        let fs = tree();
        let (dir, backups) = (Path::new(DIR), Path::new(BACKUPS));
        let confirmed = plan(&fs, &[pair("core_char_11.dat", "core_char_12.dat")]);
        let receipt = clone_in(&fs, &closed(), dir, &confirmed).unwrap();
        let id = receipt.bundle.unwrap().id;
        let bundle = backups.join(profile_key(dir)).join(&id);
        let cloned = fs.nodes().clone();

        fs.add_file(&bundle.join("core_char_12.dat"), &[9; 50], 0);
        let tampered = fs.nodes().clone();
        assert_eq!(restore_in(&fs, &closed(), &id), Err(CloneError::BadBundle));
        assert_eq!(*fs.nodes(), tampered);

        *fs.nodes() = cloned.clone();
        fs.add_file(&bundle.join("core_char_11.dat"), &[9; 40], 0);
        assert_eq!(restore_in(&fs, &closed(), &id), Err(CloneError::BadBundle));
        assert_eq!(
            restore_in(&fs, &closed(), "../../settings_Default"),
            Err(CloneError::BadBundle)
        );

        // A manifest may not name a file twice, as saved or as absent.
        *fs.nodes() = cloned;
        let manifest = fs.file(&bundle.join(MANIFEST)).unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
        json["absent"] = serde_json::json!(["core_char_12.dat"]);
        fs.add_file(&bundle.join(MANIFEST), json.to_string().as_bytes(), 0);
        assert_eq!(restore_in(&fs, &closed(), &id), Err(CloneError::BadBundle));
        json["absent"] = serde_json::json!(["../core_char_13.dat"]);
        fs.add_file(&bundle.join(MANIFEST), json.to_string().as_bytes(), 0);
        assert_eq!(restore_in(&fs, &closed(), &id), Err(CloneError::BadBundle));
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![1; 40]);
    }

    #[test]
    fn undoing_a_restore_removes_the_file_the_restore_brought_back() {
        let fs = tree();
        let dir = Path::new(DIR);
        let target = dir.join("core_char_12.dat");
        let confirmed = plan(&fs, &[pair("core_char_11.dat", "core_char_12.dat")]);
        let first = clone_in(&fs, &closed(), dir, &confirmed)
            .unwrap()
            .bundle
            .unwrap();

        // The file is deleted later. Restoring the first backup recreates it.
        fs.remove(dir, "core_char_12.dat").unwrap();
        let gone = fs.nodes().clone();
        let back = restore_in(&fs, &closed(), &first.id).unwrap();
        assert_eq!(fs.file(&target).unwrap(), vec![2; 50]);
        let before_restore = back.bundle.unwrap();
        assert_eq!(before_restore.absent, ["core_char_12.dat"]);
        assert!(before_restore.files.is_empty());
        assert_eq!(saved(&fs)[0], before_restore);

        // Undoing that restore removes the file again instead of leaving it.
        let undone = restore_in(&fs, &closed(), &before_restore.id).unwrap();
        assert_eq!(undone.written, 1);
        assert_eq!(fs.file(&target), None);
        let profile = |nodes: &BTreeMap<PathBuf, Node>| -> Vec<_> {
            nodes
                .iter()
                .filter(|(p, _)| p.starts_with(dir))
                .map(|(p, n)| (p.clone(), n.clone()))
                .collect()
        };
        assert_eq!(profile(&fs.nodes()), profile(&gone));
        // And that undo recorded the file it removed, so it too can be undone.
        assert_eq!(saved(&fs)[0].files, ["core_char_12.dat"]);
    }

    #[test]
    fn backups_taken_in_the_same_second_sort_by_serial_number() {
        let fs = tree();
        let dir = Path::new(DIR);
        let confirmed = plan(&fs, &[pair("core_char_11.dat", "core_char_12.dat")]);
        clone_in(&fs, &closed(), dir, &confirmed).unwrap();
        // Each restore of the newest backup flips the file and takes another.
        for _ in 0..11 {
            let newest = saved(&fs)[0].id.clone();
            assert_eq!(restore_in(&fs, &closed(), &newest).unwrap().written, 1);
        }
        let ids: Vec<_> = saved(&fs).into_iter().map(|bundle| bundle.id).collect();
        let mut expected: Vec<_> = (2..=12)
            .rev()
            .map(|n| format!("20261210T121500Z-{n}"))
            .collect();
        expected.push("20261210T121500Z".to_string());
        assert_eq!(ids, expected);
        // An odd number of flips after the clone leaves the original bytes.
        assert_eq!(fs.file(&dir.join("core_char_12.dat")).unwrap(), vec![2; 50]);
    }
}
