//! Activity returns actions (#701). Live mode reads and writes only the
//! activity tables and the loyalty store cache, and checks every change
//! against what storage holds under one lock. Demo mode keeps runs in
//! memory and reads the bundled store and order books: it never opens the
//! database or the network. Nothing is counted in a run without the
//! pilot's explicit action.
use std::collections::BTreeMap;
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
    industry_dag::make_vs_buy::basket::Snapshot,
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
        if let Some(action) = self.state.activity.action.take() {
            self.apply_activity(action);
        }
        if self.state.activity.open {
            self.observe_activity();
            if !self.state.activity.lp.chosen.is_empty() {
                self.state.activity.lp.held = self.lp_held();
            }
        }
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
            Action::Assign { run, keys } => {
                let events: Vec<Observed> = self
                    .state
                    .activity
                    .observed
                    .iter()
                    .filter(|e| keys.contains(&e.key))
                    .cloned()
                    .collect();
                tracing::debug!(events = events.len(), "[WALLET] counting events in a run");
                let count = |ledger: &Ledger| -> Result<Vec<Line>, Refusal> {
                    let mut fresh = ledger.clone();
                    let mut lines = Vec::new();
                    let mut refused = None;
                    for e in &events {
                        match ar::assign(&fresh, e, run, now) {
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
            } => {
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
                    at: now,
                };
                tracing::debug!(kind = kind.key(), "[WALLET] adding a line to a run");
                if demo {
                    let a = &mut self.state.activity;
                    Some(ar::manual_line(&a.ledger, run, &entry).map(|mut line| {
                        line.id = a.local_id();
                        a.ledger.lines.push(line);
                        a.line = ar::LineDraft {
                            kind,
                            ..Default::default()
                        };
                        "Line kept for this demo session"
                    }))
                } else {
                    let outcome = self.activity_write(&roster, |db, ledger| {
                        Ok(match ar::manual_line(ledger, run, &entry) {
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
        let logs = &self.state.recent_log_events;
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
            logs.len().hash(&mut h);
            logs.last().map(|e| (&e.timestamp, &e.body)).hash(&mut h);
            h.finish()
        };
        if a.observed_for == Some((pilot, print)) {
            return;
        }
        let mut seen: Vec<Observed> = Vec::new();
        if let Some((journal, transactions)) = rows {
            seen.extend(journal.iter().filter_map(|j| ar::from_journal(pilot, j)));
            seen.extend(
                transactions
                    .iter()
                    .filter_map(|t| ar::from_transaction(pilot, t)),
            );
        }
        let types = self.fitting_types.clone();
        let resolver = &self.resolver;
        let prices = &self.state.mining_ore_price_per_unit;
        let ore = |ore: &str| {
            let kind = types
                .as_deref()
                .and_then(|t| resolver.inventory_type(ore, t))
                .map(|(id, _)| id);
            let estimate = prices
                .get(ore)
                .and_then(|p| isk_cents(*p))
                .filter(|c| *c > 0);
            (kind, estimate)
        };
        seen.extend(ar::from_mining_log(pilot, &name, logs, &ore));
        let elsewhere = rows.is_none();
        let count = seen.len();
        let a = &mut self.state.activity;
        a.observed = seen;
        a.observed_for = Some((pilot, print));
        a.wallet_elsewhere = elsewhere;
        tracing::debug!(events = count, "[WALLET] activity events rebuilt");
    }

    /// Units the active pilot holds at the chosen hub for the chosen offers'
    /// trade-ins, when the pantry can vouch for them.
    fn lp_held(&self) -> Option<BTreeMap<i64, i64>> {
        let pilot = self.state.active_character_id?;
        let pantry = self.state.pantry.as_ready()?;
        let lp = &self.state.activity.lp;
        let kinds = lp
            .chosen_offers()
            .iter()
            .flat_map(|o| o.required_items.iter().map(|i| i.type_id))
            .collect();
        lp::held_at(
            pantry,
            pilot,
            lp.hub.destination.station,
            &kinds,
            self.now(),
        )
    }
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
}
