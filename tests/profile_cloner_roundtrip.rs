//! Disk round trips for the EVE client profile cloner (#707).
//!
//! Every test builds a synthetic `settings_Default` folder in a temporary
//! directory with two `core_user_*.dat` and four `core_char_*.dat` files. No
//! test reads or writes the real EVE settings folder.
#![cfg(unix)]

use chrono::{DateTime, Utc};
use mimir::app::profile_cloner::{Action, Cloner, DEMO_BACKUPS, DEMO_ROOT};
use mimir::profile_cloner::{
    bundles, clone_profile, confirm, discover, preview, restore, ClientProbe, CloneError,
    Confirmed, DatKind, DiskFs, Entry, FixedProbe, FsError, ProfileFs, Reason, Receipt, Rejection,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CHARS: [&str; 4] = [
    "core_char_2112000001.dat",
    "core_char_2112000002.dat",
    "core_char_2112000003.dat",
    "core_char_2112000004.dat",
];
const USERS: [&str; 2] = ["core_user_31000001.dat", "core_user_31000002.dat"];
const OTHERS: [&str; 3] = ["core_char__.dat", "core_public__.yaml", "prefs.ini"];

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_796_904_900, 0).unwrap()
}

fn bytes(name: &str) -> Vec<u8> {
    // Distinct content and length per file, including bytes that are not text.
    let seed = name.bytes().fold(7_u8, |a, b| a.wrapping_mul(31) ^ b);
    (0..4_096 + usize::from(seed))
        .map(|i| (i as u8).wrapping_mul(seed) ^ 0xA5)
        .collect()
}

struct Fixture {
    _temp: tempfile::TempDir,
    /// Everything a test can touch: the EVE folder and the backups beside it.
    base: PathBuf,
    root: PathBuf,
    dir: PathBuf,
    backups: PathBuf,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    // macOS reaches its temporary folder through a link at /var.
    let base = fs::canonicalize(temp.path()).unwrap();
    let root = base.join("CCP").join("EVE");
    let dir = root.join("c_tq_tranquility").join("settings_Default");
    fs::create_dir_all(&dir).unwrap();
    for name in CHARS.iter().chain(&USERS).chain(&OTHERS) {
        fs::write(dir.join(name), bytes(name)).unwrap();
    }
    Fixture {
        backups: base.join("vardis").join("profile-backups"),
        _temp: temp,
        base,
        root,
        dir,
    }
}

/// Every entry under `root`: file bytes, or a marker for folders and links.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut queue = vec![root.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                queue.push(path.clone());
                found.insert(path, None);
            } else if meta.is_file() {
                found.insert(path.clone(), Some(fs::read(&path).unwrap()));
            } else {
                found.insert(path, None);
            }
        }
    }
    found
}

/// Every regular file under `root` with its bytes.
fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    tree(root)
        .into_iter()
        .filter_map(|(path, bytes)| Some((path, bytes?)))
        .collect()
}

const TARGETS: [&str; 4] = [CHARS[1], CHARS[2], CHARS[3], USERS[1]];

fn pairs() -> Vec<(String, String)> {
    let chars = CHARS[1..].iter().map(|target| (CHARS[0], *target));
    chars
        .chain([(USERS[0], USERS[1])])
        .map(|(source, target)| (source.to_string(), target.to_string()))
        .collect()
}

/// What the pilot confirms after previewing these pairs right now.
fn plan_of(fx: &Fixture, pairs: &[(String, String)]) -> Vec<Confirmed> {
    confirm(&preview(&DiskFs, &fx.root, &fx.dir, pairs).unwrap())
}

fn plan(fx: &Fixture) -> Vec<Confirmed> {
    plan_of(fx, &pairs())
}

/// A request naming files that were never previewed.
fn unseen(pairs: &[(String, String)]) -> Vec<Confirmed> {
    pairs
        .iter()
        .map(|(source, target)| Confirmed {
            source: source.clone(),
            target: target.clone(),
            source_sha256: String::new(),
            target_sha256: String::new(),
        })
        .collect()
}

fn clone(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    fx: &Fixture,
    plan: &[Confirmed],
) -> Result<Receipt, CloneError> {
    clone_profile(fs, probe, &fx.root, &fx.dir, &fx.backups, plan, now())
}

fn put_back(
    fs: &dyn ProfileFs,
    probe: &dyn ClientProbe,
    fx: &Fixture,
    id: &str,
) -> Result<Receipt, CloneError> {
    restore(fs, probe, &fx.root, &fx.dir, &fx.backups, id, now())
}

fn closed() -> FixedProbe {
    FixedProbe(Some(Vec::new()))
}

/// Reports no client for the first few checks, then one answer for good: a
/// client that launches while a batch is under way and stays open.
struct After {
    left: Mutex<usize>,
    then: Option<Vec<u32>>,
}

impl After {
    fn checks(closed_for: usize, then: Option<Vec<u32>>) -> Self {
        Self {
            left: Mutex::new(closed_for),
            then,
        }
    }
}

impl ClientProbe for After {
    fn client_pids(&self) -> Option<Vec<u32>> {
        let mut left = self.left.lock().unwrap();
        if *left == 0 {
            return self.then.clone();
        }
        *left -= 1;
        Some(Vec::new())
    }
}

/// A clone probes three times before the backup, once before staging the new
/// files, then once before each target.
const CHECKS_BEFORE_FIRST_TARGET: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Create(PathBuf, String),
    Rename(PathBuf, String, String),
    Remove(PathBuf, String),
    MakeDir(PathBuf),
    RemoveDir(PathBuf, String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The rename fails and the target keeps its old bytes.
    Rename,
    /// The rename lands, then the call reports failure anyway.
    RenameThenError,
}

type Meanwhile = Box<dyn FnOnce() + Send>;

