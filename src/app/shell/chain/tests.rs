use super::*;
use crate::{
    app::{
        shell::{Backends, EsiClient, PortraitService, TokenStore},
        state::ExplorationRouteRequest,
    },
    exploration::{
        notebook,
        router::{RouteMode, RouterEdge},
        wanderer::Exclusion,
    },
    storage::{
        db,
        repositories::{self, CharacterRow},
    },
};
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[path = "../../../../tests/fixtures/chain.rs"]
mod fixture;
use fixture::{fixture, MAP, NOW};
const SECOND: &str = "bbbbbbbb-1234-4321-8123-abcdef012345";
const KEY: &str = "fictional-key-for-chain";
const GATES: &[&str] = &["Jita", "Ikuchi", "Ansila", "Hykkota", "Outuni", "Eskunen"];

struct Session {
    app: MimirApp,
    server: tokio::net::TcpListener,
    _storage: tempfile::TempDir,
}

impl Session {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime
            .block_on(tokio::net::TcpListener::bind(
                crate::exploration::feed_fixture::BIND,
            ))
            .unwrap();
        let mut app = MimirApp::new(false, Arc::default(), Some(runtime), None);
        app.state.daemon_logs_enabled = false;
        app.state.scout.clock = Some(NOW);
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open_in_memory().unwrap();
        for id in [7, 8] {
            let pilot = CharacterRow {
                character_id: id,
                name: "FictionalListener".into(),
                corporation_id: 1,
                alliance_id: None,
                is_active: false,
            };
            repositories::upsert_character(&conn, &pilot).unwrap();
            app.state.characters.push(pilot);
        }
        app.state.set_active_character(7);
        let scan = notebook::parse_probe_scan("ZZZ-999\tCosmic Signature\tWormhole\tPrivateCanary")
            .unwrap();
        let jita = app
            .state
            .gate_graph()
            .unwrap()
            .resolve_system("Jita")
            .unwrap();
        notebook::import_scan(&conn, 7, jita, &scan.rows, NOW).unwrap();
        notebook::confirm_connection(
            &conn,
            &notebook::ConfirmConnection {
                character_id: 7,
                from_system_id: jita,
                signature_id: "ZZZ-999".into(),
                to_system_id: 31_000_001,
                wormhole_code: "N944".into(),
                max_jump_mass_kg: None,
                expires_at: Some(NOW + 900),
                now: NOW,
            },
        )
        .unwrap();
        app.state.exploration_chain_edges = notebook::traversable_edges(&conn, 7, NOW).unwrap();
        app.state.exploration_loaded_for = Some(7);
        app.backends = Some(Backends {
            db: Arc::new(Mutex::new(conn)),
            jwt_verifier: None,
            esi: Arc::new(EsiClient::new().unwrap()),
            token_store: Arc::new(TokenStore::new(dir.path().into())),
            portraits: Arc::new(PortraitService::new(dir.path().into())),
        });
        Self {
            app,
            server,
            _storage: dir,
        }
    }

    fn notebook(&self) -> (Vec<notebook::TrackedSignature>, Vec<RouterEdge>) {
        let conn = self.app.backends.as_ref().unwrap().db.lock().unwrap();
        (
            notebook::list_signatures(&conn, 7, self.id("Jita")).unwrap(),
            notebook::traversable_edges(&conn, 7, NOW).unwrap(),
        )
    }

    fn id(&self, name: &str) -> i64 {
        self.app
            .state
            .gate_graph()
            .unwrap()
            .resolve_system(name)
            .unwrap()
    }

    fn connect(&mut self, map: &str) {
        let chain = &mut self.app.state.chain;
        chain.map = map.into();
        chain.key = KEY.into();
        chain.endpoint = Some(format!("http://{}", self.server.local_addr().unwrap()));
        chain.connect = true;
        assert!(!format!("{chain:?}").contains(KEY));
        self.app.tick_chain();
        assert!(self.app.state.chain.key.is_empty());
    }

    fn request(&self, path: &str) -> tokio::net::TcpStream {
        self.app.runtime.as_ref().unwrap().block_on(async {
            let socket = tokio::time::timeout(
                Duration::from_secs(10),
                crate::exploration::feed_fixture::accept(&self.server),
            )
            .await
            .unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
            }
            assert!(headers.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
            let fields = headers.to_ascii_lowercase();
            assert_eq!(fields.matches("authorization:").count(), 1);
            assert!(fields.contains(&format!("authorization: bearer {KEY}\r\n")));
            assert_eq!(fields.matches(KEY).count(), 1);
            for private in [
                "cookie:",
                "content-length",
                "transfer-encoding",
                "privatecanary",
                "zzz-999",
                "fictionallistener",
                "jita",
                "30000142",
                "31000001",
                "n944",
                "aaa-123",
                "bbb-456",
            ] {
                assert!(!fields.contains(private), "Forbidden field {private}");
            }
            reader.into_inner()
        })
    }

    fn respond(&self, path: &str, status: &str, mime: &str, body: &str) {
        let mut socket = self.request(path);
        let reply=format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{body}",body.len());
        self.app
            .runtime
            .as_ref()
            .unwrap()
            .block_on(socket.write_all(reply.as_bytes()))
            .unwrap();
    }

    fn read_map(&self, map: &str, destination: &str) {
        let (combined, sigs) = fixture(self.id("Jita"), self.id(destination));
        self.respond(
            &format!("/api/v1/maps/{map}/systems_and_connections"),
            "200 OK",
            "application/json",
            &combined.to_string(),
        );
        self.respond(
            &format!("/api/maps/{map}/signatures"),
            "200 OK",
            "application/json",
            &sigs.to_string(),
        );
    }

    fn update(&mut self) {
        let BackendMsg::SharedChain { ticket, update } =
            self.app.rx.recv_timeout(Duration::from_secs(10)).unwrap()
        else {
            panic!("missing update")
        };
        self.app.finish_chain(ticket, update);
    }

    fn path(&mut self, names: &[&str]) {
        self.app.start_gate_route(ExplorationRouteRequest {
            origin_id: self.id("Jita"),
            destination_id: self.id("Eskunen"),
            mode: RouteMode::Shortest,
            ship: None,
        });
        let BackendMsg::ExplorationRouteResult { route, .. } =
            self.app.rx.recv_timeout(Duration::from_secs(15)).unwrap()
        else {
            panic!("missing route")
        };
        let graph = self.app.state.gate_graph().unwrap();
        let route = route.unwrap();
        assert_eq!(route.ordered_names(&graph).unwrap(), names);
        if names != GATES {
            assert_eq!(
                route
                    .without_shared
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(|id| graph.system_name(*id).unwrap())
                    .collect::<Vec<_>>(),
                GATES
            );
        }
        self.app.finish_gate_route(Some(route));
    }
}

