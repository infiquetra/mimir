use super::*;
use crate::{
    app::{
        basket::HUBS,
        shell::{coverage, Backends},
        state::View,
    },
    auth::token_store::TokenStore,
    esi::models::AssetItem,
    fitting::dogma_catalogue::shared_bundled_dogma,
    portraits::PortraitService,
    storage::{
        coverage::{self as facts, Record, Status},
        db,
        repositories::TokenMetaRow,
    },
    EsiClient,
};
use std::{path::Path, sync::Mutex};

fn backends(path: &Path, esi: EsiClient) -> Backends {
    Backends {
        esi: Arc::new(esi),
        db: Arc::new(Mutex::new(db::open_db(&path.join("goals.db")).unwrap())),
        token_store: Arc::new(TokenStore::file_only(path.join("tokens.json"))),
        jwt_verifier: None,
        portraits: Arc::new(PortraitService::new(path.to_owned())),
    }
}

#[test]
fn session_next_step_unsigned_startup_and_demo_no_requests_or_goal_writes() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Count only requests from the app's client. A listening socket can also
    // accept unrelated connections from other processes on the build host.
    struct BlockNetwork(AtomicUsize);
    impl reqwest::dns::Resolve for BlockNetwork {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err("offline test".into()) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let attempts = Arc::new(BlockNetwork(AtomicUsize::new(0)));
    let http = reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(attempts.clone())
        .build()
        .unwrap();
    let url = "https://session.invalid/";
    let esi = EsiClient::with_http(http.clone(), url.into());
    let backend = backends(dir.path(), esi);
    let db = backend.db.clone();
    repositories::set_setting(&db.lock().unwrap(), "startup_view", "Skills").unwrap();
    let mut app = MimirApp::new(false, Default::default(), Some(rt), Some(backend));
    assert!(app.state.characters.is_empty());
    assert!(!app.state.sde_sync_requested);
    let startup = app.state.startup_view;
    app.activate_view(View::Dashboard);
    app.state.session.open();
    let types = app.fitting_types.as_deref().unwrap();
    app.state.session.paste = "[Rifter, Scout]\nDamage Control II".into();
    app.state.session.import(types).unwrap();
    let dogma = shared_bundled_dogma().unwrap();
    app.state.session.example = Some(Box::new(session::example(types, &app.sde, &dogma).unwrap()));
    app.drain_requests();
    assert!(
        !app.state.auth.is_busy()
            && !app.state.sde_sync_in_flight
            && !app.campaigns_fetch_in_flight
    );
    assert_eq!(app.state.startup_view, startup);
    app.state = *app.state.session.example.take().unwrap();
    app.state.active_character_id = Some(1);
    for a in [
        Action::Save { reserve: true },
        Action::Check,
        Action::Prices,
        Action::SignIn,
    ] {
        app.state.session.action = Some(a);
        app.drain_session();
        assert!(app.state.session.notice.is_none() && !app.state.session.loading());
    }
    assert!(app.basket_client.is_none() && app.auth_task.is_none());
    let rt = app.runtime.as_ref().unwrap();
    rt.block_on(async {
        tokio::task::yield_now().await;
        assert_eq!(rt.metrics().num_alive_tasks(), 0);
        assert_eq!(attempts.0.load(Ordering::SeqCst), 0);
        // Positive control. No actual DNS query or socket can leave the test.
        assert!(http.get(url).send().await.is_err());
        assert_eq!(attempts.0.load(Ordering::SeqCst), 1);
    });
    assert!(store::list(&db.lock().unwrap(), 1).unwrap().is_empty());
    assert!(FIRST_READ.split_whitespace().all(|s| s == "publicData"
        || s == session::QUEUE_SCOPE
        || Some(s) == Source::Skills.scope()
        || Some(s) == Source::Assets.scope()));
}

fn live(path: &Path) -> MimirApp {
    let mut app = MimirApp::new(false, Default::default(), None, None);
    app.backends = Some(backends(path, EsiClient::new().unwrap()));
    app.dogma_catalogue = shared_bundled_dogma();
    app
}

fn comparison(app: &MimirApp) -> session::Report {
    session::assess(
        &app.state,
        &app.state.session,
        app.fitting_types.as_deref().unwrap(),
        &app.sde,
        app.dogma_catalogue.as_deref().unwrap(),
    )
}