/// The real file system, recording every write and able to fail some of them.
#[derive(Default)]
struct Spy {
    log: Mutex<Vec<Op>>,
    /// Fail the n-th rename inside this folder (counting from zero), once.
    fault: Mutex<Option<(PathBuf, Fault, usize)>>,
    /// A disk that fills up and stays full: once this many files have been
    /// written, every later one fails, for the rest of the test.
    full_after: Option<usize>,
    written: Mutex<usize>,
    /// Runs just before the n-th rename inside a folder, standing in for
    /// another program that edits a file while the batch is under way.
    meanwhile: Mutex<Option<(PathBuf, usize, Meanwhile)>>,
}

impl Spy {
    fn failing(dir: &Path, fault: Fault, nth: usize) -> Self {
        Self {
            fault: Mutex::new(Some((dir.to_path_buf(), fault, nth))),
            ..Self::default()
        }
    }

    fn full_after(written: usize) -> Self {
        Self {
            full_after: Some(written),
            ..Self::default()
        }
    }

    fn meanwhile(self, dir: &Path, nth: usize, edit: impl FnOnce() + Send + 'static) -> Self {
        *self.meanwhile.lock().unwrap() = Some((dir.to_path_buf(), nth, Box::new(edit)));
        self
    }

    fn log(&self) -> Vec<Op> {
        self.log.lock().unwrap().clone()
    }

    /// Target names renamed into place inside `dir`, in order.
    fn renamed(&self, dir: &Path) -> Vec<String> {
        self.log()
            .into_iter()
            .filter_map(|op| match op {
                Op::Rename(folder, _, to) if folder == dir => Some(to),
                _ => None,
            })
            .collect()
    }

    fn trips(&self, dir: &Path) -> Option<Fault> {
        let mut slot = self.fault.lock().unwrap();
        let (folder, _, left) = slot.as_mut()?;
        if folder != dir {
            return None;
        }
        if *left > 0 {
            *left -= 1;
            return None;
        }
        slot.take().map(|(_, fault, _)| fault)
    }

    fn interleave(&self, dir: &Path) {
        let mut slot = self.meanwhile.lock().unwrap();
        let due = match slot.as_mut() {
            Some((folder, left, _)) if folder == dir => {
                let due = *left == 0;
                *left = left.saturating_sub(1);
                due
            }
            _ => false,
        };
        if due {
            if let Some((_, _, edit)) = slot.take() {
                edit();
            }
        }
    }
}

impl ProfileFs for Spy {
    fn list(&self, dir: &Path) -> Result<Vec<Entry>, FsError> {
        DiskFs.list(dir)
    }
    fn read(&self, dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>, FsError> {
        DiskFs.read(dir, name, limit)
    }
    fn create(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), FsError> {
        self.log
            .lock()
            .unwrap()
            .push(Op::Create(dir.to_path_buf(), name.to_string()));
        let mut written = self.written.lock().unwrap();
        if self.full_after.is_some_and(|limit| *written >= limit) {
            return Err(FsError::Other(std::io::ErrorKind::StorageFull));
        }
        *written += 1;
        DiskFs.create(dir, name, bytes)
    }
    fn rename(&self, dir: &Path, from: &str, to: &str) -> Result<(), FsError> {
        self.interleave(dir);
        self.log.lock().unwrap().push(Op::Rename(
            dir.to_path_buf(),
            from.to_string(),
            to.to_string(),
        ));
        match self.trips(dir) {
            Some(Fault::RenameThenError) => {
                DiskFs.rename(dir, from, to)?;
                Err(FsError::Other(std::io::ErrorKind::Other))
            }
            Some(Fault::Rename) => Err(FsError::Other(std::io::ErrorKind::PermissionDenied)),
            None => DiskFs.rename(dir, from, to),
        }
    }
    fn remove(&self, dir: &Path, name: &str) -> Result<(), FsError> {
        self.log
            .lock()
            .unwrap()
            .push(Op::Remove(dir.to_path_buf(), name.to_string()));
        DiskFs.remove(dir, name)
    }
    fn make_dir(&self, dir: &Path) -> Result<(), FsError> {
        self.log
            .lock()
            .unwrap()
            .push(Op::MakeDir(dir.to_path_buf()));
        DiskFs.make_dir(dir)
    }
    fn remove_dir(&self, parent: &Path, name: &str) -> Result<(), FsError> {
        self.log
            .lock()
            .unwrap()
            .push(Op::RemoveDir(parent.to_path_buf(), name.to_string()));
        DiskFs.remove_dir(parent, name)
    }
}

/// A sibling file this tool staged beside the targets, never a target itself.
fn staged(name: &str) -> bool {
    name.starts_with('.') && (name.ends_with(".vardis-new") || name.ends_with(".vardis-old"))
}

/// The single bundle folder under the backups folder, by its timestamp name.
fn bundle_dir(backups: &Path, id: &str) -> PathBuf {
    let keys: Vec<_> = fs::read_dir(backups)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(keys.len(), 1, "one backup folder per profile");
    let key = keys[0].file_name().unwrap().to_str().unwrap();
    assert!(key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit()));
    keys[0].join(id)
}

/// The one kept backup, checked to hold the original bytes of every target.
fn kept_backup(fx: &Fixture) -> String {
    let kept = bundles(&DiskFs, &fx.backups, &fx.dir);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].files, TARGETS);
    let saved = bundle_dir(&fx.backups, &kept[0].id);
    for target in TARGETS {
        assert_eq!(fs::read(saved.join(target)).unwrap(), bytes(target));
    }
    kept[0].id.clone()
}

