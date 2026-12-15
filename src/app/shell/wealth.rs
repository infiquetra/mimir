//! Wealth history actions (#690). Only an explicit pilot action captures,
//! forgets, clears or prunes. Demo mode keeps its history in memory and never
//! touches the database or the network. Live memory mirrors committed
//! storage, minus any pilot whose purge has not committed yet.
use super::MimirApp;
use crate::{
    app::wealth::{self, Action, Quoting, RETENTION_CHOICES},
    error::AppResult,
    esi::endpoints::basket::BasketClient,
    industry_dag::make_vs_buy::basket::Snapshot as Quotes,
    storage::wealth::{self as store, Snapshot},
};
use rusqlite::Connection;
use tokio::sync::oneshot::error::TryRecvError;

/// Seconds between attempts to commit a purge that failed.
const PURGE_RETRY: i64 = 15;

impl MimirApp {
    pub(super) fn drain_wealth(&mut self) {
        if self.state.demo {
            self.state.wealth.quoting = None;
            self.state.wealth.loaded = true;
        } else {
            let now = self.state.now_utc().timestamp();
            if self.state.wealth.purge_pending() && now >= self.state.wealth.retry_at {
                self.retry_wealth_purges();
            }
            self.land_wealth_quotes();
            if !self.state.wealth.loaded {
                self.load_wealth();
            }
        }
        let Some(action) = self.state.wealth.action.take() else {
            return;
        };
        if action == Action::Capture {
            self.start_wealth_capture();
        } else {
            self.apply_wealth(action);
        }
    }

    fn with_wealth_db<T>(
        &self,
        f: impl FnOnce(&Connection) -> AppResult<T>,
    ) -> Option<AppResult<T>> {
        if self.state.demo {
            return None;
        }
        let conn = self.backends.as_ref()?.db.lock().ok()?;
        Some(f(&conn))
    }

    /// A pilot is leaving the roster: purge its stored history in its own
    /// committed write before the removal goes on. Until that write
    /// commits the pilot stays pending, every load hides it, and the purge
    /// is retried.
    pub(super) fn purge_wealth_owner(&mut self, owner: i64) {
        if self.state.demo {
            return;
        }
        self.state.wealth.cancel_quotes();
        self.state.wealth.purging.insert(owner);
        self.retry_wealth_purges();
    }

    fn retry_wealth_purges(&mut self) {
        let pending: Vec<i64> = self.state.wealth.purging.iter().copied().collect();
        let done = self.with_wealth_db(|db| {
            Ok(pending
                .iter()
                .copied()
                .filter(|owner| store::forget(db, *owner).is_ok())
                .collect::<Vec<i64>>())
        });
        let now = self.state.now_utc().timestamp();
        let w = &mut self.state.wealth;
        for owner in done.and_then(Result::ok).unwrap_or_default() {
            w.purging.remove(&owner);
        }
        if w.purging.is_empty() {
            w.retry_at = 0;
        } else {
            w.retry_at = now.saturating_add(PURGE_RETRY);
            tracing::warn!(
                pending = w.purging.len(),
                "[WALLET] wealth history purge did not commit; will retry"
            );
        }
    }

    fn load_wealth(&mut self) {
        let Some(result) = self.with_wealth_db(|db| Ok((store::list(db)?, store::retention(db)?)))
        else {
            return;
        };
        let w = &mut self.state.wealth;
        w.loaded = true;
        match result {
            Ok((history, retained)) => {
                w.adopt(history);
                w.retained = retained;
            }
            Err(_) => {
                w.notice = Some("Could not read wealth history");
                tracing::warn!("[WALLET] wealth history unavailable");
            }
        }
    }

