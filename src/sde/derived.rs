//! Names and volumes derived from one staged CCP Static Data Export release.

use std::collections::{HashMap, HashSet};

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{de::DeserializeOwned, Deserialize};

use crate::error::{AppError, AppResult};

#[derive(Default)]
pub struct Derived {
    pub locations: HashMap<i64, String>,
    pub packaged_volumes: HashMap<i64, f64>,
    pub volumes: HashMap<i64, f64>,
}

/// Read the caller's staged records so all references and output belong to one release.
pub fn resolve(conn: &Connection) -> AppResult<Derived> {
    let mut derived = Derived {
        locations: resolve_locations(conn)?,
        ..Derived::default()
    };

    let mut categories = HashSet::new();
    visit_records(conn, "categories", |id, _: serde::de::IgnoredAny| {
        categories.insert(id);
        Ok(())
    })?;

    let mut groups = HashMap::new();
    visit_records(conn, "groups", |id, record: Group| {
        if !categories.contains(&record.category_id) {
            return Err(invalid("groups", "category reference is missing"));
        }
        groups.insert(id, record.category_id);
        Ok(())
    })?;

    visit_records(conn, "types", |id, record: ItemType| {
        let category = groups
            .get(&record.group_id)
            .ok_or_else(|| invalid("types", "group reference is missing"))?;
        let volume = checked_volume(record.volume)?;
        let explicit_packaged = checked_volume(record.packaged_volume)?;
        if let Some(volume) = volume {
            if explicit_packaged.is_some_and(|packaged| packaged > volume) {
                return Err(invalid("types", "packaged volume exceeds assembled volume"));
            }
            derived.volumes.insert(id, volume);
        }

        let packaged = explicit_packaged
            .or_else(|| {
                if record.is_repackable == Some(false) {
                    return None;
                }
                match *category {
                    SHIP_CATEGORY => ship_packaged_volume(id, record.group_id)
                        .filter(|packaged| volume.is_none_or(|volume| *packaged <= volume)),
                    CELESTIAL_CATEGORY => volume
                        .and_then(|volume| container_packaged_volume(id, record.group_id, volume)),
                    _ => None,
                }
            })
            .or(volume);
        if let Some(packaged) = packaged {
            derived.packaged_volumes.insert(id, packaged);
        }
        Ok(())
    })?;

    tracing::debug!(
        locations = derived.locations.len(),
        packaged_volumes = derived.packaged_volumes.len(),
        volumes = derived.volumes.len(),
        "[SDE] resolved staged location names and inventory volumes"
    );
    Ok(derived)
}

