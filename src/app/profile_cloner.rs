//! Settings model for the EVE client profile cloner (#707).
//!
//! The view records what the pilot asked for and the shell runs it. Demo mode
//! runs against a virtual profile tree held in memory. Live mode runs on a
//! worker thread against the real settings folder.

use crate::profile_cloner::{
    self as engine, Bundle, ClientProbe, CloneError, DatFile, DatKind, FixedProbe, MemoryFs,
    Profile, ProfileFs, Reason, Receipt, Replacement,
};
use crate::storage::repositories::CharacterRow;
use chrono::{DateTime, Utc};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Virtual paths. Nothing is ever created at them on disk.
pub const DEMO_ROOT: &str = "/vardis-demo/CCP/EVE";
pub const DEMO_BACKUPS: &str = "/vardis-demo/backups";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Scan,
    /// The exact source and target pairs the pilot previewed.
    Clone(Vec<(String, String)>),
    Restore(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub profile: Option<PathBuf>,
    /// Source file names for each kind.
    pub character: Option<String>,
    pub account: Option<String>,
    /// Targets the pilot unticked.
    pub skipped: BTreeSet<String>,
}

impl Selection {
    pub fn source(&self, kind: DatKind) -> Option<&str> {
        match kind {
            DatKind::Character => self.character.as_deref(),
            DatKind::Account => self.account.as_deref(),
        }
    }

    /// Every other file of a kind receives that kind's source.
    pub fn pairs(&self, files: &[DatFile]) -> Vec<(String, String)> {
        files
            .iter()
            .filter(|file| !self.skipped.contains(&file.name))
            .filter_map(|file| {
                let source = self.source(file.kind).filter(|name| *name != file.name)?;
                Some((source.to_string(), file.name.clone()))
            })
            .collect()
    }

    /// Keep choices that still exist. Otherwise fall back to the first usable
    /// profile and the first file of each kind.
    fn settle(&mut self, profiles: &[Profile]) {
        let mut usable = profiles.iter().filter(|profile| profile.blocked.is_none());
        let chosen = usable
            .clone()
            .find(|profile| Some(&profile.dir) == self.profile.as_ref())
            .or_else(|| usable.next());
        let Some(profile) = chosen else {
            *self = Self::default();
            return;
        };
        if self.profile.as_ref() != Some(&profile.dir) {
            *self = Self {
                profile: Some(profile.dir.clone()),
                ..Self::default()
            };
        }
        for (kind, slot) in [
            (DatKind::Character, &mut self.character),
            (DatKind::Account, &mut self.account),
        ] {
            let mut of_kind = profile.files.iter().filter(|file| file.kind == kind);
            if !of_kind
                .clone()
                .any(|file| Some(&file.name) == slot.as_ref())
            {
                *slot = of_kind.next().map(|file| file.name.clone());
            }
        }
        self.skipped
            .retain(|name| profile.files.iter().any(|file| file.name == *name));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub good: bool,
}

pub struct Request {
    pub action: Action,
    pub selection: Selection,
    pub root: PathBuf,
    pub backups: PathBuf,
    pub now: DateTime<Utc>,
}

/// Everything the view shows, read fresh after each action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub profiles: Vec<Profile>,
    pub selection: Selection,
    pub preview: Vec<Replacement>,
    pub bundles: Vec<Bundle>,
    /// Running EVE clients, or `None` when that could not be checked.
    pub clients: Option<usize>,
    pub notice: Option<Notice>,
}

fn files(count: usize) -> String {
    match count {
        1 => "1 file".to_string(),
        count => format!("{count} files"),
    }
}

fn notice(reason: Reason, result: Result<Receipt, CloneError>) -> Notice {
    let text = match (result, reason) {
        (Err(error), _) => {
            return Notice {
                text: error.to_string(),
                good: false,
            }
        }
        (Ok(done), Reason::Clone) if done.written == 0 => {
            "Targets already match the source. Nothing changed.".to_string()
        }
        (Ok(done), Reason::Restore) if done.written == 0 => {
            "The profile already matches this backup. Nothing changed.".to_string()
        }
        (Ok(done), Reason::Clone) => {
            format!("Cloned {} after saving a backup", files(done.written))
        }
        (Ok(done), Reason::Restore) => {
            format!("Restored {} from the backup", files(done.written))
        }
    };
    Notice { text, good: true }
}

