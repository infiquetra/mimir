//! Activity returns actions (#701). Live mode reads and writes only the
//! activity tables and the loyalty store cache, and checks every change
//! against what storage holds under one lock. Demo mode keeps runs in
//! memory and reads the bundled store and order books: it never opens the
//! database or the network. Nothing is counted in a run without the
//! pilot's explicit action.
use std::sync::{Arc, Mutex};

use super::MimirApp;
use crate::{
    app::activity_returns::{
        self as ar,
        lp::{self, Job, Origin},
        Action, Ledger, Line, Observed, Refusal,
    },
    app::basket::{executable_orders, HUBS},
    error::AppResult,
    esi::endpoints::{basket::BasketClient, basket::Book, demo_loyalty, get_loyalty_store_offers},
    industry_dag::make_vs_buy::{basket::Snapshot, station_fill_cents},
    storage::activity_returns as store,
    trade_calculator::isk_cents,
};
use rusqlite::Connection;

impl MimirApp {
    pub(super) fn drain_activity(&mut self) {
        if !self.state.activity.loaded {
            self.load_activity();
        }
        self.land_lp();
        self.forget_vanished_issuer();
        if let Some(action) = self.state.activity.action.take() {
            self.apply_activity(action);
        }
        if self.state.activity.open {
            self.observe_activity();
        }
        // Trade-in stock follows the pilot, hub and chosen offers whether or
        // not the activity details are open.
        let held = self.state.lp_held();
        if self.state.activity.lp.held != held {
            self.state.activity.lp.held = held;
        }
    }

    /// A store whose LP balance is gone from the loaded wallet is no longer
    /// this pilot's to rank.
    fn forget_vanished_issuer(&mut self) {
        let Some(corporation) = self.state.activity.lp.corporation else {
            return;
        };
        let Some(wallet) = self.state.wallet.as_ready() else {
            return;
        };
        if wallet
            .loyalty
            .iter()
            .any(|r| r.corporation_id == corporation && r.loyalty_points > 0)
        {
            return;
        }
        let lp = &mut self.state.activity.lp;
        lp.reset_pilot();
        lp.notice = Some("That store's LP balance is gone · choose a store");
        tracing::debug!("[WALLET] LP store dropped: its balance is gone");
    }

    fn with_activity_db<T>(
        &self,
        f: impl FnOnce(&Connection) -> AppResult<T>,
    ) -> Option<AppResult<T>> {
        if self.state.demo {
            return None;
        }
        let conn = self.backends.as_ref()?.db.lock().ok()?;
        Some(f(&conn))
    }

    fn activity_roster(&self) -> Vec<i64> {
        self.state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect()
    }

    fn now(&self) -> i64 {
        self.state.now_utc().timestamp()
    }

    fn load_activity(&mut self) {
        let roster = self.activity_roster();
        if self.state.demo {
            // Demo runs live only in memory for this session.
            let a = &mut self.state.activity;
            let mut ledger = std::mem::take(&mut a.ledger);
            ledger.retain_pilots(&roster);
            a.adopt(ledger);
            return;
        }
        let Some(result) = self.with_activity_db(store::load) else {
            return;
        };
        match result {
            Ok(mut ledger) => {
                ledger.retain_pilots(&roster);
                self.state.activity.adopt(ledger);
            }
            Err(_) => {
                self.state.activity.loaded = true;
                self.state.activity.notice = Some("Could not read activity runs");
                tracing::warn!("[DB] activity runs unavailable");
            }
        }
    }

