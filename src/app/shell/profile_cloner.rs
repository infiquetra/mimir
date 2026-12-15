//! Runs EVE profile cloner actions (#707). Demo mode stays on the virtual tree
//! and never resolves a real folder. Live work runs off the frame thread, and
//! a report is accepted only by the request that started it.
use super::{BackendMsg, MimirApp};
use crate::app::profile_cloner::{run, Notice, Report, Request};
use crate::app::state::View;
use crate::profile_cloner::{default_root, DiskFs, SystemProbe};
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
        if cloner.pending.is_some() {
            return;
        }
        let Some(action) = cloner.action.take() else {
            return;
        };
        let Some(root) = default_root() else {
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
            backups: crate::storage::db::app_data_dir().join("profile-backups"),
            now,
        };
        let ticket = Arc::new(());
        let (owner, tx) = (ticket.clone(), self.tx.clone());
        let worker = std::thread::Builder::new()
            .name("profile-cloner".to_string())
            .spawn(move || {
                let report = run(&DiskFs, &SystemProbe, request);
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
        if self.state.demo || !current {
            tracing::debug!("[UI] dropped a stale EVE profile cloner report");
            return;
        }
        cloner.land(report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::profile_cloner::Action;

    fn demo_app() -> MimirApp {
        MimirApp::new(true, Default::default(), None, None)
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
        assert!(cloner.scanned && cloner.pending.is_none());
        assert!(cloner.profiles.iter().all(|profile| profile
            .dir
            .starts_with(crate::app::profile_cloner::DEMO_ROOT)));
        assert!(!std::path::Path::new("/vardis-demo").exists());
    }

    #[test]
    fn demo_exit_drops_the_virtual_tree_and_rejects_a_late_live_report() {
        let mut app = demo_app();
        app.state.view = View::Settings;
        app.drain_profile_cloner();
        let stale = Arc::new(());
        app.state.profile_cloner.pending = Some(stale.clone());
        let report = Report {
            clients: Some(3),
            ..Report::default()
        };

        // A report cannot land while demo mode is on.
        app.land_profile_cloner(&stale, report.clone());
        assert_eq!(app.state.profile_cloner.clients, Some(0));

        app.state.clear_for_demo_exit();
        let cloner = &app.state.profile_cloner;
        assert!(!cloner.scanned && cloner.demo.is_none() && cloner.profiles.is_empty());

        // Nor can one from before the mode switch, or with the wrong ticket.
        app.land_profile_cloner(&stale, report.clone());
        assert!(!app.state.profile_cloner.scanned);
        app.state.profile_cloner.pending = Some(Arc::new(()));
        app.land_profile_cloner(&stale, report.clone());
        assert!(!app.state.profile_cloner.scanned);

        let live = app.state.profile_cloner.pending.clone().unwrap();
        app.land_profile_cloner(&live, report);
        let cloner = &app.state.profile_cloner;
        assert!(cloner.scanned && cloner.pending.is_none());
        assert_eq!(cloner.clients, Some(3));
    }

    #[test]
    fn a_busy_live_cloner_keeps_the_next_action_queued() {
        let mut app = MimirApp::new(false, Default::default(), None, None);
        let ticket = Arc::new(());
        app.state.profile_cloner.pending = Some(ticket.clone());
        app.state.profile_cloner.action = Some(Action::Scan);
        app.drain_profile_cloner();
        assert_eq!(app.state.profile_cloner.action, Some(Action::Scan));
        assert!(Arc::ptr_eq(
            app.state.profile_cloner.pending.as_ref().unwrap(),
            &ticket
        ));
    }
}
