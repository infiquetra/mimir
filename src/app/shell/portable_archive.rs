//! Runs portable archive actions (#704) inside the frame that asked for them.
//! Demo mode uses the in-memory stores held by the view model and never looks
//! at the live database, even when live backends are parked behind it.
use super::MimirApp;
use crate::app::portable_archive::Env;
use crate::app::state::View;

impl MimirApp {
    pub(super) fn drain_portable_archive(&mut self) {
        let porter = &mut self.state.portable_archive;
        if porter.action.is_none() && !(self.state.demo && self.state.view == View::Settings) {
            return;
        }
        let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
        let now = self.state.now_utc();
        let mut env = Env {
            pilots: &self.state.characters,
            sde: &self.sde,
            types: self.fitting_types.as_deref(),
            dogma: self.dogma_catalogue.as_deref(),
            now,
            home: None,
        };
        if self.state.demo {
            self.state.portable_archive.drain_demo(&env);
            return;
        }
        env.home = home.as_deref();
        let restored = match self.backends.as_ref().map(|backends| backends.db.lock()) {
            Some(Ok(conn)) => self.state.portable_archive.drain_live(&conn, &env),
            _ => {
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
    use crate::storage::portable_archive::Target;
    use crate::storage::repositories::{self as repo, TokenMetaRow};
    use std::sync::{Arc, Mutex};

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
        let mut stale = crate::app::portable_archive::Porter {
            action: Some(Action::List),
            ..Default::default()
        };
        stale.drain_demo(&Env {
            pilots: &app.state.characters,
            sde: &app.sde,
            types: None,
            dogma: None,
            now: app.state.now_utc(),
            home: None,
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
}