fn resolve_locations(conn: &Connection) -> AppResult<HashMap<i64, String>> {
    // Format and precedence follow the Celestial names section of
    // https://developers.eveonline.com/docs/guides/staticdata/#celestial-names.
    let mut locations = HashMap::new();
    visit_records(conn, "mapSolarSystems", |id, record: Named| {
        insert_location(
            &mut locations,
            id,
            id,
            LocationKind::SolarSystem,
            record.name.into_text("mapSolarSystems")?,
            "mapSolarSystems",
        )
    })?;

    visit_records(conn, "mapStars", |id, record: Star| {
        let table = "mapStars";
        let system_name = orbit_name(
            &locations,
            record.solar_system_id,
            record.solar_system_id,
            &[LocationKind::SolarSystem],
            table,
        )?;
        let name = match record.name {
            Some(name) => name.into_text(table)?,
            None => system_name.to_owned(),
        };
        insert_location(
            &mut locations,
            id,
            record.solar_system_id,
            LocationKind::Star,
            name,
            table,
        )
    })?;

    for (table, kind, parent_kind, orbit_label) in [
        ("mapPlanets", LocationKind::Planet, LocationKind::Star, None),
        (
            "mapMoons",
            LocationKind::Moon,
            LocationKind::Planet,
            Some("Moon"),
        ),
        (
            "mapAsteroidBelts",
            LocationKind::AsteroidBelt,
            LocationKind::Planet,
            Some("Asteroid Belt"),
        ),
    ] {
        visit_records(conn, table, |id, record: Orbiting| {
            let parent = orbit_name(
                &locations,
                record.orbit_id,
                record.solar_system_id,
                &[parent_kind],
                table,
            )?;
            let name = match (record.name, orbit_label) {
                (Some(name), _) => name.into_text(table)?,
                (None, Some(label)) => {
                    let index = record
                        .orbit_index
                        .filter(|index| *index > 0)
                        .ok_or_else(|| invalid(table, "orbit index must be positive"))?;
                    format!("{parent} - {label} {index}")
                }
                (None, None) => {
                    let index = record
                        .celestial_index
                        .filter(|index| (1..=3999).contains(index))
                        .ok_or_else(|| {
                            invalid(table, "celestial index is outside Roman numeral range")
                        })?;
                    format!("{parent} {}", roman_numeral(index))
                }
            };
            insert_location(
                &mut locations,
                id,
                record.solar_system_id,
                kind,
                name,
                table,
            )
        })?;
    }

    let mut corporations = HashMap::new();
    visit_records(conn, "npcCorporations", |id, record: Named| {
        corporations.insert(id, record.name.into_text("npcCorporations")?);
        Ok(())
    })?;
    let mut operations = HashMap::new();
    visit_records(conn, "stationOperations", |id, record: StationOperation| {
        operations.insert(id, record.operation_name.into_text("stationOperations")?);
        Ok(())
    })?;
    visit_records(conn, "npcStations", |id, record: Station| {
        let table = "npcStations";
        let orbit = orbit_name(
            &locations,
            record.orbit_id,
            record.solar_system_id,
            &[LocationKind::Star, LocationKind::Planet, LocationKind::Moon],
            table,
        )?;
        let owner = corporations
            .get(&record.owner_id)
            .ok_or_else(|| invalid(table, "owner reference is missing"))?;
        let operation = operations
            .get(&record.operation_id)
            .ok_or_else(|| invalid(table, "operation reference is missing"))?;

        let name = match record.name {
            Some(name) => name.into_text(table)?,
            None if record.use_operation_name => format!("{orbit} - {owner} {operation}"),
            None => format!("{orbit} - {owner}"),
        };
        insert_location(
            &mut locations,
            id,
            record.solar_system_id,
            LocationKind::Station,
            name,
            table,
        )
    })?;
    Ok(locations
        .into_iter()
        .map(|(id, location)| (id, location.name))
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocationKind {
    SolarSystem,
    Star,
    Planet,
    Moon,
    AsteroidBelt,
    Station,
}

struct Location {
    solar_system_id: i64,
    kind: LocationKind,
    name: String,
}

fn insert_location(
    locations: &mut HashMap<i64, Location>,
    id: i64,
    solar_system_id: i64,
    kind: LocationKind,
    name: String,
    table: &str,
) -> AppResult<()> {
    let location = Location {
        solar_system_id,
        kind,
        name,
    };
    if locations.insert(id, location).is_some() {
        return Err(invalid(table, "location key is already in use"));
    }
    Ok(())
}

fn orbit_name<'a>(
    locations: &'a HashMap<i64, Location>,
    orbit_id: i64,
    solar_system_id: i64,
    parent_kinds: &[LocationKind],
    table: &str,
) -> AppResult<&'a str> {
    let parent = locations
        .get(&orbit_id)
        .ok_or_else(|| invalid(table, "orbit reference is missing"))?;
    if parent.solar_system_id != solar_system_id || !parent_kinds.contains(&parent.kind) {
        return Err(invalid(
            table,
            "orbit reference points to the wrong location",
        ));
    }
    Ok(&parent.name)
}

fn roman_numeral(mut index: u16) -> String {
    let mut text = String::new();
    for (value, roman) in [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ] {
        while index >= value {
            text.push_str(roman);
            index -= value;
        }
    }
    text
}

const CELESTIAL_CATEGORY: i64 = 2;
const SHIP_CATEGORY: i64 = 6;

// Match groups and exceptional hulls against CCP's types and groups tables.
// Explicit packagedVolume always wins when present in the staged release.
fn ship_packaged_volume(type_id: i64, group_id: i64) -> Option<f64> {
    match group_id {
        29 | 31 | 1022 => Some(500.0), // Capsules, shuttles, prototype exploration ships.
        25 | 237 | 324 | 830 | 831 | 834 | 893 | 1283 | 1527 => Some(2_500.0),
        463 | 543 => Some(3_750.0), // Mining barges and exhumers.
        420 | 541 | 963 | 1305 | 1534 => Some(5_000.0), // Destroyers and strategic cruisers.
        26 | 358 | 832 | 833 | 894 | 906 | 1972 | 5087 => Some(10_000.0),
        419 | 540 | 1201 => Some(15_000.0), // Battlecruisers.
        28 | 380 | 1202 => Some(20_000.0),  // Haulers.
        941 if type_id == 42244 => Some(50_000.0), // Porpoise.
        27 | 898 | 900 | 4902 => Some(50_000.0), // Battleships and expedition command ships.
        941 => Some(500_000.0),             // Orca and its development edition.
        485 | 513 | 547 | 659 | 883 | 902 | 1538 | 4594 | 5120 => Some(1_300_000.0),
        30 => Some(10_000_000.0), // Titans.
        _ => None,
    }
}

