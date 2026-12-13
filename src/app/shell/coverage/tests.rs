use super::*;
use crate::storage::repositories::{set_token_meta, TokenMetaRow};

fn linked(db: &Connection) -> AppState {
    let mut state = AppState::default();
    for id in 1..=3 {
        let row = CharacterRow {
            character_id: id,
            name: format!("Pilot {id}"),
            corporation_id: 0,
            alliance_id: None,
            is_active: id == 1,
        };
        repositories::upsert_character(db, &row).unwrap();
        set_token_meta(
            db,
            &TokenMetaRow {
                character_id: id,
                scopes: "esi-assets.read_assets.v1".into(),
                ..Default::default()
            },
        )
        .unwrap();
        state.characters.push(row);
    }
    state.active_character_id = Some(1);
    state
}

fn setup(client: EsiClient, dir: &std::path::Path) -> MimirApp {
    let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
    let db = db::open_db(&dir.join("coverage.db")).unwrap();
    app.state = linked(&db);
    app.backends = Some(Backends {
        db: Arc::new(Mutex::new(db)),
        esi: Arc::new(client),
        token_store: Arc::new(TokenStore::file_only(dir.join("tokens.json"))),
        portraits: Arc::new(PortraitService::new(dir.to_owned())),
        jwt_verifier: None,
    });
    app
}

fn start(app: &mut MimirApp, owner: i64, now: i64) -> Option<Ticket> {
    let db = app.backends.as_ref().unwrap().db.lock().unwrap();
    let grant = repositories::corp_grant_generation(&db, owner).unwrap();
    app.state.coverage.clock = Some(now);
    app.state.coverage.begin(owner, Source::Assets, now, grant)
}

async fn check(app: &mut MimirApp, owner: i64, now: i64) {
    let ticket = start(app, owner, now).unwrap();
    assert!(start(app, owner, now).is_none(), "pending read coalesced");
    let backend = app.backends.as_ref().unwrap();
    let mut outcome = Outcome::fetch(ticket, &backend.esi, || now + 1).await;
    outcome.persist(&backend.db);
    app.land_read(outcome);
}

fn total(state: &AppState) -> i64 {
    state
        .pantry
        .as_ready()
        .unwrap()
        .items
        .iter()
        .map(|r| r.quantity)
        .sum()
}

