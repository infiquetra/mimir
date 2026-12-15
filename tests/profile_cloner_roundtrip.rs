//! Disk round trips for the EVE client profile cloner (#707).
//!
//! Every test builds a synthetic `settings_Default` folder in a temporary
//! directory with two `core_user_*.dat` and four `core_char_*.dat` files. No
//! test reads or writes the real EVE settings folder.
#![cfg(unix)]

use chrono::{DateTime, Utc};
use mimir::app::profile_cloner::{Action, Cloner, DEMO_BACKUPS, DEMO_ROOT};
use mimir::profile_cloner::{
    bundles, clone_profile, discover, preview, restore, ClientProbe, CloneError, DatKind, DiskFs,
    Entry, FixedProbe, FsError, ProfileFs, Reason, Rejection,
};
use std::collections::{BTreeMap, VecDeque};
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

fn pairs() -> Vec<(String, String)> {
    let chars = CHARS[1..].iter().map(|target| (CHARS[0], *target));
    chars
        .chain([(USERS[0], USERS[1])])
        .map(|(source, target)| (source.to_string(), target.to_string()))
        .collect()
}

fn closed() -> FixedProbe {
    FixedProbe(Some(Vec::new()))
}

/// Answers from a script, then reports no client.
struct Script(Mutex<VecDeque<Option<Vec<u32>>>>);

impl Script {
    fn new(answers: impl IntoIterator<Item = Option<Vec<u32>>>) -> Self {
        Self(Mutex::new(answers.into_iter().collect()))
    }
}

impl ClientProbe for Script {
    fn client_pids(&self) -> Option<Vec<u32>> {
        let next = self.0.lock().unwrap().pop_front();
        next.unwrap_or(Some(Vec::new()))
    }
}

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
    /// The temporary file cannot be created.
    Create,
    /// The rename fails and the target keeps its old bytes.
    Rename,
    /// The rename lands, then the call reports failure anyway.
    RenameThenError,
}

/// The real file system, recording every write and able to fail one of them.
#[derive(Default)]
struct Spy {
    log: Mutex<Vec<Op>>,
    /// Fail the n-th matching call inside this folder (counting from zero).
    fault: Mutex<Option<(PathBuf, Fault, usize)>>,
}

impl Spy {
    fn failing(dir: &Path, fault: Fault, nth: usize) -> Self {
        Self {
            fault: Mutex::new(Some((dir.to_path_buf(), fault, nth))),
            ..Self::default()
        }
    }

    fn log(&self) -> Vec<Op> {
        self.log.lock().unwrap().clone()
    }

