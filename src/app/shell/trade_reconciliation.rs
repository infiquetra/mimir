//! Trading ledger actions (#691). Live mode reads and writes only the
//! trade tables, and stores a refresh's wallet rows only once the frame
//! loop has accepted that refresh for the live session. Demo mode builds
//! the ledger from the bundled wallets in memory and never touches the
//! database or the network. Only an explicit pilot action records or
//! removes a move between pilots.
use super::MimirApp;
use crate::{
    app::state::WalletData,
    app::trade_reconciliation::{cover_move, reconcile, Action, Ledger, COVER_CHANGED},
    error::AppResult,
    esi::endpoints::dedupe_journal,
    storage::trade_reconciliation::{self as store, fees_from, fills_from},
};
use rusqlite::Connection;

/// What a live cover request did, decided under the database lock.
enum Covered {
    Recorded,
    ToppedUp,
    Unchanged,
}

impl MimirApp {
    pub(super) fn drain_trade(&mut self) {
        if !self.state.trade.loaded {
            self.load_trade();
        }
        if let Some(action) = self.state.trade.action.take() {
            self.apply_trade(action);
        }
    }

    /// An accepted live refresh: drop journal rows a page shift repeated
    /// from the copy the Wallet and Dashboard views total, then store this
    /// pilot's trades and read the ledger again. The caller has already
    /// refused demo mode and stale generations; this checks demo again.
    pub(super) fn accept_trade_wallet(&mut self, character_id: i64, wallet: &mut WalletData) {
        let repeated = dedupe_journal(&mut wallet.journal);
        if repeated > 0 {
            tracing::debug!(
                repeated,
                "[WALLET] repeated journal rows left out of totals"
            );
        }
        if self.state.demo {
            return;
        }
        let stored = self.with_trade_db(|db| {
            store::record(db, character_id, &wallet.journal, &wallet.transactions)
        });
        if matches!(stored, Some(Err(_))) {
            tracing::warn!("[DB] trading ledger rows were not stored");
        }
        self.state.trade.invalidate();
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
        let roster = self.roster();
        match action {
            Action::Cover {
                from,
                to,
                sale,
                units,
            } => {
                tracing::debug!(units, "[WALLET] recording a move between pilots");
                if demo {
                    let t = &mut self.state.trade;
                    t.notice = Some(
                        match t.cover(from, to, sale, units).map(|m| t.add_local(m)) {
                            Some(true) => "Move topped up for this demo session",
                            Some(false) => "Move kept for this demo session",
                            None => COVER_CHANGED,
                        },
                    );
                    return;
                }
                // Check and write under one lock, against what storage holds
                // now: exactly the clicked units, or nothing.
                let result = self.with_trade_db(|db| {
                    let mut ledger = store::load(db)?;
                    ledger.retain_pilots(&roster);
                    let Some(t) = cover_move(&reconcile(&ledger), from, to, sale, units) else {
                        return Ok((ledger, Covered::Unchanged));
                    };
                    let outcome = if store::add_transfer(db, &t)? {
                        Covered::ToppedUp
                    } else {
                        Covered::Recorded
                    };
                    let mut ledger = store::load(db)?;
                    ledger.retain_pilots(&roster);
                    Ok((ledger, outcome))
                });
                let notice = match &result {
                    Some(Ok((_, Covered::Recorded))) => "Move recorded on this device",
                    Some(Ok((_, Covered::ToppedUp))) => "Move topped up on this device",
                    _ => COVER_CHANGED,
                };
                self.store_trade(result.map(|r| r.map(|(ledger, _)| ledger)), notice);
            }
            Action::Undo(id) => {
                tracing::debug!("[WALLET] removing a move between pilots");
                if demo {
                    let t = &mut self.state.trade;
                    t.remove_local(id);
                    t.notice = Some("Move removed");
                    return;
                }
                let stored = self.with_trade_db(|db| {
                    store::remove_transfer(db, id)?;
                    let mut ledger = store::load(db)?;
                    ledger.retain_pilots(&roster);
                    Ok(ledger)
                });
                self.store_trade(stored, "Move removed");
            }
        }
    }