#[tokio::test]
async fn decision_coverage_three_pilots_dated_subtotal_offline_restart_recovery_and_removal() {
    const SINGLE: &str = "X-Pages: 1\r\nExpires: Thu, 01 Jan 1970 00:01:00 GMT\r\n";
    const DOUBLE: &str = "X-Pages: 2\r\nExpires: Thu, 01 Jan 1970 00:01:00 GMT\r\n";
    const NEW: &str = "X-Pages: 1\r\nExpires: Thu, 01 Jan 1970 00:04:00 GMT\r\n";
    const BOTH: &str = "X-Pages: 2\r\nExpires: Thu, 01 Jan 1970 00:04:00 GMT\r\n";
    const TWO: &str = r#"[{"item_id":1,"type_id":34,"quantity":2}]"#;
    const THREE: &str = r#"[{"item_id":2,"type_id":34,"quantity":3}]"#;
    const SEVEN: &str = r#"[{"item_id":3,"type_id":34,"quantity":7}]"#;
    let (client, dir, requests) = reads::tests::server(vec![
        (200, SINGLE, "[]"),
        (200, DOUBLE, TWO),
        (200, DOUBLE, THREE),
        (200, SINGLE, SEVEN),
        (200, NEW, "[]"),
        (200, BOTH, SEVEN),
        (500, "", ""),
        (403, "", ""),
        (429, "Retry-After: 32\r\n", ""),
        (200, BOTH, TWO),
        (200, BOTH, THREE),
        (200, NEW, SEVEN),
    ])
    .await;
    let mut app = setup(client, dir.path());
    for id in 1..=3 {
        check(&mut app, id, 10).await;
    }
    assert_eq!(
        app.state.coverage_status(1, Source::Assets),
        Status::GenuineEmpty
    );
    assert_eq!(total(&app.state), 12);
    assert!(app.state.assets_exact());
    app.state.station.draft.owners.extend([1, 2, 3]);
    assert!(app.state.station_sources_current());
    let prior = app.state.pantry.as_ready().unwrap().revisions[&2];
    assert_eq!(app.state.pantry.as_ready().unwrap().observed[&2], 11);
    assert!(start(&mut app, 2, 59).is_none(), "still valid");
    for id in 1..=3 {
        check(&mut app, id, 60).await;
    }
    assert_eq!(total(&app.state), 5);
    assert!(!app.state.assets_exact());
    assert!(!app.state.station_sources_current());
    assert!(!app
        .state
        .pantry
        .as_ready()
        .unwrap()
        .observed
        .contains_key(&2));
    assert!(app
        .state
        .pantry
        .as_ready()
        .unwrap()
        .observed
        .contains_key(&1));
    let partial = &app.state.coverage.records[&(2, Source::Assets)];
    assert_eq!(
        (
            partial.status,
            partial.pages,
            partial.expected,
            partial.observed_at
        ),
        (Status::Partial, 1, Some(2), Some(11))
    );
    assert_eq!(
        app.state.coverage_status(3, Source::Assets),
        Status::Revoked
    );
    app.state.set_active_character(2);
    let reopened = db::open_db(&dir.path().join("coverage.db")).unwrap();
    let mut offline = AppState {
        characters: app.state.characters.clone(),
        active_character_id: Some(2),
        offline: true,
        ..Default::default()
    };
    for id in 1..=3 {
        restore(&reopened, &mut offline, id);
    }
    assert_eq!(total(&offline), 5);
    assert_eq!(offline.coverage_status(1, Source::Assets), Status::Offline);
    assert_eq!(offline.coverage_status(2, Source::Assets), Status::Partial);
    assert_eq!(offline.assets.as_ready().unwrap().items.len(), 2);
    assert_eq!(offline.coverage_status(3, Source::Assets), Status::Revoked);
    assert!(!offline.assets_exact());
    check(&mut app, 2, 70).await;
    assert_eq!(
        app.state.coverage_status(2, Source::Assets),
        Status::WaitingToRetry
    );
    assert!(start(&mut app, 2, 102).is_none());
    check(&mut app, 2, 103).await;
    app.renew_coverage(3);
    check(&mut app, 3, 104).await;
    assert_ne!(app.state.pantry.as_ready().unwrap().revisions[&2], prior);
    assert_eq!(app.state.pantry.as_ready().unwrap().observed[&2], 104);
    assert!(app.state.assets_exact());
    assert_eq!(total(&app.state), 12);
    app.delete_character(3);
    assert_eq!(total(&app.state), 5);
    assert!(!app
        .state
        .coverage
        .records
        .keys()
        .any(|(owner, _)| *owner == 3));
    assert!(store::list(&reopened, 3).unwrap().is_empty());
    for view in [View::Pantry, View::Dashboard, View::Market, View::Skills] {
        app.activate_view(view);
        assert!(
            app.state.coverage.action.is_none()
                && app.state.stepup_requested.is_none()
                && !app.state.login_requested
        );
    }
    let paths = requests.await.unwrap();
    assert_eq!(paths.len(), 12);
    for (owner, expected) in [(1, 2), (2, 7), (3, 3)] {
        assert_eq!(
            paths
                .iter()
                .filter(|s| s.contains(&format!("/characters/{owner}/assets/")))
                .count(),
            expected
        );
    }
}