/// Nothing a test could see changed: the EVE folder is identical entry for
/// entry, and the only thing added anywhere is an empty backup folder.
fn assert_untouched(fx: &Fixture, root_before: &BTreeMap<PathBuf, Option<Vec<u8>>>) {
    assert_eq!(tree(&fx.root), *root_before);
    let profile_files: BTreeMap<_, _> = root_before
        .iter()
        .filter_map(|(path, bytes)| Some((path.clone(), bytes.clone()?)))
        .collect();
    assert_eq!(files(&fx.base), profile_files, "no file was added anywhere");
    assert!(bundles(&DiskFs, &fx.backups, &fx.dir).is_empty());
}

#[test]
fn discovery_and_preview_read_the_synthetic_profile_without_writing() {
    let fx = fixture();
    let before = tree(&fx.base);
    let found = discover(&DiskFs, &fx.root).unwrap();
    assert_eq!(found.len(), 1);
    let profile = &found[0];
    assert_eq!((profile.name.as_str(), profile.install), ("Default", 1));
    assert_eq!(profile.dir, fx.dir);
    assert_eq!(profile.blocked, None);
    let names: Vec<_> = profile.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, [&CHARS[..], &USERS[..]].concat());
    for file in &profile.files {
        assert_eq!(file.len, bytes(&file.name).len() as u64);
        assert!(file.modified.is_some_and(|at| at > 1_700_000_000));
    }
    let accounts = profile.files.iter().filter(|f| f.kind == DatKind::Account);
    assert_eq!(accounts.count(), 2);

    let rows = preview(&DiskFs, &fx.root, &fx.dir, &pairs()).unwrap();
    assert_eq!(rows.len(), 4);
    for row in &rows {
        assert!(!row.identical);
        assert_eq!(row.source_len, bytes(&row.source).len() as u64);
        assert_eq!(row.target_len, bytes(&row.target).len() as u64);
        assert!(row.target_modified.is_some());
        assert_ne!(row.source_sha256, row.target_sha256);
        assert_eq!(row.source_sha256.len(), 64);
    }
    assert_eq!(tree(&fx.base), before);
    assert!(!fx.backups.exists());
}

#[test]
fn clone_backs_up_and_stages_everything_then_replaces_each_target_by_rename() {
    let fx = fixture();
    let spy = Spy::default();
    let confirmed = plan(&fx);
    let receipt = clone(&spy, &closed(), &fx, &confirmed).unwrap();
    assert_eq!((receipt.written, receipt.unchanged), (4, 0));

    // The snapshot is named for the time of the clone and holds the bytes
    // every target had before it was touched.
    let bundle = receipt.bundle.unwrap();
    assert_eq!(bundle.id, "20261210T121500Z");
    assert_eq!(bundle.created, now().timestamp());
    assert_eq!(bundle.reason, Reason::Clone);
    assert!(bundle.absent.is_empty());
    assert_eq!(kept_backup(&fx), bundle.id);
    let saved = bundle_dir(&fx.backups, &bundle.id);
    let mut kept: Vec<_> = fs::read_dir(&saved)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    kept.sort();
    let mut expected: Vec<_> = TARGETS.iter().map(|t| t.to_string()).collect();
    expected.push("manifest.json".to_string());
    expected.sort();
    assert_eq!(kept, expected);
    assert_eq!(bundles(&DiskFs, &fx.backups, &fx.dir), [bundle]);

    // Byte-exact clones. Sources and unrelated files are untouched.
    for target in &CHARS[1..] {
        assert_eq!(fs::read(fx.dir.join(target)).unwrap(), bytes(CHARS[0]));
    }
    assert_eq!(fs::read(fx.dir.join(USERS[1])).unwrap(), bytes(USERS[0]));
    for name in [CHARS[0], USERS[0]].iter().chain(&OTHERS) {
        assert_eq!(fs::read(fx.dir.join(name)).unwrap(), bytes(name));
    }
    // No staged file is left beside the targets.
    assert_eq!(fs::read_dir(&fx.dir).unwrap().count(), 9);
    let mode = fs::metadata(fx.dir.join(CHARS[1])).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);

    // In the profile folder the tool only ever wrote sibling files under its
    // own names. No target was opened for writing in place.
    let log = spy.log();
    let at = |wanted: &dyn Fn(&Op) -> bool| -> Vec<usize> {
        (0..log.len()).filter(|i| wanted(&log[*i])).collect()
    };
    let creates = at(&|op| matches!(op, Op::Create(dir, _) if *dir == fx.dir));
    let renames = at(&|op| matches!(op, Op::Rename(dir, ..) if *dir == fx.dir));
    let published = at(&|op| matches!(op, Op::Rename(_, _, to) if to == "20261210T121500Z"));
    assert_eq!((creates.len(), renames.len(), published.len()), (8, 4, 1));
    for index in &creates {
        assert!(matches!(&log[*index], Op::Create(_, name) if staged(name)));
    }
    // Each target was replaced by renaming its staged copy over it.
    for (index, target) in renames.iter().zip(TARGETS) {
        let Op::Rename(_, from, to) = &log[*index] else {
            unreachable!()
        };
        assert_eq!(to, target);
        assert_eq!(*from, format!(".{target}{}", &from[target.len() + 1..]));
        assert!(from.ends_with(".vardis-new"));
    }
    // The whole backup was on disk before anything was staged, and every new
    // file and every rollback copy was on disk before the first target moved.
    assert!(published[0] < creates[0]);
    assert!(creates[7] < renames[0]);
    // Nothing was written after the first target moved, and the only removals
    // are the tool's own staged files.
    assert!(!log[renames[0]..]
        .iter()
        .any(|op| matches!(op, Op::Create(..) | Op::MakeDir(_) | Op::RemoveDir(..))));
    for op in &log {
        if let Op::Remove(dir, name) = op {
            assert!(*dir == fx.dir && staged(name), "{op:?}");
        }
    }

    // The same confirmation is now out of date, and a fresh preview has
    // nothing to confirm. Neither writes anything or takes a second backup.
    assert_eq!(
        clone(&spy, &closed(), &fx, &confirmed),
        Err(CloneError::Changed)
    );
    assert!(plan(&fx).is_empty());
    assert_eq!(clone(&spy, &closed(), &fx, &[]), Ok(Receipt::default()));
    assert_eq!(spy.log().len(), log.len());
}