    fn trips(&self, dir: &Path, wanted: &[Fault]) -> Option<Fault> {
        let mut slot = self.fault.lock().unwrap();
        let (folder, fault, left) = slot.as_mut()?;
        if folder != dir || !wanted.contains(fault) {
            return None;
        }
        if *left > 0 {
            *left -= 1;
            return None;
        }
        slot.take().map(|(_, fault, _)| fault)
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
        if self.trips(dir, &[Fault::Create]).is_some() {
            return Err(FsError::Other(std::io::ErrorKind::StorageFull));
        }
        DiskFs.create(dir, name, bytes)
    }
    fn rename(&self, dir: &Path, from: &str, to: &str) -> Result<(), FsError> {
        self.log.lock().unwrap().push(Op::Rename(
            dir.to_path_buf(),
            from.to_string(),
            to.to_string(),
        ));
        match self.trips(dir, &[Fault::Rename, Fault::RenameThenError]) {
            Some(Fault::RenameThenError) => {
                DiskFs.rename(dir, from, to)?;
                Err(FsError::Other(std::io::ErrorKind::Other))
            }
            Some(_) => Err(FsError::Other(std::io::ErrorKind::PermissionDenied)),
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

#[test]
fn discovery_and_preview_read_the_synthetic_profile_without_writing() {
    let fx = fixture();
    let before = tree(&fx.root);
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

    let rows = preview(&DiskFs, &fx.dir, &pairs()).unwrap();
    assert_eq!(rows.len(), 4);
    for row in &rows {
        assert!(!row.identical);
        assert_eq!(row.source_len, bytes(&row.source).len() as u64);
        assert_eq!(row.target_len, bytes(&row.target).len() as u64);
        assert!(row.target_modified.is_some());
    }
    assert_eq!(tree(&fx.root), before);
    assert!(!fx.backups.exists());
}

#[test]
fn clone_takes_a_timestamped_snapshot_then_replaces_each_target_atomically() {
    let fx = fixture();
    let spy = Spy::default();
    let receipt = clone_profile(&spy, &closed(), &fx.dir, &fx.backups, &pairs(), now()).unwrap();
    assert_eq!((receipt.written, receipt.unchanged), (4, 0));

    // The snapshot is named for the time of the clone and holds the bytes
    // every target had before it was touched.
    let bundle = receipt.bundle.unwrap();
    assert_eq!(bundle.id, "20261210T121500Z");
    assert_eq!(bundle.created, now().timestamp());
    assert_eq!(bundle.reason, Reason::Clone);
    let saved = bundle_dir(&fx.backups, &bundle.id);
    let targets = [CHARS[1], CHARS[2], CHARS[3], USERS[1]];
    assert_eq!(bundle.files, targets);
    for target in targets {
        assert_eq!(fs::read(saved.join(target)).unwrap(), bytes(target));
    }
    let mut kept: Vec<_> = fs::read_dir(&saved)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    kept.sort();
    let mut expected: Vec<_> = targets.iter().map(|t| t.to_string()).collect();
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
    // No temporary file is left beside the targets.
    assert_eq!(fs::read_dir(&fx.dir).unwrap().count(), 9);
    let mode = fs::metadata(fx.dir.join(CHARS[1])).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);

    // Each target was written to a sibling temporary file in the same folder
    // and then renamed over. No target was ever opened for writing in place.
    let log = spy.log();
    let profile_ops: Vec<_> = log
        .iter()
        .filter(|op| matches!(op, Op::Create(dir, _) | Op::Rename(dir, ..) if *dir == fx.dir))
        .collect();
    assert_eq!(profile_ops.len(), 8);
    for (step, target) in profile_ops.chunks(2).zip(targets) {
        let (Op::Create(_, temp), Op::Rename(_, from, to)) = (step[0], step[1]) else {
            panic!("expected a create then a rename, got {step:?}");
        };
        assert_eq!((from, to.as_str()), (temp, target));
        assert!(temp.starts_with('.') && temp.ends_with(".vardis-tmp") && temp != target);
    }
    // The whole snapshot was on disk before the first profile write.
    let first_write = log
        .iter()
        .position(|op| matches!(op, Op::Create(dir, _) if *dir == fx.dir))
        .unwrap();
    let published = log
        .iter()
        .position(|op| matches!(op, Op::Rename(_, _, to) if *to == "20261210T121500Z"))
        .unwrap();
    assert!(published < first_write);
    assert!(!log
        .iter()
        .any(|op| matches!(op, Op::Remove(..) | Op::RemoveDir(..))));

    // Cloning again changes nothing and takes no second snapshot.
    let again = clone_profile(&spy, &closed(), &fx.dir, &fx.backups, &pairs(), now()).unwrap();
    assert_eq!((again.bundle, again.written, again.unchanged), (None, 0, 4));
    assert_eq!(spy.log().len(), log.len());
}

#[test]
fn an_active_eve_client_refuses_before_any_disk_write() {
    let fx = fixture();
    let before = tree(&fx.root);
    for (probe, expected) in [
        (FixedProbe(Some(vec![4_242])), CloneError::ClientRunning(1)),
        (
            FixedProbe(Some(vec![4_242, 4_243])),
            CloneError::ClientRunning(2),
        ),
        (FixedProbe(None), CloneError::ProbeUnavailable),
    ] {
        let spy = Spy::default();
        assert_eq!(
            clone_profile(&spy, &probe, &fx.dir, &fx.backups, &pairs(), now()),
            Err(expected.clone())
        );
        assert_eq!(
            restore(
                &spy,
                &probe,
                &fx.dir,
                &fx.backups,
                "20261210T121500Z",
                now()
            ),
            Err(expected)
        );
        assert!(spy.log().is_empty(), "no write of any kind was attempted");
    }
    assert_eq!(tree(&fx.root), before);
    assert!(
        !fx.backups.exists(),
        "not even the backup folder was created"
    );
}

#[test]
fn a_client_that_starts_after_the_snapshot_still_blocks_every_profile_write() {
    let fx = fixture();
    let before = tree(&fx.root);
    let spy = Spy::default();
    let closed_twice = [Some(Vec::new()), Some(Vec::new())];
    let probe = Script::new(closed_twice.into_iter().chain([Some(vec![4_242])]));
    assert_eq!(
        clone_profile(&spy, &probe, &fx.dir, &fx.backups, &pairs(), now()),
        Err(CloneError::ClientRunning(1))
    );
    assert_eq!(tree(&fx.root), before);
    assert!(!spy
        .log()
        .iter()
        .any(|op| matches!(op, Op::Create(dir, _) | Op::Rename(dir, ..) if *dir == fx.dir)));
    // The unused snapshot was removed, so no rollback is offered for it.
    assert!(bundles(&DiskFs, &fx.backups, &fx.dir).is_empty());
}

#[test]
fn symlinks_parent_traversal_and_foreign_file_names_are_rejected() {
    let fx = fixture();
    let outside = fx.root.join("outside.dat");
    fs::write(&outside, b"must never change").unwrap();
    let pair = |source: &str, target: &str| vec![(source.to_string(), target.to_string())];
    let refuse = |dir: &Path, pairs: Vec<(String, String)>| {
        let before = tree(&fx.root);
        let spy = Spy::default();
        let result = clone_profile(&spy, &closed(), dir, &fx.backups, &pairs, now());
        assert_eq!(tree(&fx.root), before);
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
        preview(&DiskFs, &fx.dir, &pair(a, b)),
        Err(CloneError::Rejected(Rejection::Symlink))
    );
    assert_eq!(
        restore(
            &DiskFs,
            &closed(),
            &fx.dir,
            &fx.backups,
            "20261210T121500Z",
            now()
        ),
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
    clone_profile(&DiskFs, &closed(), &fx.dir, &fx.backups, &pair(a, b), now()).unwrap();
}

#[test]
fn a_linked_backup_folder_or_bad_bundle_name_changes_no_profile_file() {
    let fx = fixture();
    let elsewhere = fx.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(fx.backups.parent().unwrap()).unwrap();
    symlink(&elsewhere, &fx.backups).unwrap();
    let before = tree(&fx.root);
    assert_eq!(
        clone_profile(&DiskFs, &closed(), &fx.dir, &fx.backups, &pairs(), now()),
        Err(CloneError::Backup(FsError::Symlink))
    );
    assert_eq!(tree(&fx.root), before);
    fs::remove_file(&fx.backups).unwrap();

    let receipt = clone_profile(&DiskFs, &closed(), &fx.dir, &fx.backups, &pairs(), now()).unwrap();
    let id = receipt.bundle.unwrap().id;
    let cloned = tree(&fx.root);
    for name in [
        "..",
        "../..",
        "20261210T121500Z/../20261210T121500Z",
        "20261210T121500Z.partial",
        "20270101T000000Z",
    ] {
        assert_eq!(
            restore(&DiskFs, &closed(), &fx.dir, &fx.backups, name, now()),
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
        restore(&DiskFs, &closed(), &fx.dir, &fx.backups, &id, now()),
        Err(CloneError::BadBundle)
    );
    fs::write(saved.join(CHARS[1]), original).unwrap();
    assert_eq!(tree(&fx.root), cloned);
}

#[test]
fn a_mid_batch_write_failure_rolls_every_touched_file_back() {
    // Fail on the third of four targets, at each step a write can fail.
    for (fault, restored) in [
        (Fault::Create, 2),
        (Fault::Rename, 2),
        (Fault::RenameThenError, 3),
    ] {
        let fx = fixture();
        let before = tree(&fx.root);
        let spy = Spy::failing(&fx.dir, fault, 2);
        let result = clone_profile(&spy, &closed(), &fx.dir, &fx.backups, &pairs(), now());
        let Err(CloneError::RolledBack {
            restored: count, ..
        }) = result
        else {
            panic!("expected a rollback, got {result:?}");
        };
        assert_eq!(count, restored);

        // Every profile file is back to its original bytes, with no stray
        // temporary file, and the fourth target was never attempted.
        assert_eq!(tree(&fx.root), before);
        let touched: Vec<_> = spy
            .log()
            .into_iter()
            .filter_map(|op| match op {
                Op::Rename(dir, _, to) if dir == fx.dir => Some(to),
                _ => None,
            })
            .collect();
        assert!(!touched.iter().any(|name| name == USERS[1]));

        // The snapshot taken before the failed batch is kept.
        let kept = bundles(&DiskFs, &fx.backups, &fx.dir);
        assert_eq!(kept.len(), 1);
        let saved = bundle_dir(&fx.backups, &kept[0].id);
        for target in &kept[0].files {
            assert_eq!(fs::read(saved.join(target)).unwrap(), bytes(target));
        }
    }
}

#[test]
fn a_failed_snapshot_changes_nothing_and_leaves_no_partial_bundle() {
    let fx = fixture();
    let before = tree(&fx.root);
    // The backup folder for this profile does not exist yet, so fail the
    // second file written anywhere outside the profile folder.
    struct NoSpace(Spy, Mutex<usize>);
    impl ProfileFs for NoSpace {
        fn list(&self, dir: &Path) -> Result<Vec<Entry>, FsError> {
            self.0.list(dir)
        }
        fn read(&self, dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>, FsError> {
            self.0.read(dir, name, limit)
        }
        fn create(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), FsError> {
            let mut seen = self.1.lock().unwrap();
            *seen += 1;
            if *seen == 2 {
                return Err(FsError::Other(std::io::ErrorKind::StorageFull));
            }
            self.0.create(dir, name, bytes)
        }
        fn rename(&self, dir: &Path, from: &str, to: &str) -> Result<(), FsError> {
            self.0.rename(dir, from, to)
        }
        fn remove(&self, dir: &Path, name: &str) -> Result<(), FsError> {
            self.0.remove(dir, name)
        }
        fn make_dir(&self, dir: &Path) -> Result<(), FsError> {
            self.0.make_dir(dir)
        }
        fn remove_dir(&self, parent: &Path, name: &str) -> Result<(), FsError> {
            self.0.remove_dir(parent, name)
        }
    }
    let fs_ = NoSpace(Spy::default(), Mutex::new(0));
    assert_eq!(
        clone_profile(&fs_, &closed(), &fx.dir, &fx.backups, &pairs(), now()),
        Err(CloneError::Backup(FsError::Other(
            std::io::ErrorKind::StorageFull
        )))
    );
    let after = tree(&fx.root);
    for (path, content) in &before {
        assert_eq!(after.get(path), Some(content));
    }
    assert!(!fs_
        .0
        .log()
        .iter()
        .any(|op| matches!(op, Op::Create(dir, _) | Op::Rename(dir, ..) if *dir == fx.dir)));
    // Only the empty per-profile backup folder remains.
    assert!(bundles(&DiskFs, &fx.backups, &fx.dir).is_empty());
    assert!(tree(&fx.backups).values().all(Option::is_none));
    assert_eq!(tree(&fx.backups).len(), 1);
}

#[test]
fn one_click_restore_returns_the_snapshot_byte_for_byte() {
    let fx = fixture();
    let original = tree(&fx.dir);
    let receipt = clone_profile(&DiskFs, &closed(), &fx.dir, &fx.backups, &pairs(), now()).unwrap();
    let first = receipt.bundle.unwrap();
    let cloned = tree(&fx.dir);
    assert_ne!(cloned, original);

    // The profile keeps changing after the clone: one target is rewritten and
    // another is deleted. One call with the bundle name undoes all of it.
    fs::write(fx.dir.join(CHARS[2]), b"rewritten by a later session").unwrap();
    fs::remove_file(fx.dir.join(CHARS[3])).unwrap();
    let later = now() + chrono::Duration::minutes(5);
    let undone = restore(&DiskFs, &closed(), &fx.dir, &fx.backups, &first.id, later).unwrap();
    assert_eq!((undone.written, undone.unchanged), (4, 0));
    assert_eq!(tree(&fx.dir), original);

    // The restore saved what it replaced, so it can be undone as well.
    let kept = bundles(&DiskFs, &fx.backups, &fx.dir);
    assert_eq!(kept.len(), 2);
    assert_eq!(
        (kept[0].id.as_str(), kept[0].reason),
        ("20261210T122000Z", Reason::Restore)
    );
    assert_eq!(kept[1], first);
    // It holds the three targets that existed. The deleted one had no bytes.
    assert_eq!(kept[0].files, [CHARS[1], CHARS[2], USERS[1]]);

    // Restoring the same bundle again finds nothing to do.
    let again = restore(&DiskFs, &closed(), &fx.dir, &fx.backups, &first.id, later).unwrap();
    assert_eq!((again.bundle, again.written, again.unchanged), (None, 0, 4));
    assert_eq!(bundles(&DiskFs, &fx.backups, &fx.dir).len(), 2);
}

#[test]
fn a_failed_restore_rolls_back_and_removes_a_file_it_had_recreated() {
    let fx = fixture();
    let receipt = clone_profile(&DiskFs, &closed(), &fx.dir, &fx.backups, &pairs(), now()).unwrap();
    let id = receipt.bundle.unwrap().id;
    fs::remove_file(fx.dir.join(CHARS[1])).unwrap();
    let before = tree(&fx.dir);
    let spy = Spy::failing(&fx.dir, Fault::Rename, 2);
    let result = restore(&spy, &closed(), &fx.dir, &fx.backups, &id, now());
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
    let pairs = cloner.selection.pairs(&cloner.profile().unwrap().files);
    assert_eq!(pairs.len(), 4);
    cloner.action = Some(Action::Clone(pairs));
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