// Container groups overlap in assembled volume. Apply each rule within its
// group to the sizes sold on the market (see UniWiki's Containers tables).
fn container_packaged_volume(type_id: i64, group_id: i64, volume: f64) -> Option<f64> {
    match (group_id, volume) {
        (340, 100.0) if type_id == 56362 => None, // GM's Secret Stash Container.
        (12 | 340 | 448, 100.0) => Some(10.0),
        (12 | 340 | 448, 325.0) => Some(33.0),
        (12 | 340 | 448, 650.0) => Some(65.0),
        (340, 1_500.0 | 3_000.0) => Some(volume / 10.0),
        (448, 2_000_000.0) => Some(10_000.0), // Station Container.
        (448, 5_000_000.0 | 10_000_000.0)
        | (649, 1_000.0 | 5_000.0 | 10_000.0 | 50_000.0 | 120_000.0 | 250_000.0) => {
            Some(volume / 100.0)
        }
        _ => None,
    }
}

fn checked_volume(volume: Option<f64>) -> AppResult<Option<f64>> {
    if volume.is_some_and(|volume| !volume.is_finite() || volume < 0.0) {
        return Err(invalid("types", "volume must be finite and nonnegative"));
    }
    Ok(volume)
}

fn visit_records<R: DeserializeOwned>(
    conn: &Connection,
    table: &str,
    mut visit: impl FnMut(i64, R) -> AppResult<()>,
) -> AppResult<()> {
    let mut statement = conn.prepare(
        "SELECT record_id, data FROM sde_records WHERE table_name = ?1 ORDER BY record_id",
    )?;
    let mut rows = statement.query([table])?;
    while let Some(row) = rows.next()? {
        let ValueRef::Text(raw) = row.get_ref(1)? else {
            return Err(invalid(table, "record is not text"));
        };
        // Deserialize only the needed fields, and discard the parser's error
        // because its display string can contain an untrusted raw value.
        let record =
            serde_json::from_slice(raw).map_err(|_| invalid(table, "invalid record format"))?;
        visit(row.get(0)?, record)?;
    }
    Ok(())
}