#[test]
fn an_active_eve_client_refuses_before_any_disk_write() {
    let fx = fixture();
    let confirmed = plan(&fx);
    let before = tree(&fx.base);
    for (probe, expected) in [
        (FixedProbe(Some(vec![4_242])), CloneError::ClientRunning(1)),
        (
            FixedProbe(Some(vec![4_242, 4_243])),
            CloneError::ClientRunning(2),
        ),
        (FixedProbe(None), CloneError::ProbeUnavailable),
    ] {
        let spy = Spy::default();
        assert_eq!(clone(&spy, &probe, &fx, &confirmed), Err(expected.clone()));
        assert_eq!(
            put_back(&spy, &probe, &fx, "20261210T121500Z"),
            Err(expected)
        );
        assert!(spy.log().is_empty(), "no write of any kind was attempted");
    }
    assert_eq!(tree(&fx.base), before);
    assert!(
        !fx.backups.exists(),
        "not even the backup folder was created"
    );
}

#[test]
fn a_client_that_starts_before_the_first_target_leaves_everything_as_it_was() {
    // One run for every check a clone makes before it moves the first target.
    for closed_for in 0..CHECKS_BEFORE_FIRST_TARGET {
        let fx = fixture();
        let confirmed = plan(&fx);
        let before = tree(&fx.root);
        let spy = Spy::default();
        let probe = After::checks(closed_for, Some(vec![4_242]));
        assert_eq!(
            clone(&spy, &probe, &fx, &confirmed),
            Err(CloneError::ClientRunning(1)),
            "client seen at check {closed_for}"
        );
        assert!(spy.renamed(&fx.dir).is_empty());
        // Any backup taken was removed, so no rollback is offered for it, and
        // any file staged beside the targets is gone.
        assert_untouched(&fx, &before);
        if closed_for < 3 {
            assert!(spy.log().is_empty(), "refused before the backup");
        }
    }
}

#[test]
fn a_client_that_starts_after_target_one_halts_the_batch_and_keeps_the_backup() {
    // The client appears before the second, third or fourth target, and once
    // more as "cannot tell", which is treated the same way.
    let cases = [
        (1, Some(vec![4_242])),
        (2, Some(vec![4_242])),
        (3, Some(vec![4_242, 4_243])),
        (1, None),
    ];
    for (written, answer) in cases {
        let fx = fixture();
        let original = tree(&fx.dir);
        let spy = Spy::default();
        let probe = After::checks(CHECKS_BEFORE_FIRST_TARGET + written - 1, answer);
        let result = clone(&spy, &probe, &fx, &plan(&fx));
        let Err(CloneError::Interrupted {
            written: done,
            remaining,
            bundle,
        }) = result
        else {
            panic!("expected the batch to halt, got {result:?}");
        };
        assert_eq!((done, remaining), (written, 4 - written));

        // Targets already replaced hold the clone. The rest were never
        // touched, and nothing was written to undo them while EVE may be open.
        assert_eq!(spy.renamed(&fx.dir), TARGETS[..written]);
        for (index, target) in TARGETS.iter().enumerate() {
            let source = if *target == USERS[1] {
                USERS[0]
            } else {
                CHARS[0]
            };
            let expected = if index < written { source } else { target };
            assert_eq!(fs::read(fx.dir.join(target)).unwrap(), bytes(expected));
        }
        assert_eq!(fs::read_dir(&fx.dir).unwrap().count(), 9, "no staged file");

        // The backup from before the batch is kept whole, and once EVE is
        // closed one restore puts every file back.
        assert_eq!(kept_backup(&fx), bundle);
        let undone = put_back(&DiskFs, &closed(), &fx, &bundle).unwrap();
        assert_eq!((undone.written, undone.unchanged), (written, 4 - written));
        assert_eq!(tree(&fx.dir), original);
    }
}

#[test]
fn a_client_that_starts_during_a_failed_batch_blocks_the_automatic_undo() {
    let fx = fixture();
    let original = tree(&fx.dir);
    // The third target fails to move, and by then a client is running.
    let spy = Spy::failing(&fx.dir, Fault::Rename, 2);
    let probe = After::checks(CHECKS_BEFORE_FIRST_TARGET + 2, Some(vec![4_242]));
    let result = clone(&spy, &probe, &fx, &plan(&fx));
    let Err(CloneError::RollbackIncomplete {
        bundle, unrestored, ..
    }) = result
    else {
        panic!("expected an incomplete rollback, got {result:?}");
    };
    assert_eq!(unrestored, 2);
    // Only the three attempted renames happened. Nothing was put back.
    assert_eq!(spy.renamed(&fx.dir), TARGETS[..3]);
    assert_eq!(fs::read(fx.dir.join(CHARS[1])).unwrap(), bytes(CHARS[0]));
    assert_eq!(fs::read(fx.dir.join(CHARS[2])).unwrap(), bytes(CHARS[0]));
    assert_eq!(fs::read(fx.dir.join(CHARS[3])).unwrap(), bytes(CHARS[3]));
    assert_eq!(fs::read(fx.dir.join(USERS[1])).unwrap(), bytes(USERS[1]));
    assert_eq!(fs::read_dir(&fx.dir).unwrap().count(), 9);

    assert_eq!(kept_backup(&fx), bundle);
    put_back(&DiskFs, &closed(), &fx, &bundle).unwrap();
    assert_eq!(tree(&fx.dir), original);
}

