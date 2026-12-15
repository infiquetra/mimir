//! Runs portable archive actions (#704) inside the frame that asked for them.
//! Demo mode uses the in-memory stores held by the view model and never looks
//! at the live database, even when live backends are parked behind it.
use super::MimirApp;
use crate::app::coverage::denied;
use crate::app::portable_archive::{Access, Env};
use crate::app::state::{AppState, View};
use crate::storage::portable_archive::{Disk, Files};

/// The roster, and for each pilot whether the game has refused them access
/// to anything during this run.
fn access(state: &AppState) -> Access {
    let refused = |id: i64| {
        state.session.queue_denied.contains(&id)
            || state
                .coverage
                .records
                .iter()
                .any(|((owner, _), record)| *owner == id && denied(record.status))
    };
    state
        .characters
        .iter()
        .map(|pilot| (pilot.character_id, refused(pilot.character_id)))
        .collect()
}

impl MimirApp {
    pub(super) fn drain_portable_archive(&mut self) {
        self.drain_portable_archive_with(&Disk);
    }

    fn drain_portable_archive_with(&mut self, files: &dyn Files) {
        let porter = &self.state.portable_archive;
        let showing = self.state.demo && self.state.view == View::Settings;
        if porter.action.is_none() && !porter.holding() && !showing {
            return;
        }
        // A removed pilot or a lost sign-in drops what was read under the
        // old roster before anything asked for against it can run.
        let access = access(&self.state);
        self.state.portable_archive.observe(access);
        let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
        let now = self.state.now_utc();
        let mut env = Env {
            pilots: &self.state.characters,
            sde: &self.sde,
            types: self.fitting_types.as_deref(),
            dogma: self.dogma_catalogue.as_deref(),
            now,
            home: None,
            queue_refused: &self.state.session.queue_denied,
            files,
        };
        if self.state.demo {
            self.state.portable_archive.drain_demo(&env);
            return;
        }
        env.home = home.as_deref();
        // The shared storage lock is taken inside each step that needs it
        // and never around a file read, write or sync.
        let restored = match self.backends.as_ref() {
            Some(backends) => self.state.portable_archive.drain_live(&backends.db, &env),
            None => {
                tracing::debug!("[UI] portable archive action dropped: no live storage");
                self.state.portable_archive.unavailable();
                None
            }
        };
        if restored.is_some_and(|receipt| receipt.total() > 0) {
            // The restored rows belong to lists that are already on screen.
            self.load_skill_plans_into_state();
            let state = &mut self.state;
            if state.variants.library.is_some() && state.variants.action.is_none() {
                state.variants.action = Some(crate::app::variants::Action::List);
            }
            if state.session.open && state.session.action.is_none() {
                state.session.action = Some(crate::app::session::Action::List);
            }
            self.tx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::portable_archive::Action;
    use crate::app::shell::Backends;
    use crate::skills::plans::SkillPlanEntry;
    use crate::storage::coverage::{Record, Source, Status};
    use crate::storage::portable_archive::{FileError, Target};
    use crate::storage::repositories::{self as repo, TokenMetaRow};
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    const SCOPES: &str =
        "esi-skills.read_skills.v1 esi-skills.read_skillqueue.v1 esi-assets.read_assets.v1";

    fn new_app(demo: bool) -> MimirApp {
        let mut app = MimirApp::new(demo, Arc::new(Mutex::new(Vec::new())), None, None);
        app.fitting_types = crate::names::FittingTypes::shared_bundled();
        app.dogma_catalogue = crate::fitting::dogma_catalogue::shared_bundled_dogma();
        app.state.view = View::Settings;
        app
    }

    fn run(app: &mut MimirApp, action: Action) {
        app.state.portable_archive.action = Some(action);
        app.drain_portable_archive();
    }

    /// Every row of every table, as text.
    fn dump(conn: &rusqlite::Connection) -> Vec<String> {
        let mut names = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let names: Vec<String> = names
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut rows = Vec::new();
        for name in names {
            let mut query = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
            let width = query.column_count();
            let mut found = query.query([]).unwrap();
            while let Some(row) = found.next().unwrap() {
                let cells: Vec<rusqlite::types::Value> =
                    (0..width).map(|i| row.get(i).unwrap()).collect();
                rows.push(format!("{name}: {cells:?}"));
            }
        }
        rows.sort();
        rows
    }

    /// A live database file with one signed-in pilot per demo pilot and a
    /// plan of its own, parked behind the app as real backends would be.
    fn park_live_database(
        app: &mut MimirApp,
        dir: &std::path::Path,
    ) -> Arc<Mutex<rusqlite::Connection>> {
        let conn = crate::storage::db::open_db(&dir.join("vardis.db")).unwrap();
        for pilot in &app.state.characters {
            repo::upsert_character(&conn, pilot).unwrap();
            let meta = TokenMetaRow {
                character_id: pilot.character_id,
                scopes: "publicData".into(),
                ..Default::default()
            };
            repo::set_token_meta(&conn, &meta).unwrap();
            let stamp = "2026-12-01T00:00:00+00:00";
            let id =
                repo::create_skill_plan(&conn, pilot.character_id, "Live plan", "", stamp).unwrap();
            let entries = [SkillPlanEntry {
                skill_id: 3300,
                target_level: 5,
            }];
            repo::replace_skill_plan_entries(&conn, pilot.character_id, id, &entries, stamp)
                .unwrap();
        }
        let db = Arc::new(Mutex::new(conn));
        let aside = dir.join("aside");
        app.backends = Some(Backends {
            esi: Arc::new(crate::esi::client::EsiClient::default()),
            token_store: Arc::new(crate::auth::token_store::TokenStore::file_only(
                aside.join("tokens.json"),
            )),
            db: db.clone(),
            jwt_verifier: None,
            portraits: Arc::new(crate::portraits::PortraitService::new(aside)),
        });
        db
    }

    #[test]
    fn portable_plan_restore_demo_never_reads_or_writes_the_live_database_or_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = new_app(true);
        assert!(app.state.demo && app.state.characters.len() >= 2);
        let live = park_live_database(&mut app, dir.path());
        let before = dump(&live.lock().unwrap());
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        let on_disk = files();

        // Export: the list comes from the demo store, never the live one.
        run(&mut app, Action::List);
        let porter = &mut app.state.portable_archive;
        let listing = porter.listing.as_mut().unwrap();
        let titles: Vec<&str> = listing
            .rows
            .plans
            .iter()
            .map(|row| row.title.as_str())
            .collect();
        assert_eq!(
            titles,
            ["Tackle basics", "Frigate gunnery", "Hauler basics"]
        );
        assert!(!titles.contains(&"Live plan"));
        listing.select_all();
        // A path typed in demo mode is ignored. Nothing is written anywhere.
        let target = dir.path().join("demo.json");
        porter.export_path = target.display().to_string();
        run(&mut app, Action::Write);
        let porter = &mut app.state.portable_archive;
        assert!(porter.export_notice.as_ref().unwrap().good);
        assert!(porter
            .export_notice
            .as_ref()
            .unwrap()
            .text
            .contains("No file was written"));
        assert!(!target.exists());
        let held = porter.demo.as_ref().unwrap().file.clone().unwrap();

        // Restore: the archive is the bytes held in memory, and a typed path
        // to a real file is not read.
        std::fs::write(&target, b"not an archive").unwrap();
        porter.restore_path = target.display().to_string();
        run(&mut app, Action::Open);
        let ids: Vec<i64> = app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        let opened = app.state.portable_archive.opened.as_mut().unwrap();
        assert_eq!(opened.content.len(), 5);
        assert_eq!(opened.mapping, [Target::Unset, Target::Unset]);
        opened.mapping = vec![Target::Pilot(ids[0]), Target::Pilot(ids[1])];
        run(&mut app, Action::Preview);
        let opened = app.state.portable_archive.opened.as_ref().unwrap();
        assert_eq!(opened.problem, None);
        assert_eq!(opened.preview.as_ref().unwrap().adding(), 5);
        run(&mut app, Action::Restore);
        let porter = &app.state.portable_archive;
        assert!(
            porter.restore_notice.as_ref().unwrap().good,
            "{:?}",
            porter.restore_notice
        );
        let demo = porter.demo.as_ref().unwrap();
        assert_eq!(
            repo::list_skill_plans(&demo.fresh, ids[0]).unwrap().len(),
            3
        );
        assert_eq!(demo.file.as_ref(), Some(&held));

        // The parked live database and the folder are exactly as they were.
        assert_eq!(dump(&live.lock().unwrap()), before);
        std::fs::remove_file(&target).unwrap();
        assert_eq!(files(), on_disk);
        assert!(!crate::storage::db::db_path().starts_with(dir.path()));
    }

    #[test]
    fn portable_plan_restore_state_never_crosses_between_demo_and_live() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = new_app(true);
        let live = park_live_database(&mut app, dir.path());
        run(&mut app, Action::List);
        app.state
            .portable_archive
            .listing
            .as_mut()
            .unwrap()
            .select_all();
        run(&mut app, Action::Write);
        run(&mut app, Action::Open);
        let ids: Vec<i64> = app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        let opened = app.state.portable_archive.opened.as_mut().unwrap();
        opened.mapping = vec![Target::Pilot(ids[0]), Target::Pilot(ids[1])];
        run(&mut app, Action::Preview);
        assert!(app
            .state
            .portable_archive
            .opened
            .as_ref()
            .unwrap()
            .preview
            .is_some());
        let before = dump(&live.lock().unwrap());

        // Leaving demo mode drops the opened demo archive and its preview.
        let characters = app.state.characters.clone();
        assert!(app.state.set_demo_mode(false));
        assert!(!app.state.demo);
        let porter = &app.state.portable_archive;
        assert!(porter.opened.is_none() && porter.listing.is_none() && porter.demo.is_none());

        // Even if a caller skipped that reset, a queued demo restore is
        // dropped by the live drain instead of reaching live storage.
        app.state.characters = characters;
        let mut stale = crate::app::portable_archive::Porter::default();
        stale.action = Some(Action::List);
        stale.drain_demo(&Env {
            pilots: &app.state.characters,
            sde: &app.sde,
            types: None,
            dogma: None,
            now: app.state.now_utc(),
            home: None,
            queue_refused: &Default::default(),
            files: &Disk,
        });
        assert!(stale.demo.is_some() && stale.listing.is_some());
        stale.action = Some(Action::Restore);
        app.state.portable_archive = stale;
        app.drain_portable_archive();
        let porter = &app.state.portable_archive;
        assert!(porter.demo.is_none() && porter.listing.is_none() && porter.action.is_none());
        assert_eq!(dump(&live.lock().unwrap()), before);

        // Live mode lists live rows, and entering demo drops them again.
        run(&mut app, Action::List);
        let titles: Vec<String> = app
            .state
            .portable_archive
            .listing
            .as_ref()
            .unwrap()
            .rows
            .plans
            .iter()
            .map(|row| row.title.clone())
            .collect();
        assert_eq!(titles, ["Live plan", "Live plan"]);
        assert!(app.state.set_demo_mode(true));
        assert!(app.state.portable_archive.listing.is_none());
        app.state.view = View::Settings;
        app.drain_portable_archive();
        let porter = &app.state.portable_archive;
        assert!(porter.demo.is_some() && porter.listing.is_none());
        // Idle frames keep the same demo stores.
        run(&mut app, Action::List);
        app.state
            .portable_archive
            .listing
            .as_mut()
            .unwrap()
            .select_all();
        run(&mut app, Action::Write);
        app.drain_portable_archive();
        app.drain_portable_archive();
        assert!(app
            .state
            .portable_archive
            .demo
            .as_ref()
            .unwrap()
            .file
            .is_some());
        assert_eq!(dump(&live.lock().unwrap()), before);
    }

