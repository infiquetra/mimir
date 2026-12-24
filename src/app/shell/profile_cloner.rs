//! Runs EVE profile cloner actions (#707). Demo mode stays on the virtual tree
//! and never resolves a real folder. Live work runs off the frame thread, and
//! a report is accepted only by the request that started it.
use super::{BackendMsg, MimirApp};
use crate::app::profile_cloner::{run, Notice, Report, Request};
use crate::app::state::View;
use crate::profile_cloner::{default_root, DiskFs, SystemProbe};
use std::path::PathBuf;
use std::sync::Arc;

impl MimirApp {
    pub(super) fn drain_profile_cloner(&mut self) {
        let now = self.state.now_utc();
        let cloner = &mut self.state.profile_cloner;
        if self.state.demo {
            if cloner.action.is_some() || self.state.view == View::Settings {
                cloner.drain_demo(now);
            }
            return;
        }
        if cloner.working() || cloner.action.is_none() {
            return;
        }
        let folders = default_root().map(|root| {
            (
                root,
                crate::storage::db::app_data_dir().join("profile-backups"),
            )
        });
        self.start_profile_cloner(folders, |request| run(&DiskFs, &SystemProbe, request));
    }

    /// Hand the queued action to a worker thread. `folders` is the EVE settings
    /// root and the backup folder. `work` is what the worker runs, so a test
    /// can hold it at a known point.
    fn start_profile_cloner(
        &mut self,
        folders: Option<(PathBuf, PathBuf)>,
        work: impl FnOnce(Request) -> Report + Send + 'static,
    ) {
        let now = self.state.now_utc();
        let cloner = &mut self.state.profile_cloner;
        let Some(action) = cloner.action.take() else {
            return;
        };
        let Some((root, backups)) = folders else {
            cloner.scanned = true;
            cloner.notice = Some(Notice {
                text: "EVE client profiles can be cloned on macOS only.".to_string(),
                good: false,
            });
            return;
        };
        let request = Request {
            action,
            selection: cloner.selection.clone(),
            root,
            backups,
            now,
        };
        let ticket = Arc::new(());
        let (owner, tx) = (ticket.clone(), self.tx.clone());
        let worker = std::thread::Builder::new()
            .name("profile-cloner".to_string())
            .spawn(move || {
                let report = work(request);
                tx.send(BackendMsg::ProfileCloner(owner, Box::new(report)));
            });
        match worker {
            Ok(_) => {
                cloner.pending = Some(ticket);
                tracing::debug!("[UI] EVE profile cloner work started");
            }
            Err(_) => {
                cloner.notice = Some(Notice {
                    text: "Could not start the profile cloner. Nothing was changed.".to_string(),
                    good: false,
                });
            }
        }
    }

