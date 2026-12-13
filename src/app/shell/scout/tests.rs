use super::*;
use crate::app::state::ExplorationRouteRequest;
use crate::exploration::{evescout, router::RouteMode};
use std::{net::TcpListener, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const REPORT: i64 = 1_797_120_000;
const BODY: &str = include_str!("../../../exploration/evescout/public_signatures.json");
const GATES: &[&str] = &["Jita", "Ikuchi", "Ansila", "Hykkota", "Outuni", "Eskunen"];
const SHORTCUT: &[&str] = &["Jita", "Thera", "Outuni", "Eskunen"];

fn session(demo: bool) -> (MimirApp, TcpListener) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut app = MimirApp::new(demo, Arc::default(), Some(runtime), None);
    // The live log watcher would also send status messages on the worker channel.
    app.state.daemon_logs_enabled = false;
    app.state.scout.endpoint = Some(format!(
        "http://{}/v2/public/signatures",
        listener.local_addr().unwrap()
    ));
    app.state.scout.clock = Some(REPORT + 60);
    (app, listener)
}

// Wait for a particular background delivery, then exercise the production
// drain, including its ticket, route revision and mode checks.
fn receive(app: &MimirApp) -> BackendMsg {
    app.rx
        .recv_timeout(Duration::from_secs(15))
        .expect("worker response")
}

