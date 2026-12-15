//! Wealth history actions (#690). Only an explicit pilot action captures,
//! forgets, clears or prunes. Demo mode keeps its history in memory and never
//! touches the database or the network.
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

impl MimirApp {
    pub(super) fn drain_wealth(&mut self) {
        if self.state.demo {
            self.state.wealth.quoting = None;
            self.state.wealth.loaded = true;
        } else {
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

    fn load_wealth(&mut self) {
        let Some(result) = self.with_wealth_db(|db| Ok((store::list(db)?, store::retention(db)?)))
        else {
            return;
        };
        let w = &mut self.state.wealth;
        w.loaded = true;
        match result {
            Ok((history, retained)) => {
                w.history = history;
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
        if state.demo {
            let now = state.now_utc().timestamp();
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
        let types = wealth::quote_types(state);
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
                w.forget(owner);
                "Pilot removed from wealth history"
            }
            Action::Clear => {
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
        self.store_wealth(stored, notice);
    }

    fn store_wealth(&mut self, result: Option<AppResult<Vec<Snapshot>>>, notice: &'static str) {
        let w = &mut self.state.wealth;
        match result {
            Some(Ok(history)) => {
                w.history = history;
                w.before = None;
                w.after = None;
                w.notice = Some(notice);
            }
            _ => {
                w.notice = Some("Could not update wealth history");
                tracing::warn!("[WALLET] wealth history update failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::wealth::Action;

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
