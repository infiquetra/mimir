use super::*;
use crate::app::state::ExplorationRouteRequest;
use crate::exploration::{
    notebook,
    router::{RouteMode, RouteVia},
};
use crate::storage::repositories::CharacterRow;

const JITA: i64 = 30_000_142;
const PERIMETER: i64 = 30_000_144;
const NEW_CALDARI: i64 = 30_000_145;
const ISOLATED: i64 = 31_000_001;

fn unsigned() -> (tempfile::TempDir, MimirApp) {
    let dir = tempfile::tempdir().unwrap();
    let db = db::open_db(&dir.path().join("fresh.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM sde_stargates", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let services = Backends {
        db: Arc::new(Mutex::new(db)),
        jwt_verifier: None,
        esi: Arc::new(EsiClient::new().unwrap()),
        token_store: Arc::new(TokenStore::new(dir.path().into())),
        portraits: Arc::new(PortraitService::new(dir.path().into())),
    };
    let app = MimirApp::new(false, Arc::default(), None, Some(services));
    assert!(app.state.active_character_id.is_none());
    assert!(app.state.sde_base_url.is_empty());
    // Startup may seed a two-system reference for other tools. Exercise
    // routing with both synchronized tables actually empty.
    app.backends
        .as_ref()
        .unwrap()
        .db
        .lock()
        .unwrap()
        .execute_batch("DELETE FROM sde_stargates; DELETE FROM sde_solar_systems;")
        .unwrap();
    (dir, app)
}

fn request(app: &mut MimirApp, origin_id: i64, destination_id: i64) {
    app.state.exploration_route_request = Some(ExplorationRouteRequest {
        origin_id,
        destination_id,
        mode: RouteMode::Shortest,
        ship: None,
    });
    app.drain_exploration_requests();
}

#[test]
fn offline_gate_route_fresh_unsigned_store_and_demo_agree_with_map() {
    let (_dir, live) = unsigned();
    let demo = MimirApp::new(true, Arc::default(), None, None);
    for mut app in [live, demo] {
        app.ensure_starmap_universe();
        let graph = app.starmap_universe.clone().unwrap();
        let from = graph.index_of(JITA).unwrap();
        let to = graph.index_of(PERIMETER).unwrap();
        assert!(graph.gate_neighbors(from).contains(&to));
        assert!(Arc::ptr_eq(&graph, &app.state.gate_graph().unwrap()));
        for (a, b) in [(JITA, PERIMETER), (PERIMETER, JITA), (JITA, NEW_CALDARI)] {
            request(&mut app, a, b);
            let path = app
                .state
                .exploration_route_result
                .as_ref()
                .expect("public gate path");
            assert_eq!(path.system_ids, [a, b]);
            assert_eq!(path.steps[1].via, Some(RouteVia::Gate));
            assert!(graph
                .gate_neighbors(graph.index_of(a).unwrap())
                .contains(&graph.index_of(b).unwrap()));
            if b == NEW_CALDARI {
                assert_eq!(
                    path.ordered_names(&graph).unwrap().join("\n"),
                    "Jita\nNew Caldari"
                );
            }
        }
    }
}

#[test]
fn offline_gate_route_rejects_partial_graph_before_replacing_last_complete_one() {
    use crate::starmap::UniverseGraph;
    let db = db::open_in_memory().unwrap();
    db.execute_batch("INSERT INTO sde_meta VALUES ('release','first');
        INSERT INTO sde_solar_systems VALUES (1,'North',1,0.5,1,1,1), (2,'East',1,0.5,2,1,1), (3,'West',1,0.5,3,1,1);
        INSERT INTO sde_stargates VALUES (101,'',1,102,2), (102,'',2,101,1);").unwrap();
    let mut active = UniverseGraph::from_db_shared(&db).unwrap();
    let (_dir, mut app) = unsigned();
    let install = |app: &mut MimirApp, graph: &Arc<UniverseGraph>| {
        let mut data =
            ReferenceData::prepare(&db, false, Default::default(), Default::default()).unwrap();
        data.universe = Some(graph.clone());
        app.install_reference(data);
        app.ensure_starmap_universe();
        assert!(Arc::ptr_eq(app.starmap_universe.as_ref().unwrap(), graph));
        assert!(Arc::ptr_eq(&app.state.gate_graph().unwrap(), graph));
    };
    install(&mut app, &active);
    request(&mut app, 1, 2);
    let old = app.state.exploration_route_result.clone().unwrap();
    assert_eq!(old.ordered_names(&active).unwrap(), ["North", "East"]);
    let stale = BackendMsg::ExplorationRouteResult {
        pilot: None,
        generation: app.state.active_character_generation,
        revision: app.state.route_revision,
        route: Some(old),
    };
    let neighbors = |graph: &UniverseGraph| {
        graph
            .gate_neighbors(graph.index_of(1).unwrap())
            .iter()
            .map(|&n| graph.node(n).unwrap().name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(neighbors(&active), ["East"]);
    db.execute_batch(
        "UPDATE sde_meta SET value='second';
        UPDATE sde_stargates SET destination_system_id=3 WHERE stargate_id=101;",
    )
    .unwrap();
    assert!(UniverseGraph::from_db_shared(&db).is_err());
    assert!(Arc::ptr_eq(&active, &app.state.gate_graph().unwrap()));
    assert!(Arc::ptr_eq(&active, app.starmap_universe.as_ref().unwrap()));
    assert_eq!(neighbors(&active), ["East"]);
    db.execute_batch("UPDATE sde_stargates SET system_id=3 WHERE stargate_id=102;")
        .unwrap();
    active = UniverseGraph::from_db_shared(&db).unwrap();
    install(&mut app, &active);
    app.tx.send(stale);
    app.drain_requests();
    assert!(app.state.exploration_route_result.is_none());
    request(&mut app, 1, 2);
    assert!(app.state.exploration_route_result.is_none());
    request(&mut app, 1, 3);
    let route = app.state.exploration_route_result.as_ref().unwrap();
    assert_eq!(route.ordered_names(&active).unwrap(), ["North", "West"]);
    assert_eq!(neighbors(&active), ["West"]);
    assert!(active
        .gate_neighbors(active.index_of(2).unwrap())
        .is_empty());
    assert!(active.index_of(JITA).is_none());
}

#[test]
fn offline_gate_route_disconnected_pair_clears_previous_result() {
    let (_dir, mut app) = unsigned();
    request(&mut app, JITA, PERIMETER);
    request(&mut app, JITA, ISOLATED);
    assert!(app.state.exploration_route_result.is_none());
    assert!(app
        .state
        .exploration_route_message
        .as_deref()
        .is_some_and(|s| s.contains("No path")));
}

#[test]
fn offline_gate_route_only_active_pilot_can_use_verified_notebook_shortcut() {
    let (_dir, mut app) = unsigned();
    for id in [7, 8] {
        app.state.characters.push(CharacterRow {
            character_id: id,
            name: "Scout".into(),
            corporation_id: 1,
            alliance_id: None,
            is_active: false,
        });
    }
    app.state.set_active_character(7);
    let now = app.state.now_utc().timestamp();
    {
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        for pilot in &app.state.characters {
            repositories::upsert_character(&conn, pilot).unwrap();
        }
        let scan =
            notebook::parse_probe_scan("ABC-123\tCosmic Signature\tWormhole\tWormhole ABC-123")
                .unwrap();
        notebook::import_scan(&conn, 7, JITA, &scan.rows, now).unwrap();
        notebook::confirm_connection(
            &conn,
            &notebook::ConfirmConnection {
                character_id: 7,
                from_system_id: JITA,
                signature_id: "ABC-123".into(),
                to_system_id: ISOLATED,
                wormhole_code: "N944".into(),
                max_jump_mass_kg: Some(1_000_000),
                expires_at: Some(now + 3600),
                now,
            },
        )
        .unwrap();
        app.state.exploration_chain_edges = notebook::traversable_edges(&conn, 7, now).unwrap();
        app.state.exploration_loaded_for = Some(7);
    }
    request(&mut app, JITA, ISOLATED);
    let route = app
        .state
        .exploration_route_result
        .as_ref()
        .expect("verified shortcut");
    assert!(matches!(
        route.steps[1].via,
        Some(RouteVia::Wormhole { .. })
    ));
    let delayed = BackendMsg::ExplorationRouteResult {
        pilot: Some(7),
        generation: app.state.active_character_generation,
        revision: app.state.route_revision,
        route: Some(route.clone()),
    };
    let delayed_load = BackendMsg::ExplorationUpdated {
        character_id: 7,
        clipboard: false,
        generation: app.state.active_character_generation,
        edges: app.state.exploration_chain_edges.clone(),
        signatures: Vec::new(),
        signatures_system_id: None,
        status: "Old notebook".into(),
    };
    app.state.set_active_character(8);
    assert!(app.state.exploration_chain_edges.is_empty());
    assert!(app.state.exploration_route_result.is_none());
    request(&mut app, JITA, ISOLATED);
    assert!(app.state.exploration_route_result.is_none());
    app.state.set_active_character(7);
    app.tx.send(delayed_load);
    app.tx.send(delayed);
    app.drain_requests();
    assert!(app.state.exploration_chain_edges.is_empty());
    assert!(app.state.exploration_route_result.is_none());
    request(&mut app, JITA, ISOLATED);
    assert!(app.state.exploration_route_result.is_some());
    app.state.remove_character(7);
    {
        let conn = app.backends.as_ref().unwrap().db.lock().unwrap();
        assert!(repositories::delete_character(&conn, 7).unwrap());
        assert!(notebook::traversable_edges(&conn, 7, now)
            .unwrap()
            .is_empty());
    }
    assert!(app.state.exploration_route_result.is_none());
    request(&mut app, JITA, ISOLATED);
    assert!(app.state.exploration_route_result.is_none());
}