/// Runs one action, then reads the folder again so the view never shows a
/// guess about what is on disk.
pub fn run(fs: &dyn ProfileFs, probe: &dyn ClientProbe, request: Request) -> Report {
    let Request {
        action,
        mut selection,
        root,
        backups,
        now,
    } = request;
    let mut outcome = match (action, selection.profile.clone()) {
        (Action::Clone(pairs), Some(dir)) => Some(notice(
            Reason::Clone,
            engine::clone_profile(fs, probe, &dir, &backups, &pairs, now),
        )),
        (Action::Restore(id), Some(dir)) => Some(notice(
            Reason::Restore,
            engine::restore(fs, probe, &dir, &backups, &id, now),
        )),
        _ => None,
    };
    let profiles = engine::discover(fs, &root).unwrap_or_else(|error| {
        outcome.get_or_insert(Notice {
            text: error.to_string(),
            good: false,
        });
        Vec::new()
    });
    selection.settle(&profiles);
    let mut report = Report {
        clients: probe.client_pids().map(|pids| pids.len()),
        notice: outcome,
        ..Report::default()
    };
    if let Some(profile) = profiles
        .iter()
        .find(|profile| Some(&profile.dir) == selection.profile.as_ref())
    {
        let pairs = selection.pairs(&profile.files);
        report.preview = engine::preview(fs, &profile.dir, &pairs).unwrap_or_default();
        report.bundles = engine::bundles(fs, &backups, &profile.dir);
    }
    report.profiles = profiles;
    report.selection = selection;
    report
}

/// The virtual tree and simulated client state for demo mode.
#[derive(Debug)]
pub struct Demo {
    pub fs: Arc<MemoryFs>,
    pub client_running: bool,
}