fn update(app: &mut MimirApp, listener: &TcpListener, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let runtime = app.runtime.as_ref().unwrap();
    let server = {
        let _guard = runtime.enter();
        tokio::net::TcpListener::from_std(listener.try_clone().unwrap()).unwrap()
    };
    let server = runtime.spawn(async move {
        let (stream, _) = server.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(headers.starts_with("GET /v2/public/signatures HTTP/1.1\r\n"));
        assert!(!headers.to_lowercase().contains("authorization"));
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    app.tick_scout();
    app.tick_scout();
    let message = receive(app);
    assert!(matches!(message, BackendMsg::ScoutFetched { .. }));
    app.runtime.as_ref().unwrap().block_on(server).unwrap();
    app.tx.send(message);
    app.drain_requests();
    assert!(app.state.scout.pending.is_none());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn start(app: &mut MimirApp) {
    let graph = app.state.gate_graph().unwrap();
    app.state.exploration_route_request = Some(ExplorationRouteRequest {
        origin_id: graph.resolve_system("Jita").unwrap(),
        destination_id: graph.resolve_system("Eskunen").unwrap(),
        mode: RouteMode::Shortest,
        ship: None,
    });
    app.drain_requests();
}

fn expect_path(app: &mut MimirApp, expected: &[&str]) {
    let msg = receive(app);
    assert!(
        matches!(msg, BackendMsg::ExplorationRouteResult { .. }),
        "unexpected message while checking {expected:?}"
    );
    app.tx.send(msg);
    app.drain_requests();
    let route = app.state.exploration_route_result.as_ref().unwrap();
    let graph = app.state.gate_graph().unwrap();
    assert_eq!(route.ordered_names(&graph).unwrap(), expected);
    assert_eq!(route.jumps() as usize, expected.len() - 1);
    if expected == SHORTCUT {
        assert_eq!(route.gate_jumps, Some(5));
        assert_eq!(route.public_keys, ["evescout:101", "evescout:102"]);
    } else {
        assert!(route.public_keys.is_empty());
    }
}

#[test]
fn public_connection_feed_worker_five_gates_three_legs_then_five_without_new_input() {
    let (mut app, listener) = session(false);
    assert!(app.state.exploration_snapshot.is_none());
    assert!(app.state.active_character_id.is_none());
    start(&mut app);
    expect_path(&mut app, GATES);
    app.state.scout.enabled = true;
    update(&mut app, &listener, "200 OK", BODY);
    expect_path(&mut app, SHORTCUT);
    let mut snapshot = app.state.exploration_snapshot.clone().unwrap();
    assert_eq!(app.state.public_edges(REPORT + 299).len(), 6);
    assert_eq!(snapshot.fetched_at, REPORT + 60);
    app.state.scout.clock = Some(REPORT + 300);
    app.drain_requests();
    expect_path(&mut app, GATES);
    // A new retrieval of the very same report remains view-only.
    app.state.scout.clock = Some(REPORT + 360);
    update(&mut app, &listener, "200 OK", BODY);
    expect_path(&mut app, GATES);
    // The provider's shorter expiry also wins over an explicit stale request.
    assert!(evescout::snapshot_edges(&snapshot, REPORT + 16 * 3600, true).is_empty());
    for row in &mut snapshot.connections {
        row.expires_at = None;
    }
    let last = evescout::snapshot_edges(&snapshot, REPORT + 86_399, true);
    assert_eq!(last.len(), 6);
    assert!(last.iter().all(|edge| edge.is_expired(REPORT + 86_400)));
    assert!(evescout::snapshot_edges(&snapshot, REPORT + 86_400, true).is_empty());
}

#[test]
fn public_connection_feed_removal_or_failure_withdraws_shortcut_and_preserves_gates() {
    for (status, body, outcome) in [
        ("200 OK", "[]", ScoutStatus::Ready),
        ("503 Unavailable", "", ScoutStatus::Unavailable),
        (
            "429 Throttled\r\nRetry-After: 900",
            "",
            ScoutStatus::Throttled,
        ),
        ("403 Forbidden", "", ScoutStatus::Permission),
        ("200 OK", "{\"unknown\":[]}", ScoutStatus::Unsupported),
    ] {
        let (mut app, listener) = session(false);
        app.state.scout.enabled = true;
        update(&mut app, &listener, "200 OK", BODY);
        start(&mut app);
        expect_path(&mut app, SHORTCUT);
        // Force a new retrieval while the first report would still be fresh.
        app.state.scout.retry_at = None;
        app.state.scout.clock = Some(REPORT + 120);
        update(&mut app, &listener, status, body);
        expect_path(&mut app, GATES);
        assert_eq!(app.state.scout.status, outcome);
        assert!(app.state.public_edges(REPORT + 120).is_empty());
        let snapshot = app.state.exploration_snapshot.as_ref().unwrap();
        if outcome == ScoutStatus::Ready {
            assert!(snapshot.connections.is_empty());
        } else {
            assert_eq!(snapshot.fetched_at, REPORT + 60);
            assert_eq!(snapshot.connections.len(), 3);
        }
        if outcome == ScoutStatus::Throttled {
            assert_eq!(app.state.scout.retry_at, Some(REPORT + 1020));
            app.state.disable_scout();
            app.state.scout.enabled = true;
            app.state.scout.clock = Some(REPORT + 1019);
            app.tick_scout();
            assert!(app.state.scout.pending.is_none());
        }
    }
}

#[test]
fn public_connection_feed_turnur_respects_local_confirmation_and_mass_filter() {
    use crate::exploration::router::{self, RouteVia, RouterEdge, ShipClass};
    let (mut app, listener) = session(false);
    app.state.scout.enabled = true;
    update(&mut app, &listener, "200 OK", BODY);
    let graph = app.state.gate_graph().unwrap();
    let from = graph.resolve_system("Turnur").unwrap();
    let to = graph.resolve_system("Nifshed").unwrap();
    let now = REPORT + 60;
    let nodes = router::system_nodes(&graph, None);
    let find = |edges: &[RouterEdge], ship| {
        router::find_route(&nodes, edges, from, to, RouteMode::Shortest, ship, now)
    };
    let mut edges = app.state.public_edges(now);
    assert_eq!(find(&edges, None).unwrap().public_keys, ["evescout:103"]);
    assert!(find(&edges, Some(ShipClass::Frigate)).is_none());
    let local = RouterEdge::wormhole(from, to, "N944", Some(1_300_000_000), Some(now + 60));
    edges.push(local.clone());
    assert!(find(&edges, None).unwrap().public_keys.is_empty());
    app.state.scout.retry_at = None;
    update(&mut app, &listener, "503 Unavailable", "");
    let mut fallback = app.state.public_edges(now);
    assert!(fallback.is_empty());
    fallback.push(local);
    let route = find(&fallback, Some(ShipClass::Frigate)).unwrap();
    assert!(matches!(
        route.steps[1].via,
        Some(RouteVia::Wormhole { .. })
    ));
    assert!(route.public_keys.is_empty());
}

#[test]
fn public_connection_feed_disabled_and_demo_do_not_start_any_request() {
    for demo in [false, true] {
        let (mut app, listener) = session(demo);
        app.state.scout.enabled = demo;
        for _ in 0..3 {
            app.tick_scout();
        }
        assert!(app.state.scout.pending.is_none());
        assert_eq!(app.state.scout.status, ScoutStatus::Disabled);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn public_connection_feed_cannot_land_after_opt_out_and_reenable() {
    let (mut app, _listener) = session(false);
    app.state.scout.enabled = true;
    app.tick_scout();
    let ticket = app.state.scout.pending.as_ref().unwrap().ticket.clone();
    app.state.disable_scout();
    app.state.scout.enabled = true;
    app.tick_scout();
    app.finish_scout(ticket, live::parse_live(BODY.as_bytes(), REPORT + 60));
    assert!(app.state.exploration_snapshot.is_none());
    assert_eq!(app.state.scout.status, ScoutStatus::Refreshing);
    assert!(app.state.scout.pending.is_some());
}