fn stream(map: &str) -> String {
    format!("/api/maps/{map}/events/stream?events=connection_added,connection_removed,connection_updated")
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn shared_chain_overlay_two_maps_pilot_fence_revocation_and_read_only_requests() {
    let mut s = Session::new();
    let logs = Logs::default();
    let capture = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || capture.clone())
        .finish();
    // Keep another test thread from disabling these callsites for this subscriber.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _scope = tracing::subscriber::set_default(subscriber);
    let notebook = s.notebook();
    assert_eq!((notebook.0.len(), notebook.1.len()), (1, 2));
    s.path(GATES);
    s.connect(MAP);
    s.read_map(MAP, "Outuni");
    s.update();
    assert_eq!(s.app.state.chain.status, Status::Ready);
    s.path(&["Jita", "Outuni", "Eskunen"]);
    let ticket = s.app.state.chain.pending.as_ref().unwrap().ticket.clone();
    let stale = s.app.state.shared_snapshot(NOW).unwrap().clone();
    // Hold the first subscription open through the pilot transition.
    let _open_stream = s.request(&stream(MAP));
    s.app.state.set_active_character(8);
    assert!(s.app.state.chain.pending.is_none() && s.app.state.chain.snapshot.is_none());
    assert!(s.app.state.exploration_route_result.is_none());
    assert!(s.app.state.active_chain_edges().is_empty());
    s.path(GATES);
    s.connect(SECOND);
    s.app.finish_chain(ticket, Update::Ready(stale, NOW));
    assert!(s.app.state.shared_snapshot(NOW).is_none());
    s.read_map(SECOND, "Hykkota");
    s.update();
    s.path(&["Jita", "Hykkota", "Outuni", "Eskunen"]);
    s.respond(&stream(SECOND), "403 Forbidden", "application/json", "{}");
    // Other parallel tests register these callsites without a subscriber.
    tracing::callsite::rebuild_interest_cache();
    s.update();
    assert_eq!(s.app.state.chain.status, Status::Failed(Error::Revoked));
    assert!(s.app.state.exploration_route_result.is_none());
    assert!(s.app.state.chain.snapshot.is_none() && s.app.state.chain.pending.is_none());
    s.path(GATES);
    assert_eq!(s.notebook(), notebook);
    let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("[EXPLORE]"),
        "No exploration diagnostics captured"
    );
    for private in [
        MAP,
        SECOND,
        KEY,
        "PrivateCanary",
        "ZZZ-999",
        "AAA-123",
        "BBB-456",
        "Jita",
        "Outuni",
        "FictionalListener",
        "30000142",
        "31000001",
    ] {
        assert!(!log.contains(private));
    }
}