#[test]
fn only_confirmed_differences_are_written_and_stale_confirmations_write_nothing() {
    // One target already matches its source. It is shown as identical and is
    // not part of the confirmation.
    let fx = fixture();
    fs::write(fx.dir.join(CHARS[2]), bytes(CHARS[0])).unwrap();
    let rows = preview(&DiskFs, &fx.root, &fx.dir, &pairs()).unwrap();
    let identical: Vec<_> = rows.iter().filter(|row| row.identical).collect();
    assert_eq!(identical.len(), 1);
    assert_eq!(identical[0].target, CHARS[2]);
    let confirmed = confirm(&rows);
    let targets: Vec<_> = confirmed.iter().map(|item| item.target.as_str()).collect();
    assert_eq!(targets, [CHARS[1], CHARS[3], USERS[1]]);

    // Another program then rewrites that file. The clone leaves it alone,
    // because overwriting it was never shown or confirmed.
    fs::write(fx.dir.join(CHARS[2]), b"saved by another program").unwrap();
    let spy = Spy::default();
    let receipt = clone(&spy, &closed(), &fx, &confirmed).unwrap();
    assert_eq!((receipt.written, receipt.unchanged), (3, 0));
    assert_eq!(
        receipt.bundle.unwrap().files,
        [CHARS[1], CHARS[3], USERS[1]]
    );
    assert_eq!(
        fs::read(fx.dir.join(CHARS[2])).unwrap(),
        b"saved by another program"
    );
    assert_eq!(spy.renamed(&fx.dir), [CHARS[1], CHARS[3], USERS[1]]);

    // A confirmed target, or the source, changes between the preview and the
    // clone. Nothing at all is written, not even a backup.
    let mut flipped = bytes(CHARS[0]);
    flipped[9] ^= 1;
    let edits: [(&str, Vec<u8>); 4] = [
        (CHARS[3], b"saved by another program".to_vec()),
        // Even an edit that happens to make the target match the source.
        (USERS[1], bytes(USERS[0])),
        (CHARS[0], flipped),
        (USERS[0], Vec::new()),
    ];
    for (name, edit) in edits {
        let fx = fixture();
        let confirmed = plan(&fx);
        assert_eq!(confirmed.len(), 4);
        fs::write(fx.dir.join(name), edit).unwrap();
        let before = tree(&fx.base);
        let spy = Spy::default();
        assert_eq!(
            clone(&spy, &closed(), &fx, &confirmed),
            Err(CloneError::Changed),
            "{name}"
        );
        assert!(spy.log().is_empty(), "{name}");
        assert_eq!(tree(&fx.base), before, "{name}");
    }
}

