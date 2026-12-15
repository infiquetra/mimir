//! Trading ledger actions (#691). Live mode reads and writes only the
//! trade tables. Demo mode builds the ledger from the bundled wallets in
//! memory and never touches the database or the network. Only an explicit
//! pilot action records or removes a move between pilots.
use super::MimirApp;
use crate::{
    app::trade_reconciliation::{Action, Ledger},
    error::AppResult,
    storage::trade_reconciliation::{self as store, fees_from, fills_from},
};
use rusqlite::Connection;

impl MimirApp {
    pub(super) fn drain_trade(&mut self) {
        if !self.state.trade.loaded {
            self.load_trade();
        }
        if let Some(action) = self.state.trade.action.take() {
            self.apply_trade(action);
        }
    }

    fn with_trade_db<T>(
        &self,
        f: impl FnOnce(&Connection) -> AppResult<T>,
    ) -> Option<AppResult<T>> {
        if self.state.demo {
            return None;
        }
        let conn = self.backends.as_ref()?.db.lock().ok()?;
        Some(f(&conn))
    }

    fn roster(&self) -> Vec<i64> {
        self.state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect()
    }

    fn load_trade(&mut self) {
        let roster = self.roster();
        if self.state.demo {
            let mut ledger = Ledger::default();
            for &id in &roster {
                if let Some(data) = self.demo_bundle.as_ref().and_then(|b| b.character_data(id)) {
                    ledger.fills.extend(fills_from(id, &data.transactions).0);
                    ledger.fees.extend(fees_from(id, &data.journal));
                }
            }
            // Moves recorded in this demo session live only in memory.
            ledger.transfers = std::mem::take(&mut self.state.trade.ledger.transfers);
            ledger.retain_pilots(&roster);
            self.state.trade.adopt(ledger);
            tracing::debug!("[DEMO] trading ledger built from bundled wallets");
            return;
        }
        let Some(result) = self.with_trade_db(store::load) else {
            return;
        };
        match result {
            Ok(mut ledger) => {
                // A pilot whose removal did not commit stays out of view.
                ledger.retain_pilots(&roster);
                tracing::debug!(fills = ledger.fills.len(), "[WALLET] trading ledger ready");
                self.state.trade.adopt(ledger);
            }
            Err(_) => {
                self.state.trade.loaded = true;
                self.state.trade.notice = Some("Could not read trading history");
                tracing::warn!("[WALLET] trading ledger unavailable");
            }
        }
    }

    fn apply_trade(&mut self, action: Action) {
        let demo = self.state.demo;
        let t = &mut self.state.trade;
        match action {
            Action::Cover { from, to, sale } => {
                let Some(transfer) = t.cover(from, to, sale) else {
                    t.notice = Some("Nothing left to cover for that sale");
                    return;
                };
                tracing::debug!(
                    units = transfer.units,
                    "[WALLET] recording a move between pilots"
                );
                if demo {
                    t.add_local(transfer);
                    t.notice = Some("Move kept for this demo session");
                    return;
                }
                let stored = self.with_trade_db(|db| {
                    store::add_transfer(db, &transfer)?;
                    store::load(db)
                });
                self.store_trade(stored, "Move recorded on this device");
            }
            Action::Undo(id) => {
                tracing::debug!("[WALLET] removing a move between pilots");
                if demo {
                    t.remove_local(id);
                    t.notice = Some("Move removed");
                    return;
                }
                let stored = self.with_trade_db(|db| {
                    store::remove_transfer(db, id)?;
                    store::load(db)
                });
                self.store_trade(stored, "Move removed");
            }
        }
    }