    pub(super) fn land_profile_cloner(&mut self, ticket: &Arc<()>, report: Report) {
        let cloner = &mut self.state.profile_cloner;
        let current = cloner
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, ticket));
        if !current {
            tracing::debug!("[UI] dropped a stale EVE profile cloner report");
            return;
        }
        if self.state.demo {
            // Only reachable if a caller entered demo mode without
            // `set_demo_mode`. Live results are never shown over the demo tree.
            cloner.pending = None;
            self.state.status_message =
                "EVE profile work finished while demo mode was on. Leave demo mode and check again."
                    .to_string();
            tracing::warn!("[UI] live EVE profile report arrived in demo mode");
            return;
        }
        cloner.land(report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::profile_cloner::{Action, DEMO_ROOT};
    use crate::profile_cloner::{FixedProbe, MemoryFs};
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    // Windows needs a drive letter to call a path absolute.
    const ROOT: &str = if cfg!(windows) {
        "C:/virtual/CCP/EVE"
    } else {
        "/virtual/CCP/EVE"
    };

    fn demo_app() -> MimirApp {
        MimirApp::new(true, Default::default(), None, None)
    }

    /// A live app whose worker scans a virtual tree and waits to be released.
    fn paused_worker() -> (MimirApp, mpsc::Sender<()>) {
        let fs = MemoryFs::default();
        let dir = Path::new(ROOT).join("client_tq_tranquility/settings_Default");
        fs.add_file(&dir.join("core_char_11.dat"), b"one", 5);
        fs.add_file(&dir.join("core_char_12.dat"), b"two", 5);
        let (release, held) = mpsc::channel::<()>();
        let mut app = MimirApp::new(false, Default::default(), None, None);
        app.state.profile_cloner.action = Some(Action::Scan);
        app.start_profile_cloner(
            Some((ROOT.into(), Path::new(ROOT).with_file_name("backups"))),
            move |request| {
                let _ = held.recv();
                run(&fs, &FixedProbe(Some(Vec::new())), request)
            },
        );
        (app, release)
    }

    fn wait_for_report(app: &mut MimirApp) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.state.profile_cloner.working() {
            assert!(Instant::now() < deadline, "the worker never reported");
            app.drain_requests();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn demo_cloner_scans_only_from_settings_and_stays_on_the_virtual_tree() {
        let mut app = demo_app();
        app.state.view = View::Dashboard;
        app.drain_profile_cloner();
        assert!(!app.state.profile_cloner.scanned && app.state.profile_cloner.demo.is_none());

        app.state.view = View::Settings;
        app.drain_profile_cloner();
        let cloner = &app.state.profile_cloner;
        assert!(cloner.scanned && !cloner.working());
        assert!(cloner
            .profiles
            .iter()
            .all(|profile| profile.dir.starts_with(DEMO_ROOT)));
        assert!(!Path::new(DEMO_ROOT).ancestors().nth(2).unwrap().exists());

        // Leaving demo mode drops the virtual tree and everything read from it.
        assert!(app.state.set_demo_mode(false));
        let cloner = &app.state.profile_cloner;
        assert!(!cloner.scanned && cloner.demo.is_none() && cloner.profiles.is_empty());
    }

    #[test]
    fn demo_mode_cannot_be_entered_or_left_while_a_live_worker_is_paused() {
        let (mut app, release) = paused_worker();
        assert!(app.state.profile_cloner.working());

        // Entering is refused, and the worker keeps its ticket.
        assert!(!app.state.set_demo_mode(true));
        assert!(!app.state.demo && app.state.profile_cloner.working());
        assert!(app.state.status_message.contains("EVE profile work"));
        // A second action queued meanwhile does not start a second worker.
        let ticket = app.state.profile_cloner.pending.clone().unwrap();
        app.state.profile_cloner.action = Some(Action::Scan);
        app.drain_profile_cloner();
        assert!(Arc::ptr_eq(
            app.state.profile_cloner.pending.as_ref().unwrap(),
            &ticket
        ));
        app.state.profile_cloner.action = None;

        // Leaving is refused the same way.
        app.state.demo = true;
        assert!(!app.state.set_demo_mode(false));
        assert!(app.state.demo && app.state.profile_cloner.working());
        app.state.demo = false;

        // Once the worker reports, its result lands and both switches work.
        release.send(()).unwrap();
        wait_for_report(&mut app);
        let cloner = &app.state.profile_cloner;
        assert!(cloner.scanned && cloner.clients == Some(0));
        assert_eq!(cloner.profiles.len(), 1);
        assert_eq!(cloner.preview.len(), 1);
        assert!(app.state.set_demo_mode(true) && app.state.demo);
        assert!(app.state.set_demo_mode(false) && !app.state.demo);
    }

    #[test]
    fn a_mode_switch_that_skips_the_gate_still_cannot_disown_the_worker() {
        let (mut app, release) = paused_worker();
        let ticket = app.state.profile_cloner.pending.clone().unwrap();

        // Seeding demo data directly resets the cloner but keeps the ticket.
        crate::demo::data::seed_demo_state(&mut app.state);
        assert!(app.state.demo);
        assert!(Arc::ptr_eq(
            app.state.profile_cloner.pending.as_ref().unwrap(),
            &ticket
        ));

        // The live report is received, and never shown over the demo tree.
        release.send(()).unwrap();
        wait_for_report(&mut app);
        let cloner = &app.state.profile_cloner;
        assert!(!cloner.scanned && cloner.profiles.is_empty());
        assert!(app.state.status_message.contains("Leave demo mode"));
    }

    #[test]
    fn a_report_for_another_request_is_dropped() {
        let mut app = MimirApp::new(false, Default::default(), None, None);
        let report = Report {
            clients: Some(3),
            ..Report::default()
        };
        app.land_profile_cloner(&Arc::new(()), report.clone());
        assert!(!app.state.profile_cloner.scanned);

        let ticket = Arc::new(());
        app.state.profile_cloner.pending = Some(ticket.clone());
        app.land_profile_cloner(&Arc::new(()), report.clone());
        assert!(!app.state.profile_cloner.scanned && app.state.profile_cloner.working());

        app.land_profile_cloner(&ticket, report);
        let cloner = &app.state.profile_cloner;
        assert!(cloner.scanned && !cloner.working());
        assert_eq!(cloner.clients, Some(3));
    }

    #[test]
    fn a_platform_without_an_eve_folder_starts_no_worker() {
        let mut app = MimirApp::new(false, Default::default(), None, None);
        app.state.profile_cloner.action = Some(Action::Scan);
        app.start_profile_cloner(None, |_| unreachable!("no worker may start"));
        let cloner = &app.state.profile_cloner;
        assert!(cloner.scanned && !cloner.working());
        assert!(cloner.notice.as_ref().is_some_and(|notice| !notice.good));
    }
}