#[test]
fn symlinks_parent_traversal_and_foreign_file_names_are_rejected() {
    let fx = fixture();
    let outside = fx.root.join("outside.dat");
    fs::write(&outside, b"must never change").unwrap();
    let pair = |source: &str, target: &str| vec![(source.to_string(), target.to_string())];
    let refuse = |dir: &Path, pairs: Vec<(String, String)>| {
        let before = tree(&fx.base);
        let spy = Spy::default();
        let plan = unseen(&pairs);
        let result = clone_profile(&spy, &closed(), &fx.root, dir, &fx.backups, &plan, now());
        assert_eq!(tree(&fx.base), before);
        assert!(spy.log().is_empty());
        assert!(!fx.backups.exists());
        match result {
            Err(CloneError::Rejected(why)) => why,
            other => panic!("expected a rejection, got {other:?}"),
        }
    };
    let (a, b) = (CHARS[0], CHARS[1]);

    // Paths that leave the selected folder.
    for target in [
        "../core_char_2112000002.dat",
        "../settings_Default/core_char_2112000002.dat",
        "/tmp/core_char_2112000002.dat",
        "sub/core_char_2112000002.dat",
        "..",
    ] {
        assert_eq!(refuse(&fx.dir, pair(a, target)), Rejection::Escapes);
        assert_eq!(refuse(&fx.dir, pair(target, b)), Rejection::Escapes);
    }
    assert_eq!(
        refuse(&fx.dir.join("..").join("settings_Default"), pair(a, b)),
        Rejection::Escapes
    );
    assert_eq!(
        refuse(Path::new("settings_Default"), pair(a, b)),
        Rejection::Escapes
    );

    // A real settings folder that is not under the selected EVE folder, or
    // not at the depth where EVE keeps its profiles.
    let elsewhere = fx.base.join("other/c_tq_tranquility/settings_Default");
    let nested = fx.dir.parent().unwrap().join("old/settings_Default");
    for dir in [&elsewhere, &nested] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(a), bytes(a)).unwrap();
        fs::write(dir.join(b), bytes(b)).unwrap();
    }
    assert_eq!(refuse(&elsewhere, pair(a, b)), Rejection::Escapes);
    assert_eq!(refuse(&nested, pair(a, b)), Rejection::Folder);
    assert_eq!(
        preview(&DiskFs, &fx.root, &elsewhere, &pair(a, b)),
        Err(CloneError::Rejected(Rejection::Escapes))
    );
    assert_eq!(
        restore(
            &DiskFs,
            &closed(),
            &fx.root,
            &elsewhere,
            &fx.backups,
            "20261210T121500Z",
            now()
        ),
        Err(CloneError::Rejected(Rejection::Escapes))
    );

    // Names outside ^core_(char|user)_[0-9]+\.dat$, even when the file exists.
    for target in [
        "core_char__.dat",
        "core_public__.yaml",
        "prefs.ini",
        "core_char_2112000002.dat.bak",
        "core_char_2112000002.DAT",
        "core_corp_2112000002.dat",
        "",
    ] {
        assert_eq!(refuse(&fx.dir, pair(a, target)), Rejection::FileName);
        assert_eq!(refuse(&fx.dir, pair(target, b)), Rejection::FileName);
    }
    assert_eq!(
        refuse(fx.dir.parent().unwrap(), pair(a, b)),
        Rejection::Folder
    );
    assert_eq!(refuse(&fx.dir, pair(a, a)), Rejection::Pairing);
    assert_eq!(refuse(&fx.dir, pair(a, USERS[0])), Rejection::Pairing);
    assert_eq!(
        refuse(&fx.dir, pair(a, "core_char_999.dat")),
        Rejection::NotRegular
    );

    // A selected folder that is itself a link, or sits below one.
    let install = fx.dir.parent().unwrap();
    symlink(&fx.dir, install.join("settings_Linked")).unwrap();
    assert_eq!(
        refuse(&install.join("settings_Linked"), pair(a, b)),
        Rejection::Symlink
    );
    symlink(install, fx.root.join("linked_tranquility")).unwrap();
    assert_eq!(
        refuse(
            &fx.root.join("linked_tranquility").join("settings_Default"),
            pair(a, b)
        ),
        Rejection::Symlink
    );
    let found = discover(&DiskFs, &fx.root).unwrap();
    let listed: Vec<_> = found.iter().map(|p| (p.name.as_str(), p.blocked)).collect();
    assert_eq!(
        listed,
        [("Default", None), ("Linked", Some(Rejection::Symlink))]
    );
    fs::remove_file(install.join("settings_Linked")).unwrap();
    fs::remove_file(fx.root.join("linked_tranquility")).unwrap();

    // A target that is a link to a file outside the folder.
    let linked = fx.dir.join("core_char_2112000009.dat");
    symlink(&outside, &linked).unwrap();
    assert_eq!(
        refuse(&fx.dir, pair(a, "core_char_2112000009.dat")),
        Rejection::Symlink
    );
    // The same link blocks the folder even when the batch does not name it.
    assert_eq!(refuse(&fx.dir, pair(a, b)), Rejection::Symlink);
    assert_eq!(
        preview(&DiskFs, &fx.root, &fx.dir, &pair(a, b)),
        Err(CloneError::Rejected(Rejection::Symlink))
    );
    assert_eq!(
        put_back(&DiskFs, &closed(), &fx, "20261210T121500Z"),
        Err(CloneError::Rejected(Rejection::Symlink))
    );
    fs::remove_file(&linked).unwrap();

    // So does a link with an unrelated name, and a folder posing as a file.
    symlink(&outside, fx.dir.join("notes.txt")).unwrap();
    assert_eq!(refuse(&fx.dir, pair(a, b)), Rejection::Symlink);
    fs::remove_file(fx.dir.join("notes.txt")).unwrap();
    fs::create_dir(fx.dir.join("core_char_2112000008.dat")).unwrap();
    assert_eq!(refuse(&fx.dir, pair(a, b)), Rejection::NotRegular);
    fs::remove_dir(fx.dir.join("core_char_2112000008.dat")).unwrap();

    assert_eq!(fs::read(&outside).unwrap(), b"must never change");
    // With every trap removed the same batch goes through.
    let confirmed = plan_of(&fx, &pair(a, b));
    assert_eq!(
        clone(&DiskFs, &closed(), &fx, &confirmed).unwrap().written,
        1
    );
}

#[test]
fn a_linked_backup_folder_or_bad_bundle_name_changes_no_profile_file() {
    let fx = fixture();
    let elsewhere = fx.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(fx.backups.parent().unwrap()).unwrap();
    symlink(&elsewhere, &fx.backups).unwrap();
    let before = tree(&fx.base);
    let confirmed = plan(&fx);
    assert_eq!(
        clone(&DiskFs, &closed(), &fx, &confirmed),
        Err(CloneError::Backup(FsError::Symlink))
    );
    assert_eq!(tree(&fx.base), before);
    fs::remove_file(&fx.backups).unwrap();

    let receipt = clone(&DiskFs, &closed(), &fx, &confirmed).unwrap();
    let id = receipt.bundle.unwrap().id;
    let cloned = tree(&fx.base);
    for name in [
        "..",
        "../..",
        "20261210T121500Z/../20261210T121500Z",
        "20261210T121500Z.partial",
        "20261210T121500Z-1",
        "20270101T000000Z",
    ] {
        assert_eq!(
            put_back(&DiskFs, &closed(), &fx, name),
            Err(CloneError::BadBundle),
            "{name}"
        );
    }
    // A backup whose bytes no longer match its recorded hash is refused whole.
    let saved = bundle_dir(&fx.backups, &id);
    let original = fs::read(saved.join(CHARS[1])).unwrap();
    let mut damaged = original.clone();
    damaged[100] ^= 1;
    fs::write(saved.join(CHARS[1]), damaged).unwrap();
    assert_eq!(
        put_back(&DiskFs, &closed(), &fx, &id),
        Err(CloneError::BadBundle)
    );
    fs::write(saved.join(CHARS[1]), original).unwrap();
    assert_eq!(tree(&fx.base), cloned);
}

#[test]
fn a_mid_batch_write_failure_puts_back_only_what_the_batch_changed() {
    // Fail on the third of four targets, with the rename either not landing
    // or landing and then reporting failure.
    for (fault, restored) in [(Fault::Rename, 2), (Fault::RenameThenError, 3)] {
        let fx = fixture();
        let before = tree(&fx.root);
        let spy = Spy::failing(&fx.dir, fault, 2);
        let result = clone(&spy, &closed(), &fx, &plan(&fx));
        let Err(CloneError::RolledBack {
            restored: count, ..
        }) = result
        else {
            panic!("expected a rollback, got {result:?}");
        };
        assert_eq!(count, restored);

        // Every profile file is back to its original bytes, with no staged
        // file left, and the fourth target was never attempted.
        assert_eq!(tree(&fx.root), before);
        assert!(!spy.renamed(&fx.dir).iter().any(|name| name == USERS[1]));
        // The snapshot taken before the failed batch is kept.
        kept_backup(&fx);
    }
}