    #[test]
    fn portable_plan_restore_live_round_trip_writes_one_private_file_and_reloads_plans() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let mut app = new_app(true);
        let live = park_live_database(&mut app, &folder);
        let characters = app.state.characters.clone();
        assert!(app.state.set_demo_mode(false));
        app.state.characters = characters.clone();
        app.state.active_character_id = Some(characters[0].character_id);
        app.state.view = View::Settings;

        run(&mut app, Action::List);
        let porter = &mut app.state.portable_archive;
        porter.listing.as_mut().unwrap().selection.plans.insert(0);
        // Nothing is written without a path the pilot typed.
        run(&mut app, Action::Write);
        let porter = &mut app.state.portable_archive;
        assert!(!porter.export_notice.as_ref().unwrap().good);
        let file = folder.join("plans.json");
        porter.export_path = file.display().to_string();
        run(&mut app, Action::Write);
        assert!(
            app.state
                .portable_archive
                .export_notice
                .as_ref()
                .unwrap()
                .good
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("Live plan") && text.contains("Pilot 1"));
        for pilot in &characters {
            assert!(!text.contains(&pilot.name), "pilot name in archive");
            assert!(!text.contains(&pilot.character_id.to_string()));
        }
        // A second write to the same path is refused.
        run(&mut app, Action::Write);
        let notice = app.state.portable_archive.export_notice.clone().unwrap();
        assert!(
            !notice.good && notice.text.contains("already exists"),
            "{notice:?}"
        );