#[tokio::test]
async fn decision_coverage_late_success_cannot_undo_permission_loss_or_removal() {
    let reply = (200, "X-Pages: 1\r\n", r#"[{"item_id":8,"quantity":111}]"#);
    let (client, dir, requests) = reads::tests::server(vec![reply, reply]).await;
    let mut app = setup(client, dir.path());
    let db = app.backends.as_ref().unwrap().db.clone();
    for id in [1, 2] {
        let ticket = start(&mut app, id, 10).unwrap();
        let mut late = Outcome::fetch(ticket, &app.backends.as_ref().unwrap().esi, || 11).await;
        if id == 1 {
            set_token_meta(
                &db.lock().unwrap(),
                &TokenMetaRow {
                    character_id: id,
                    scopes: String::new(),
                    ..Default::default()
                },
            )
            .unwrap();
        } else {
            app.delete_character(id);
        }
        late.persist(&db);
        app.land_read(late);
        assert!(store::payload(&db.lock().unwrap(), id, Source::Assets)
            .unwrap()
            .is_none());
        assert_eq!(total(&app.state), 0);
    }
    assert_eq!(
        app.state.coverage_status(1, Source::Assets),
        Status::MissingScope
    );
    assert_eq!(requests.await.unwrap().len(), 2);
}

#[test]
fn decision_coverage_navigation_and_demo_make_zero_requests_then_one_explicit_retry() {
    use crate::auth::token_store::{AccessToken, RefreshToken};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let store = Arc::new(TokenStore::file_only(dir.path().join("tokens.json")));
    store
        .save(&StoredTokens {
            character_id: 2,
            access: AccessToken("fixture".into()),
            refresh: RefreshToken("unused".into()),
            expires_at_unix: i64::MAX,
        })
        .unwrap();
    let esi = EsiClient::with_http(
        reqwest::Client::new(),
        format!("http://{}", listener.local_addr().unwrap()),
    )
    .with_token_store(store);
    let mut app = setup(esi, dir.path());
    app.runtime = Some(runtime);
    app.last_active_id = Some(1);
    app.state.daemon_logs_enabled = false;
    // Exercise ordinary navigation after startup. Public campaign polling
    // runs on a timer on every frame, including frames with no view change.
    app.state
        .campaigns
        .on_success(crate::campaigns::demo_snapshot(
            app.state.now_utc().timestamp(),
        ));
    for view in [
        View::Pantry,
        View::Market,
        View::Dashboard,
        View::Skills,
        View::Industry,
    ] {
        app.activate_view(view);
        app.drain_requests();
        assert!(!app.state.auth.is_busy() && app.auth_task.is_none());
        assert!(app.state.stepup_requested.is_none() && app.state.coverage.recovering.is_none());
    }
    app.state.demo = true;
    app.state.coverage.action = Some((2, Source::Assets));
    app.drain_coverage();
    assert!(!app.schedule_read(2, Source::Assets));
    app.runtime.as_ref().unwrap().block_on(async {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    app.state.demo = false;
    app.state.coverage.action = Some((2, Source::Assets));
    app.drain_coverage();
    assert!(app.state.coverage.pending(2, Source::Assets));
    assert!(!app.schedule_read(2, Source::Assets));
    app.runtime.as_ref().unwrap().block_on(async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut lines = BufReader::new(&mut stream).lines();
        assert!(lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .starts_with("GET /characters/2/assets/"));
        while lines
            .next_line()
            .await
            .unwrap()
            .is_some_and(|line| !line.is_empty())
        {}
        let reply =
            b"HTTP/1.1 200 OK\r\nX-Pages: 1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
        stream.write_all(reply).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    assert_eq!(app.state.active_character_id, Some(1));
    assert!(!app.state.auth.is_busy());
}

#[test]
fn decision_coverage_lost_grant_purges_before_a_rapid_regrant() {
    let conn = db::open_in_memory().unwrap();
    let _ = linked(&conn);
    let mut r = blank(2, Source::Assets, Status::Complete, 5);
    r.observed_at = Some(6);
    r.count = 1;
    store::save(&conn, &r, Some(r#"[{"item_id":1,"quantity":8}]"#)).unwrap();
    for scopes in ["", "esi-assets.read_assets.v1"] {
        set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 2,
                scopes: scopes.into(),
                ..Default::default()
            },
        )
        .unwrap();
    }
    assert!(store::payload(&conn, 2, Source::Assets).unwrap().is_none());
    assert!(repositories::list_character_assets(&conn, 2)
        .unwrap()
        .is_empty());
}