#[test]
fn a_file_edited_by_another_program_during_a_failed_batch_is_left_alone() {
    let edit = b"saved by another program during the batch".to_vec();

    // The fourth target is never reached. Another program saves it while the
    // third target is failing. Rolling back must not undo that save.
    let fx = fixture();
    let (path, saved) = (fx.dir.join(USERS[1]), edit.clone());
    let spy = Spy::failing(&fx.dir, Fault::Rename, 2)
        .meanwhile(&fx.dir, 2, move || fs::write(path, saved).unwrap());
    let result = clone(&spy, &closed(), &fx, &plan(&fx));
    assert!(
        matches!(result, Err(CloneError::RolledBack { restored: 2, .. })),
        "{result:?}"
    );
    assert_eq!(fs::read(fx.dir.join(USERS[1])).unwrap(), edit);
    for target in &CHARS[1..] {
        assert_eq!(fs::read(fx.dir.join(target)).unwrap(), bytes(target));
    }
    // Only the first two targets were ever renamed back.
    assert_eq!(
        spy.renamed(&fx.dir),
        [CHARS[1], CHARS[2], CHARS[3], CHARS[2], CHARS[1]]
    );
    assert_eq!(fs::read_dir(&fx.dir).unwrap().count(), 9);
    kept_backup(&fx);

    // A target the batch has not reached yet is saved by another program just
    // before its turn. The batch stops there instead of overwriting it.
    let fx = fixture();
    let (path, saved) = (fx.dir.join(CHARS[3]), edit.clone());
    let spy = Spy::default().meanwhile(&fx.dir, 1, move || fs::write(path, saved).unwrap());
    let result = clone(&spy, &closed(), &fx, &plan(&fx));
    assert_eq!(
        result,
        Err(CloneError::RolledBack {
            cause: FsError::Mismatch,
            restored: 2
        })
    );
    assert_eq!(fs::read(fx.dir.join(CHARS[3])).unwrap(), edit);
    for target in [CHARS[1], CHARS[2], USERS[1]] {
        assert_eq!(fs::read(fx.dir.join(target)).unwrap(), bytes(target));
    }
    assert_eq!(
        spy.renamed(&fx.dir),
        [CHARS[1], CHARS[2], CHARS[2], CHARS[1]]
    );

    // A target the batch already replaced is saved again by another program.
    // It no longer holds what the batch wrote, so it is not put back either,
    // and the failure says a file was left as it is.
    let fx = fixture();
    let (path, saved) = (fx.dir.join(CHARS[1]), edit.clone());
    let spy = Spy::failing(&fx.dir, Fault::Rename, 2)
        .meanwhile(&fx.dir, 2, move || fs::write(path, saved).unwrap());
    let result = clone(&spy, &closed(), &fx, &plan(&fx));
    let Err(CloneError::RollbackIncomplete {
        bundle, unrestored, ..
    }) = result
    else {
        panic!("expected an incomplete rollback, got {result:?}");
    };
    assert_eq!(unrestored, 1);
    assert_eq!(fs::read(fx.dir.join(CHARS[1])).unwrap(), edit);
    for target in [CHARS[2], CHARS[3], USERS[1]] {
        assert_eq!(fs::read(fx.dir.join(target)).unwrap(), bytes(target));
    }
    assert_eq!(kept_backup(&fx), bundle);
}

#[test]
fn a_disk_that_stays_full_never_leaves_the_profile_partly_changed() {
    // A whole clone of four targets writes thirteen files: four backup copies
    // and the backup manifest, then four new files and four rollback copies
    // beside the targets. Run the batch with the disk filling up, and staying
    // full, at every one of those points.
    for room in 0..13 {
        let fx = fixture();
        let before = tree(&fx.root);
        let spy = Spy::full_after(room);
        let result = clone(&spy, &closed(), &fx, &plan(&fx));
        let full = FsError::Other(std::io::ErrorKind::StorageFull);
        let expected = if room < 5 {
            CloneError::Backup(full)
        } else {
            CloneError::Prepare(full)
        };
        assert_eq!(result, Err(expected), "room for {room} files");
        // No target was ever moved, so there was nothing to put back, and the
        // whole tree is as it was apart from an empty backup folder.
        assert!(spy.renamed(&fx.dir).is_empty(), "room for {room} files");
        assert_untouched(&fx, &before);
    }

    // With room for exactly those thirteen files the batch goes through
    // without asking the disk for anything more.
    let fx = fixture();
    let spy = Spy::full_after(13);
    assert_eq!(clone(&spy, &closed(), &fx, &plan(&fx)).unwrap().written, 4);
}

