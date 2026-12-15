//! Doctrine self-check plumbing (#696). A check reads only what is already
//! on this machine. Reading from EVE is its own explicit action. Demo mode
//! reads the bundled pilots and never opens the database or the keyring.
use super::MimirApp;
use crate::{
    app::{
        doctrine_check::{audit, Action, Secret, Slot},
        fit_training::PilotSnapshot,
    },
    esi::endpoints,
    storage::coverage::Source,
};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tracing::instrument::WithSubscriber;

/// Where the seed behind reply keys is kept once a pilot has opted in. The
/// seed derives the reply key of every plan, so it is never written to the
/// database or to a file, and never logged.
const SEED_SERVICE: &str = "com.infiquetra.vardis.doctrine";
const SEED_ACCOUNT: &str = "reply-key-seed";
const NO_RULES: &str = "Fitting rules are unavailable";

fn decode(text: &str) -> Option<[u8; 32]> {
    let mut bytes = [0_u8; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

fn encode(seed: &[u8; 32]) -> String {
    seed.iter().map(|b| format!("{b:02x}")).collect()
}

fn stored_seed() -> Option<[u8; 32]> {
    let entry = crate::auth::keyring_entry(SEED_SERVICE, SEED_ACCOUNT).ok()?;
    entry.get_password().ok().as_deref().and_then(decode)
}

fn store_seed(seed: &[u8; 32]) -> bool {
    crate::auth::keyring_entry(SEED_SERVICE, SEED_ACCOUNT)
        .and_then(|entry| entry.set_password(&encode(seed)))
        .is_ok()
}

impl MimirApp {
    pub(super) fn drain_doctrine_check(&mut self) {
        let action = self.state.doctrine.action.take();
        let doctrine = &self.state.doctrine;
        // A loaded pack is kept true to its evidence even while its panel
        // is closed: other views show counts from it.
        if action.is_none() && doctrine.pending.is_none() && doctrine.pack.is_none() {
            return;
        }
        let loaded = doctrine.pack.is_some();
        let types = self.fitting_types.clone();
        match action {
            Some(Action::Clear) => self.state.doctrine.clear(),
            Some(Action::Pin) => {
                let organizer = &mut self.state.doctrine.organizer;
                organizer.notice = Some(match types.as_deref().map(|t| organizer.pin(t)) {
                    None => NO_RULES.into(),
                    Some(Ok(0)) => "Revision pinned".into(),
                    Some(Ok(1)) => "Revision pinned · 1 earlier reply no longer applies".into(),
                    Some(Ok(n)) => {
                        format!("Revision pinned · {n} earlier replies no longer apply")
                    }
                    Some(Err(reason)) => reason.message(),
                });
            }
            Some(Action::Check) => match types.as_deref().map(|t| self.state.doctrine.import(t)) {
                None => self.state.doctrine.notice = Some(NO_RULES.into()),
                Some(Err(reason)) => self.state.doctrine.notice = Some(reason.message()),
                Some(Ok(())) => self.use_local_doctrine_evidence(),
            },
            // Demo mode never writes to disk.
            Some(Action::SavePlan) => {
                let organizer = &mut self.state.doctrine.organizer;
                organizer.notice = Some(match organizer.tally.plan() {
                    _ if self.state.demo => "Demo mode does not write files".into(),
                    None => "Pin a doctrine revision first".into(),
                    Some(plan) => {
                        let folder = crate::storage::db::app_data_dir().join("doctrine-plans");
                        match crate::app::doctrine_check::save_plan(&folder, plan) {
                            Ok(name) => format!("Plan file saved · doctrine-plans/{name}"),
                            Err(reason) => reason.into(),
                        }
                    }
                });
            }
            Some(Action::Recheck) if loaded => self.use_local_doctrine_evidence(),
            Some(Action::Refresh) if loaded => self.refresh_doctrine_pilots(),
            Some(Action::Shared) => self.keep_doctrine_seed(),
            Some(Action::Recheck | Action::Refresh) | None => {}
        }
        let landed = self
            .state
            .doctrine
            .pending
            .as_ref()
            .and_then(|slot| slot.lock().ok()?.take());
        if let Some(pilots) = landed {
            let now = self.state.now_utc().timestamp();
            let doctrine = &mut self.state.doctrine;
            doctrine.pending = None;
            doctrine.loading = false;
            doctrine.audit = None;
            if !self.state.demo {
                tracing::debug!("[FITTING] doctrine pilots read count={}", pilots.len());
                doctrine.pilots = pilots;
                doctrine.pilots_at = now;
            }
        }
        let doctrine = &self.state.doctrine;
        if doctrine.pack.is_none() || doctrine.loading {
            return;
        }
        self.ensure_doctrine_secret();
        // Recompute whenever the cached result stops matching the linked
        // pilots, fresh reads, stock and reservations it was made from.
        if self.state.doctrine_current().is_none() {
            self.recompute_doctrine();
        }
    }

    /// Check and Recheck use only what is already on this machine: fresh
    /// local skill and stock reads, and the last queue read while recent.
    /// Nothing here reaches the network, online or offline.
    fn use_local_doctrine_evidence(&mut self) {
        let now = self.state.now_utc().timestamp();
        let ids: Vec<i64> = self
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        let offline = self.state.offline;
        let doctrine = &mut self.state.doctrine;
        doctrine.audit = None;
        if !self.state.demo {
            doctrine.notice =
                offline.then(|| "Offline · checked against what is already on this machine".into());
            tracing::debug!("[FITTING] doctrine self-check uses local evidence");
            return;
        }
        doctrine.pilots.clear();
        doctrine.pilots_at = now;
        if let Some(bundle) = &self.demo_bundle {
            for id in ids {
                if let Some(data) = bundle.character_data(id) {
                    doctrine.pilots.insert(
                        id,
                        PilotSnapshot {
                            skills: Some(data.skills.clone()),
                            queue: Some(data.queue.clone()),
                            attributes: data
                                .detail
                                .as_ref()
                                .and_then(|d| d.attributes.as_ref().ok().cloned()),
                        },
                    );
                }
            }
        }
        tracing::debug!("[DEMO] doctrine self-check uses bundled pilots");
    }

    /// The one path that reads from EVE, and only when the pilot asks:
    /// skill sheets and stock through the shared coverage reads, plus each
    /// pilot's queue and attributes. Offline it is declined with a notice
    /// and the local result stays as it is.
    fn refresh_doctrine_pilots(&mut self) {
        let doctrine = &mut self.state.doctrine;
        if self.state.demo {
            doctrine.notice = Some("Demo pilots are bundled · nothing to refresh".into());
            return;
        }
        if self.state.offline || self.backends.is_none() || self.runtime.is_none() {
            doctrine.notice =
                Some("Offline · cannot refresh from EVE. Showing what is already here.".into());
            return;
        }
        doctrine.notice = None;
        let ids: Vec<i64> = self
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        for &id in &ids {
            self.schedule_read(id, Source::Skills);
            self.schedule_read(id, Source::Assets);
        }
        let (Some(backends), Some(runtime)) = (&self.backends, &self.runtime) else {
            return;
        };
        let slot: Slot = Arc::new(Mutex::new(None));
        let doctrine = &mut self.state.doctrine;
        doctrine.pending = Some(slot.clone());
        doctrine.loading = true;
        let tx = self.tx.clone();
        let esi = backends.esi.clone();
        tracing::debug!("[FITTING] refreshing doctrine pilots count={}", ids.len());
        runtime.spawn(async move {
            let mut pilots = BTreeMap::new();
            for id in ids {
                // The shared client traces endpoint paths, which include the
                // character number. Keep this read count-only in the log.
                let data = async {
                    PilotSnapshot {
                        // Skills arrive through the coverage grant checks.
                        skills: None,
                        queue: endpoints::get_skill_queue(&esi, id).await.ok(),
                        attributes: endpoints::get_attributes(&esi, id).await.ok(),
                    }
                }
                .with_subscriber(tracing::subscriber::NoSubscriber::default())
                .await;
                pilots.insert(id, data);
            }
            // A cleared or restarted check dropped its side of the slot.
            if let Ok(mut landed) = slot.lock() {
                *landed = Some(pilots);
            }
            tx.request_repaint();
        });
    }

    fn recompute_doctrine(&mut self) {
        let Some(pack) = self.state.doctrine.pack.clone() else {
            return;
        };
        let (Some(types), Some(dogma)) = (self.fitting_types.clone(), self.dogma_catalogue.clone())
        else {
            self.state.doctrine.notice = Some(NO_RULES.into());
            return;
        };
        let result = audit(
            &self.state,
            &pack,
            &self.sde,
            &dogma,
            &types,
            &self.resolver,
        );
        let doctrine = &mut self.state.doctrine;
        if doctrine
            .selected
            .is_none_or(|key| !result.cells.contains_key(&key))
        {
            doctrine.selected = result.cells.keys().next().copied();
        }
        if doctrine.notice.as_deref() == Some(NO_RULES) {
            doctrine.notice = None;
        }
        doctrine.audit = Some(Arc::new(result));
    }

    /// Demo mode uses a fixed in-memory seed. Live mode uses the seed the
    /// pilot kept in the system keyring when they last opted in. Without
    /// one it makes a random seed that exists only in memory: checking a
    /// pack and reading a preview store nothing anywhere.
    fn ensure_doctrine_secret(&mut self) {
        let demo = self.state.demo;
        let doctrine = &mut self.state.doctrine;
        if doctrine.secret.is_some() {
            return;
        }
        if demo {
            let seed = Sha256::digest(b"vardis demo doctrine reply secret");
            doctrine.secret = Some(Secret::new(seed.into()));
            return;
        }
        if let Some(seed) = stored_seed() {
            doctrine.secret = Some(Secret::new(seed));
            doctrine.secret_kept = true;
            return;
        }
        let mut seed = [0_u8; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        doctrine.secret = Some(Secret::new(seed));
        doctrine.secret_kept = false;
        tracing::debug!("[FITTING] reply key seed created in memory only");
    }

    /// The pilot read the preview, ticked the consent box and copied a
    /// reply. Their reply key now has to stay the same across restarts, so
    /// the seed goes into the system keyring, and nowhere else. If the
    /// keyring refuses, the seed stays in memory and the pilot is told.
    fn keep_doctrine_seed(&mut self) {
        let demo = self.state.demo;
        let doctrine = &mut self.state.doctrine;
        let Some(secret) = doctrine.secret else {
            return;
        };
        if demo || doctrine.secret_kept || !doctrine.reply.consent {
            return;
        }
        if store_seed(&secret.0) {
            doctrine.secret_kept = true;
            tracing::debug!("[FITTING] reply key seed kept in the system keyring");
        } else {
            tracing::warn!("[FITTING] system keyring refused the reply key seed");
            doctrine.notice = Some(
                "Reply key could not be kept in the system keyring · a reply sent after a restart counts as a new responder"
                    .into(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{
            doctrine_check::{Skills, Staging, Stock, EXAMPLE_PACK},
            shell::Backends,
            state::LoadState,
        },
        auth::token_store::TokenStore,
        fitting::doctrine::{response_key, ReadinessTier, Tally},
        pantry::{
            indexer::{PantryItem, StockKey},
            readiness::{Reservation, StationPlan},
            PantrySnapshot,
        },
        portraits::PortraitService,
        storage::{
            coverage::{Record, Status},
            db,
            repositories::CharacterRow,
        },
        EsiClient,
    };

    const PILOT: i64 = 9_100_001;
    const JITA: i64 = 60003760;

    /// A live app over a database file in `dir`, with one linked pilot and
    /// a runtime that is never driven: a spawned read stays queued. The
    /// client points at a local port nothing listens on, so no test here
    /// can reach EVE even if a read were ever driven.
    fn live(dir: &std::path::Path) -> MimirApp {
        let services = Backends {
            db: Arc::new(Mutex::new(db::open_db(&dir.join("vardis.db")).unwrap())),
            jwt_verifier: None,
            esi: Arc::new(EsiClient::with_http(
                reqwest::Client::new(),
                "http://127.0.0.1:1".into(),
            )),
            token_store: Arc::new(TokenStore::file_only(dir.join("tokens.json"))),
            portraits: Arc::new(PortraitService::new(dir.into())),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app = MimirApp::new(false, Arc::default(), Some(runtime), Some(services));
        app.fitting_types = crate::names::FittingTypes::shared_bundled();
        app.dogma_catalogue = crate::fitting::dogma_catalogue::shared_bundled_dogma();
        app.state.characters.push(CharacterRow {
            character_id: PILOT,
            name: "Seed Canary".into(),
            is_active: true,
            ..Default::default()
        });
        app.state.active_character_id = Some(PILOT);
        app
    }

    fn check(app: &mut MimirApp) {
        app.state.doctrine.open = true;
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
    }

    fn keyring_seed() -> Option<String> {
        crate::auth::keyring_entry(SEED_SERVICE, SEED_ACCOUNT)
            .unwrap()
            .get_password()
            .ok()
    }

    /// Every byte the database has put on disk, after a full checkpoint.
    fn disk(app: &MimirApp, dir: &std::path::Path) -> Vec<u8> {
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let mut bytes = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                bytes.extend(std::fs::read(path).unwrap());
            }
        }
        bytes
    }

    fn holds(bytes: &[u8], needle: &[u8]) -> bool {
        bytes.windows(needle.len()).any(|window| window == needle)
    }

    fn demo() -> MimirApp {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(vec![])), None, None);
        app.fitting_types = crate::names::FittingTypes::shared_bundled();
        app.dogma_catalogue = crate::fitting::dogma_catalogue::shared_bundled_dogma();
        app
    }

    #[test]
    fn fleet_fit_check_waits_for_fitting_rules_then_completes() {
        let mut app = demo();
        let rules = app.dogma_catalogue.take();
        app.state.doctrine.open = true;
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
        assert!(app.state.doctrine.pack.is_some() && app.state.doctrine.audit.is_none());
        assert_eq!(app.state.doctrine.notice.as_deref(), Some(NO_RULES));
        app.dogma_catalogue = rules;
        app.drain_doctrine_check();
        assert!(app.state.doctrine.current().is_some());
        assert_eq!(app.state.doctrine.notice, None);
    }

    #[test]
    fn fleet_fit_check_demo_one_click_audits_every_linked_pilot_offline() {
        let mut app = demo();
        assert!(app.backends.is_none(), "demo never opens storage");
        let ids: Vec<i64> = app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        assert_eq!(ids.len(), 2);
        app.state.doctrine.open = true;
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        assert!(app.has_pending_work());
        app.drain_doctrine_check();
        assert!(!app.has_pending_work());
        let doctrine = &app.state.doctrine;
        let (pack, result) = doctrine.current().expect("one drain completes the check");
        assert_eq!(pack.roles.len(), 2);
        assert_eq!(result.pilots, ids);
        assert!(matches!(result.staging, Staging::Named(_)));
        // The first demo pilot holds a bare Rifter at the staging station.
        let tackle = result.cell(0, ids[0]).unwrap();
        assert!(matches!(
            &tackle.fits[0].stock,
            Stock::Missing { multibuy, units: 1, .. } if multibuy == "Damage Control II x1"
        ));
        let scout = result.cell(1, ids[0]).unwrap().chosen();
        assert!(matches!(scout.stock, Stock::Ready { .. }));
        // The second keeps its Rifter elsewhere.
        let away = result.cell(1, ids[1]).unwrap().chosen();
        assert!(matches!(
            &away.stock,
            Stock::Missing { multibuy, .. } if multibuy == "Rifter x1"
        ));
        // The bundled demo queues ended before the demo clock, so the
        // training estimate declines to guess and no tier is claimed.
        assert_eq!(
            scout.skills,
            Skills::Unknown("Queue dates are out of date. Refresh pilot skills.".into())
        );
        assert_eq!(result.best_tier(1), None);
        assert_eq!(doctrine.selected, Some((0, ids[0])));
        let now = app.state.now_utc().timestamp();
        app.state.doctrine.reply.role = Some("Scout".into());
        assert!(app.state.doctrine_reply().is_none());

        // With an empty queue the same pilots get a dated skill gap, and
        // the reply names the role and one tier, never a pilot.
        for pilot in app.state.doctrine.pilots.values_mut() {
            pilot.queue = Some(vec![]);
        }
        app.state.doctrine.audit = None;
        app.drain_doctrine_check();
        let token = app.state.doctrine_reply().unwrap();
        assert_eq!(token.readiness_tier, ReadinessTier::SkillGap);
        assert_eq!(Some(token.readiness_tier), result_tier(&app, 1));
        let text = token.render();
        for pilot in &app.state.characters {
            assert!(!text.contains(&pilot.name));
            assert!(!text.contains(&pilot.character_id.to_string()));
        }
        // The organizer side counts it once.
        app.state.doctrine.organizer.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Pin);
        app.drain_doctrine_check();
        let organizer = &mut app.state.doctrine.organizer;
        assert_eq!(organizer.notice.as_deref(), Some("Revision pinned"));
        organizer.reply.clone_from(&text);
        organizer.add_reply(now);
        organizer.reply = text;
        organizer.add_reply(now);
        assert_eq!(
            organizer.notice.as_deref(),
            Some("Reply already counted. Nothing was added.")
        );
        let seats = organizer.tally.seats(now);
        assert_eq!(seats[1].ready + seats[1].preparing, 1);
        assert_eq!(seats[0].vacant, 3);
        // Opting in while in demo mode keeps nothing in the keyring.
        app.state.doctrine.reply.consent = true;
        app.state.doctrine.action = Some(Action::Shared);
        app.drain_doctrine_check();
        assert!(!app.state.doctrine.secret_kept);
        assert_eq!(keyring_seed(), None);
        // Neither does asking demo mode to refresh from EVE.
        app.state.doctrine.action = Some(Action::Refresh);
        app.drain_doctrine_check();
        assert!(!app.state.doctrine.loading && app.state.doctrine.pending.is_none());
        assert_eq!(
            app.state.doctrine.notice.as_deref(),
            Some("Demo pilots are bundled · nothing to refresh")
        );
    }

    #[test]
    fn fleet_fit_check_reply_seed_stays_out_of_the_database_until_opt_in_keeps_it_in_the_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = live(dir.path());
        check(&mut app);
        let doctrine = &app.state.doctrine;
        assert!(doctrine.pack.is_some() && doctrine.current().is_some());
        let seed = doctrine.secret.expect("a check makes a seed in memory").0;
        assert!(!doctrine.secret_kept);
        let text = encode(&seed);
        // Before opt-in: nothing in the keyring, nothing in the database.
        assert_eq!(keyring_seed(), None);
        let clean = |app: &MimirApp| {
            let bytes = disk(app, dir.path());
            assert!(bytes.len() > 4_096, "the database file was read");
            assert!(!holds(&bytes, text.as_bytes()) && !holds(&bytes, &seed));
            assert!(!holds(&bytes, b"doctrine_reply"));
            let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
            let settings: i64 = conn
                .query_row(
                    "SELECT count(*) FROM app_settings WHERE key LIKE '%doctrine%' OR value = ?1",
                    [&text],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(settings, 0);
        };
        clean(&app);
        // Reading the preview is not opting in, and neither is a copy
        // signal that arrives without the consent box ticked.
        app.state.doctrine.reply.withdraw = true;
        let previewed = app
            .state
            .doctrine_reply()
            .expect("withdrawing needs no tier");
        let plan = app.state.doctrine.pack.clone().unwrap();
        assert_eq!(previewed.response_key, response_key(&seed, &plan.revision));
        app.state.doctrine.action = Some(Action::Shared);
        app.drain_doctrine_check();
        assert!(!app.state.doctrine.secret_kept);
        assert_eq!(keyring_seed(), None);
        clean(&app);

        // Opt-in: the seed goes into the keyring, and still not to disk.
        app.state.doctrine.reply.consent = true;
        app.state.doctrine.action = Some(Action::Shared);
        app.drain_doctrine_check();
        assert!(app.state.doctrine.secret_kept);
        assert_eq!(keyring_seed(), Some(text.clone()));
        assert_eq!(app.state.doctrine.notice, None);
        clean(&app);
        // Clearing the pack and leaving for demo mode write nothing either.
        app.state.doctrine.action = Some(Action::Clear);
        app.drain_doctrine_check();
        assert_eq!(app.state.doctrine.secret.map(|s| s.0), Some(seed));
        clean(&app);

        // The next session reads the kept seed back: same reply key.
        let next = tempfile::tempdir().unwrap();
        let mut again = live(next.path());
        check(&mut again);
        assert_eq!(again.state.doctrine.secret.map(|s| s.0), Some(seed));
        assert!(again.state.doctrine.secret_kept);
        let bytes = disk(&again, next.path());
        assert!(!holds(&bytes, text.as_bytes()) && !holds(&bytes, &seed));
    }

    fn fresh(source: Source, now: i64) -> Record {
        Record {
            owner: PILOT,
            source,
            status: Status::Complete,
            requested_at: now - 30,
            completed_at: now - 30,
            observed_at: Some(now - 30),
            expires_at: Some(now + 600),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        }
    }

    fn stocked(app: &mut MimirApp, now: i64) {
        let rifter = PantryItem {
            character_id: PILOT,
            item_id: 1,
            type_id: 587,
            location_id: JITA,
            quantity: 1,
            location_type: "station".into(),
            location_flag: "Hangar".into(),
            ..Default::default()
        };
        let mut stock = PantrySnapshot::new(vec![rifter], vec![]);
        stock.observed.insert(PILOT, now - 30);
        app.state.pantry = LoadState::Ready(stock);
        app.state.station_ledger = Some(Vec::new());
        app.resolver.insert_with_category(
            JITA,
            "Jita IV - Moon 4 - Caldari Navy Assembly Plant".into(),
            "station".into(),
        );
        let held = fresh(Source::Assets, now);
        app.state
            .coverage
            .records
            .insert((PILOT, Source::Assets), held);
    }

    #[test]
    fn fleet_fit_check_checks_use_local_snapshots_and_only_refresh_reads_from_eve() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = live(dir.path());
        let now = app.state.now_utc().timestamp();
        stocked(&mut app, now);
        let quiet = |app: &MimirApp| {
            let doctrine = &app.state.doctrine;
            !doctrine.loading
                && doctrine.pending.is_none()
                && !app.state.coverage.pending(PILOT, Source::Skills)
                && !app.state.coverage.pending(PILOT, Source::Assets)
        };
        // Online: a check and a recheck start no read of any kind.
        check(&mut app);
        assert!(quiet(&app));
        app.state.doctrine.action = Some(Action::Recheck);
        app.drain_doctrine_check();
        assert!(quiet(&app));
        // The fresh local stock read is used. No skill sheet is on this
        // machine, and that half stays unknown instead of being fetched.
        let scout = |app: &MimirApp| {
            let (_, result) = app.state.doctrine_current().expect("checked");
            result.cell(1, PILOT).unwrap().chosen().clone()
        };
        assert_eq!(scout(&app).stock, Stock::Ready { station: JITA });
        assert_eq!(
            scout(&app).skills,
            Skills::Unknown("No fresh skills read on this machine · refresh from EVE".into())
        );
        assert_eq!(scout(&app).tier(), None);

        // Offline: the same local stock read still counts, the notice says
        // what was used, and an explicit refresh is declined, not queued.
        app.state.offline = true;
        app.state.doctrine.action = Some(Action::Recheck);
        app.drain_doctrine_check();
        assert!(!app.state.source_current(PILOT, Source::Assets));
        assert_eq!(scout(&app).stock, Stock::Ready { station: JITA });
        assert_eq!(
            app.state.doctrine.notice.as_deref(),
            Some("Offline · checked against what is already on this machine")
        );
        app.state.doctrine.action = Some(Action::Refresh);
        app.drain_doctrine_check();
        assert!(quiet(&app));
        assert_eq!(
            app.state.doctrine.notice.as_deref(),
            Some("Offline · cannot refresh from EVE. Showing what is already here.")
        );
        assert_eq!(scout(&app).stock, Stock::Ready { station: JITA });

        // An expired local read is no longer evidence, online or off.
        let held = app.state.coverage.records.get_mut(&(PILOT, Source::Assets));
        held.unwrap().expires_at = Some(now);
        app.drain_doctrine_check();
        assert_eq!(
            scout(&app).stock,
            Stock::Unknown("No fresh stock read on this machine · refresh from EVE")
        );

        // Online again, only the explicit refresh starts reading.
        app.state.offline = false;
        app.state.doctrine.action = Some(Action::Recheck);
        app.drain_doctrine_check();
        assert!(quiet(&app));
        app.state.doctrine.action = Some(Action::Refresh);
        app.drain_doctrine_check();
        assert!(app.state.doctrine.loading && app.state.doctrine.pending.is_some());
        // Clearing drops the refresh: its late result has nowhere to land.
        app.state.doctrine.action = Some(Action::Clear);
        app.drain_doctrine_check();
        assert!(quiet(&app) && app.state.doctrine.pack.is_none());
    }

    #[test]
    fn fleet_fit_check_closed_panel_never_leaves_a_stale_result_to_be_shown() {
        let mut app = demo();
        check(&mut app);
        let pilot = app.state.characters[0].character_id;
        let before = app.state.doctrine.audit.clone().unwrap();
        assert_eq!(
            before.cell(1, pilot).unwrap().chosen().stock,
            Stock::Ready { station: JITA }
        );
        // The panel is closed, then another plan reserves the pilot's hull.
        app.state.doctrine.open = false;
        app.drain_doctrine_check();
        assert!(Arc::ptr_eq(
            app.state.doctrine.audit.as_ref().unwrap(),
            &before
        ));
        let ledger = app.state.station_ledger.get_or_insert_with(Vec::new);
        ledger.push(Reservation {
            plan: StationPlan {
                pilot,
                number: 900,
                destination: JITA,
                copies: 1,
                hull: 587,
                per_copy: BTreeMap::from([(587, 1)]),
                ..Default::default()
            },
            claims: BTreeMap::from([(
                StockKey {
                    kind: 587,
                    owner: pilot,
                    station: JITA,
                },
                1,
            )]),
        });
        // The cached result is at once neither shown nor shared...
        assert!(app.state.doctrine_current().is_none());
        // ...and the next frame replaces it without the panel being open.
        app.drain_doctrine_check();
        let (_, after) = app
            .state
            .doctrine_current()
            .expect("recomputed while closed");
        assert_ne!(after.evidence, before.evidence);
        assert!(matches!(
            after.cell(1, pilot).unwrap().chosen().stock,
            Stock::Missing { .. }
        ));
    }

    fn result_tier(app: &MimirApp, role: usize) -> Option<ReadinessTier> {
        app.state.doctrine.audit.as_deref()?.best_tier(role)
    }

    #[test]
    fn fleet_fit_check_refused_pack_and_clear_leave_no_partial_state() {
        let mut app = demo();
        app.state.doctrine.open = true;
        app.state.doctrine.paste = "# Role: Tackle x0\n[Rifter, Tackle]".into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
        let doctrine = &app.state.doctrine;
        assert!(doctrine.pack.is_none() && doctrine.audit.is_none());
        assert!(doctrine.secret.is_none() && doctrine.pilots.is_empty());
        assert_eq!(
            doctrine.notice.as_deref(),
            Some("Line 1: seats must be between 1 and 256.")
        );
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
        app.state.doctrine.organizer.tally = {
            let mut tally = Tally::default();
            tally
                .pin(app.state.doctrine.pack.as_deref().unwrap().clone())
                .unwrap();
            tally
        };
        app.state.doctrine.action = Some(Action::Clear);
        app.drain_doctrine_check();
        let doctrine = &app.state.doctrine;
        assert!(doctrine.pack.is_none() && doctrine.audit.is_none() && doctrine.open);
        assert!(doctrine.organizer.tally.plan().is_some());
        app.state.doctrine.action = Some(Action::SavePlan);
        app.drain_doctrine_check();
        assert_eq!(
            app.state.doctrine.organizer.notice.as_deref(),
            Some("Demo mode does not write files")
        );
        // Leaving demo mode drops the demo secret and the organizer plan.
        app.state.clear_for_demo_exit();
        assert!(app.state.doctrine.secret.is_none());
        assert!(app.state.doctrine.organizer.tally.plan().is_none());
    }

    #[test]
    fn fleet_fit_check_secret_text_round_trips_and_rejects_bad_lengths() {
        let bytes = [0xab_u8; 32];
        let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(decode(&text), Some(bytes));
        assert_eq!(decode(&text[2..]), None);
        assert_eq!(decode(&"zz".repeat(32)), None);
    }
}