    fn start_wealth_capture(&mut self) {
        let state = &mut self.state;
        let now = state.now_utc().timestamp();
        if state.demo {
            let quotes = state.basket.snapshot.clone();
            match wealth::capture(state, quotes.as_deref(), now) {
                Some(snapshot) => {
                    state.wealth.record(snapshot);
                    state.wealth.notice = Some("Snapshot kept for this demo session");
                }
                None => state.wealth.notice = Some("Select at least one pilot"),
            }
            return;
        }
        if state.offline {
            state.wealth.notice = Some("Reconnect to capture a current view");
            return;
        }
        if state.wealth.quoting.is_some() {
            return;
        }
        let types = wealth::quote_types(state, now);
        if types.is_empty() {
            self.finish_wealth_capture(None);
            return;
        }
        if self.basket_client.is_none() {
            self.basket_client = BasketClient::new();
        }
        let (Some(client), Some(runtime)) = (self.basket_client.clone(), self.runtime.as_ref())
        else {
            self.state.wealth.notice = Some("Market service unavailable");
            return;
        };
        let destination = self.state.wealth.hub.destination;
        let count = types.len();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = runtime.spawn(async move {
            let books = client.fetch(destination.region, &types).await;
            let _ = tx.send(Quotes { destination, books });
        });
        self.state.wealth.quoting = Some(Quoting { rx, task });
        self.state.wealth.notice = None;
        tracing::debug!(
            types = count,
            "[WALLET] requested marks for wealth snapshot"
        );
    }