fn invalid(table: &str, reason: &str) -> AppError {
    AppError::Message(format!("[SDE] {table}: {reason}"))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Name {
    Localized { en: String },
    Plain(String),
}

impl Name {
    fn into_text(self, table: &str) -> AppResult<String> {
        let text = match self {
            Self::Localized { en } => en,
            Self::Plain(text) => text,
        };
        if !crate::names::resolver::is_displayable_name(&text)
            || text.len() > 512
            || text.chars().any(char::is_control)
        {
            return Err(invalid(table, "invalid English display name"));
        }
        Ok(text)
    }
}

#[derive(Deserialize)]
struct Named {
    name: Name,
}

#[derive(Deserialize)]
struct Star {
    #[serde(rename = "solarSystemID")]
    solar_system_id: i64,
    #[serde(rename = "uniqueName", alias = "name")]
    name: Option<Name>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Orbiting {
    #[serde(rename = "solarSystemID")]
    solar_system_id: i64,
    #[serde(rename = "orbitID")]
    orbit_id: i64,
    celestial_index: Option<u16>,
    orbit_index: Option<u16>,
    #[serde(rename = "uniqueName", alias = "name")]
    name: Option<Name>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StationOperation {
    operation_name: Name,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Station {
    #[serde(rename = "solarSystemID")]
    solar_system_id: i64,
    #[serde(rename = "orbitID")]
    orbit_id: i64,
    #[serde(rename = "ownerID")]
    owner_id: i64,
    #[serde(rename = "operationID")]
    operation_id: i64,
    use_operation_name: bool,
    #[serde(rename = "uniqueName", alias = "name")]
    name: Option<Name>,
}

#[derive(Deserialize)]
struct Group {
    #[serde(rename = "categoryID")]
    category_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemType {
    #[serde(rename = "groupID")]
    group_id: i64,
    is_repackable: Option<bool>,
    packaged_volume: Option<f64>,
    volume: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn staged_records() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sde_records (
                table_name TEXT NOT NULL,
                record_id INTEGER NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY (table_name, record_id)
            ) WITHOUT ROWID;",
        )
        .unwrap();
        conn
    }

    fn put(conn: &Connection, table: &str, id: i64, data: Value) {
        conn.execute(
            "INSERT INTO sde_records VALUES (?1, ?2, ?3)",
            rusqlite::params![table, id, data.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn same_build_release_derives_celestial_and_station_names() {
        let conn = staged_records();
        for (table, id, data) in [
            ("mapSolarSystems", 1, json!({"name":{"en":"New Eden"}})),
            ("mapStars", 2, json!({"solarSystemID":1})),
            (
                "mapPlanets",
                3,
                json!({"orbitID":2,"solarSystemID":1,"celestialIndex":9}),
            ),
            (
                "mapPlanets",
                4,
                json!({"orbitID":2,"solarSystemID":1,"celestialIndex":10,"uniqueName":{"en":"Home"}}),
            ),
            (
                "mapMoons",
                5,
                json!({"orbitID":3,"solarSystemID":1,"orbitIndex":2}),
            ),
            (
                "mapAsteroidBelts",
                6,
                json!({"orbitID":4,"solarSystemID":1,"orbitIndex":1}),
            ),
            (
                "npcCorporations",
                7,
                json!({"name":{"en":"Federation Navy"}}),
            ),
            (
                "stationOperations",
                8,
                json!({"operationName":{"en":"Assembly Plant"}}),
            ),
            (
                "npcStations",
                9,
                json!({"orbitID":5,"solarSystemID":1,"ownerID":7,"operationID":8,"useOperationName":true}),
            ),
            (
                "npcStations",
                10,
                json!({"orbitID":4,"solarSystemID":1,"ownerID":7,"operationID":8,"useOperationName":false}),
            ),
            (
                "npcStations",
                11,
                json!({"orbitID":2,"solarSystemID":1,"ownerID":7,"operationID":8,"useOperationName":false}),
            ),
        ] {
            put(&conn, table, id, data);
        }

        let derived = resolve(&conn).unwrap();
        for (id, name) in [
            (1, "New Eden"),
            (2, "New Eden"),
            (3, "New Eden IX"),
            (4, "Home"),
            (5, "New Eden IX - Moon 2"),
            (6, "Home - Asteroid Belt 1"),
            (9, "New Eden IX - Moon 2 - Federation Navy Assembly Plant"),
            (10, "Home - Federation Navy"),
            (11, "New Eden - Federation Navy"),
        ] {
            assert_eq!(derived.locations.get(&id).map(String::as_str), Some(name));
        }
    }

    #[test]
    fn same_build_release_prefers_explicit_packaged_volumes_and_derives_fallbacks() {
        let conn = staged_records();
        for category in [2, 4, 6] {
            put(&conn, "categories", category, json!({}));
        }
        for (group, category) in [(25, 6), (941, 6), (12, 2), (448, 2), (649, 2), (18, 4)] {
            put(&conn, "groups", group, json!({"categoryID":category}));
        }
        for (id, data) in [
            (34, json!({"groupID":18,"volume":0.01})),
            (587, json!({"groupID":25,"volume":27289})),
            (
                589,
                json!({"groupID":25,"volume":27289,"packagedVolume":2000}),
            ),
            (
                590,
                json!({"groupID":25,"volume":27289,"isRepackable":false}),
            ),
            (3293, json!({"groupID":12,"volume":325})),
            (3468, json!({"groupID":649,"volume":0.01})),
            (17366, json!({"groupID":448,"volume":2000000})),
            (33003, json!({"groupID":649,"volume":250000})),
            (42244, json!({"groupID":941,"volume":400000})),
            (48648, json!({"groupID":18})),
        ] {
            put(&conn, "types", id, data);
        }

        let derived = resolve(&conn).unwrap();
        for (id, packaged) in [
            (34, 0.01),
            (587, 2500.0),
            (589, 2000.0),
            (590, 27289.0),
            (3293, 33.0),
            (3468, 0.01),
            (17366, 10000.0),
            (33003, 2500.0),
            (42244, 50000.0),
        ] {
            assert_eq!(derived.packaged_volumes.get(&id), Some(&packaged));
        }
        assert_eq!(derived.volumes.get(&587), Some(&27289.0));
        assert_eq!(derived.volumes.get(&17366), Some(&2000000.0));
        assert!(!derived.volumes.contains_key(&48648));
        assert!(!derived.packaged_volumes.contains_key(&48648));
    }

    #[test]
    fn same_build_release_rejects_invalid_derived_references_without_payloads() {
        let conn = staged_records();
        put(
            &conn,
            "mapSolarSystems",
            1,
            json!({"name":{"en":"New Eden"}}),
        );
        put(
            &conn,
            "mapPlanets",
            2,
            json!({"orbitID":987654321,"solarSystemID":1,"celestialIndex":9}),
        );

        let Err(error) = resolve(&conn) else {
            panic!("a broken planet orbit should fail validation");
        };
        let message = error.to_string();
        assert!(message.contains("mapPlanets"));
        assert!(message.contains("orbit"));
        assert!(!message.contains("987654321"));
    }
}