impl Default for Demo {
    fn default() -> Self {
        // 2026-11-28 12:00 UTC, the fixed clock demo mode displays.
        const ANCHOR: i64 = 1_795_867_200;
        const HOUR: i64 = 3_600;
        let fs = MemoryFs::default();
        let home = Path::new(DEMO_ROOT).join("demo_sharedcache_tq_tranquility");
        let fill = |len: usize, seed: u8| -> Vec<u8> {
            (0..len)
                .map(|i| (i as u8).wrapping_mul(seed).wrapping_add(seed))
                .collect()
        };
        // The first two files belong to the demo pilots. The rest show the
        // fallback labels for characters and accounts Vardis does not know.
        for (profile, name, len, seed, age) in [
            ("Default", "core_char_90000001.dat", 184_320, 3, 26),
            ("Default", "core_char_90000002.dat", 176_128, 5, 51),
            ("Default", "core_char_90000003.dat", 151_552, 7, 98),
            ("Default", "core_char_90000004.dat", 149_504, 11, 243),
            ("Default", "core_user_7000001.dat", 61_440, 13, 26),
            ("Default", "core_user_7000002.dat", 58_368, 17, 98),
            ("Default", "core_char__.dat", 2_048, 19, 400),
            ("Default", "core_public__.yaml", 1_024, 23, 400),
            ("Fleet", "core_char_90000001.dat", 122_880, 29, 170),
            ("Fleet", "core_char_90000002.dat", 120_832, 31, 171),
            ("Fleet", "core_user_7000001.dat", 57_344, 37, 170),
        ] {
            let dir = home.join(format!("settings_{profile}"));
            fs.add_file(&dir.join(name), &fill(len, seed), ANCHOR - age * HOUR);
        }
        fs.add_symlink(&home.join("settings_Synced"));
        tracing::debug!("[DEMO] built the virtual EVE client profile tree");
        Self {
            fs: Arc::new(fs),
            client_running: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct Cloner {
    /// False until the first scan lands.
    pub scanned: bool,
    pub profiles: Vec<Profile>,
    pub selection: Selection,
    pub preview: Vec<Replacement>,
    pub bundles: Vec<Bundle>,
    pub clients: Option<usize>,
    pub notice: Option<Notice>,
    /// Set by the view, taken by the shell.
    pub action: Option<Action>,
    /// The live worker whose report is still awaited.
    pub pending: Option<Arc<()>>,
    pub demo: Option<Demo>,
}

impl Cloner {
    pub fn profile(&self) -> Option<&Profile> {
        self.profiles
            .iter()
            .find(|profile| Some(&profile.dir) == self.selection.profile.as_ref())
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some() || self.action.is_some()
    }

    /// Whether the last check found no running client. Unknown counts as no.
    pub fn clear_to_write(&self) -> bool {
        self.clients == Some(0)
    }

    pub fn land(&mut self, report: Report) {
        tracing::debug!(
            profiles = report.profiles.len(),
            previewed = report.preview.len(),
            backups = report.bundles.len(),
            "[UI] EVE profile cloner state refreshed"
        );
        self.scanned = true;
        self.pending = None;
        self.profiles = report.profiles;
        self.selection = report.selection;
        self.preview = report.preview;
        self.bundles = report.bundles;
        self.clients = report.clients;
        self.notice = report.notice;
    }

    /// Demo mode only. Runs the queued action, or the first scan, against the
    /// virtual tree. No real path is resolved, read, or written.
    pub fn drain_demo(&mut self, now: DateTime<Utc>) {
        let action = match self.action.take() {
            Some(action) => action,
            None if !self.scanned => Action::Scan,
            None => return,
        };
        let demo = self.demo.get_or_insert_with(Demo::default);
        demo.fs.set_clock(now.timestamp());
        let probe = FixedProbe(Some(vec![1; usize::from(demo.client_running)]));
        let report = run(
            demo.fs.as_ref(),
            &probe,
            Request {
                action,
                selection: self.selection.clone(),
                root: DEMO_ROOT.into(),
                backups: DEMO_BACKUPS.into(),
                now,
            },
        );
        self.land(report);
    }
}

/// A pilot name for a linked character. Otherwise a numbered fallback, since
/// the numeric ID in the file name is never shown.
pub fn label(files: &[DatFile], name: &str, pilots: &[CharacterRow]) -> String {
    let pilot = |file: &DatFile| {
        (file.kind == DatKind::Character)
            .then(|| pilots.iter().find(|p| Some(p.character_id) == file.id()))
            .flatten()
    };
    let Some(file) = files.iter().find(|file| file.name == name) else {
        return "Unknown file".to_string();
    };
    if let Some(pilot) = pilot(file) {
        return pilot.name.clone();
    }
    let position = files
        .iter()
        .filter(|other| other.kind == file.kind && pilot(other).is_none())
        .position(|other| other.name == name)
        .map_or(1, |index| index + 1);
    match file.kind {
        DatKind::Character => format!("Unlinked character {position}"),
        DatKind::Account => format!("Account {position}"),
    }
}

pub fn time(seconds: i64) -> String {
    DateTime::from_timestamp(seconds, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "an unknown time".to_string())
}

pub fn size(len: u64) -> String {
    match len {
        0..1_024 => format!("{len} B"),
        len => format!("{} KB", len.div_ceil(1_024)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pilots() -> Vec<CharacterRow> {
        vec![
            CharacterRow {
                character_id: 90_000_001,
                name: "Aria Voss".into(),
                ..Default::default()
            },
            CharacterRow {
                character_id: 90_000_002,
                name: "Marcus Hale".into(),
                ..Default::default()
            },
        ]
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_795_867_200, 0).unwrap()
    }

    #[test]
    fn demo_scan_selects_the_first_usable_profile_and_previews_every_other_file() {
        let mut cloner = Cloner::default();
        cloner.drain_demo(now());
        assert!(cloner.scanned && cloner.clear_to_write() && !cloner.busy());
        let names: Vec<_> = cloner
            .profiles
            .iter()
            .map(|p| (p.name.as_str(), p.files.len(), p.blocked.is_some()))
            .collect();
        assert_eq!(
            names,
            [
                ("Default", 6, false),
                ("Fleet", 3, false),
                ("Synced", 0, true)
            ]
        );
        let profile = cloner.profile().unwrap();
        assert_eq!(profile.name, "Default");
        assert_eq!(
            cloner.selection.character.as_deref(),
            Some("core_char_90000001.dat")
        );
        assert_eq!(
            cloner.selection.account.as_deref(),
            Some("core_user_7000001.dat")
        );
        assert_eq!(cloner.preview.len(), 4);
        assert!(cloner.preview.iter().all(|row| !row.identical));
        assert!(cloner.bundles.is_empty());

        let labels: Vec<_> = profile
            .files
            .iter()
            .map(|file| label(&profile.files, &file.name, &pilots()))
            .collect();
        assert_eq!(
            labels,
            [
                "Aria Voss",
                "Marcus Hale",
                "Unlinked character 1",
                "Unlinked character 2",
                "Account 1",
                "Account 2",
            ]
        );
        assert!(labels.iter().all(|l| !l.contains("9000000")));
    }

    #[test]
    fn demo_clone_refuses_while_a_client_runs_then_clones_and_rolls_back() {
        let mut cloner = Cloner::default();
        cloner.drain_demo(now());
        let fs = cloner.demo.as_ref().unwrap().fs.clone();
        let target = Path::new(DEMO_ROOT)
            .join("demo_sharedcache_tq_tranquility/settings_Default/core_char_90000002.dat");
        let original = fs.file(&target).unwrap();
        let pairs = cloner.selection.pairs(&cloner.profile().unwrap().files);
        assert_eq!(pairs.len(), 4);

        cloner.demo.as_mut().unwrap().client_running = true;
        cloner.action = Some(Action::Clone(pairs.clone()));
        cloner.drain_demo(now());
        assert_eq!(cloner.clients, Some(1));
        let refused = cloner.notice.clone().unwrap();
        assert!(!refused.good && refused.text.starts_with("Quit EVE first"));
        assert_eq!(fs.file(&target).unwrap(), original);
        assert!(cloner.bundles.is_empty());

        cloner.demo.as_mut().unwrap().client_running = false;
        cloner.action = Some(Action::Clone(pairs));
        cloner.drain_demo(now());
        assert_eq!(
            cloner.notice.clone().unwrap().text,
            "Cloned 4 files after saving a backup"
        );
        assert_ne!(fs.file(&target).unwrap(), original);
        assert!(cloner.preview.iter().all(|row| row.identical));
        assert_eq!(cloner.bundles.len(), 1);

        cloner.action = Some(Action::Restore(cloner.bundles[0].id.clone()));
        cloner.drain_demo(now());
        assert_eq!(
            cloner.notice.clone().unwrap().text,
            "Restored 4 files from the backup"
        );
        assert_eq!(fs.file(&target).unwrap(), original);
        assert_eq!(cloner.bundles.len(), 2);
        assert!(cloner.preview.iter().all(|row| !row.identical));
    }

    #[test]
    fn selection_changes_settle_against_the_files_that_exist() {
        let mut cloner = Cloner::default();
        cloner.drain_demo(now());
        cloner.selection.character = Some("core_char_90000002.dat".into());
        cloner.selection.account = Some("core_user_404.dat".into());
        cloner.selection.skipped = ["core_char_90000004.dat", "gone.dat"]
            .map(String::from)
            .into();
        cloner.action = Some(Action::Scan);
        cloner.drain_demo(now());
        assert_eq!(
            cloner.selection.character.as_deref(),
            Some("core_char_90000002.dat")
        );
        assert_eq!(
            cloner.selection.account.as_deref(),
            Some("core_user_7000001.dat")
        );
        assert_eq!(cloner.selection.skipped.len(), 1);
        let targets: Vec<_> = cloner.preview.iter().map(|r| r.target.as_str()).collect();
        assert_eq!(
            targets,
            [
                "core_char_90000001.dat",
                "core_char_90000003.dat",
                "core_user_7000002.dat",
            ]
        );

        // A blocked or unknown profile cannot stay selected.
        cloner.selection.profile =
            Some(Path::new(DEMO_ROOT).join("demo_sharedcache_tq_tranquility/settings_Synced"));
        cloner.action = Some(Action::Scan);
        cloner.drain_demo(now());
        assert_eq!(cloner.profile().unwrap().name, "Default");
    }

    #[test]
    fn sizes_and_times_render_without_raw_numbers() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(184_320), "180 KB");
        assert_eq!(size(1_025), "2 KB");
        assert_eq!(time(1_795_867_200), "2026-11-28 12:00 UTC");
    }
}
