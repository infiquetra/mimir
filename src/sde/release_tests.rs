//! End-to-end release tests use a loopback server and disposable SQLite files.
use super::{http_sync::*, *};
use crate::storage::db;
use serde_json::json;
use std::{
    io::Write,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TABLES: &[&str] = &[
    "types",
    "groups",
    "categories",
    "mapSolarSystems",
    "mapStargates",
    "dogmaAttributes",
    "dogmaEffects",
    "typeDogma",
    "blueprints",
    "planetSchematics",
    "mapStars",
    "mapPlanets",
    "mapMoons",
    "mapAsteroidBelts",
    "npcStations",
    "npcCorporations",
    "stationOperations",
];
const FIRST: &str = "20261210T110000Z";
const SECOND: &str = "20261210T120000Z";

#[derive(Default)]
struct Server {
    second: bool,
    fault: &'static str,
    requests: Vec<String>,
}

fn rows(table: &str, second: bool, fault: &str) -> String {
    let name = if second { "Alloy" } else { "Ore" };
    let dest = if fault == "reference" {
        44
    } else if second {
        33
    } else {
        22
    };
    let values = match table {
        "types" => vec![
            json!({"typeID":1, "groupID":25, "published":true, "volume":10000.0, "name":{"en":name}}),
            json!({"typeID":2, "groupID":25, "published":true, "volume":1.0, "name":{"en":"Plate"}}),
            json!({"typeID":3, "groupID":25, "published":true, "volume":0.01, "name":{"en":"Blueprint"}}),
        ],
        "groups" => vec![json!({"groupID":25, "categoryID":6, "name":{"en":"Frigate"}})],
        "categories" => vec![json!({"categoryID":6, "name":{"en":"Ship"}})],
        "mapSolarSystems" => [(11, "North"), (22, "East"), (33, "West")]
            .into_iter()
            .map(|(id, name)| {
                json!({
                    "solarSystemID":id, "name":{"en":name}, "regionID":1,
                    "securityStatus":0.5, "position":{"x":id, "y":0, "z":1}
                })
            })
            .collect(),
        "mapStargates" => vec![
            json!({"stargateID":101, "solarSystemID":11,
                   "destination":{"solarSystemID":dest, "stargateID":102}}),
            json!({"stargateID":102, "solarSystemID":dest,
                   "destination":{"solarSystemID":11, "stargateID":101}}),
        ],
        "dogmaAttributes" => vec![json!({"attributeID":37, "name":"maxVelocity"})],
        "dogmaEffects" => vec![json!({"effectID":4, "name":"shieldBoosting"})],
        "typeDogma" => vec![json!({
            "typeID":1, "dogmaAttributes":[{"attributeID":37, "value":123}],
            "dogmaEffects":[{"effectID":4, "isDefault":false}]
        })],
        "blueprints" => vec![json!({
            "blueprintTypeID":3, "maxProductionLimit":300,
            "activities":{"manufacturing":{
                "time":600, "materials":[{"quantity":2, "typeID":1}],
                "products":[{"quantity":1, "typeID":2}]
            }}
        })],
        "planetSchematics" => vec![json!({
            "schematicID":65, "cycleTime":3600, "name":{"en":"Plate"}, "pins":[3],
            "types":[{"typeID":1, "isInput":true, "quantity":40},
                     {"typeID":2, "isInput":false, "quantity":5}]
        })],
        "mapStars" => vec![json!({"starID":110, "solarSystemID":11})],
        "mapPlanets" => vec![json!({
            "planetID":111, "solarSystemID":11, "celestialIndex":1, "orbitID":110
        })],
        "mapMoons" => vec![json!({
            "moonID":112, "solarSystemID":11, "celestialIndex":1, "orbitID":111, "orbitIndex":1
        })],
        "mapAsteroidBelts" => vec![json!({
            "asteroidBeltID":113, "solarSystemID":11, "celestialIndex":1, "orbitID":111, "orbitIndex":1
        })],
        "npcCorporations" => vec![json!({"corporationID":210, "name":{"en":"Labs"}})],
        "stationOperations" => vec![json!({"operationID":310, "operationName":{"en":"Research"}})],
        "npcStations" => vec![json!({
            "stationID":410, "ownerID":210, "operationID":310, "solarSystemID":11,
            "orbitID":112, "celestialIndex":1, "orbitIndex":1, "useOperationName":true
        })],
        "_changes" => vec![json!({
            "comparedWith":format!("tranquility@{FIRST}"),
            "tables":[{"table":"types", "changed":{"ints":[1], "strings":[]}},
                      {"table":"mapStargates", "changed":{"ints":[101,102], "strings":[]}}]
        })],
        "_schemaChangelog" => vec![json!({
            "afterBuildNumber":77, "date":"2026-11-01", "tables":[{"table":"groups", "fields":[]}]
        })],
        _ => panic!("unexpected table"),
    };
    values.iter().map(|v| format!("{v}\n")).collect()
}

async fn fixture() -> (SdeSync, Arc<Mutex<Server>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = SdeSync::new(format!("{origin}/tranquility/latest/")).unwrap();
    let state = Arc::new(Mutex::new(Server::default()));
    let shared = state.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buffer = [0; 4096];
            let n = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..n]);
            let Some(path) = request.split_ascii_whitespace().nth(1) else {
                continue;
            };
            let (second, fault) = {
                let mut s = shared.lock().unwrap();
                s.requests.push(path.into());
                (s.second, s.fault)
            };
            let release = if second { SECOND } else { FIRST };
            let root = format!("/tranquility/{release}/");
            let mut header = "200 OK".to_string();
            let mut truncated = false;
            let mut size_override = None;
            let mut bytes = Vec::new();
            if path == "/tranquility/latest/" {
                let target = if fault == "redirect" {
                    "http://localhost:1/secret"
                } else {
                    &root
                };
                header = format!("302 Found\r\nLocation: {target}");
            } else if path == root {
                let mut tables = serde_json::Map::new();
                for &table in TABLES.iter().chain(&["_changes", "_schemaChangelog"]) {
                    if fault == "missing" && table == "blueprints" {
                        continue;
                    }
                    let version = if second && table == "types" {
                        "b".repeat(64)
                    } else {
                        "a".repeat(64)
                    };
                    let folder = if fault == "mixed" && table == "types" {
                        "/tranquility/latest/"
                    } else {
                        &root
                    };
                    let mut entry = json!({
                        "version": version,
                        "jsonl": {"url": format!("{origin}{folder}data/{table}.jsonl")}
                    });
                    if table == "_changes" && (fault == "expired" || fault == "record") {
                        entry["record"] = json!({
                            "urlTemplate": format!("{origin}{folder}_changes/{{key}}.json")
                        });
                    }
                    tables.insert(table.to_owned(), entry);
                }
                header.push_str("\r\nETag: \"build77\"");
                if second && request.to_ascii_lowercase().contains("if-none-match:") {
                    header = "304 Not Modified".into();
                }
                bytes = json!({"buildNumber":77,"release":release,"tables":tables})
                    .to_string()
                    .into_bytes();
                if fault == "oversize" {
                    size_override = Some(usize::MAX / 2);
                }
                if fault == "bomb" {
                    bytes = vec![b' '; 4 * 1024 * 1024 + 1];
                }
            } else if path == format!("{root}data/types.jsonl") {
                let version = if fault == "wrong_blob" {
                    "c"
                } else if second {
                    "b"
                } else {
                    "a"
                };
                header = format!("302 Found\r\nLocation: /blobs/{}.jsonl", version.repeat(64));
            } else if path.starts_with("/blobs/") {
                bytes = rows("types", second, fault).into_bytes();
            } else if path == format!("{root}_changes/tranquility@{FIRST}.json") {
                if fault == "expired" {
                    header = "404 Not Found".into();
                } else {
                    bytes = rows("_changes", second, fault).into_bytes();
                }
            } else if let Some(table) = path
                .strip_prefix(&format!("{root}data/"))
                .and_then(|v| v.strip_suffix(".jsonl"))
            {
                bytes = rows(table, second, fault).into_bytes();
                truncated = fault == "interrupt" && table == "mapStargates";
            } else {
                header = "404 Not Found".into();
            }
            if !bytes.is_empty() {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(&bytes).unwrap();
                bytes = encoder.finish().unwrap();
                header.push_str("\r\nContent-Encoding: gzip");
            }
            let length = size_override.unwrap_or(bytes.len());
            if truncated {
                bytes.truncate(bytes.len() / 2);
            }
            if fault == "stream" && path == root {
                header = "200 OK".into();
                bytes = vec![b'x'; 2 * 1024 * 1024 + 1];
            } else {
                header.push_str(&format!("\r\nContent-Length: {length}"));
            }
            let _ = socket
                .write_all(format!("HTTP/1.1 {header}\r\nConnection: close\r\n\r\n").as_bytes())
                .await;
            let _ = socket.write_all(&bytes).await;
        }
    });
    (client, state)
}