#[test]
fn shared_chain_overlay_event_withdrawal_then_incomplete_read_and_demo() {
    let mut s = Session::new();
    s.connect(MAP);
    s.read_map(MAP, "Outuni");
    s.update();
    s.path(&["Jita", "Outuni", "Eskunen"]);
    s.respond(&stream(MAP),"200 OK","text/event-stream",
        &format!("event: connection_removed\nid: 1\ndata: {{\"map_id\":\"{MAP}\",\"type\":\"connection_removed\",\"id\":\"1\",\"payload\":{{}}}}\n\n"));
    s.update();
    assert!(s.app.state.chain.snapshot.is_none() && s.app.state.exploration_route_result.is_none());
    s.respond(
        &format!("/api/v1/maps/{MAP}/systems_and_connections"),
        "200 OK",
        "application/json",
        r#"{"systems":[],"connections":[],"next":"next-page"}"#,
    );
    s.respond(
        &format!("/api/maps/{MAP}/signatures"),
        "200 OK",
        "application/json",
        r#"{"data":[]}"#,
    );
    s.update();
    assert_eq!(s.app.state.chain.status, Status::Failed(Error::Unsupported));
    s.path(GATES);
    s.app.state.demo = true;
    s.connect(MAP);
    assert!(s.app.state.chain.pending.is_none());
    assert!(s.app.runtime.as_ref().unwrap().block_on(async {
        tokio::time::timeout(
            Duration::from_millis(50),
            crate::exploration::feed_fixture::accept(&s.server),
        )
        .await
        .is_err()
    }));
}

#[test]
fn shared_chain_overlay_permission_timeout_disconnect_removal_and_demo_cancel_inflight() {
    for action in ["timeout", "disconnect", "remove", "demo"] {
        let mut s = Session::new();
        s.connect(MAP);
        s.read_map(MAP, "Outuni");
        s.update();
        s.path(&["Jita", "Outuni", "Eskunen"]);
        let pending = s.app.state.chain.pending.as_ref().unwrap();
        let task = pending.task.abort_handle();
        let late = pending.ticket.clone();
        let old = s.app.state.chain.snapshot.clone().unwrap();
        match action {
            "timeout" => {
                s.app.state.scout.clock = Some(NOW + 90);
                s.app.tick_chain();
            }
            "disconnect" => s.app.state.withdraw_chain(Status::Disconnected),
            "remove" => s.app.state.remove_character(7),
            _ => {
                s.app.state.demo = true;
                s.app.tick_chain();
            }
        }
        s.app.finish_chain(late, Update::Ready(old, NOW));
        assert!(s.app.state.exploration_route_result.is_none());
        assert!(s.app.state.chain.pending.is_none() && s.app.state.chain.snapshot.is_none());
        s.app.runtime.as_ref().unwrap().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                while !task.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
    }
}

#[test]
fn shared_chain_overlay_quarantine_signatures_expiry_conflicts_and_scope() {
    let s = Session::new();
    let graph = s.app.state.gate_graph().unwrap();
    let reference = &s.app.state.exploration.as_ready().unwrap().reference;
    let (a, b, c) = (s.id("Jita"), s.id("Outuni"), s.id("Ikuchi"));
    let (map, sigs) = fixture(a, b);
    let parse = |map: &serde_json::Value, sigs: &serde_json::Value| {
        Snapshot::parse(
            MAP,
            map.to_string().as_bytes(),
            sigs.to_string().as_bytes(),
            reference,
        )
    };
    let valid = parse(&map, &sigs).unwrap();
    assert_eq!((valid.reports.len(), valid.duplicates), (1, 1));
    let report = &valid.reports[0];
    let pair = report.eligible(&graph, &[], NOW).unwrap();
    assert_eq!(
        report.eligible(&graph, pair, NOW),
        Err(Exclusion::Duplicate)
    );
    assert_eq!(
        report.eligible(&graph, &[], NOW + 3540),
        Err(Exclusion::Expired)
    );
    let mut local = RouterEdge::wormhole(a, c, "B274", None, None);
    local.signature = Some("AAA-123".into());
    assert_eq!(
        report.eligible(&graph, &[local], NOW),
        Err(Exclusion::Conflicting)
    );
    let mut conflict = sigs.clone();
    let mut other = conflict["data"][0].clone();
    other["linked_system_id"] = c.into();
    conflict["data"].as_array_mut().unwrap().push(other);
    assert_eq!(
        parse(&map, &conflict).unwrap().reports[0].eligible(&graph, &[], NOW),
        Err(Exclusion::Conflicting)
    );
    for (field, value, reason) in [
        (
            "verified",
            serde_json::Value::Bool(false),
            Exclusion::Unverified,
        ),
        (
            "expires_at",
            "2026-12-13T00:01:00Z".into(),
            Exclusion::Expired,
        ),
        ("mass_status", 2.into(), Exclusion::Restricted),
        ("time_status", 1.into(), Exclusion::Restricted),
    ] {
        let mut changed = map.clone();
        for row in changed["connections"].as_array_mut().unwrap() {
            row[field] = value.clone();
        }
        assert_eq!(
            parse(&changed, &sigs).unwrap().reports[0].eligible(&graph, &[], NOW),
            Err(reason)
        );
    }
    let mut other = sigs.clone();
    other["data"][0]["map_id"] = SECOND.into();
    assert_eq!(parse(&map, &other), Err(Error::Revoked));
    other["data"].as_array_mut().unwrap().clear();
    assert_eq!(
        parse(&map, &other).unwrap().reports[0].eligible(&graph, &[], NOW),
        Err(Exclusion::Unverified)
    );
}