        // Restore the first pilot's plan onto the second pilot.
        let porter = &mut app.state.portable_archive;
        porter.restore_path = file.display().to_string();
        run(&mut app, Action::Open);
        let opened = app.state.portable_archive.opened.as_mut().unwrap();
        opened.mapping = vec![Target::Pilot(characters[1].character_id)];
        run(&mut app, Action::Preview);
        let opened = app.state.portable_archive.opened.as_ref().unwrap();
        // The second pilot already has an identical "Live plan".
        assert_eq!(opened.preview.as_ref().unwrap().adding(), 0);
        let before = dump(&live.lock().unwrap());
        run(&mut app, Action::Close);
        assert!(app.state.portable_archive.opened.is_none());
        assert_eq!(dump(&live.lock().unwrap()), before);

        // Change the second pilot's plan so the archive's copy is new, then
        // restore to the active pilot's neighbour and see the list reload.
        {
            let conn = live.lock().unwrap();
            let other = characters[0].character_id;
            let id = repo::list_skill_plans(&conn, other).unwrap()[0].plan_id;
            assert!(repo::delete_skill_plan(&conn, other, id).unwrap());
        }
        app.load_skill_plans_into_state();
        assert!(app.state.skill_plans.as_ready().unwrap().is_empty());
        run(&mut app, Action::Open);
        let opened = app.state.portable_archive.opened.as_mut().unwrap();
        opened.mapping = vec![Target::Pilot(characters[0].character_id)];
        run(&mut app, Action::Preview);
        run(&mut app, Action::Restore);
        let notice = app.state.portable_archive.restore_notice.clone().unwrap();
        assert!(
            notice.good && notice.text.starts_with("Restored 1 item."),
            "{notice:?}"
        );
        let plans = app.state.skill_plans.as_ready().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].name, "Live plan");

        // A damaged file is refused with its reason and opens nothing.
        std::fs::write(folder.join("cut.json"), &text[..text.len() / 2]).unwrap();
        app.state.portable_archive.restore_path = folder.join("cut.json").display().to_string();
        run(&mut app, Action::Open);
        let porter = &app.state.portable_archive;
        assert!(porter.opened.is_none());
        assert_eq!(
            porter.restore_notice.as_ref().unwrap().text,
            "This file is damaged or incomplete. Nothing was restored."
        );
    }
    /// A live app with the demo roster signed in on a database in `dir`.
    fn live_app(dir: &Path) -> (MimirApp, Arc<Mutex<rusqlite::Connection>>, Vec<i64>) {
        let mut app = new_app(true);
        let live = park_live_database(&mut app, dir);
        let characters = app.state.characters.clone();
        assert!(app.state.set_demo_mode(false));
        let ids = characters.iter().map(|c| c.character_id).collect();
        app.state.characters = characters;
        app.state.active_character_id = app.state.characters.first().map(|c| c.character_id);
        app.state.view = View::Settings;
        (app, live, ids)
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".json"))
            .collect();
        names.sort();
        names
    }

    fn denied_record(owner: i64) -> Record {
        Record {
            owner,
            source: Source::Assets,
            status: Status::Revoked,
            requested_at: 1,
            completed_at: 1,
            observed_at: None,
            expires_at: None,
            retry_at: None,
            etag: None,
            pages: 0,
            expected: None,
            count: 0,
        }
    }

    fn export_text(app: &MimirApp) -> String {
        let notice = app.state.portable_archive.export_notice.as_ref();
        notice.map(|n| n.text.clone()).unwrap_or_default()
    }

    #[test]
    fn portable_plan_restore_export_drops_its_list_when_a_pilot_is_removed_or_loses_access() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (mut app, live, ids) = live_app(&folder);
        let target = folder.join("out.json");
        let tick_all = |app: &mut MimirApp| {
            run(app, Action::List);
            let porter = &mut app.state.portable_archive;
            porter.listing.as_mut().unwrap().select_all();
            porter.export_path = target.display().to_string();
        };
        const START_AGAIN: &str = "Your pilots or their sign-ins changed. Start again.";

        // The game refuses a pilot's assets. The list read before that is
        // dropped, and so is the write that was asked for against it.
        tick_all(&mut app);
        app.state
            .coverage
            .records
            .insert((ids[1], Source::Assets), denied_record(ids[1]));
        run(&mut app, Action::Write);
        let porter = &app.state.portable_archive;
        assert!(porter.listing.is_none() && porter.action.is_none());
        assert_eq!(export_text(&app), START_AGAIN);
        assert!(files_in(&folder).is_empty());

        // The same when the game refuses a pilot's skill queue. Here the
        // list is dropped on the next frame, with nothing asked for.
        tick_all(&mut app);
        app.state.session.queue_denied.insert(ids[0]);
        app.drain_portable_archive();
        assert!(app.state.portable_archive.listing.is_none());
        assert_eq!(export_text(&app), START_AGAIN);
        run(&mut app, Action::Write);
        assert!(files_in(&folder).is_empty());

        // An opened archive and its pilot choices are dropped the same way.
        app.state.session.queue_denied.clear();
        app.state.coverage.records.clear();
        tick_all(&mut app);
        run(&mut app, Action::Write);
        assert_eq!(files_in(&folder), ["out.json"]);
        app.state.portable_archive.restore_path = target.display().to_string();
        app.state.portable_archive.tab = crate::app::portable_archive::Tab::Restore;
        run(&mut app, Action::Open);
        let opened = app.state.portable_archive.opened.as_mut().unwrap();
        opened.mapping = ids.iter().rev().map(|&id| Target::Pilot(id)).collect();
        run(&mut app, Action::Preview);
        let opened = app.state.portable_archive.opened.as_ref().unwrap();
        assert!(opened.preview.is_some(), "{:?}", opened.problem);
        let before = dump(&live.lock().unwrap());
        app.state
            .coverage
            .records
            .insert((ids[0], Source::Assets), denied_record(ids[0]));
        run(&mut app, Action::Restore);
        let porter = &app.state.portable_archive;
        assert!(porter.opened.is_none() && porter.action.is_none());
        assert_eq!(porter.restore_notice.as_ref().unwrap().text, START_AGAIN);
        assert_eq!(dump(&live.lock().unwrap()), before);

        // Removing a pilot drops the list at once, before another frame.
        app.state.coverage.records.clear();
        app.state.portable_archive.tab = crate::app::portable_archive::Tab::Export;
        std::fs::remove_file(&target).unwrap();
        tick_all(&mut app);
        app.state.portable_archive.action = Some(Action::Write);
        app.state.remove_character(ids[1]);
        let porter = &app.state.portable_archive;
        assert!(porter.listing.is_none() && porter.action.is_none());
        app.drain_portable_archive();
        assert!(files_in(&folder).is_empty());
    }

    #[test]
    fn portable_plan_restore_export_reads_storage_again_and_refuses_a_list_that_went_stale() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (mut app, live, ids) = live_app(&folder);
        let target = folder.join("out.json");
        let tick_all = |app: &mut MimirApp| {
            let porter = &mut app.state.portable_archive;
            porter.listing.as_mut().unwrap().select_all();
            porter.export_path = target.display().to_string();
        };
        const STALE: &str = "Your saved items or pilots changed since this list was read. \
                             Tick what you want again. Nothing was written.";
        let listed = |app: &MimirApp| {
            let listing = app.state.portable_archive.listing.as_ref().unwrap();
            (listing.rows.plans.len(), listing.selection.len())
        };

        // Nothing the app's own state knows about changes in these cases.
        // Only storage does, as it would from a worker or another window.
        run(&mut app, Action::List);
        tick_all(&mut app);
        assert_eq!(listed(&app), (ids.len(), ids.len()));
        {
            // A plan is renamed after the list was read.
            let conn = live.lock().unwrap();
            let id = repo::list_skill_plans(&conn, ids[0]).unwrap()[0].plan_id;
            let stamp = "2026-12-02T00:00:00+00:00";
            assert!(
                repo::update_skill_plan_text(&conn, ids[0], id, "Renamed plan", "", stamp).unwrap()
            );
        }
        run(&mut app, Action::Write);
        assert_eq!(export_text(&app), STALE);
        assert!(files_in(&folder).is_empty());
        // The list on screen is the new one, with nothing ticked.
        assert_eq!(listed(&app), (ids.len(), 0));
        let listing = app.state.portable_archive.listing.as_ref().unwrap();
        assert!(listing.rows.plans.iter().any(|r| r.title == "Renamed plan"));

        // The game revoked a pilot's sign-in, recorded in storage only.
        tick_all(&mut app);
        live.lock()
            .unwrap()
            .execute(
                "INSERT INTO decision_coverage
                     (character_id, source, region, type_id, status, requested_at, completed_at, pages)
                 VALUES (?1, 'jobs', 0, 0, 'revoked', 1, 1, 0)",
                [ids[1]],
            )
            .unwrap();
        run(&mut app, Action::Write);
        assert_eq!(export_text(&app), STALE);
        assert!(files_in(&folder).is_empty());
        assert_eq!(listed(&app), (ids.len() - 1, 0));
        // Reading the list says who is missing and why.
        run(&mut app, Action::List);
        assert_eq!(
            export_text(&app),
            "1 pilot must sign in again before their items can be exported."
        );

        // A pilot removed from storage (signed out elsewhere).
        tick_all(&mut app);
        assert!(repo::delete_character(&live.lock().unwrap(), ids[0]).is_ok());
        run(&mut app, Action::Write);
        assert_eq!(export_text(&app), STALE);
        assert!(files_in(&folder).is_empty());

        // With nothing changing underneath, the ticked items are written,
        // and none of them belongs to the removed or the revoked pilot.
        tick_all(&mut app);
        let ticked = listed(&app).1;
        assert_eq!(ticked, ids.len() - 2);
        run(&mut app, Action::Write);
        let notice = app.state.portable_archive.export_notice.clone().unwrap();
        if ticked == 0 {
            assert_eq!(notice.text, "Tick at least one item to export.");
            assert!(files_in(&folder).is_empty());
        } else {
            assert!(notice.good, "{notice:?}");
            let text = std::fs::read_to_string(&target).unwrap();
            assert!(!text.contains("Renamed plan"));
            assert_eq!(text.matches("\"Live plan\"").count(), ticked);
        }
    }

    /// Reads and writes through the real file system, and checks each time
    /// that the app's shared storage is free while the file is in use.
    struct Watched {
        storage: Arc<Mutex<rusqlite::Connection>>,
        writes: Cell<usize>,
        reads: Cell<usize>,
    }

    impl Files for Watched {
        fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), FileError> {
            assert!(
                self.storage.try_lock().is_ok(),
                "storage is held during a file write"
            );
            self.writes.set(self.writes.get() + 1);
            Disk.write(path, bytes)
        }

        fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
            assert!(
                self.storage.try_lock().is_ok(),
                "storage is held during a file read"
            );
            self.reads.set(self.reads.get() + 1);
            Disk.read(path)
        }
    }

    #[test]
    fn portable_plan_restore_never_holds_storage_while_a_file_is_read_or_written() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (mut app, live, ids) = live_app(&folder);
        let watched = Watched {
            storage: live.clone(),
            writes: Cell::new(0),
            reads: Cell::new(0),
        };
        let run = |app: &mut MimirApp, action: Action| {
            app.state.portable_archive.action = Some(action);
            app.drain_portable_archive_with(&watched);
        };
        let file = folder.join("plans.json");

        run(&mut app, Action::List);
        let porter = &mut app.state.portable_archive;
        porter.listing.as_mut().unwrap().select_all();
        porter.export_path = file.display().to_string();
        run(&mut app, Action::Write);
        assert!(
            app.state
                .portable_archive
                .export_notice
                .as_ref()
                .unwrap()
                .good
        );
        // A refused write was also attempted with storage free.
        run(&mut app, Action::Write);
        assert!(export_text(&app).contains("already exists"));

        app.state.portable_archive.restore_path = file.display().to_string();
        run(&mut app, Action::Open);
        let opened = app.state.portable_archive.opened.as_mut().unwrap();
        opened.mapping = ids.iter().rev().map(|&id| Target::Pilot(id)).collect();
        run(&mut app, Action::Preview);
        run(&mut app, Action::Restore);
        let notice = app.state.portable_archive.restore_notice.clone().unwrap();
        assert!(notice.good, "{notice:?}");
        assert_eq!((watched.writes.get(), watched.reads.get()), (2, 1));
        // Storage is free again once the frame is over.
        assert!(live.try_lock().is_ok());
    }

    #[test]
    fn portable_plan_restore_export_names_the_limit_that_blocks_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (mut app, live, ids) = live_app(&folder);
        let target = folder.join("out.json");
        app.state.portable_archive.export_path = target.display().to_string();
        let stamp = "2026-12-03T00:00:00+00:00";

        // Nothing ticked.
        run(&mut app, Action::List);
        run(&mut app, Action::Write);
        assert_eq!(export_text(&app), "Tick at least one item to export.");

        // More plans than one archive holds.
        {
            let conn = live.lock().unwrap();
            for n in 0..500 {
                repo::create_skill_plan(&conn, ids[0], &format!("Plan {n}"), "", stamp).unwrap();
            }
        }
        run(&mut app, Action::List);
        app.state
            .portable_archive
            .listing
            .as_mut()
            .unwrap()
            .select_all();
        run(&mut app, Action::Write);
        assert_eq!(
            export_text(&app),
            "One archive holds at most 500 skill plans. Untick some items. Nothing was written."
        );
        assert!(files_in(&folder).is_empty());

        // Fewer plans, but too many bytes.
        {
            let conn = live.lock().unwrap();
            conn.execute("DELETE FROM skill_plans WHERE name LIKE 'Plan %'", [])
                .unwrap();
            let entries: Vec<SkillPlanEntry> = (0..2_000)
                .map(|n| SkillPlanEntry {
                    skill_id: 1_000_000 + n,
                    target_level: 5,
                })
                .collect();
            for n in 0..40 {
                let id = repo::create_skill_plan(&conn, ids[0], &format!("Long {n}"), "", stamp)
                    .unwrap();
                assert!(
                    repo::replace_skill_plan_entries(&conn, ids[0], id, &entries, stamp).unwrap()
                );
            }
        }
        run(&mut app, Action::List);
        app.state
            .portable_archive
            .listing
            .as_mut()
            .unwrap()
            .select_all();
        run(&mut app, Action::Write);
        assert_eq!(
            export_text(&app),
            "These items make a file larger than 4 MB. Untick some items. Nothing was written."
        );
        assert!(files_in(&folder).is_empty());

        // Within both bounds the same list writes.
        let porter = &mut app.state.portable_archive;
        let selection = &mut porter.listing.as_mut().unwrap().selection;
        selection.plans = [0, 1].into();
        run(&mut app, Action::Write);
        assert!(export_text(&app).starts_with("Archive written · 2 items."));
        assert_eq!(files_in(&folder), ["out.json"]);
    }
    /// Everything the logger is handed, as text.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Log lines are mirrored to standard error and to the Settings log
    /// panel, so a pilot's or a game type's number must not be in any of them.
    #[test]
    fn portable_plan_restore_logs_carry_no_pilot_or_game_type_number() {
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer({
                let captured = captured.clone();
                move || captured.clone()
            })
            .finish();
        // The logger decides once per log line whether anyone listens, and
        // while exactly one logger exists it asks the thread that reaches
        // the line first. Another test's thread has no logger and would
        // answer "nobody" for every thread. A second logger held here makes
        // the question go to all of them, so this capture misses nothing.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        // Skills, ship, modules and the trade hub the fixtures use.
        let mut numbers: std::collections::BTreeSet<String> =
            ["3300", "3392", "3449", "587", "484", "526", "60003760"]
                .map(String::from)
                .into();
        // Both apps are built before the capture starts: what is captured
        // is the portable archive's own work and nothing around it.
        let mut demo = new_app(true);
        let demo_ids: Vec<i64> = demo
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        numbers.extend(demo_ids.iter().map(i64::to_string));
        let (mut app, live, ids) = live_app(&folder);
        {
            // A stored entry that cannot be read back: its level is 9.
            let conn = live.lock().unwrap();
            let id = repo::list_skill_plans(&conn, ids[0]).unwrap()[0].plan_id;
            conn.execute(
                "INSERT INTO skill_plan_entries
                     (character_id, plan_id, sort_position, skill_id, target_level)
                 VALUES (?1, ?2, 7, 3392, 9)",
                [ids[0], id],
            )
            .unwrap();
        }

        tracing::subscriber::with_default(subscriber, || {
            // Demo mode: seeding both in-memory stores, then a whole round.
            run(&mut demo, Action::List);
            let porter = &mut demo.state.portable_archive;
            porter.listing.as_mut().unwrap().select_all();
            run(&mut demo, Action::Write);
            run(&mut demo, Action::Open);
            let opened = demo.state.portable_archive.opened.as_mut().unwrap();
            opened.mapping = vec![Target::Pilot(demo_ids[0]), Target::Pilot(demo_ids[1])];
            run(&mut demo, Action::Preview);
            run(&mut demo, Action::Restore);
            assert!(demo
                .state
                .portable_archive
                .restore_notice
                .as_ref()
                .is_some_and(|notice| notice.good));

            // Live mode: a list that meets the unreadable entry, a write,
            // and a restore that reloads the plan list.
            run(&mut app, Action::List);
            let file = folder.join("plans.json");
            let porter = &mut app.state.portable_archive;
            porter.listing.as_mut().unwrap().selection.plans.insert(0);
            porter.export_path = file.display().to_string();
            porter.restore_path = file.display().to_string();
            run(&mut app, Action::Write);
            assert!(export_text(&app).starts_with("Archive written"));
            live.lock()
                .unwrap()
                .execute_batch("DELETE FROM skill_plan_entries; DELETE FROM skill_plans")
                .unwrap();
            run(&mut app, Action::Open);
            let opened = app.state.portable_archive.opened.as_mut().unwrap();
            opened.mapping = vec![Target::Pilot(ids[0])];
            run(&mut app, Action::Preview);
            run(&mut app, Action::Restore);
            assert_eq!(app.state.skill_plans.as_ready().unwrap().len(), 1);
        });

        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        // The capture is live: the lines from each path are there.
        for expected in [
            "[DEMO] portable archive demo stores seeded in memory",
            "[CORP] grant generation advanced generation=",
            "[PLANS] replace_skill_plan_entries count=",
            "[PLANS] skipped invalid stored plan entries count=1",
            "[DB] portable archive inventory read",
            "[DB] portable archive written",
            "[DB] portable archive restored",
            "[PLANS] plans loaded plans=1 entries=1",
        ] {
            assert!(text.contains(expected), "missing log line: {expected}");
        }
        for line in text.lines() {
            assert!(!line.contains("character_id"), "{line}");
            assert!(!line.contains("pilot_id"), "{line}");
            let runs = line
                .split(|c: char| !c.is_ascii_digit())
                .filter(|run| !run.is_empty());
            for run in runs {
                assert!(!numbers.contains(run), "number {run} in log line: {line}");
            }
        }
    }

    /// Every string under `content` that is text and not a fixed word:
    /// slot names and module states are words the format defines, and the
    /// pilot list holds only positions.
    fn carried_text(value: &serde_json::Value, key: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(text) if !matches!(key, "flag" | "state" | "pilots") => {
                out.push(text.clone());
            }
            serde_json::Value::Array(items) => {
                items.iter().for_each(|item| carried_text(item, key, out));
            }
            serde_json::Value::Object(fields) => fields
                .iter()
                .for_each(|(key, field)| carried_text(field, key, out)),
            _ => {}
        }
    }

    #[test]
    fn portable_plan_restore_previews_show_every_piece_of_text_and_name_a_separate_owner() {
        use crate::app::session::{Checkpoint, Goal};
        use crate::esi::models::{CharacterFitting, FittingItem};
        use crate::fitting::variants::Variant;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (mut app, live, ids) = live_app(&folder);
        let names: Vec<String> = app
            .state
            .characters
            .iter()
            .map(|c| c.name.clone())
            .collect();
        {
            let conn = live.lock().unwrap();
            for &id in &ids {
                let meta = TokenMetaRow {
                    character_id: id,
                    scopes: SCOPES.into(),
                    ..Default::default()
                };
                repo::set_token_meta(&conn, &meta).unwrap();
            }
            // Text the pilot typed, in every place an item keeps any.
            let stamp = "2026-12-04T00:00:00+00:00";
            let id = repo::create_skill_plan(
                &conn,
                ids[0],
                "canary-plan-name",
                "canary-plan-note",
                stamp,
            )
            .unwrap();
            let entries = [SkillPlanEntry {
                skill_id: 3300,
                target_level: 5,
            }];
            repo::replace_skill_plan_entries(&conn, ids[0], id, &entries, stamp).unwrap();
            let fit = CharacterFitting {
                fitting_id: 77,
                name: "canary-fit-name".into(),
                description: Some("canary-fit-note".into()),
                ship_type_id: 587,
                items: vec![FittingItem {
                    flag: "HiSlot0".into(),
                    quantity: 1,
                    type_id: 484,
                }],
            };
            let mut variant = Variant::new(&fit, None, None, "canary-release");
            variant.name = "canary-variant-name".into();
            repo::variants::save(&conn, ids[0], None, &variant).unwrap();
            // A goal the second pilot saved for the first pilot alone.
            let goal = Goal {
                hull: 587,
                parts: [(587, 1), (484, 3)].into(),
                pilots: [(ids[0], Default::default())].into(),
                station: 60003760,
                budget: 120,
                preparation: 45,
                ..Default::default()
            };
            let checkpoint = Checkpoint {
                basis: [(ids[0], Default::default())].into(),
                at: 1,
                goal,
            };
            let payload = serde_json::to_string(&checkpoint).unwrap();
            crate::storage::session::save(&conn, ids[1], &[ids[0]].into(), &payload, None).unwrap();
        }

        run(&mut app, Action::List);
        let file = folder.join("plans.json");
        let porter = &mut app.state.portable_archive;
        porter.export_path = file.display().to_string();
        porter.restore_path = file.display().to_string();
        let listing = porter.listing.as_mut().unwrap();
        listing.select_all();
        assert_eq!(
            listing.rows.goals[0].pilots,
            format!("Owner {} · pilots {}", names[1], names[0])
        );
        let shown = |rows: &crate::app::portable_archive::Rows| -> String {
            let all = rows.plans.iter().chain(&rows.variants).chain(&rows.goals);
            all.map(|row| format!("{}\n{}\n", row.title, row.detail))
                .collect()
        };
        let exported = shown(&listing.rows);
        run(&mut app, Action::Write);
        assert!(export_text(&app).starts_with("Archive written"));

        let text = std::fs::read_to_string(&file).unwrap();
        let archive: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut carried = Vec::new();
        carried_text(&archive["content"], "", &mut carried);
        for canary in [
            "canary-plan-name",
            "canary-variant-name",
            "canary-fit-name",
            "canary-release",
        ] {
            assert!(carried.iter().any(|text| text == canary), "{canary}");
        }
        // What the pilot wrote about a plan and a fit is not in the file.
        for private in ["canary-plan-note", "canary-fit-note", "description"] {
            assert!(!text.contains(private), "{private}");
        }

        run(&mut app, Action::Open);
        let opened = app.state.portable_archive.opened.as_ref().unwrap();
        let arriving = shown(&opened.rows);
        // Nothing typed leaves or arrives without being on screen first.
        for carried in &carried {
            assert!(exported.contains(carried), "not shown on export: {carried}");
            assert!(
                arriving.contains(carried),
                "not shown on restore: {carried}"
            );
        }
        assert_eq!(
            opened.rows.goals[0].pilots,
            "Owner Pilot 2 · pilots Pilot 1"
        );
        // A goal that is its owner's alone names that pilot once.
        assert_eq!(
            crate::app::portable_archive::goal_pilots("Pilot 1".into(), vec!["Pilot 1".into()]),
            "Pilot 1"
        );
    }
}