    fn store_trade(&mut self, result: Option<AppResult<Ledger>>, notice: &'static str) {
        let roster = self.roster();
        let t = &mut self.state.trade;
        match result {
            Some(Ok(mut ledger)) => {
                ledger.retain_pilots(&roster);
                t.adopt(ledger);
                t.notice = Some(notice);
            }
            _ => {
                // Show what storage really holds on the next frame.
                t.loaded = false;
                t.notice = Some("Could not update trading history");
                tracing::warn!("[WALLET] trading ledger update failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Backends;
    use super::*;
    use crate::app::trade_reconciliation::{Fee, FeeKind, Fill};
    use crate::auth::token_store::TokenStore;
    use crate::esi::client::EsiClient;
    use crate::portraits::PortraitService;
    use crate::storage::{db, repositories};
    use std::sync::{Arc, Mutex};

    const LYRA: i64 = 900_000_001;
    const ORION: i64 = 900_000_002;

    fn fill(owner: i64, id: i64, at: i64, units: i64, buy: bool) -> Fill {
        Fill {
            owner,
            id,
            at,
            type_id: 34,
            location: 60_003_760,
            units,
            unit_cents: if buy { 10_000 } else { 13_000 },
            buy,
            personal: true,
        }
    }

    fn live() -> (MimirApp, tempfile::TempDir) {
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
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: Arc::new(Mutex::new(conn)),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let mut app = MimirApp::new(false, Arc::default(), None, Some(backends));
        app.state.trade.reset();
        (app, dir)
    }

    fn seed(app: &MimirApp, owner: i64, fills: &[Fill], fees: &[Fee]) {
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        for f in fills {
            conn.execute(
                "INSERT INTO trade_fills VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    owner,
                    f.id,
                    f.at,
                    f.type_id,
                    f.location,
                    f.units,
                    f.unit_cents,
                    f.buy,
                    f.personal
                ],
            )
            .unwrap();
        }
        for f in fees {
            conn.execute(
                "INSERT INTO trade_fees VALUES (?1, ?2, ?3, 'sales_tax', ?4, ?5)",
                rusqlite::params![owner, f.id, f.at, f.cents, f.trade],
            )
            .unwrap();
        }
    }

    #[test]
    fn realized_trade_return_live_cover_records_one_move_and_undo_removes_it() {
        let (mut app, _dir) = live();
        seed(&app, LYRA, &[fill(LYRA, 1, 10, 2, true)], &[]);
        seed(
            &app,
            ORION,
            &[fill(ORION, 2, 20, 2, false)],
            &[Fee {
                owner: ORION,
                id: 9,
                at: 20,
                kind: FeeKind::SalesTax,
                cents: 500,
                trade: Some(2),
            }],
        );
        app.drain_trade();
        let all = app.state.trade_pilots();
        assert_eq!(app.state.trade.report().totals(&all).unmatched_units, 2);
        app.state.trade.action = Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 2,
        });
        app.drain_trade();
        assert_eq!(app.state.trade.notice, Some("Move recorded on this device"));
        let totals = app.state.trade.report().totals(&all);
        assert_eq!(
            (totals.unmatched_units, totals.realized()),
            (0, 2 * 3_000 - 500)
        );
        // A second request finds nothing left to cover and stores nothing.
        app.state.trade.action = Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 2,
        });
        app.drain_trade();
        assert_eq!(app.state.trade.ledger.transfers.len(), 1);
        let id = app.state.trade.ledger.transfers[0].id;
        app.state.trade.action = Some(Action::Undo(id));
        app.drain_trade();
        assert!(app.state.trade.ledger.transfers.is_empty());
        assert_eq!(app.state.trade.report().totals(&all).unmatched_units, 2);
    }

    #[test]
    fn realized_trade_return_failed_pilot_removal_stays_hidden_across_reloads() {
        let (mut app, _dir) = live();
        seed(&app, LYRA, &[fill(LYRA, 1, 10, 2, true)], &[]);
        seed(&app, ORION, &[fill(ORION, 2, 20, 1, false)], &[]);
        app.drain_trade();
        // The removal leaves memory even though storage still holds the
        // pilot (as when the database delete fails).
        app.state.characters.retain(|c| c.character_id != LYRA);
        app.state.remove_character(LYRA);
        app.state.trade.invalidate();
        app.drain_trade();
        assert!(app.state.trade.ledger.fills.iter().all(|f| f.owner != LYRA));
        assert!(app.state.trade.report().open.is_empty());
    }

    #[test]
    fn realized_trade_return_demo_never_touches_the_database() {
        let (mut app, _dir) = live();
        seed(&app, LYRA, &[fill(LYRA, 1, 10, 2, true)], &[]);
        app.state.demo = true;
        app.state.trade.reset();
        app.drain_trade();
        assert!(app.state.trade.loaded);
        assert!(
            app.state.trade.ledger.fills.is_empty(),
            "demo reads no stored rows"
        );
        app.state
            .trade
            .adopt(crate::app::trade_reconciliation::Ledger {
                fills: vec![fill(LYRA, 1, 10, 2, true), fill(ORION, 2, 20, 2, false)],
                ..Default::default()
            });
        app.state.trade.action = Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 2,
        });
        app.drain_trade();
        assert_eq!(
            app.state.trade.notice,
            Some("Move kept for this demo session")
        );
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        let stored: i64 = conn
            .query_row("SELECT COUNT(*) FROM trade_transfers", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 0);
    }
}