    fn land_wealth_quotes(&mut self) {
        let Some(quoting) = &mut self.state.wealth.quoting else {
            return;
        };
        match quoting.rx.try_recv() {
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Closed) => {
                self.state.wealth.quoting = None;
                self.state.wealth.notice = Some("Market quotes unavailable · try again");
            }
            Ok(quotes) => {
                self.state.wealth.quoting = None;
                if quotes.destination == self.state.wealth.hub.destination {
                    self.finish_wealth_capture(Some(quotes));
                }
            }
        }
    }

    fn finish_wealth_capture(&mut self, quotes: Option<Quotes>) {
        let now = self.state.now_utc().timestamp();
        let Some(snapshot) = wealth::capture(&self.state, quotes.as_ref(), now) else {
            self.state.wealth.notice = Some("Select at least one pilot");
            return;
        };
        let saved = self.with_wealth_db(|db| {
            store::save(db, &snapshot)?;
            store::list(db)
        });
        self.store_wealth(saved, "Snapshot saved on this device");
    }

    fn apply_wealth(&mut self, action: Action) {
        let w = &mut self.state.wealth;
        w.confirm = None;
        let notice = match action {
            Action::Forget(owner) => {
                w.cancel_quotes();
                w.forget(owner);
                "Pilot removed from wealth history"
            }
            Action::Clear => {
                w.cancel_quotes();
                w.history.clear();
                "Wealth history cleared"
            }
            Action::Retain(keep) if RETENTION_CHOICES.contains(&keep) => {
                w.retained = keep;
                w.prune();
                "Retention updated"
            }
            Action::Retain(_) | Action::Capture => return,
        };
        if self.state.demo {
            self.state.wealth.notice = Some(notice);
            return;
        }
        if let Action::Forget(owner) = action {
            // Hidden from every load until the purge commits.
            self.state.wealth.purging.insert(owner);
        }
        let stored = self.with_wealth_db(|db| {
            match action {
                Action::Forget(owner) => {
                    store::forget(db, owner)?;
                }
                Action::Clear => store::clear(db)?,
                Action::Retain(keep) => store::set_retention(db, keep)?,
                Action::Capture => {}
            }
            store::list(db)
        });
        if let (Action::Forget(owner), Some(Ok(_))) = (action, &stored) {
            self.state.wealth.purging.remove(&owner);
        }
        self.store_wealth(stored, notice);
    }

    fn store_wealth(&mut self, result: Option<AppResult<Vec<Snapshot>>>, notice: &'static str) {
        let w = &mut self.state.wealth;
        match result {
            Some(Ok(history)) => {
                w.adopt(history);
                w.before = None;
                w.after = None;
                w.notice = Some(notice);
            }
            _ => {
                // Show what storage really holds on the next frame.
                w.loaded = false;
                w.notice = Some("Could not update wealth history");
                tracing::warn!("[WALLET] wealth history update failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Backends;
    use super::*;
    use crate::app::wealth::Action;
    use crate::auth::token_store::TokenStore;
    use crate::esi::client::EsiClient;
    use crate::portraits::PortraitService;
    use crate::storage::{
        db, repositories,
        wealth::{Basis, Line, Owner},
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    const LYRA: i64 = 90_000_001;
    const ORION: i64 = 90_000_002;

    fn view(taken_at: i64) -> Snapshot {
        let owner = |id: i64| Owner {
            character_id: id,
            cash: Basis::Included,
            holdings: Basis::Included,
            orders: Basis::NotObserved,
            balance: 1_000,
            escrow: 0,
            observed_at: Some(taken_at - 60),
            excluded_units: 0,
        };
        Snapshot {
            id: 0,
            taken_at,
            hub: "Jita".into(),
            priced_at: None,
            owners: vec![owner(LYRA), owner(ORION)],
            lines: [LYRA, ORION]
                .map(|id| Line {
                    owner: id,
                    type_id: 34,
                    place: 60_003_760,
                    held: 10,
                    listed: 0,
                })
                .to_vec(),
            prices: BTreeMap::from([(34, 5.0)]),
        }
    }

    /// Live mode over an in-memory database holding two linked pilots and
    /// two shared snapshots. Nothing here reaches the network.
    fn live() -> (tempfile::TempDir, MimirApp) {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open_in_memory().unwrap();
        for id in [LYRA, ORION] {
            repositories::upsert_character(
                &conn,
                &repositories::CharacterRow {
                    character_id: id,
                    name: "Pilot".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        for at in [1_000, 2_000] {
            store::save(&conn, &view(at)).unwrap();
        }
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: Arc::new(Mutex::new(conn)),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let app = MimirApp::new(false, Arc::default(), None, Some(backends));
        (dir, app)
    }

    fn sql<T>(app: &MimirApp, f: impl FnOnce(&Connection) -> T) -> T {
        f(&app.backends.as_ref().unwrap().db.lock().unwrap())
    }

    fn stored(app: &MimirApp, owner: i64) -> i64 {
        sql(app, |db| {
            db.query_row(
                "SELECT (SELECT COUNT(*) FROM wealth_owners WHERE character_id = ?1)
                      + (SELECT COUNT(*) FROM wealth_lines WHERE character_id = ?1)",
                [owner],
                |row| row.get(0),
            )
            .unwrap()
        })
    }

    fn shown(app: &MimirApp) -> BTreeSet<i64> {
        let history = &app.state.wealth.history;
        let owners = history.iter().flat_map(|s| s.owners.iter());
        let lines = history.iter().flat_map(|s| s.lines.iter());
        owners
            .map(|o| o.character_id)
            .chain(lines.map(|l| l.owner))
            .collect()
    }

    #[test]
    fn wealth_reconciliation_failed_purge_stays_hidden_across_reloads() {
        let (_dir, mut app) = live();
        app.drain_wealth();
        assert_eq!(shown(&app), BTreeSet::from([LYRA, ORION]));

        // Storage refuses to let go of Orion's rows.
        sql(&app, |db| {
            db.execute_batch(
                "CREATE TEMP TRIGGER hold_rows BEFORE DELETE ON wealth_owners
                 BEGIN SELECT RAISE(ABORT, 'held'); END;",
            )
            .unwrap()
        });
        app.delete_character(ORION);
        assert!(app.state.wealth.purge_pending(), "the failure is kept");
        assert_eq!(stored(&app, ORION), 4, "nothing was half deleted");
        assert_eq!(shown(&app), BTreeSet::from([LYRA]));

        // Neither a full reload nor a write that re-reads storage brings
        // the removed pilot back.
        app.state.wealth.loaded = false;
        app.drain_wealth();
        assert_eq!(shown(&app), BTreeSet::from([LYRA]));
        assert_eq!(app.state.wealth.history.len(), 2);
        app.state.wealth.action = Some(Action::Retain(14));
        app.drain_wealth();
        assert_eq!(shown(&app), BTreeSet::from([LYRA]));

        // The purge commits on the next retry once storage allows it.
        sql(&app, |db| {
            db.execute_batch("DROP TRIGGER hold_rows").unwrap()
        });
        app.drain_wealth();
        assert!(app.state.wealth.purge_pending(), "retries are paced");
        app.state.wealth.retry_at = 0;
        app.drain_wealth();
        assert!(!app.state.wealth.purge_pending());
        assert_eq!(stored(&app, ORION), 0);
        assert_eq!(stored(&app, LYRA), 4, "other pilots keep their history");
    }

    #[test]
    fn wealth_reconciliation_late_marks_after_a_purge_never_repopulate() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_dir, mut app) = live();
        app.drain_wealth();
        let destination = app.state.wealth.hub.destination;
        let late = || Quotes {
            destination,
            books: BTreeMap::new(),
        };
        for purge in [Action::Forget(LYRA), Action::Clear] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = rt.spawn(std::future::pending::<()>());
            app.state.wealth.quoting = Some(Quoting { rx, task });
            app.state.wealth.action = Some(purge);
            app.drain_wealth();
            assert!(!app.state.wealth.quoting(), "{purge:?}");
            assert!(tx.send(late()).is_err(), "{purge:?}");
            app.drain_wealth();
            assert!(!shown(&app).contains(&LYRA), "{purge:?}");
        }
        assert!(app.state.wealth.history.is_empty());
        let count: i64 = sql(&app, |db| {
            db.query_row("SELECT COUNT(*) FROM wealth_snapshots", [], |r| r.get(0))
                .unwrap()
        });
        assert_eq!(count, 0, "no late capture was saved");
    }

    #[test]
    fn wealth_reconciliation_live_forget_keeps_exclusion_and_commits() {
        let (_dir, mut app) = live();
        app.drain_wealth();
        app.state.wealth.set_included(ORION, false);
        app.state.wealth.action = Some(Action::Forget(ORION));
        app.drain_wealth();
        assert!(app.state.wealth.excluded.contains(&ORION), "not reselected");
        assert!(!app.state.wealth.purge_pending());
        assert_eq!(stored(&app, ORION), 0);
        assert_eq!(shown(&app), BTreeSet::from([LYRA]));
    }

    #[test]
    fn wealth_reconciliation_demo_capture_stays_in_memory() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        assert!(app.backends.is_none());
        app.state.wealth.action = Some(Action::Capture);
        app.drain_wealth();
        app.state.wealth.action = Some(Action::Capture);
        app.drain_wealth();
        assert_eq!(app.state.wealth.history.len(), 2);
        assert!(app.state.wealth.quoting.is_none());
        assert!(
            app.basket_client.is_none(),
            "demo never builds a market client"
        );
        assert!(app.state.wealth.pair().is_some());
        app.state.wealth.action = Some(Action::Clear);
        app.drain_wealth();
        assert!(app.state.wealth.history.is_empty());
    }

    #[test]
    fn wealth_reconciliation_live_offline_capture_is_refused() {
        let mut app = MimirApp::new(false, Default::default(), None, None);
        app.state.offline = true;
        app.state.wealth.action = Some(Action::Capture);
        app.drain_wealth();
        assert!(app.state.wealth.history.is_empty());
        assert!(app.state.wealth.quoting.is_none());
        assert_eq!(
            app.state.wealth.notice,
            Some("Reconnect to capture a current view")
        );
    }
}