// Day one at noon, Sol wins under 100 ISK. Day two at noon, Vale's
// training is complete, Sol's hull has moved away, and yesterday's
// quote is unavailable. Only Vale can finish, with no purchase.
#[test]
fn session_next_step_two_authorized_pilots_restart_and_recompute_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = live(dir.path());
    let mut fixture = session::example(
        app.fitting_types.as_deref().unwrap(),
        &app.sde,
        app.dogma_catalogue.as_deref().unwrap(),
    )
    .unwrap();
    let start = fixture.now_utc().timestamp();
    let mut saved = 0;
    for day in 0..=1 {
        let now = start + day * 86400;
        let db = app.backends.as_ref().unwrap().db.clone();
        let conn = db.lock().unwrap();
        if day == 0 {
            for pilot in &fixture.characters {
                repositories::upsert_character(&conn, pilot).unwrap();
                repositories::set_token_meta(
                    &conn,
                    &TokenMetaRow {
                        character_id: pilot.character_id,
                        scopes: FIRST_READ.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            app.state.session.goal = fixture.session.goal.clone();
            app.state.session.quotes = fixture.session.quotes.take();
        }
        app.state.scout.clock = Some(now);
        app.state.characters = repositories::list_characters(&conn).unwrap();
        app.state.active_character_id = Some(1);
        if day == 1 {
            reload(&mut app.state, &conn, 1).unwrap();
            app.state.session.reopen(saved);
            assert_eq!(app.state.session.goal, fixture.session.goal);
            assert!(app.state.session.confirmed.is_empty());
            assert!(
                comparison(&app).next.is_none(),
                "old evidence cannot authorize a step"
            );
        }
        for id in 1..=2 {
            let i = if day == 1 { 2 } else { id };
            let pilot = &fixture.session.queues[&i].data;
            let skills = pilot.skills.as_ref().unwrap();
            let stock: Vec<_> = fixture
                .pantry
                .as_ready()
                .unwrap()
                .items
                .iter()
                .filter(|item| item.character_id == id)
                .map(|item| AssetItem {
                    type_id: item.type_id,
                    item_id: item.item_id,
                    location_id: if day == 1 && id == 2 {
                        HUBS[1].destination.station
                    } else {
                        item.location_id
                    },
                    quantity: item.quantity,
                    location_type: "station".into(),
                    location_flag: "Hangar".into(),
                    ..Default::default()
                })
                .collect();
            for (source, count, payload) in [
                (
                    Source::Skills,
                    skills.skills.len(),
                    serde_json::to_string(skills).unwrap(),
                ),
                (
                    Source::Assets,
                    stock.len(),
                    serde_json::to_string(&stock).unwrap(),
                ),
            ] {
                facts::save(
                    &conn,
                    &Record {
                        owner: id,
                        source,
                        status: Status::Complete,
                        requested_at: now,
                        completed_at: now,
                        observed_at: Some(now),
                        expires_at: Some(now + 300),
                        retry_at: None,
                        etag: None,
                        pages: 1,
                        expected: Some(1),
                        count,
                    },
                    Some(&payload),
                )
                .unwrap();
            }
            coverage::restore(&conn, &mut app.state, id);
            app.state.session.queues.insert(
                id,
                Training {
                    at: now,
                    data: PilotSnapshot {
                        queue: pilot.queue.clone(),
                        ..Default::default()
                    },
                },
            );
            app.state.session.confirmed.insert(id);
        }
        app.state.station_ledger = Some(repositories::station_reservations(&conn).unwrap());
        drop(conn);
        let r = comparison(&app);
        if day == 0 {
            assert_eq!(r.next, Some(Step::Prepare(2)));
            assert!(store::list(&db.lock().unwrap(), 1).unwrap().is_empty());
            app.persist_session(1, Action::Save { reserve: false })
                .unwrap();
            saved = app.state.session.current.unwrap();
            let payload = &store::list(&db.lock().unwrap(), 1).unwrap()[0].payload;
            for private in [
                "Vale",
                "Sol",
                "Fictional",
                "Damage Control",
                "access_token",
                "Hangar",
            ] {
                assert!(!payload.contains(private));
            }
            drop(db);
            drop(app);
            app = live(dir.path());
        } else {
            assert_eq!(r.next, Some(Step::Prepare(1)));
            let old = &app.state.session.previous().unwrap().prior;
            assert_eq!(old.at, start);
            assert_eq!(old.basis[&2].cost, Some(65.0));
            assert_eq!(r.pilots[&2].basis.cost, None);
            let changes =
                |id| old.basis[&id].changes(&r.pilots[&id].basis, true, |_| "Rifter".into());
            assert!(changes(1).iter().any(|s| s.contains("Training finished")));
            assert!(changes(2).iter().any(|s| s == "Rifter shortage · 0 → 1"));
            assert_eq!(r.pilots[&1].basis.cost, Some(0.0));
            app.state.set_active_character(2);
            assert!(app.state.session.saved.is_empty() && app.state.session.goal.pilots.is_empty());
            assert!(store::list(&db.lock().unwrap(), 2).unwrap().is_empty());
            // Reauthorization can finish before an old queue refusal arrives.
            // Only the current grant may invalidate this pilot's saved goals.
            let conn = db.lock().unwrap();
            let old = repositories::corp_grant_generation(&conn, 2).unwrap();
            let new = repositories::advance_corp_grant_generation(&conn, 2).unwrap();
            assert!(!crate::app::deadlines::queue_refused(&conn, 2, old).unwrap());
            assert_eq!(store::list(&conn, 1).unwrap().len(), 1);
            assert!(crate::app::deadlines::queue_refused(&conn, 2, new).unwrap());
            assert!(store::list(&conn, 1).unwrap().is_empty());
        }
    }
}