    /// Check and write under one lock, against what storage holds now, then
    /// show what storage holds after.
    fn activity_write(
        &mut self,
        roster: &[i64],
        f: impl FnOnce(&Connection, &Ledger) -> AppResult<Result<&'static str, Refusal>>,
    ) -> Option<Result<&'static str, Refusal>> {
        let result = self.with_activity_db(|db| {
            let mut ledger = store::load(db)?;
            ledger.retain_pilots(roster);
            let outcome = f(db, &ledger)?;
            let mut after = store::load(db)?;
            after.retain_pilots(roster);
            Ok((outcome, after))
        })?;
        match result {
            Ok((outcome, ledger)) => {
                self.state.activity.adopt(ledger);
                Some(outcome)
            }
            Err(_) => {
                tracing::warn!("[DB] activity change not stored");
                Some(Err(Refusal::Invalid))
            }
        }
    }

    fn apply_activity(&mut self, action: Action) {
        let roster = self.activity_roster();
        let now = self.now();
        let demo = self.state.demo;
        let outcome: Option<Result<&'static str, Refusal>> = match action {
            Action::SaveRun(run) => {
                tracing::debug!(
                    activity = run.activity.key(),
                    "[WALLET] saving an activity run"
                );
                if !roster.contains(&run.pilot) {
                    Some(Err(Refusal::Invalid))
                } else if demo {
                    let a = &mut self.state.activity;
                    Some(ar::check_run(&a.ledger, &run, now).map(|()| {
                        let mut run = run;
                        if run.id == 0 {
                            run.id = a.local_id();
                            a.ledger.runs.push(run.clone());
                        } else if let Some(old) = a.ledger.runs.iter_mut().find(|r| r.id == run.id)
                        {
                            *old = run.clone();
                        }
                        a.selected = Some(run.id);
                        a.draft = ar::RunDraft::of(&run);
                        "Run kept for this demo session"
                    }))
                } else {
                    let mut saved = None;
                    let outcome = self.activity_write(&roster, |db, ledger| {
                        if let Err(why) = ar::check_run(ledger, &run, now) {
                            return Ok(Err(why));
                        }
                        saved = store::save_run(db, &run)?;
                        Ok(match saved {
                            Some(_) => Ok("Run saved on this device"),
                            None => Err(Refusal::UnknownRun),
                        })
                    });
                    if let Some(id) = saved {
                        let a = &mut self.state.activity;
                        a.selected = Some(id);
                        if let Some(run) = a.ledger.run(id) {
                            a.draft = ar::RunDraft::of(run);
                        }
                    }
                    outcome
                }
            }
            Action::DeleteRun(id) => {
                tracing::debug!("[WALLET] deleting an activity run");
                let a = &mut self.state.activity;
                a.selected = a.selected.filter(|s| *s != id);
                a.draft = ar::RunDraft::default();
                if demo {
                    a.ledger.runs.retain(|r| r.id != id);
                    a.ledger.lines.retain(|l| l.run != id);
                    Some(Ok("Run removed from this demo session"))
                } else {
                    self.activity_write(&roster, |db, _| {
                        Ok(if store::delete_run(db, id)? {
                            Ok("Run and its lines removed")
                        } else {
                            Err(Refusal::UnknownRun)
                        })
                    })
                }
            }
            Action::Assign { .. } | Action::ConfirmLateSale { .. } => {
                let (run, keys, late) = match action {
                    Action::ConfirmLateSale { run, key } => (run, vec![key], true),
                    Action::Assign { run, keys } => (run, keys, false),
                    _ => unreachable!(),
                };
                let events: Vec<Observed> = self
                    .state
                    .activity
                    .observed
                    .iter()
                    .filter(|e| keys.contains(&e.key))
                    .cloned()
                    .collect();
                tracing::debug!(
                    events = events.len(),
                    late,
                    "[WALLET] counting events in a run"
                );
                let count = |ledger: &Ledger| -> Result<Vec<Line>, Refusal> {
                    let mut fresh = ledger.clone();
                    let mut lines = Vec::new();
                    let mut refused = None;
                    for e in &events {
                        let line = if late {
                            ar::assign_late_sale(&fresh, e, run, now)
                        } else {
                            ar::assign(&fresh, e, run, now)
                        };
                        match line {
                            Ok(line) => {
                                fresh.lines.push(line.clone());
                                lines.push(line);
                            }
                            Err(why) => refused = Some(why),
                        }
                    }
                    match (lines.is_empty(), refused) {
                        (true, Some(why)) => Err(why),
                        (true, None) => Err(Refusal::Taken),
                        _ => Ok(lines),
                    }
                };
                if demo {
                    let a = &mut self.state.activity;
                    Some(count(&a.ledger).map(|lines| {
                        for mut line in lines {
                            line.id = a.local_id();
                            a.ledger.lines.push(line);
                        }
                        "Counted in this run for this demo session"
                    }))
                } else {
                    self.activity_write(&roster, |db, ledger| {
                        Ok(match count(ledger) {
                            Ok(lines) => {
                                if store::add_lines(db, &lines)? == lines.len() {
                                    Ok("Counted in this run on this device")
                                } else {
                                    Ok("Some events were already counted and were left out")
                                }
                            }
                            Err(why) => Err(why),
                        })
                    })
                }
            }
            Action::AddLine {
                run,
                kind,
                cents,
                item,
                units,
                estimate,
                at,
            } => {
                // Loot was acquired during the run: by default at its end.
                // Money moves now unless the pilot gives a time.
                let at = at.unwrap_or_else(|| match self.state.activity.ledger.run(run) {
                    Some(r) if kind == ar::Kind::Loot => r.ended_at.unwrap_or(now).min(now),
                    _ => now,
                });
                let type_id = if matches!(kind, ar::Kind::Loot | ar::Kind::Sale) {
                    self.fitting_types
                        .as_deref()
                        .and_then(|types| self.resolver.inventory_type(&item, types))
                        .map_or(0, |(id, _)| id)
                } else {
                    0
                };
                let entry = ar::Manual {
                    kind,
                    cents,
                    type_id,
                    units,
                    estimate,
                    at,
                };
                tracing::debug!(kind = kind.key(), "[WALLET] adding a line to a run");
                if demo {
                    let a = &mut self.state.activity;
                    Some(
                        ar::manual_line(&a.ledger, run, &entry, now).map(|mut line| {
                            line.id = a.local_id();
                            a.ledger.lines.push(line);
                            a.line = ar::LineDraft {
                                kind,
                                ..Default::default()
                            };
                            "Line kept for this demo session"
                        }),
                    )
                } else {
                    let outcome = self.activity_write(&roster, |db, ledger| {
                        Ok(match ar::manual_line(ledger, run, &entry, now) {
                            Ok(line) => {
                                store::add_lines(db, &[line])?;
                                Ok("Line saved on this device")
                            }
                            Err(why) => Err(why),
                        })
                    });
                    if matches!(outcome, Some(Ok(_))) {
                        self.state.activity.line = ar::LineDraft {
                            kind,
                            ..Default::default()
                        };
                    }
                    outcome
                }
            }
            Action::RemoveLine(id) => {
                tracing::debug!("[WALLET] removing a line from a run");
                if demo {
                    self.state.activity.ledger.lines.retain(|l| l.id != id);
                    Some(Ok("Line removed from this demo session"))
                } else {
                    self.activity_write(&roster, |db, _| {
                        Ok(if store::remove_line(db, id)? {
                            Ok("Line removed")
                        } else {
                            Err(Refusal::UnknownRun)
                        })
                    })
                }
            }
            Action::LoadStore(corporation) => {
                self.load_store(corporation);
                None
            }
            Action::Quote => {
                self.quote_offers();
                None
            }
        };
        if let Some(outcome) = outcome {
            self.state.activity.notice = Some(match outcome {
                Ok(done) => done,
                Err(why) => why.label(),
            });
            self.state.activity.observed_for = None;
        }
    }

    fn load_store(&mut self, corporation: i64) {
        if corporation <= 0 {
            return;
        }
        let now = self.now();
        self.state.activity.lp.select_store(corporation);
        if self.state.demo {
            let lp = &mut self.state.activity.lp;
            match demo_loyalty(now)
                .stores
                .into_iter()
                .find(|s| s.corporation_id == corporation)
            {
                Some(store) => {
                    lp.store = Some(Arc::new(store));
                    lp.origin = Some(Origin::Demo);
                }
                None => lp.notice = Some("The demo carries no offers for this store"),
            }
            tracing::debug!("[DEMO] loyalty store read from the bundle");
            return;
        }
        let cached = self
            .with_activity_db(|db| store::load_store(db, corporation))
            .and_then(Result::ok)
            .flatten();
        let fresh = cached.as_ref().is_some_and(|s| s.is_fresh(now));
        if let Some(stored) = cached {
            let lp = &mut self.state.activity.lp;
            lp.origin = Some(if fresh {
                Origin::Current {
                    fetched_at: stored.fetched_at,
                }
            } else {
                Origin::OutOfDate {
                    fetched_at: stored.fetched_at,
                }
            });
            lp.store = Some(Arc::new(stored));
        }
        if fresh {
            tracing::debug!("[WALLET] loyalty store read from today's copy");
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            self.state.activity.lp.notice = Some("Offers service unavailable");
            return;
        };
        let esi = backends.esi.clone();
        let wake = self.tx.clone();
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        let task = runtime.spawn(async move {
            let result = get_loyalty_store_offers(&esi, corporation, now)
                .await
                .map_err(|_| "Could not read this loyalty store");
            if let Ok(mut s) = out.lock() {
                *s = Some(result);
            }
            wake.request_repaint();
        });
        self.state.activity.lp.store_job = Some(Job::new(slot, Some(task)));
        tracing::debug!("[WALLET] loyalty store refresh started");
    }

    fn quote_offers(&mut self) {
        let now = self.now();
        let lp = &mut self.state.activity.lp;
        let offers = lp.chosen_offers();
        let types = lp::quote_types(&offers);
        if types.is_empty() {
            lp.notice = Some("Choose offers to compare first");
            return;
        }
        if types.len() > lp::MAX_QUOTE_TYPES {
            lp.notice = Some("A depth quote reads at most 32 market types");
            return;
        }
        let hub = lp.hub;
        if self.state.demo {
            if hub != HUBS[0] {
                lp.notice = Some("The demo carries Jita orders only");
                lp.snapshot = None;
                return;
            }
            let orders = demo_loyalty(now).orders;
            let books = types
                .iter()
                .map(|&kind| {
                    (
                        kind,
                        Book {
                            orders: orders
                                .iter()
                                .filter(|o| o.type_id == kind)
                                .cloned()
                                .collect(),
                            observed_at: now,
                            expires_at: now + 300,
                            pages: 1,
                            expected: 1,
                            issue: None,
                        },
                    )
                })
                .collect();
            lp.snapshot = Some(Arc::new(Snapshot {
                destination: hub.destination,
                books,
            }));
            lp.notice = None;
            tracing::debug!("[DEMO] LP depth quote built from bundled orders");
            return;
        }
        if lp.quote_job.is_some() {
            return;
        }
        if self.basket_client.is_none() {
            self.basket_client = BasketClient::new();
        }
        let (Some(client), Some(runtime)) = (self.basket_client.clone(), self.runtime.as_ref())
        else {
            self.state.activity.lp.notice = Some("Market service unavailable");
            return;
        };
        let graph = self.state.gate_graph();
        let wake = self.tx.clone();
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        let ids: Vec<i64> = types.into_iter().collect();
        let task = runtime.spawn(async move {
            let destination = hub.destination;
            let mut books = client.fetch(destination.region, &ids).await;
            for book in books.values_mut() {
                book.orders = executable_orders(&book.orders, hub, graph.as_deref());
            }
            if let Ok(mut s) = out.lock() {
                *s = Some(Snapshot { destination, books });
            }
            wake.request_repaint();
        });
        let lp = &mut self.state.activity.lp;
        lp.quote_job = Some(Job::new(slot, Some(task)));
        lp.notice = None;
        tracing::debug!("[MARKET] LP depth quote started");
    }

    /// Take finished store and quote requests. A request for a store or hub
    /// that is no longer selected was dropped with it and never lands.
    fn land_lp(&mut self) {
        let demo = self.state.demo;
        let landed = self
            .state
            .activity
            .lp
            .store_job
            .as_ref()
            .and_then(|job| job.take());
        if let Some(result) = landed {
            self.state.activity.lp.store_job = None;
            match result {
                Ok(fresh)
                    if !demo
                        && Some(fresh.corporation_id) == self.state.activity.lp.corporation =>
                {
                    if matches!(
                        self.with_activity_db(|db| store::save_store(db, &fresh)),
                        Some(Err(_))
                    ) {
                        tracing::warn!("[DB] loyalty store copy not stored");
                    }
                    let lp = &mut self.state.activity.lp;
                    lp.origin = Some(Origin::Current {
                        fetched_at: fresh.fetched_at,
                    });
                    let known: std::collections::BTreeSet<i64> =
                        fresh.offers.iter().map(|o| o.offer_id).collect();
                    lp.chosen.retain(|id| known.contains(id));
                    lp.store = Some(Arc::new(fresh));
                    tracing::debug!("[WALLET] loyalty store refreshed");
                }
                Ok(_) => {}
                Err(why) => {
                    self.state.activity.lp.notice = Some(why);
                    tracing::warn!("[WALLET] loyalty store refresh failed");
                }
            }
        }
        let quoted = self
            .state
            .activity
            .lp
            .quote_job
            .as_ref()
            .and_then(|job| job.take());
        if let Some(snapshot) = quoted {
            let lp = &mut self.state.activity.lp;
            lp.quote_job = None;
            if !demo && snapshot.destination == lp.hub.destination {
                lp.snapshot = Some(Arc::new(snapshot));
                tracing::debug!("[MARKET] LP depth quote landed");
            }
        }
    }

    /// Rebuild the events the selected run's pilot could assign: that
    /// pilot's own wallet rows and mining log lines only.
    fn observe_activity(&mut self) {
        let a = &self.state.activity;
        let Some(run) = a.selected.and_then(|id| a.ledger.run(id)) else {
            if !a.observed.is_empty() || a.observed_for.is_some() {
                let a = &mut self.state.activity;
                a.observed.clear();
                a.observed_for = None;
            }
            return;
        };
        let pilot = run.pilot;
        let Some(name) = self
            .state
            .characters
            .iter()
            .find(|c| c.character_id == pilot)
            .map(|c| c.name.clone())
        else {
            return;
        };
        let demo_rows = self
            .demo_bundle
            .as_ref()
            .filter(|_| self.state.demo)
            .and_then(|b| b.character_data(pilot))
            .map(|d| (&d.journal[..], &d.transactions[..]));
        let live_rows = self
            .state
            .wallet
            .as_ready()
            .filter(|_| !self.state.demo && self.state.active_character_id == Some(pilot))
            .map(|w| (&w.journal[..], &w.transactions[..]));
        let rows = demo_rows.or(live_rows);
        let now = self.now();
        let snapshots = self.quote_snapshots();
        let print = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            pilot.hash(&mut h);
            if let Some((journal, transactions)) = rows {
                journal.len().hash(&mut h);
                journal.first().map(|j| j.id).hash(&mut h);
                journal.last().map(|j| j.id).hash(&mut h);
                transactions.len().hash(&mut h);
                transactions.first().map(|t| t.transaction_id).hash(&mut h);
            }
            let logs = &self.state.recent_log_events;
            // Counts every line pushed, so an identical line still rebuilds.
            self.state.daemon_event_count.hash(&mut h);
            logs.len().hash(&mut h);
            logs.last().map(|e| (&e.timestamp, &e.body)).hash(&mut h);
            // A quote that lands, changes or expires rebuilds the estimates.
            for snap in &snapshots {
                (Arc::as_ptr(snap) as usize).hash(&mut h);
                snap.books
                    .keys()
                    .filter(|&&kind| snap.book(snap.destination, kind, now).is_ok())
                    .count()
                    .hash(&mut h);
            }
            h.finish()
        };
        if self.state.activity.observed_for == Some((pilot, print)) {
            return;
        }
        let ordinals = self
            .state
            .activity
            .log_ids
            .align(&self.state.recent_log_events);
        let types = self.fitting_types.clone();
        let resolver = &self.resolver;
        let demo = self.state.demo;
        let prices = &self.state.mining_ore_price_per_unit;
        let ore = |ore: &str| {
            let kind = types
                .as_deref()
                .and_then(|t| resolver.inventory_type(ore, t))
                .map(|(id, _)| id);
            let quote = if demo {
                // The bundled demo quotes, dated at the demo's own moment.
                prices
                    .get(ore)
                    .and_then(|p| isk_cents(*p))
                    .filter(|c| *c > 0)
                    .map(|cents| ar::OreQuote { cents, at: now })
            } else {
                kind.and_then(|kind| ore_quote(&snapshots, kind, now))
            };
            (kind, quote)
        };
        let seen = ar::observe(
            pilot,
            rows,
            &name,
            &self.state.recent_log_events,
            &ordinals,
            &ore,
        );
        let elsewhere = rows.is_none();
        let count = seen.events.len();
        let unreadable = seen.unreadable;
        let a = &mut self.state.activity;
        a.observed = seen.events;
        a.unreadable = unreadable;
        a.observed_for = Some((pilot, print));
        a.wallet_elsewhere = elsewhere;
        tracing::debug!(
            events = count,
            unreadable = unreadable.total(),
            "[WALLET] activity events rebuilt"
        );
    }

    /// Verified order books held now, live only: the LP depth quote and the
    /// Industry basket's.
    fn quote_snapshots(&self) -> Vec<Arc<Snapshot>> {
        if self.state.demo {
            return Vec::new();
        }
        [
            self.state.activity.lp.snapshot.clone(),
            self.state.basket.snapshot.clone(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// What one unit of an ore would sell for now at a verified hub book that
/// is still current, dated when the book was read. `None` without one.
fn ore_quote(snapshots: &[Arc<Snapshot>], kind: i64, now: i64) -> Option<ar::OreQuote> {
    snapshots.iter().find_map(|snap| {
        let book = snap.book(snap.destination, kind, now).ok()?;
        let fill = station_fill_cents(&book.orders, snap.destination.station, kind, 1, true, now)?;
        (fill.filled == 1 && fill.cents > 0).then_some(ar::OreQuote {
            cents: fill.cents,
            at: book.observed_at,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::Backends;
    use super::*;
    use crate::app::activity_returns::{Activity, EventKey, Kind, Run, Source};
    use crate::auth::token_store::TokenStore;
    use crate::esi::client::EsiClient;
    use crate::portraits::PortraitService;
    use crate::storage::{db, repositories};

    const ARIA: i64 = 90_000_001;
    const T0: i64 = 1_795_860_000;

    fn run(pilot: i64) -> Run {
        Run {
            id: 0,
            pilot,
            activity: Activity::CombatDed,
            started_at: T0,
            ended_at: Some(T0 + 3_600),
            prep_secs: 0,
            travel_secs: 0,
            note: String::new(),
        }
    }

    /// A live app over an in-memory database with one pilot. The token
    /// and portrait stores sit in a temporary directory.
    fn live_app() -> (MimirApp, Arc<Mutex<Connection>>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open_in_memory().unwrap();
        let pilot = repositories::CharacterRow {
            character_id: ARIA,
            name: "Live Pilot".into(),
            ..Default::default()
        };
        repositories::upsert_character(&conn, &pilot).unwrap();
        let db = Arc::new(Mutex::new(conn));
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: db.clone(),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let mut app = MimirApp::new(false, Arc::default(), None, Some(backends));
        app.state.daemon_logs_enabled = false;
        app.state.activity.reset();
        app.state.characters = vec![pilot];
        app.state.active_character_id = Some(ARIA);
        (app, db, dir)
    }

    fn act(app: &mut MimirApp, action: Action) {
        app.state.activity.action = Some(action);
        app.drain_activity();
    }

    #[test]
    fn activity_returns_live_runs_persist_and_events_count_once_under_one_lock() {
        let (mut app, db, _dir) = live_app();
        act(&mut app, Action::SaveRun(run(ARIA)));
        assert_eq!(app.state.activity.notice, Some("Run saved on this device"));
        let id = app.state.activity.ledger.runs[0].id;
        assert_eq!(app.state.activity.selected, Some(id));
        let bounty = Observed {
            pilot: ARIA,
            key: EventKey {
                source: Source::Journal,
                id: 41,
            },
            at: T0 + 60,
            kind: Kind::Income,
            part: None,
            cents: 10_000,
            type_id: 0,
            name: String::new(),
            units: 0,
            estimate: None,
            estimated_at: None,
            what: "Bounty",
        };
        app.state.activity.observed = vec![bounty.clone()];
        act(
            &mut app,
            Action::Assign {
                run: id,
                keys: vec![bounty.key],
            },
        );
        assert_eq!(
            app.state.activity.notice,
            Some("Counted in this run on this device")
        );
        // A second click, or a stale copy of the event, counts nothing more.
        app.state.activity.observed = vec![bounty.clone()];
        act(
            &mut app,
            Action::Assign {
                run: id,
                keys: vec![bounty.key],
            },
        );
        assert_eq!(app.state.activity.notice, Some(Refusal::Taken.label()));
        let stored = store::load(&db.lock().unwrap()).unwrap();
        assert_eq!(stored.lines.len(), 1);
        // A storage write that bypasses the check still cannot double count.
        let line = stored.lines[0].clone();
        assert_eq!(store::add_lines(&db.lock().unwrap(), &[line]).unwrap(), 0);

        act(&mut app, Action::DeleteRun(id));
        assert!(store::load(&db.lock().unwrap()).unwrap().runs.is_empty());
        assert_eq!(app.state.activity.selected, None);
    }

    #[test]
    fn activity_returns_demo_runs_and_lp_quotes_stay_in_memory() {
        let mut app = MimirApp::new(true, Arc::default(), None, None);
        assert!(app.backends.is_none());
        app.state.characters = vec![repositories::CharacterRow {
            character_id: ARIA,
            name: "Aria Voss".into(),
            ..Default::default()
        }];
        app.state.active_character_id = Some(ARIA);
        act(&mut app, Action::SaveRun(run(ARIA)));
        assert_eq!(
            app.state.activity.notice,
            Some("Run kept for this demo session")
        );
        let id = app.state.activity.ledger.runs[0].id;
        act(
            &mut app,
            Action::AddLine {
                run: id,
                kind: Kind::Income,
                cents: 50_000,
                item: String::new(),
                units: 0,
                estimate: None,
                at: None,
            },
        );
        assert_eq!(app.state.activity.ledger.lines.len(), 1);
        act(&mut app, Action::LoadStore(1_000_166));
        let lp = &app.state.activity.lp;
        assert_eq!(lp.origin, Some(Origin::Demo));
        assert_eq!(lp.store.as_ref().unwrap().offers.len(), 5);
        assert!(!lp.loading(), "demo never starts a request");
        let offers = app.state.activity.lp.store.as_ref().unwrap().offers.clone();
        for o in &offers {
            assert!(app.state.activity.lp.toggle(o));
        }
        act(&mut app, Action::Quote);
        assert!(app.state.activity.lp.snapshot.is_some());
        assert!(app.basket_client.is_none(), "no market client in demo");
        // Another hub has no bundled orders: nothing is quoted.
        app.state.activity.lp.select_hub(HUBS[1]);
        act(&mut app, Action::Quote);
        assert!(app.state.activity.lp.snapshot.is_none());
        assert_eq!(
            app.state.activity.lp.notice,
            Some("The demo carries Jita orders only")
        );
        // Leaving demo forgets every demo run and store.
        app.state.reset_for_mode_switch();
        assert!(app.state.activity.ledger.runs.is_empty());
        assert!(app.state.activity.lp.store.is_none());
    }

    #[test]
    fn activity_returns_switching_pilot_drops_a_store_request_in_flight() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mut app, _db, _dir) = live_app();
        app.runtime = Some(runtime);
        act(&mut app, Action::LoadStore(1_000_166));
        let job = app
            .state
            .activity
            .lp
            .store_job
            .as_ref()
            .expect("request started");
        let abort = job.task.as_ref().unwrap().abort_handle();
        let slot = job.slot.clone();
        app.state.activity.switch_pilot();
        assert!(app.state.activity.lp.store_job.is_none());
        app.runtime.as_ref().unwrap().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while !abort.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
        // A result that lands now has no job to land in.
        *slot.lock().unwrap() = Some(Err("late"));
        app.drain_activity();
        assert_eq!(app.state.activity.lp.notice, None);
        assert!(app.state.activity.lp.store.is_none());
    }

    fn mined(listener: &str, ts: &str, body: &str) -> crate::daemon::LogEvent {
        crate::daemon::LogEvent {
            source: crate::daemon::LogSource::GameLog,
            kind: crate::daemon::LogEventKind::Mining,
            timestamp: Some(ts.into()),
            listener: Some(listener.into()),
            channel: None,
            speaker: None,
            body: body.into(),
        }
    }

    fn open_run(app: &mut MimirApp, run: i64) {
        app.state.activity.open = true;
        app.state.activity.select(Some(run));
        app.drain_activity();
    }

    #[test]
    fn activity_returns_an_evicted_twin_line_cannot_be_counted_in_a_second_run() {
        let (mut app, db, _dir) = live_app();
        app.state.scout.clock = Some(T0 + 7_200);
        let mining = Run {
            activity: Activity::Mining,
            ..run(ARIA)
        };
        act(&mut app, Action::SaveRun(mining.clone()));
        act(&mut app, Action::SaveRun(mining));
        let (a, b) = (
            app.state.activity.ledger.runs[0].id,
            app.state.activity.ledger.runs[1].id,
        );
        let twin = "You mined 50 units of Veldspar";
        for _ in 0..2 {
            app.state
                .push_log_event(mined("Live Pilot", "2026.11.28 10:00:30", twin));
        }
        open_run(&mut app, a);
        let seen = app.state.activity.observed.clone();
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0].key, seen[1].key);
        let second = seen[1].key;
        act(
            &mut app,
            Action::Assign {
                run: a,
                keys: vec![second],
            },
        );
        assert_eq!(
            app.state.activity.notice,
            Some("Counted in this run on this device")
        );
        // Ninety-nine more lines push the first twin out of the ring.
        for n in 0..99 {
            let ts = format!("2026.11.28 10:01:{:02}", n % 60);
            app.state
                .push_log_event(mined("Other Pilot", &ts, "You mined 9 units of Scordite"));
        }
        app.drain_activity();
        let survivor = app.state.activity.observed.clone();
        assert_eq!(survivor.len(), 1);
        assert_eq!(survivor[0].key, second, "the survivor keeps its identity");
        // It cannot be counted again, in this run or the other.
        app.state.activity.select(Some(b));
        app.drain_activity();
        act(
            &mut app,
            Action::Assign {
                run: b,
                keys: vec![survivor[0].key],
            },
        );
        assert_eq!(app.state.activity.notice, Some(Refusal::Taken.label()));
        // Nor through SQLite directly.
        let stored = store::load(&db.lock().unwrap()).unwrap();
        assert_eq!(stored.lines.len(), 1);
        let mut again = stored.lines[0].clone();
        again.run = b;
        again.id = 0;
        assert_eq!(store::add_lines(&db.lock().unwrap(), &[again]).unwrap(), 0);
    }

    fn railgun_store(fetched_at: i64, expires_at: i64) -> crate::esi::endpoints::LoyaltyStore {
        crate::esi::endpoints::LoyaltyStore {
            corporation_id: 1_000_166,
            offers: vec![crate::esi::models::LoyaltyOffer {
                offer_id: 7,
                type_id: 1_225,
                quantity: 1,
                lp_cost: 1_500,
                isk_cost: 500_000,
                ak_cost: 0,
                required_items: vec![crate::esi::models::LoyaltyRequiredItem {
                    type_id: 2_048,
                    quantity: 2,
                }],
            }],
            rejected: 0,
            fetched_at,
            expires_at,
        }
    }

    fn verdict(app: &MimirApp) -> lp::Verdict {
        let lp = &app.state.activity.lp;
        let offers = lp.chosen_offers();
        let now = app.state.now_utc().timestamp();
        lp::rank(&lp::Inputs {
            offers: &offers,
            snapshot: None,
            destination: lp.hub.destination,
            held: None,
            fees: Default::default(),
            redemptions: 10,
            now,
            offers_expire_at: lp.store.as_ref().map_or(now, |s| s.expires_at),
        })[0]
            .verdict
            .clone()
    }

    #[test]
    fn activity_returns_expired_offers_never_rank_through_a_failed_refresh() {
        let (mut app, db, _dir) = live_app();
        let now = T0 + 7_200;
        app.state.scout.clock = Some(now);
        let expired = lp::Verdict::NotRanked(lp::OFFERS_EXPIRED);
        // A stored copy whose own expiry passed a minute ago.
        store::save_store(&db.lock().unwrap(), &railgun_store(now - 600, now - 60)).unwrap();
        act(&mut app, Action::LoadStore(1_000_166));
        app.state.activity.lp.chosen.insert(7);
        assert_eq!(verdict(&app), expired);
        // The refresh fails (offline): the old copy stays shown, unranked.
        let failed = Arc::new(Mutex::new(Some(Err("Could not read this loyalty store"))));
        app.state.activity.lp.store_job = Some(Job::new(failed, None));
        app.drain_activity();
        assert_eq!(
            app.state.activity.lp.notice,
            Some("Could not read this loyalty store")
        );
        assert!(app.state.activity.lp.store.is_some());
        assert_eq!(verdict(&app), expired);
        // A fresh fetch whose response expires in five minutes recovers.
        let fresh = Arc::new(Mutex::new(Some(Ok(railgun_store(now, now + 300)))));
        app.state.activity.lp.store_job = Some(Job::new(fresh, None));
        app.drain_activity();
        assert_eq!(
            app.state.activity.lp.origin,
            Some(Origin::Current { fetched_at: now })
        );
        assert_eq!(verdict(&app), lp::Verdict::NotRanked("No market quote yet"));
        // It expires while the view stays open, with no reload at all.
        app.state.scout.clock = Some(now + 300);
        assert_eq!(verdict(&app), expired);
        let kept = store::load_store(&db.lock().unwrap(), 1_000_166)
            .unwrap()
            .unwrap();
        assert_eq!(
            kept.expires_at,
            now + 300,
            "the response's own expiry is kept"
        );
    }

    fn coverage(
        owner: i64,
        status: crate::storage::coverage::Status,
        now: i64,
    ) -> crate::storage::coverage::Record {
        crate::storage::coverage::Record {
            owner,
            source: crate::storage::coverage::Source::Assets,
            status,
            requested_at: now - 120,
            completed_at: now - 60,
            observed_at: Some(now - 60),
            expires_at: Some(now + 3_600),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        }
    }

    #[test]
    fn activity_returns_trade_in_stock_follows_pilot_hub_and_current_assets_only() {
        use crate::pantry::indexer::StockKey;
        use crate::storage::coverage::{Source as Covered, Status};
        let (mut app, _db, _dir) = live_app();
        let now = T0 + 7_200;
        app.state.scout.clock = Some(now);
        app.state.coverage.clock = Some(now);
        let lp = &mut app.state.activity.lp;
        lp.corporation = Some(1_000_166);
        lp.store = Some(Arc::new(railgun_store(now, now + 300)));
        lp.chosen.insert(7);
        let mut pantry = crate::pantry::PantrySnapshot::default();
        pantry.observed.insert(ARIA, now - 60);
        for (hub, units) in [(HUBS[0], 10), (HUBS[1], 3)] {
            pantry.station_stock.units.insert(
                StockKey {
                    kind: 2_048,
                    owner: ARIA,
                    station: hub.destination.station,
                },
                units,
            );
        }
        app.state.pantry = crate::app::state::LoadState::Ready(pantry);
        app.state.station_ledger = Some(Vec::new());
        app.state.coverage.records.insert(
            (ARIA, Covered::Assets),
            coverage(ARIA, Status::Complete, now),
        );
        // The activity details stay collapsed: stock is read regardless.
        assert!(!app.state.activity.open);
        app.drain_activity();
        let held = |app: &MimirApp| {
            app.state
                .activity
                .lp
                .held_for(Some(ARIA))
                .map(|h| h.get(&2_048).copied())
        };
        assert_eq!(held(&app), Ok(Some(10)));
        // Another hub: the old stock is never used for it.
        app.state.activity.lp.select_hub(HUBS[1]);
        assert!(held(&app).is_err());
        app.drain_activity();
        assert_eq!(held(&app), Ok(Some(3)));
        // Another pilot's view of the same stock does not carry over.
        assert!(app.state.activity.lp.held_for(Some(ARIA + 1)).is_err());
        // Assets that are not current establish nothing.
        for status in [Status::Revoked, Status::Stale, Status::Partial] {
            app.state
                .coverage
                .records
                .insert((ARIA, Covered::Assets), coverage(ARIA, status, now));
            app.drain_activity();
            assert_eq!(
                held(&app),
                Err("Assets not current for this pilot"),
                "{status:?}"
            );
        }
        let mut expired = coverage(ARIA, Status::Complete, now);
        expired.expires_at = Some(now);
        app.state
            .coverage
            .records
            .insert((ARIA, Covered::Assets), expired);
        app.drain_activity();
        assert!(held(&app).is_err(), "expired");
        app.state.coverage.records.insert(
            (ARIA, Covered::Assets),
            coverage(ARIA, Status::Complete, now),
        );
        app.state.offline = true;
        app.drain_activity();
        assert!(held(&app).is_err(), "offline");
        app.state.offline = false;
        // A refresh in flight: even a complete record is not current yet.
        let mut lapsed = coverage(ARIA, Status::Complete, now);
        lapsed.expires_at = Some(now - 1);
        app.state
            .coverage
            .records
            .insert((ARIA, Covered::Assets), lapsed);
        let _pending = app
            .state
            .coverage
            .begin(ARIA, Covered::Assets, now, 1)
            .unwrap();
        app.state.coverage.records.insert(
            (ARIA, Covered::Assets),
            coverage(ARIA, Status::Complete, now),
        );
        app.drain_activity();
        assert!(held(&app).is_err(), "pending");
        app.state.coverage.cancel();
        app.drain_activity();
        assert_eq!(held(&app), Ok(Some(3)));
        // Fees: worst case unless skills are current, and always labelled.
        assert_eq!(app.state.lp_fees().1, lp::FeeBasis::WorstCase);
        assert_eq!(app.state.lp_fees().0.accounting_level, 0);
        let mut skills = coverage(ARIA, Status::Complete, now);
        skills.source = Covered::Skills;
        app.state
            .coverage
            .records
            .insert((ARIA, Covered::Skills), skills);
        assert_eq!(app.state.lp_fees().1, lp::FeeBasis::Skills);
        app.state.basket.override_skills = true;
        assert_eq!(app.state.lp_fees().1, lp::FeeBasis::SetByHand);
    }

    #[test]
    fn activity_returns_a_store_whose_balance_is_gone_is_forgotten() {
        use crate::esi::models::LoyaltyPointItem;
        let (mut app, _db, _dir) = live_app();
        let wallet = |points| crate::app::state::WalletData {
            loyalty: vec![LoyaltyPointItem {
                corporation_id: 1_000_166,
                loyalty_points: points,
            }],
            ..Default::default()
        };
        app.state.wallet = crate::app::state::LoadState::Ready(wallet(15_000));
        app.state.activity.lp.corporation = Some(1_000_166);
        app.state.activity.lp.chosen.insert(7);
        app.drain_activity();
        assert_eq!(app.state.activity.lp.corporation, Some(1_000_166));
        // The balance is spent to zero, then the issuer is gone entirely.
        for wallet in [wallet(0), Default::default()] {
            app.state.activity.lp.corporation = Some(1_000_166);
            app.state.wallet = crate::app::state::LoadState::Ready(wallet);
            app.drain_activity();
            let lp = &app.state.activity.lp;
            assert_eq!(lp.corporation, None);
            assert!(lp.chosen.is_empty());
            assert_eq!(
                lp.notice,
                Some("That store's LP balance is gone · choose a store")
            );
        }
    }

    #[test]
    fn activity_returns_ore_estimates_use_dated_verified_quotes_and_keep_their_time() {
        let (mut app, _db, _dir) = live_app();
        let now = T0 + 7_200;
        app.state.scout.clock = Some(now);
        app.fitting_types = Some(Arc::new(
            crate::names::fitting_types::FittingTypes::load_bundled().unwrap(),
        ));
        act(
            &mut app,
            Action::SaveRun(Run {
                activity: Activity::Mining,
                ..run(ARIA)
            }),
        );
        let id = app.state.activity.ledger.runs[0].id;
        app.state.push_log_event(mined(
            "Live Pilot",
            "2026.11.28 10:00:30",
            "You mined 100 units of Veldspar",
        ));
        // The demo-only price map is never read in live mode.
        app.state
            .mining_ore_price_per_unit
            .insert("Veldspar".into(), 99.0);
        let quote = |price: f64, observed_at: i64| {
            let hub = HUBS[0].destination;
            Arc::new(Snapshot {
                destination: hub,
                books: [(
                    1_230,
                    Book {
                        orders: vec![crate::esi::models::RegionalOrder {
                            order_id: 1,
                            type_id: 1_230,
                            location_id: hub.station,
                            price,
                            volume_remain: 1_000,
                            volume_total: 1_000,
                            min_volume: 1,
                            is_buy_order: true,
                            issued: "2026-11-28T09:00:00Z".into(),
                            duration: 90,
                            range: "station".into(),
                            ..Default::default()
                        }],
                        observed_at,
                        expires_at: observed_at + 300,
                        pages: 1,
                        expected: 1,
                        issue: None,
                    },
                )]
                .into(),
            })
        };
        open_run(&mut app, id);
        let estimate = |app: &MimirApp| {
            let e = &app.state.activity.observed[0];
            (e.estimate, e.estimated_at)
        };
        assert_eq!(estimate(&app), (None, None), "no verified quote yet");
        app.state.activity.lp.snapshot = Some(quote(15.0, now - 30));
        app.drain_activity();
        assert_eq!(estimate(&app), (Some(1_500), Some(now - 30)));
        // Counted later, the line keeps the quote's time, not the click's.
        app.state.scout.clock = Some(now + 200);
        let key = app.state.activity.observed[0].key;
        act(
            &mut app,
            Action::Assign {
                run: id,
                keys: vec![key],
            },
        );
        let line = app.state.activity.ledger.lines[0].clone();
        assert_eq!(
            (line.estimate, line.estimated_at),
            (Some(1_500), Some(now - 30))
        );
        act(&mut app, Action::RemoveLine(line.id));
        // The quote expires: the same log row is no longer priced.
        app.state.scout.clock = Some(now + 270);
        app.drain_activity();
        assert_eq!(estimate(&app), (None, None));
        // A refreshed quote prices it again, dated when it was read.
        app.state.activity.lp.snapshot = Some(quote(16.0, now + 260));
        app.drain_activity();
        assert_eq!(estimate(&app), (Some(1_600), Some(now + 260)));
        assert_eq!(app.state.recent_log_events.len(), 1, "log rows unchanged");
    }
}