async fn sync(client: &SdeSync, conn: &mut rusqlite::Connection) -> AppResult<SyncOutcome> {
    let snapshot = read_snapshot(conn)?;
    match client.fetch_if_allowed(&snapshot, false).await? {
        FetchOutcome::Ready(build) => commit_fetched_build(conn, &snapshot, *build),
        FetchOutcome::NotModified { build_number } => Ok(SyncOutcome::NotModified { build_number }),
        FetchOutcome::SkippedDemo => panic!("live sync skipped"),
    }
}

fn check_release(conn: &rusqlite::Connection, release: &str, item: &str, destination: &str) {
    assert_eq!(
        local_meta(conn, "release").unwrap().as_deref(),
        Some(release)
    );
    assert_eq!(local_build_number(conn).unwrap(), 77);
    let name: String = conn
        .query_row("SELECT name FROM sde_types WHERE type_id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(name, item);
    let map = crate::starmap::UniverseGraph::from_db(conn).unwrap();
    let from = map.index_of(11).unwrap();
    let neighbors = map.gate_neighbors(from);
    assert_eq!(neighbors.len(), 1);
    assert_eq!(map.node(neighbors[0]).unwrap().name, destination);
    let edges = crate::exploration::router::stargate_edges(&map);
    assert!(edges
        .iter()
        .any(|e| e.from_id == 11 && map.index_of(e.to_id) == Some(neighbors[0])));
}

#[test]
fn same_build_release_official_default() {
    assert_eq!(
        SdeSync::new(String::new())
            .unwrap()
            .base_url()
            .trim_end_matches('/'),
        "https://sde.evetech.net/tranquility/latest"
    );
}

#[tokio::test]
async fn offline_gate_route_release_removal_and_interrupted_update_are_atomic() {
    use crate::exploration::router::{find_route, stargate_edges, system_nodes, RouteMode};
    use crate::starmap::UniverseGraph;
    let (client, server) = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("routes.db");
    let mut conn = db::open_db(&path).unwrap();
    let verify = |graph: &UniverseGraph, release: &str, destination: &str, disconnected: &str| {
        assert_eq!(graph.source_label(), format!("Synced gates · {release}"));
        let start = graph.resolve_system("North").unwrap();
        let map = graph
            .gate_neighbors(graph.index_of(start).unwrap())
            .iter()
            .map(|&index| ("North", graph.node(index).unwrap().name.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(map, [("North", destination)]);
        let nodes = system_nodes(graph, None);
        let edges = stargate_edges(graph);
        let route = |end| {
            find_route(
                &nodes,
                &edges,
                start,
                graph.resolve_system(end).unwrap(),
                RouteMode::Shortest,
                None,
                0,
            )
        };
        let ordered = route(destination).unwrap();
        assert_eq!(
            ordered.ordered_names(graph).unwrap(),
            ["North", destination]
        );
        assert!(route(disconnected).is_none());
    };
    let before = read_snapshot(&conn).unwrap();
    let FetchOutcome::Ready(first) = client.fetch_build(&before).await.unwrap() else {
        panic!("missing first release")
    };
    let (_, data) = publish::commit(&mut conn, &before, *first).unwrap();
    let current = data.unwrap().universe.unwrap();
    verify(&current, FIRST, "East", "West");
    {
        let mut state = server.lock().unwrap();
        state.second = true;
        state.fault = "interrupt";
    }
    assert!(sync(&client, &mut conn).await.is_err());
    verify(&current, FIRST, "East", "West");
    drop(conn);
    let mut conn = db::open_db(&path).unwrap();
    let restored = super::reference::ReferenceData::installed(&conn).unwrap();
    verify(&restored.universe.unwrap(), FIRST, "East", "West");
    server.lock().unwrap().fault = "";
    let before = read_snapshot(&conn).unwrap();
    let FetchOutcome::Ready(next) = client.fetch_build(&before).await.unwrap() else {
        panic!("missing next release")
    };
    let (_, data) = publish::commit(&mut conn, &before, *next).unwrap();
    verify(&data.unwrap().universe.unwrap(), SECOND, "West", "East");
    let restored = super::reference::ReferenceData::installed(&conn).unwrap();
    verify(&restored.universe.unwrap(), SECOND, "West", "East");
}

#[tokio::test]
async fn saved_plan_impact_publication_is_atomic_persistent_and_scoped_to_pilot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot.db");
    let (client, state) = fixture().await;
    let mut conn = db::open_db(&path).unwrap();
    sync(&client, &mut conn).await.unwrap();
    conn.execute_batch("INSERT INTO characters(character_id) VALUES(1),(2)")
        .unwrap();
    impact::refresh(
        &mut conn,
        1,
        None,
        Some(impact::Production {
            name: "Plate job".into(),
            product_type_id: 2,
            quantity: 3,
            buy_type_ids: Default::default(),
        }),
    )
    .unwrap();
    let report = |db: &rusqlite::Connection| impact::load_report(db, 1).unwrap().unwrap();
    let old = report(&conn);
    assert_eq!(old.revision.industry, FIRST);
    assert_eq!(old.plans[0].status, impact::Status::Valid);
    state.lock().unwrap().second = true;
    // Fail after impact evaluation, before release publication completes.
    conn.execute_batch(
        "CREATE TEMP TRIGGER abort_publication BEFORE DELETE ON sde_meta
        BEGIN SELECT RAISE(ABORT,'test rollback'); END;",
    )
    .unwrap();
    assert!(sync(&client, &mut conn).await.is_err());
    assert_eq!(report(&conn), old);
    check_release(&conn, FIRST, "Ore", "East");
    conn.execute_batch("DROP TRIGGER abort_publication")
        .unwrap();
    sync(&client, &mut conn).await.unwrap();
    let compared = report(&conn);
    assert_eq!(compared.previous.as_ref().unwrap().industry, FIRST);
    assert_eq!(compared.revision.industry, SECOND);
    assert_eq!(compared.rerun, 1);
    assert_eq!(compared.replay, impact::Replay::Targeted);
    assert!(conn
        .query_row(
            "SELECT previous IS NOT NULL FROM saved_plan_impact",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    let writes = conn.total_changes();
    sync(&client, &mut conn).await.unwrap();
    assert_eq!(conn.total_changes(), writes);
    drop(conn);
    let conn = db::open_db(&path).unwrap();
    assert_eq!(report(&conn), compared);
    assert!(impact::load_report(&conn, 2).unwrap().is_none());
    crate::storage::repositories::delete_character(&conn, 1).unwrap();
    assert!(impact::load_report(&conn, 1).unwrap().is_none());
}

#[tokio::test]
async fn same_build_release_changes_route_once_and_skips_unchanged_tables() {
    let (client, state) = fixture().await;
    let mut conn = db::open_in_memory().unwrap();
    let before = read_snapshot(&conn).unwrap();
    assert!(matches!(
        client.fetch_if_allowed(&before, true).await.unwrap(),
        FetchOutcome::SkippedDemo
    ));
    assert!(state.lock().unwrap().requests.is_empty());
    sync(&client, &mut conn).await.unwrap();
    check_release(&conn, FIRST, "Ore", "East");
    let old = read_snapshot(&conn).unwrap();
    {
        let mut s = state.lock().unwrap();
        s.second = true;
        s.requests.clear();
    }
    let FetchOutcome::Ready(late) = client.fetch_build(&old).await.unwrap() else {
        panic!("missing delta")
    };
    sync(&client, &mut conn).await.unwrap();
    check_release(&conn, SECOND, "Alloy", "West");
    let installed = read_snapshot(&conn).unwrap();
    assert_eq!(
        installed.updated_tables,
        ["groups", "mapStargates", "types"]
    );
    assert!(installed.checked_at.is_some());
    let recovered = super::reference::ReferenceData::installed(&conn).unwrap();
    assert_eq!(recovered.items[&1], "Alloy");
    assert_eq!(recovered.fittings.repackaged_volume(1), Some(2500.0));
    assert_eq!(recovered.dogma.unwrap().attribute(1, 37), Some(123.0));
    assert!(recovered.industry.unwrap().is_manufacturing_blueprint(3));
    assert_eq!(recovered.planets.unwrap().schematic_count(), 1);
    {
        let mut s = state.lock().unwrap();
        for table in [
            "_changes",
            "_schemaChangelog",
            "groups",
            "types",
            "mapStargates",
        ] {
            assert!(s
                .requests
                .iter()
                .any(|r| r.ends_with(&format!("/{table}.jsonl"))));
        }
        assert!(!s.requests.iter().any(|r| r.ends_with("/blueprints.jsonl")));
        s.requests.clear();
    }
    conn.execute_batch("CREATE TRIGGER forbid_swap BEFORE DELETE ON sde_types BEGIN SELECT RAISE(ABORT,'unexpected replacement'); END;").unwrap();
    assert!(matches!(
        commit_fetched_build(&mut conn, &old, *late).unwrap(),
        SyncOutcome::NotModified { .. }
    ));
    assert!(matches!(
        sync(&client, &mut conn).await.unwrap(),
        SyncOutcome::NotModified { .. }
    ));
    assert_eq!(state.lock().unwrap().requests.len(), 2);
}

#[tokio::test]
async fn same_build_release_record_delta_survives_concurrent_check() {
    let (client, state) = fixture().await;
    let mut conn = db::open_in_memory().unwrap();
    sync(&client, &mut conn).await.unwrap();
    let installed = read_snapshot(&conn).unwrap();
    {
        let mut s = state.lock().unwrap();
        s.second = true;
        s.fault = "record";
        s.requests.clear();
    }
    let FetchOutcome::Ready(delta) = client.fetch_build(&installed).await.unwrap() else {
        panic!("missing delta")
    };
    // A second window checked for updates, without publishing any data.
    conn.execute("UPDATE sde_meta SET value='1' WHERE key='checked_at'", [])
        .unwrap();
    commit_fetched_build(&mut conn, &installed, *delta).unwrap();
    check_release(&conn, SECOND, "Alloy", "West");
    let s = state.lock().unwrap();
    assert!(s.requests.contains(&format!(
        "/tranquility/{SECOND}/_changes/tranquility@{FIRST}.json"
    )));
    assert!(!s.requests.iter().any(|r| r.ends_with("blueprints.jsonl")));
}

#[tokio::test]
async fn same_build_release_expired_delta_replaces_full_snapshot() {
    let (client, state) = fixture().await;
    let mut conn = db::open_in_memory().unwrap();
    sync(&client, &mut conn).await.unwrap();
    {
        let mut s = state.lock().unwrap();
        s.second = true;
        s.fault = "expired";
        s.requests.clear();
    }
    sync(&client, &mut conn).await.unwrap();
    check_release(&conn, SECOND, "Alloy", "West");
    assert!(state.lock().unwrap().requests.contains(&format!(
        "/tranquility/{SECOND}/_changes/tranquility@{FIRST}.json"
    )));
    for table in TABLES {
        assert!(state
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.ends_with(&format!("/{table}.jsonl"))));
    }
}

#[tokio::test]
async fn same_build_release_interruption_and_invalid_references_survive_restart() {
    let (client, state) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let mut conn = db::open_db(&path).unwrap();
    sync(&client, &mut conn).await.unwrap();
    for fault in ["interrupt", "reference", "missing", "mixed", "wrong_blob"] {
        {
            let mut s = state.lock().unwrap();
            s.second = true;
            s.fault = fault;
        }
        assert!(sync(&client, &mut conn).await.is_err(), "{fault}");
        drop(conn);
        conn = db::open_db(&path).unwrap();
        check_release(&conn, FIRST, "Ore", "East");
        let recovered = super::reference::ReferenceData::installed(&conn).unwrap();
        let mut names = crate::names::NameResolver::new();
        names.install_static(recovered.items, recovered.locations);
        assert_eq!(names.name(1), "Ore");
        assert_eq!(names.location_name(410), "North I - Moon 1 - Labs Research");
    }
    state.lock().unwrap().fault = "";
    conn.execute_batch("CREATE TRIGGER stop_publish BEFORE INSERT ON sde_stargates BEGIN SELECT RAISE(ABORT,'stop'); END").unwrap();
    assert!(sync(&client, &mut conn).await.is_err());
    check_release(&conn, FIRST, "Ore", "East");
}

#[tokio::test]
async fn same_build_release_rejects_redirects_and_unbounded_bodies() {
    let (client, state) = fixture().await;
    let mut conn = db::open_in_memory().unwrap();
    for (fault, reason) in [
        ("redirect", "redirect"),
        ("oversize", "too large"),
        ("bomb", "too large"),
        ("stream", "too large"),
    ] {
        state.lock().unwrap().fault = fault;
        let text = sync(&client, &mut conn).await.unwrap_err().to_string();
        assert!(
            text.contains(reason) && !text.contains("secret"),
            "{fault}: {text}"
        );
        assert_eq!(local_build_number(&conn).unwrap(), 0);
    }
}

#[tokio::test]
async fn same_build_release_migrates_legacy_mirror_without_trusting_its_validator() {
    let (client, _) = fixture().await;
    let mut conn = db::open_in_memory().unwrap();
    ensure_embedded_baseline(&mut conn).unwrap();
    conn.execute_batch("UPDATE sde_meta SET value='77' WHERE key='build_number'; INSERT INTO sde_meta VALUES ('etag','legacy');").unwrap();
    sync(&client, &mut conn).await.unwrap();
    check_release(&conn, FIRST, "Ore", "East");
}
