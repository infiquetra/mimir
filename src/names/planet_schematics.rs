//! Bundled planet schematics (`assets/sde/planet_schematics.json`): the 68
//! Planetary Industry factory schematics from the pinned SDE build 3503375
//! member `planetSchematics.jsonl` (see `docs/pi-schematics-design.md`).

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde::Deserialize;

use crate::error::{AppError, AppResult};
use crate::sde::catalogue::{catalogue_error, read_records, record_ids};

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SchematicTypeQty {
    #[serde(rename = "typeId")]
    pub type_id: i64,
    pub quantity: i64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PlanetSchematic {
    #[serde(rename = "schematicId")]
    pub schematic_id: i64,
    pub name: String,
    #[serde(rename = "cycleTime")]
    pub cycle_time: i64,
    pub pins: Vec<i64>,
    pub inputs: Vec<SchematicTypeQty>,
    pub output: SchematicTypeQty,
}

impl PlanetSchematic {
    pub fn allows_pin_type(&self, pin_type_id: i64) -> bool {
        if pin_type_id <= 0 {
            return false;
        }
        self.pins.binary_search(&pin_type_id).is_ok()
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schematic_id <= 0 {
            return Err("schematicId <= 0");
        }
        let name = self.name.trim();
        if name.is_empty() {
            return Err("name is empty");
        }
        let name_digits = name.strip_prefix(['-', '+']).unwrap_or(name);
        if !name_digits.is_empty() && name_digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("name is numeric");
        }
        if self.cycle_time <= 0 {
            return Err("cycleTime <= 0");
        }
        if self.pins.is_empty() {
            return Err("pins is empty");
        }
        if self.pins.iter().any(|&pin| pin <= 0) {
            return Err("pins contain a non-positive id");
        }
        if self.pins.windows(2).any(|w| w[0] >= w[1]) {
            return Err("pins not strictly ascending");
        }
        if !(1..=3).contains(&self.inputs.len()) {
            return Err("inputs count outside 1..=3");
        }
        for input in &self.inputs {
            if input.type_id <= 0 {
                return Err("input typeId <= 0");
            }
            if input.quantity <= 0 {
                return Err("input quantity <= 0");
            }
        }
        if self.inputs.windows(2).any(|w| w[0].type_id >= w[1].type_id) {
            return Err("inputs not strictly ascending");
        }
        if self.output.type_id <= 0 {
            return Err("output typeId <= 0");
        }
        if self.output.quantity <= 0 {
            return Err("output quantity <= 0");
        }
        if self
            .inputs
            .iter()
            .any(|input| input.type_id == self.output.type_id)
        {
            return Err("output type repeats an input");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct SyncedSchematic {
    #[serde(rename = "schematicID")]
    id: i64,
    #[serde(rename = "cycleTime")]
    cycle_time: i64,
    name: LocalizedName,
    pins: Vec<i64>,
    types: Vec<SyncedSchematicType>,
}

#[derive(Deserialize)]
struct LocalizedName {
    en: String,
}

#[derive(Deserialize)]
struct SyncedSchematicType {
    #[serde(rename = "typeID")]
    type_id: i64,
    #[serde(rename = "isInput")]
    is_input: bool,
    quantity: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct PlanetSchematicsManifest {
    // `sdeBuild`/`sourceFiles`/`generatedBy` are intentionally absent:
    // serde ignores unknown keys, so the loader never gates on the pinned
    // build. Carrying an unread field only to satisfy the manifest shape
    // tripped `-D warnings` dead-code; a future rebuild updates data and
    // tests, not loader code (design section 4).
    #[serde(rename = "datasetSchema", default)]
    dataset_schema: i64,
    #[serde(rename = "rowCounts", default)]
    row_counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Deserialize)]
struct PlanetSchematicsFile {
    #[serde(default)]
    manifest: Option<PlanetSchematicsManifest>,
    #[serde(default)]
    schematics: Vec<PlanetSchematic>,
}

pub struct PlanetSchematicsRef {
    pub schematics: Vec<PlanetSchematic>,
}

impl PlanetSchematicsRef {
    pub fn load_bundled() -> AppResult<Self> {
        tracing::debug!("[PI] loading bundled planet schematics");
        Self::from_json(include_str!("../../assets/sde/planet_schematics.json"))
    }

    /// Shared bundled planet schematics (#641 repair, the
    /// #648 dogma pattern): parsed at most once per
    /// process, failure cached too.
    pub fn shared_bundled() -> Option<std::sync::Arc<Self>> {
        use std::sync::OnceLock;
        static SHARED: OnceLock<Result<std::sync::Arc<PlanetSchematicsRef>, String>> =
            OnceLock::new();
        let result = SHARED.get_or_init(|| match Self::load_bundled() {
            Ok(catalogue) => {
                tracing::info!(
                    "[PI] bundled planet schematics loaded schematics={}",
                    catalogue.schematic_count()
                );
                Ok(std::sync::Arc::new(catalogue))
            }
            Err(error) => Err(error.to_string()),
        });
        match result {
            Ok(arc) => Some(std::sync::Arc::clone(arc)),
            Err(message) => {
                tracing::warn!("[PI] shared planet schematics unavailable: {message}");
                None
            }
        }
    }

    /// Read and validate Planetary Industry recipes from the synced release.
    pub fn from_synced(conn: &Connection) -> AppResult<Self> {
        let types = record_ids(conn, "types")?;
        let mut schematics = Vec::new();
        read_records(
            conn,
            "planetSchematics",
            |row: &SyncedSchematic| row.id,
            |row| {
                let mut pins = row.pins;
                if pins.iter().any(|pin| !types.contains(pin)) {
                    return Err(catalogue_error(
                        "planetSchematics",
                        "unknown pin type reference",
                    ));
                }
                pins.sort_unstable();
                let mut inputs = Vec::new();
                let mut output = None;
                for entry in row.types {
                    if !types.contains(&entry.type_id) {
                        return Err(catalogue_error(
                            "planetSchematics",
                            "unknown recipe type reference",
                        ));
                    }
                    let quantity = SchematicTypeQty {
                        type_id: entry.type_id,
                        quantity: entry.quantity,
                    };
                    if entry.is_input {
                        inputs.push(quantity);
                    } else if output.replace(quantity).is_some() {
                        return Err(catalogue_error(
                            "planetSchematics",
                            "schematic has multiple outputs",
                        ));
                    }
                }
                inputs.sort_unstable_by_key(|input| input.type_id);
                let schematic = PlanetSchematic {
                    schematic_id: row.id,
                    name: row.name.en,
                    cycle_time: row.cycle_time,
                    pins,
                    inputs,
                    output: output.ok_or_else(|| {
                        catalogue_error("planetSchematics", "missing schematic output")
                    })?,
                };
                schematic
                    .validate()
                    .map_err(|reason| catalogue_error("planetSchematics", reason))?;
                schematics.push(schematic);
                Ok(())
            },
        )?;
        let catalogue = Self { schematics };
        tracing::debug!(
            "[SDE] synced planet schematics loaded schematics={} type_entries={}",
            catalogue.schematic_count(),
            catalogue.type_entry_count(),
        );
        Ok(catalogue)
    }

    pub fn from_json(json: &str) -> AppResult<Self> {
        let file: PlanetSchematicsFile = serde_json::from_str(json)?;
        let manifest = file.manifest.ok_or_else(|| {
            AppError::Message("[PI] planet schematics manifest is missing".to_string())
        })?;
        if manifest.dataset_schema != 1 {
            return Err(AppError::Message(
                "[PI] manifest datasetSchema != 1".to_string(),
            ));
        }
        if file.schematics.is_empty() {
            return Err(AppError::Message(
                "[PI] planet schematics catalogue is empty".to_string(),
            ));
        }
        let input_count: usize = file.schematics.iter().map(|s| s.inputs.len()).sum();
        let output_count = file.schematics.len();
        let type_entry_count = input_count + output_count;
        if manifest.row_counts.get("schematics") != Some(&file.schematics.len()) {
            return Err(AppError::Message(
                "[PI] manifest rowCounts.schematics mismatches parsed schematics".to_string(),
            ));
        }
        if manifest.row_counts.get("typeEntries") != Some(&type_entry_count) {
            return Err(AppError::Message(
                "[PI] manifest rowCounts.typeEntries mismatches parsed type entries".to_string(),
            ));
        }
        if manifest.row_counts.get("inputs") != Some(&input_count) {
            return Err(AppError::Message(
                "[PI] manifest rowCounts.inputs mismatches parsed inputs".to_string(),
            ));
        }
        if manifest.row_counts.get("outputs") != Some(&output_count) {
            return Err(AppError::Message(
                "[PI] manifest rowCounts.outputs mismatches parsed outputs".to_string(),
            ));
        }
        for schematic in &file.schematics {
            schematic.validate().map_err(|reason| {
                let id = schematic.schematic_id;
                AppError::Message(format!("[PI] schematic {id} {reason}"))
            })?;
        }
        if file
            .schematics
            .windows(2)
            .any(|w| w[0].schematic_id >= w[1].schematic_id)
        {
            return Err(AppError::Message(
                "[PI] schematic ids not strictly ascending".to_string(),
            ));
        }
        tracing::info!(
            "[PI] planet schematics loaded schematics={} type_entries={}",
            file.schematics.len(),
            type_entry_count
        );
        Ok(Self {
            schematics: file.schematics,
        })
    }

    pub fn schematic_count(&self) -> usize {
        self.schematics.len()
    }

    pub fn type_entry_count(&self) -> usize {
        self.schematics.iter().map(|s| s.inputs.len() + 1).sum()
    }

    pub fn schematic(&self, schematic_id: i64) -> Option<&PlanetSchematic> {
        if schematic_id <= 0 {
            return None;
        }
        self.schematics
            .binary_search_by_key(&schematic_id, |s| s.schematic_id)
            .ok()
            .map(|i| &self.schematics[i])
    }
}

/// What a colony pin type does in the route graph (#694). The
/// membership tables below list the published types of the five
/// colony structure groups, read from ESI `universe/groups` and
/// `universe/types` on 2026-12-14. A type outside them has no
/// role, so the forecast reports it instead of guessing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ColonyPinRole {
    CommandCenter,
    Extractor,
    Factory,
    Launchpad,
    Storage,
}

/// Storage volumes in thousandths of a cubic metre, so every
/// colony volume sum stays in exact integers.
pub const COMMAND_CENTER_CAPACITY_MILLI_M3: i64 = 500_000;
pub const LAUNCHPAD_CAPACITY_MILLI_M3: i64 = 10_000_000;
pub const STORAGE_CAPACITY_MILLI_M3: i64 = 12_000_000;

const COMMAND_CENTER_TYPES: [i64; 8] = [2254, 2524, 2525, 2533, 2534, 2549, 2550, 2551];
const EXTRACTOR_TYPES: [i64; 8] = [2848, 3060, 3061, 3062, 3063, 3064, 3067, 3068];
const FACTORY_TYPES: [i64; 18] = [
    2469, 2470, 2471, 2472, 2473, 2474, 2475, 2480, 2481, 2482, 2483, 2484, 2485, 2490, 2491, 2492,
    2493, 2494,
];
const LAUNCHPAD_TYPES: [i64; 8] = [2256, 2542, 2543, 2544, 2552, 2555, 2556, 2557];
const STORAGE_TYPES: [i64; 8] = [2257, 2535, 2536, 2541, 2558, 2560, 2561, 2562];

impl ColonyPinRole {
    /// Volume this pin can hold, or `None` for a pin that stores
    /// nothing of its own (extractors route out at once; factories
    /// hold one cycle of inputs, counted in units, not volume).
    pub fn storage_capacity_milli_m3(self) -> Option<i64> {
        match self {
            Self::CommandCenter => Some(COMMAND_CENTER_CAPACITY_MILLI_M3),
            Self::Launchpad => Some(LAUNCHPAD_CAPACITY_MILLI_M3),
            Self::Storage => Some(STORAGE_CAPACITY_MILLI_M3),
            Self::Extractor | Self::Factory => None,
        }
    }
}

pub fn colony_pin_role(pin_type_id: i64) -> Option<ColonyPinRole> {
    let tables: [(&[i64], ColonyPinRole); 5] = [
        (&COMMAND_CENTER_TYPES, ColonyPinRole::CommandCenter),
        (&EXTRACTOR_TYPES, ColonyPinRole::Extractor),
        (&FACTORY_TYPES, ColonyPinRole::Factory),
        (&LAUNCHPAD_TYPES, ColonyPinRole::Launchpad),
        (&STORAGE_TYPES, ColonyPinRole::Storage),
    ];
    tables
        .into_iter()
        .find(|(types, _)| types.binary_search(&pin_type_id).is_ok())
        .map(|(_, role)| role)
}

/// Unit volumes of the planetary commodity tiers, raw resource to
/// advanced commodity, in thousandths of a cubic metre.
const TIER_VOLUME_MILLI_M3: [i64; 5] = [5, 190, 750, 3_000, 50_000];

const RAW_RESOURCE_TYPES: [i64; 15] = [
    2073, 2267, 2268, 2270, 2272, 2286, 2287, 2288, 2305, 2306, 2307, 2308, 2309, 2310, 2311,
];
const BASIC_COMMODITY_TYPES: [i64; 15] = [
    2389, 2390, 2392, 2393, 2395, 2396, 2397, 2398, 2399, 2400, 2401, 3645, 3683, 3779, 9828,
];
const REFINED_COMMODITY_TYPES: [i64; 24] = [
    44, 2312, 2317, 2319, 2321, 2327, 2328, 2329, 2463, 3689, 3691, 3693, 3695, 3697, 3725, 3775,
    3828, 9830, 9832, 9836, 9838, 9840, 9842, 15317,
];
const SPECIALIZED_COMMODITY_TYPES: [i64; 21] = [
    2344, 2345, 2346, 2348, 2349, 2351, 2352, 2354, 2358, 2360, 2361, 2366, 2367, 9834, 9846, 9848,
    12836, 17136, 17392, 17898, 28974,
];
const ADVANCED_COMMODITY_TYPES: [i64; 8] = [2867, 2868, 2869, 2870, 2871, 2872, 2875, 2876];

/// Volume of one unit of a planetary commodity in thousandths of a
/// cubic metre, or `None` for a type that is not one of the 83
/// commodities of the bundled schematics (read from ESI
/// `universe/types` on 2026-12-14).
pub fn commodity_volume_milli_m3(type_id: i64) -> Option<i64> {
    let tiers: [&[i64]; 5] = [
        &RAW_RESOURCE_TYPES,
        &BASIC_COMMODITY_TYPES,
        &REFINED_COMMODITY_TYPES,
        &SPECIALIZED_COMMODITY_TYPES,
        &ADVANCED_COMMODITY_TYPES,
    ];
    tiers
        .into_iter()
        .zip(TIER_VOLUME_MILLI_M3)
        .find(|(types, _)| types.binary_search(&type_id).is_ok())
        .map(|(_, volume)| volume)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sde::catalogue::test_records;
    use serde_json::{json, Value};

    #[test]
    fn same_build_release_loads_planet_schematics_and_checks_pin_links() {
        let conn = test_records(&[
            ("types", 2470, r#"{"typeID":2470}"#),
            ("types", 2389, r#"{"typeID":2389}"#),
            ("types", 9838, r#"{"typeID":9838}"#),
            (
                "planetSchematics",
                65,
                r#"{"schematicID":65,"cycleTime":3600,"name":{"en":"Superconductors"},"pins":[2470],"types":[{"typeID":9838,"isInput":false,"quantity":5},{"typeID":2389,"isInput":true,"quantity":40}]}"#,
            ),
        ]);
        let catalogue = PlanetSchematicsRef::from_synced(&conn).unwrap();
        let schematic = catalogue.schematic(65).unwrap();
        assert_eq!(schematic.name, "Superconductors");
        assert_eq!(schematic.cycle_time, 3600);
        assert!(schematic.allows_pin_type(2470));
        assert_eq!(schematic.inputs, vec![qty(2389, 40)]);
        assert_eq!(schematic.output, qty(9838, 5));
        conn.execute(
            "DELETE FROM sde_records WHERE table_name = 'types' AND record_id = 2470",
            [],
        )
        .unwrap();
        let err = PlanetSchematicsRef::from_synced(&conn)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("planetSchematics"));
        assert!(err.contains("pin"));
        assert!(!err.contains("2470"));
    }

    fn qty(type_id: i64, quantity: i64) -> SchematicTypeQty {
        SchematicTypeQty { type_id, quantity }
    }

    fn schematic(
        schematic_id: i64,
        name: &str,
        cycle_time: i64,
        pins: Vec<i64>,
        inputs: Vec<SchematicTypeQty>,
        output: SchematicTypeQty,
    ) -> PlanetSchematic {
        PlanetSchematic {
            schematic_id,
            name: name.to_string(),
            cycle_time,
            pins,
            inputs,
            output,
        }
    }

    #[test]
    fn bundled_catalogue_pins() {
        let data = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        assert_eq!(data.schematic_count(), 68);
        assert_eq!(data.type_entry_count(), 203);
        let recomputed_entries: usize = data.schematics.iter().map(|s| s.inputs.len() + 1).sum();
        assert_eq!(recomputed_entries, 203);
        let recomputed_inputs: usize = data.schematics.iter().map(|s| s.inputs.len()).sum();
        assert_eq!(recomputed_inputs, 135);
        assert_eq!(data.schematics.first().map(|s| s.schematic_id), Some(65));
        assert_eq!(data.schematics.last().map(|s| s.schematic_id), Some(135));
        assert!(data.schematic(93).is_none());
        assert!(data.schematic(101).is_none());
        assert!(data.schematic(120).is_none());
        assert!(data.schematic(0).is_none());
        assert!(data.schematic(-1).is_none());

        let mut cycle_1800 = 0usize;
        let mut cycle_3600 = 0usize;
        let mut pin_universe = std::collections::BTreeSet::new();
        for s in &data.schematics {
            assert!(
                (1..=3).contains(&s.inputs.len()),
                "schematic {} inputs outside 1..=3",
                s.schematic_id
            );
            match s.cycle_time {
                1800 => cycle_1800 += 1,
                3600 => cycle_3600 += 1,
                other => panic!("schematic {} cycle {other}", s.schematic_id),
            }
            for input in &s.inputs {
                assert!(
                    [6, 10, 40, 3000].contains(&input.quantity),
                    "schematic {} input quantity {}",
                    s.schematic_id,
                    input.quantity
                );
            }
            assert!(
                [1, 3, 5, 20].contains(&s.output.quantity),
                "schematic {} output quantity {}",
                s.schematic_id,
                s.output.quantity
            );
            for pin in &s.pins {
                pin_universe.insert(*pin);
            }
        }
        assert_eq!(cycle_1800, 15);
        assert_eq!(cycle_3600, 53);
        let universe: Vec<i64> = pin_universe.into_iter().collect();
        assert_eq!(
            universe,
            vec![
                2469, 2470, 2471, 2472, 2473, 2474, 2475, 2480, 2481, 2482, 2483, 2484, 2485, 2490,
                2491, 2492, 2493, 2494
            ]
        );
    }

    #[test]
    fn bundled_real_data_spot_pins() {
        let data = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let advanced = vec![2470, 2472, 2474, 2480, 2484, 2485, 2491, 2494];
        let basic = vec![2469, 2471, 2473, 2481, 2483, 2490, 2492, 2493];
        assert_eq!(
            data.schematic(65),
            Some(&schematic(
                65,
                "Superconductors",
                3600,
                advanced.clone(),
                vec![qty(2389, 40), qty(3645, 40)],
                qty(9838, 5)
            ))
        );
        assert_eq!(
            data.schematic(75),
            Some(&schematic(
                75,
                "Enriched Uranium",
                3600,
                advanced.clone(),
                vec![qty(2399, 40), qty(2400, 40)],
                qty(44, 5)
            ))
        );
        assert_eq!(
            data.schematic(89),
            Some(&schematic(
                89,
                "Ukomi Superconductor",
                3600,
                advanced.clone(),
                vec![qty(3691, 10), qty(9838, 10)],
                qty(17136, 3)
            ))
        );
        assert_eq!(
            data.schematic(95),
            Some(&schematic(
                95,
                "Gel-Matrix Biopaste",
                3600,
                advanced.clone(),
                vec![qty(2317, 10), qty(2329, 10), qty(9838, 10)],
                qty(2348, 3)
            ))
        );
        assert_eq!(
            data.schematic(112),
            Some(&schematic(
                112,
                "Organic Mortar Applicators",
                3600,
                vec![2475, 2482],
                vec![qty(2344, 6), qty(2393, 40), qty(9848, 6)],
                qty(2870, 1)
            ))
        );
        assert_eq!(
            data.schematic(121),
            Some(&schematic(
                121,
                "Water",
                1800,
                basic.clone(),
                vec![qty(2268, 3000)],
                qty(3645, 20)
            ))
        );
        assert_eq!(
            data.schematic(135),
            Some(&schematic(
                135,
                "Industrial Fibers",
                1800,
                basic,
                vec![qty(2305, 3000)],
                qty(2397, 20)
            ))
        );
        let s65 = data.schematic(65).expect("65");
        assert!(s65.allows_pin_type(2480));
        assert!(!s65.allows_pin_type(2481));
        assert!(!s65.allows_pin_type(2475));
        assert!(!s65.allows_pin_type(0));
    }

    fn minimal_valid_json() -> String {
        r#"{"manifest":{"sdeBuild":3503375,"datasetSchema":1,"sourceFiles":[{"name":"planetSchematics.jsonl","sha256":"x"}],"generatedBy":"scripts/sde/generate_planet_schematics_sde.py","rowCounts":{"schematics":2,"typeEntries":5,"inputs":3,"outputs":2}},"schematics":[{"schematicId":65,"name":"Alpha","cycleTime":3600,"pins":[2470,2480],"inputs":[{"typeId":2389,"quantity":40},{"typeId":3645,"quantity":40}],"output":{"typeId":9838,"quantity":5}},{"schematicId":66,"name":"Beta","cycleTime":1800,"pins":[2475,2482],"inputs":[{"typeId":2268,"quantity":3000}],"output":{"typeId":3645,"quantity":20}}]}"#.to_string()
    }

    fn valid_value() -> Value {
        serde_json::from_str(&minimal_valid_json()).expect("minimal literal parses")
    }

    fn to_json(v: &Value) -> String {
        serde_json::to_string(v).expect("mutated value serializes")
    }

    #[test]
    fn from_json_rejects_invalid_catalogues() {
        let valid =
            PlanetSchematicsRef::from_json(&minimal_valid_json()).expect("minimal literal loads");
        assert_eq!(valid.schematic_count(), 2);
        assert_eq!(valid.type_entry_count(), 5);

        assert!(PlanetSchematicsRef::from_json("{not json").is_err());

        let mut empty = valid_value();
        empty["schematics"] = json!([]);
        empty["manifest"]["rowCounts"] = json!({
            "schematics": 0, "typeEntries": 0, "inputs": 0, "outputs": 0
        });
        assert!(PlanetSchematicsRef::from_json(&to_json(&empty)).is_err());

        let mut no_manifest = valid_value();
        no_manifest
            .as_object_mut()
            .expect("object")
            .remove("manifest");
        assert!(PlanetSchematicsRef::from_json(&to_json(&no_manifest)).is_err());

        let mut schema = valid_value();
        schema["manifest"]["datasetSchema"] = json!(2);
        assert!(PlanetSchematicsRef::from_json(&to_json(&schema)).is_err());

        for key in ["schematics", "typeEntries", "inputs", "outputs"] {
            let mut off = valid_value();
            let current = off["manifest"]["rowCounts"][key].as_i64().expect("count");
            off["manifest"]["rowCounts"][key] = json!(current + 1);
            assert!(
                PlanetSchematicsRef::from_json(&to_json(&off)).is_err(),
                "rowCounts.{key} off by one must fail"
            );
        }

        let mut dup = valid_value();
        dup["schematics"][1]["schematicId"] = json!(65);
        assert!(PlanetSchematicsRef::from_json(&to_json(&dup)).is_err());

        let mut order = valid_value();
        order["schematics"][1]["schematicId"] = json!(64);
        assert!(PlanetSchematicsRef::from_json(&to_json(&order)).is_err());

        let mut zero_id = valid_value();
        zero_id["schematics"][0]["schematicId"] = json!(0);
        assert!(PlanetSchematicsRef::from_json(&to_json(&zero_id)).is_err());

        let mut empty_name = valid_value();
        empty_name["schematics"][0]["name"] = json!("");
        assert!(PlanetSchematicsRef::from_json(&to_json(&empty_name)).is_err());

        let mut blank_name = valid_value();
        blank_name["schematics"][0]["name"] = json!("  ");
        assert!(PlanetSchematicsRef::from_json(&to_json(&blank_name)).is_err());

        let mut numeric_name = valid_value();
        numeric_name["schematics"][0]["name"] = json!("99999999999999999999999999");
        assert!(PlanetSchematicsRef::from_json(&to_json(&numeric_name)).is_err());

        let mut zero_cycle = valid_value();
        zero_cycle["schematics"][0]["cycleTime"] = json!(0);
        assert!(PlanetSchematicsRef::from_json(&to_json(&zero_cycle)).is_err());

        let mut no_pins = valid_value();
        no_pins["schematics"][0]["pins"] = json!([]);
        assert!(PlanetSchematicsRef::from_json(&to_json(&no_pins)).is_err());

        let mut unsorted_pins = valid_value();
        unsorted_pins["schematics"][0]["pins"] = json!([2480, 2470]);
        assert!(PlanetSchematicsRef::from_json(&to_json(&unsorted_pins)).is_err());

        let mut dup_pins = valid_value();
        dup_pins["schematics"][0]["pins"] = json!([2470, 2470]);
        assert!(PlanetSchematicsRef::from_json(&to_json(&dup_pins)).is_err());

        let mut zero_pin = valid_value();
        zero_pin["schematics"][0]["pins"] = json!([0, 2470]);
        assert!(PlanetSchematicsRef::from_json(&to_json(&zero_pin)).is_err());

        let mut no_inputs = valid_value();
        no_inputs["schematics"][0]["inputs"] = json!([]);
        no_inputs["manifest"]["rowCounts"]["inputs"] = json!(1);
        no_inputs["manifest"]["rowCounts"]["typeEntries"] = json!(3);
        assert!(PlanetSchematicsRef::from_json(&to_json(&no_inputs)).is_err());

        let mut four_inputs = valid_value();
        four_inputs["schematics"][0]["inputs"]
            .as_array_mut()
            .expect("array")
            .push(json!({"typeId": 2399, "quantity": 40}));
        four_inputs["manifest"]["rowCounts"]["inputs"] = json!(4);
        four_inputs["manifest"]["rowCounts"]["typeEntries"] = json!(6);
        assert!(PlanetSchematicsRef::from_json(&to_json(&four_inputs)).is_err());

        let mut zero_input_qty = valid_value();
        zero_input_qty["schematics"][0]["inputs"][0]["quantity"] = json!(0);
        assert!(PlanetSchematicsRef::from_json(&to_json(&zero_input_qty)).is_err());

        let mut zero_output_qty = valid_value();
        zero_output_qty["schematics"][0]["output"]["quantity"] = json!(0);
        assert!(PlanetSchematicsRef::from_json(&to_json(&zero_output_qty)).is_err());

        let mut zero_input_type = valid_value();
        zero_input_type["schematics"][0]["inputs"][0]["typeId"] = json!(0);
        assert!(PlanetSchematicsRef::from_json(&to_json(&zero_input_type)).is_err());

        let mut neg_output_type = valid_value();
        neg_output_type["schematics"][0]["output"]["typeId"] = json!(-1);
        assert!(PlanetSchematicsRef::from_json(&to_json(&neg_output_type)).is_err());

        let mut unsorted_inputs = valid_value();
        unsorted_inputs["schematics"][0]["inputs"] = json!([
            {"typeId": 3645, "quantity": 40},
            {"typeId": 2389, "quantity": 40}
        ]);
        assert!(PlanetSchematicsRef::from_json(&to_json(&unsorted_inputs)).is_err());

        let mut output_repeats_input = valid_value();
        output_repeats_input["schematics"][0]["output"]["typeId"] = json!(2389);
        assert!(PlanetSchematicsRef::from_json(&to_json(&output_repeats_input)).is_err());
    }

    #[test]
    fn colony_pin_roles_cover_every_bundled_factory_type_and_stay_sorted() {
        for table in [
            &COMMAND_CENTER_TYPES[..],
            &EXTRACTOR_TYPES,
            &FACTORY_TYPES,
            &LAUNCHPAD_TYPES,
            &STORAGE_TYPES,
            &RAW_RESOURCE_TYPES,
            &BASIC_COMMODITY_TYPES,
            &REFINED_COMMODITY_TYPES,
            &SPECIALIZED_COMMODITY_TYPES,
            &ADVANCED_COMMODITY_TYPES,
        ] {
            assert!(table.windows(2).all(|w| w[0] < w[1]), "table not ascending");
        }
        let data = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        for s in &data.schematics {
            for pin in &s.pins {
                assert_eq!(colony_pin_role(*pin), Some(ColonyPinRole::Factory));
            }
        }
        assert_eq!(colony_pin_role(2256), Some(ColonyPinRole::Launchpad));
        assert_eq!(colony_pin_role(2562), Some(ColonyPinRole::Storage));
        assert_eq!(colony_pin_role(2254), Some(ColonyPinRole::CommandCenter));
        assert_eq!(colony_pin_role(3068), Some(ColonyPinRole::Extractor));
        assert_eq!(colony_pin_role(20001), None);
        assert_eq!(colony_pin_role(0), None);
        assert_eq!(
            ColonyPinRole::Launchpad.storage_capacity_milli_m3(),
            Some(10_000_000)
        );
        assert_eq!(
            ColonyPinRole::Storage.storage_capacity_milli_m3(),
            Some(12_000_000)
        );
        assert_eq!(
            ColonyPinRole::CommandCenter.storage_capacity_milli_m3(),
            Some(500_000)
        );
        assert_eq!(ColonyPinRole::Factory.storage_capacity_milli_m3(), None);
        assert_eq!(ColonyPinRole::Extractor.storage_capacity_milli_m3(), None);
    }

    #[test]
    fn commodity_volumes_cover_every_bundled_schematic_type() {
        let data = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let mut seen = std::collections::BTreeSet::new();
        for s in &data.schematics {
            let out = commodity_volume_milli_m3(s.output.type_id).expect("output volume");
            seen.insert(s.output.type_id);
            for input in &s.inputs {
                let vol = commodity_volume_milli_m3(input.type_id).expect("input volume");
                seen.insert(input.type_id);
                // Every schematic refines upward: a unit of output is
                // bulkier than a unit of any input.
                assert!(vol < out, "schematic {} volume order", s.name);
            }
        }
        assert_eq!(seen.len(), 83);
        assert_eq!(commodity_volume_milli_m3(2268), Some(5));
        assert_eq!(commodity_volume_milli_m3(3645), Some(190));
        assert_eq!(commodity_volume_milli_m3(9838), Some(750));
        assert_eq!(commodity_volume_milli_m3(17136), Some(3_000));
        assert_eq!(commodity_volume_milli_m3(2867), Some(50_000));
        assert_eq!(commodity_volume_milli_m3(34), None);
        assert_eq!(commodity_volume_milli_m3(0), None);
    }
}