#[test]
fn rolling_back_on_a_full_disk_needs_no_new_file() {
    for (fault, restored) in [(Fault::Rename, 2), (Fault::RenameThenError, 3)] {
        let fx = fixture();
        let before = tree(&fx.root);
        // The disk is full from the moment staging ends, and the third target
        // then fails to move.
        let spy = Spy {
            full_after: Some(13),
            ..Spy::failing(&fx.dir, fault, 2)
        };
        let result = clone(&spy, &closed(), &fx, &plan(&fx));
        assert!(
            matches!(result, Err(CloneError::RolledBack { restored: n, .. }) if n == restored),
            "{result:?}"
        );
        assert_eq!(tree(&fx.root), before);
        // The entire tree: the profile as it was, plus only the kept backup.
        let id = kept_backup(&fx);
        let saved = bundle_dir(&fx.backups, &id);
        let mut expected: BTreeMap<_, _> = files(&fx.root);
        for target in TARGETS {
            expected.insert(saved.join(target), bytes(target));
        }
        let mut found = files(&fx.base);
        assert!(found.remove(&saved.join("manifest.json")).is_some());
        assert_eq!(found, expected);

        // From the first target on, replacing and putting back were renames
        // and removals only. Nothing asked the disk for a new file.
        let log = spy.log();
        let first = log
            .iter()
            .position(|op| matches!(op, Op::Rename(dir, ..) if *dir == fx.dir))
            .unwrap();
        assert!(!log[first..]
            .iter()
            .any(|op| matches!(op, Op::Create(..) | Op::MakeDir(_))));
    }
}

#[test]
fn one_click_restore_returns_the_snapshot_byte_for_byte_and_can_be_undone() {
    let fx = fixture();
    let original = tree(&fx.dir);
    let receipt = clone(&DiskFs, &closed(), &fx, &plan(&fx)).unwrap();
    let first = receipt.bundle.unwrap();
    let cloned = tree(&fx.dir);
    assert_ne!(cloned, original);

    // The profile keeps changing after the clone: one target is rewritten and
    // another is deleted. One call with the bundle name undoes all of it.
    fs::write(fx.dir.join(CHARS[2]), b"rewritten by a later session").unwrap();
    fs::remove_file(fx.dir.join(CHARS[3])).unwrap();
    let later_state = tree(&fx.dir);
    let later = now() + chrono::Duration::minutes(5);
    let (root, dir, backups) = (&fx.root, &fx.dir, &fx.backups);
    let undone = restore(&DiskFs, &closed(), root, dir, backups, &first.id, later).unwrap();
    assert_eq!((undone.written, undone.unchanged), (4, 0));
    assert_eq!(tree(&fx.dir), original);

    // The restore saved what it replaced: the three targets that existed, and
    // a note that the deleted one was absent.
    let kept = bundles(&DiskFs, &fx.backups, &fx.dir);
    assert_eq!(kept.len(), 2);
    assert_eq!(
        (kept[0].id.as_str(), kept[0].reason),
        ("20261210T122000Z", Reason::Restore)
    );
    assert_eq!(kept[1], first);
    assert_eq!(kept[0].files, [CHARS[1], CHARS[2], USERS[1]]);
    assert_eq!(kept[0].absent, [CHARS[3]]);

    // Restoring the same bundle again finds nothing to do.
    let again = restore(&DiskFs, &closed(), root, dir, backups, &first.id, later).unwrap();
    assert_eq!((again.bundle, again.written, again.unchanged), (None, 0, 4));
    assert_eq!(bundles(&DiskFs, &fx.backups, &fx.dir).len(), 2);

    // Undoing the restore brings back the later state exactly, which means
    // removing the file the restore had created.
    let much_later = later + chrono::Duration::minutes(5);
    let redo = restore(
        &DiskFs,
        &closed(),
        root,
        dir,
        backups,
        &kept[0].id,
        much_later,
    )
    .unwrap();
    assert_eq!((redo.written, redo.unchanged), (4, 0));
    assert_eq!(tree(&fx.dir), later_state);
    assert!(!fx.dir.join(CHARS[3]).exists());
    // And that step recorded the file it removed, so it can be undone too.
    let newest = &bundles(&DiskFs, &fx.backups, &fx.dir)[0];
    assert_eq!(newest.files, [CHARS[1], CHARS[2], USERS[1], CHARS[3]]);
    assert!(newest.absent.is_empty());
}

#[test]
fn a_failed_restore_rolls_back_and_removes_a_file_it_had_recreated() {
    let fx = fixture();
    let receipt = clone(&DiskFs, &closed(), &fx, &plan(&fx)).unwrap();
    let id = receipt.bundle.unwrap().id;
    fs::remove_file(fx.dir.join(CHARS[1])).unwrap();
    let before = tree(&fx.dir);
    let spy = Spy::failing(&fx.dir, Fault::Rename, 2);
    let result = put_back(&spy, &closed(), &fx, &id);
    assert!(matches!(
        result,
        Err(CloneError::RolledBack { restored: 2, .. })
    ));
    assert_eq!(tree(&fx.dir), before);
    assert!(!fx.dir.join(CHARS[1]).exists());
}

#[test]
fn demo_mode_clones_a_virtual_tree_and_never_touches_the_disk() {
    let clock = DateTime::from_timestamp(1_795_867_200, 0).unwrap();
    let mut cloner = Cloner::default();
    cloner.drain_demo(clock);
    assert!(cloner.scanned);
    assert!(cloner
        .profiles
        .iter()
        .all(|profile| profile.dir.starts_with(DEMO_ROOT)));
    let plan = cloner.plan();
    assert_eq!(plan.len(), 4);
    cloner.action = Some(Action::Clone(plan));
    cloner.drain_demo(clock);
    assert!(cloner.notice.as_ref().unwrap().good);
    assert_eq!(cloner.bundles.len(), 1);
    cloner.action = Some(Action::Restore(cloner.bundles[0].id.clone()));
    cloner.drain_demo(clock);
    assert!(cloner.notice.as_ref().unwrap().good);
    assert_eq!(cloner.bundles.len(), 2);

    // The demo tree and its backups exist only in memory.
    for path in [DEMO_ROOT, DEMO_BACKUPS, "/vardis-demo"] {
        assert!(fs::symlink_metadata(path).is_err(), "{path} is on disk");
    }
    // The disk backend cannot see what the virtual tree holds.
    assert!(discover(&DiskFs, Path::new(DEMO_ROOT)).unwrap().is_empty());
}