    fn store_trade(&mut self, result: Option<AppResult<Ledger>>, notice: &'static str) {
        let t = &mut self.state.trade;
        match result {
            Some(Ok(ledger)) => {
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
    use super::super::{BackendMsg, Backends};
    use super::*;
    use crate::app::state::{BlueprintsData, CharacterDetailData};
    use crate::app::trade_reconciliation::{Fee, FeeKind, Fill};
    use crate::auth::token_store::TokenStore;
    use crate::esi::client::EsiClient;
    use crate::esi::models::{CharacterPublicInfo, WalletTransactionItem};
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
        app.state.daemon_logs_enabled = false;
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

    fn rows(app: &MimirApp, table: &str) -> i64 {
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn cover(units: i64) -> Option<Action> {
        Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 2,
            units,
        })
    }

    #[test]
    fn realized_trade_return_live_cover_records_one_move_and_undo_removes_it() {
        let (mut app, _dir) = live();
        seed(&app, LYRA, &[fill(LYRA, 1, 10, 3, true)], &[]);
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
        // More than the sale lacks: nothing stored, and the pilot is told.
        app.state.trade.action = cover(3);
        app.drain_trade();
        assert_eq!(app.state.trade.notice, Some(COVER_CHANGED));
        assert_eq!(rows(&app, "trade_transfers"), 0);
        // Exactly the clicked unit, then a top-up of the second.
        app.state.trade.action = cover(1);
        app.drain_trade();
        assert_eq!(app.state.trade.notice, Some("Move recorded on this device"));
        app.state.trade.action = cover(1);
        app.drain_trade();
        assert_eq!(
            app.state.trade.notice,
            Some("Move topped up on this device")
        );
        assert_eq!(rows(&app, "trade_transfers"), 1);
        assert_eq!(app.state.trade.ledger.transfers[0].units, 2);
        let totals = app.state.trade.report().totals(&all);
        assert_eq!(
            (totals.unmatched_units, totals.realized()),
            (0, 2 * 3_000 - 500)
        );
        // A further request finds nothing left and stores nothing.
        app.state.trade.action = cover(1);
        app.drain_trade();
        assert_eq!(app.state.trade.notice, Some(COVER_CHANGED));
        assert_eq!(app.state.trade.ledger.transfers[0].units, 2);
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
        app.state.trade.adopt(Ledger {
            fills: vec![fill(LYRA, 1, 10, 2, true), fill(ORION, 2, 20, 2, false)],
            ..Default::default()
        });
        app.state.trade.action = cover(2);
        app.drain_trade();
        assert_eq!(
            app.state.trade.notice,
            Some("Move kept for this demo session")
        );
        assert_eq!(rows(&app, "trade_transfers"), 0);
    }

    fn refresh(app: &MimirApp, transaction_id: i64) {
        let transactions = vec![WalletTransactionItem {
            transaction_id,
            journal_ref_id: 1,
            date: "2026-12-01T10:00:00Z".into(),
            type_id: 34,
            quantity: 1,
            unit_price: 100.0,
            is_buy: true,
            is_personal: true,
            client_id: 1,
            location_id: 60_003_760,
        }];
        app.tx.send(BackendMsg::Refreshed {
            generation: 1,
            character_id: LYRA,
            info: Box::new(CharacterPublicInfo {
                name: "Lyra".into(),
                ..Default::default()
            }),
            queue: Vec::new(),
            wallet: Box::new(WalletData {
                transactions,
                ..Default::default()
            }),
            detail: Box::new(CharacterDetailData {
                attributes: Ok(Default::default()),
                implants: Ok(Vec::new()),
                clones: Ok(Default::default()),
                standings: Ok(Vec::new()),
                location: Ok(Default::default()),
                ship: Ok(Default::default()),
                online: Ok(Default::default()),
            }),
            blueprints: Ok(BlueprintsData::default()),
            planetary_colonies: Ok(Vec::new()),
            fittings_list: Ok(Vec::new()),
        });
    }

    #[test]
    fn realized_trade_return_refresh_landing_after_demo_switch_writes_no_rows() {
        let (mut app, _dir) = live();
        app.state.characters = vec![repositories::CharacterRow {
            character_id: LYRA,
            name: "Lyra".into(),
            is_active: true,
            ..Default::default()
        }];
        app.state.set_active_character(LYRA);
        app.refresh_generation.insert(LYRA, 1);
        // An accepted live refresh stores its trades.
        refresh(&app, 41);
        app.drain_requests();
        assert_eq!(rows(&app, "trade_fills"), 1);
        // A second refresh is still in flight when the pilot switches to
        // demo; it lands afterwards with the same generation.
        refresh(&app, 42);
        assert!(app.state.set_demo_mode(true));
        app.drain_requests();
        assert_eq!(rows(&app, "trade_fills"), 1, "nothing written after demo");
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        let late: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trade_fills WHERE transaction_id = 42",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(late, 0);
    }
}
