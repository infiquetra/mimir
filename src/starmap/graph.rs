//! New Eden universe graph (#645): solar systems with real
//! CCP SDE galactic positions plus stargate adjacency.
//!
//! The shipped universe is the bundled SDE extract
//! (`assets/sde/universe_systems.psv` +
//! `assets/sde/universe_jumps.psv`, generated from the CCP
//! SDE `mapSolarSystems` / `mapSolarSystemJumps` slices and
//! cross-checked against ESI `/universe/systems/{id}`).
//! [`UniverseGraph::from_db`] overlays the local `sde_*`
//! tables (refreshed by SDE-over-HTTP sync) onto that base:
//! synced names, security, regions, and positions win per
//! system, but the overlay never shrinks the universe, so
//! offline and demo launches always plot the full map.
//! Synthetic universes exist only behind `#[cfg(test)]`
//! for the performance budgets and are never shipped.

use std::collections::HashMap;

use glam::Vec3;

use crate::error::{AppError, AppResult};

use super::jump_planner::LIGHT_YEAR_METERS;

/// One solar system: resolved name (raw IDs never render),
/// region, true security status, and CCP SDE galactic
/// position in meters.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemNode {
    pub system_id: i64,
    pub name: String,
    pub region_id: i64,
    pub security: f32,
    pub position_m: [f64; 3],
}

/// Reciprocal light-year for the render-path conversion
/// (multiplication beats three f64 divisions per system
/// in the per-frame prep budget; planner math keeps the
/// exact division in `distance_ly`).
const INV_LIGHT_YEAR_METERS: f64 = 1.0 / LIGHT_YEAR_METERS;

impl SystemNode {
    /// Position in light-years from the galactic origin.
    pub fn position_ly(&self) -> Vec3 {
        Vec3::new(
            (self.position_m[0] * INV_LIGHT_YEAR_METERS) as f32,
            (self.position_m[1] * INV_LIGHT_YEAR_METERS) as f32,
            (self.position_m[2] * INV_LIGHT_YEAR_METERS) as f32,
        )
    }

    /// Wormhole space (J-space regions start at 11000000).
    pub fn is_wormhole_space(&self) -> bool {
        self.region_id >= 11_000_000
    }

    /// Coarse security band label without any raw ID.
    pub fn security_band(&self) -> &'static str {
        if self.is_wormhole_space() {
            "Wormhole space"
        } else if self.security >= 0.45 {
            "High security"
        } else if self.security > 0.0 {
            "Low security"
        } else {
            "Null security"
        }
    }
}

/// Which per-system layer colors the stars. Only `Security`
/// ships real bundled data; the activity layers render the
/// honest "Awaiting data" badge (no fabricated heat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeatmapMode {
    #[default]
    Security,
    Activity,
    Sovereignty,
    CostIndex,
    Contested,
}

impl HeatmapMode {
    pub const ALL: [HeatmapMode; 5] = [
        HeatmapMode::Security,
        HeatmapMode::Activity,
        HeatmapMode::Sovereignty,
        HeatmapMode::CostIndex,
        HeatmapMode::Contested,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            HeatmapMode::Security => "Security",
            HeatmapMode::Activity => "Jumps / Kills",
            HeatmapMode::Sovereignty => "Sov / Power",
            HeatmapMode::CostIndex => "Cost Index",
            HeatmapMode::Contested => "Contested Frontlines",
        }
    }

    /// Whether this layer has real data behind it today.
    pub fn data_available(&self) -> bool {
        matches!(self, HeatmapMode::Security | HeatmapMode::Contested)
    }
}

/// The full plotted universe: nodes, undirected stargate
/// edges (node-index pairs), and framing statistics.
#[derive(Debug, Clone)]
pub struct UniverseGraph {
    nodes: Vec<SystemNode>,
    gates: Vec<(u32, u32)>,
    adjacency: Vec<Vec<u32>>,
    by_id: HashMap<i64, u32>,
    centroid_ly: Vec3,
    radius_ly: f32,
    kspace_centroid_ly: Vec3,
    kspace_radius_ly: f32,
}

impl UniverseGraph {
    pub fn from_parts(nodes: Vec<SystemNode>, gates: Vec<(u32, u32)>) -> Self {
        let by_id: HashMap<i64, u32> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.system_id, index as u32))
            .collect();
        let mut adjacency = vec![Vec::new(); nodes.len()];
        for &(a, b) in &gates {
            if (a as usize) < nodes.len() && (b as usize) < nodes.len() && a != b {
                adjacency[a as usize].push(b);
                adjacency[b as usize].push(a);
            }
        }
        let centroid_ly = if nodes.is_empty() {
            Vec3::ZERO
        } else {
            let sum = nodes
                .iter()
                .fold(Vec3::ZERO, |acc, node| acc + node.position_ly());
            sum / nodes.len() as f32
        };
        let radius_ly = nodes
            .iter()
            .map(|node| (node.position_ly() - centroid_ly).length())
            .fold(1.0f32, f32::max);
        // K-space framing (#645 repair, P1-1): the ~3,000
        // wormhole systems sit hundreds of light-years from
        // New Eden in CCP coordinates, so the whole-universe
        // centroid lands in empty space and the map opened
        // blank. Frame on known space instead: every system
        // with `region_id < 11_000_000` (the same boundary
        // `is_wormhole_space` uses). Pochven (region
        // 10000070, 27 systems inside the K-space volume)
        // stays included: it barely moves the centroid and
        // the region boundary stays the single rule.
        let (kspace_centroid_ly, kspace_radius_ly) = {
            let kspace: Vec<&SystemNode> = nodes
                .iter()
                .filter(|node| !node.is_wormhole_space())
                .collect();
            if kspace.is_empty() {
                (centroid_ly, radius_ly)
            } else {
                let centroid = kspace
                    .iter()
                    .fold(Vec3::ZERO, |acc, node| acc + node.position_ly())
                    / kspace.len() as f32;
                let radius = kspace
                    .iter()
                    .map(|node| (node.position_ly() - centroid).length())
                    .fold(1.0f32, f32::max);
                (centroid, radius)
            }
        };
        tracing::info!(
            "[STARMAP] universe graph ready systems={} gates={} radius_ly={:.1} kspace_radius_ly={:.1}",
            nodes.len(),
            gates.len(),
            radius_ly,
            kspace_radius_ly
        );
        Self {
            nodes,
            gates,
            adjacency,
            by_id,
            centroid_ly,
            radius_ly,
            kspace_centroid_ly,
            kspace_radius_ly,
        }
    }

    /// Parse the bundled SDE extract (offline, demo-safe).
    pub fn bundled() -> AppResult<Self> {
        const SYSTEMS: &str = include_str!("../../assets/sde/universe_systems.psv");
        const JUMPS: &str = include_str!("../../assets/sde/universe_jumps.psv");
        let nodes = parse_systems_psv(SYSTEMS)?;
        let by_id: HashMap<i64, u32> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.system_id, index as u32))
            .collect();
        let gates = parse_jumps_psv(JUMPS, &by_id);
        Ok(Self::from_parts(nodes, gates))
    }

    /// Process-shared bundled universe, parsed once
    /// (mirrors `shared_bundled_dogma` from #648): demo mode
    /// and every fresh shell (tests construct many apps)
    /// must open the Star Map in microseconds instead of
    /// re-parsing 8,490 systems per app. Failure is cached.
    pub fn shared_bundled() -> Option<std::sync::Arc<Self>> {
        use std::sync::OnceLock;
        static SHARED: OnceLock<Result<std::sync::Arc<UniverseGraph>, String>> = OnceLock::new();
        let result = SHARED.get_or_init(|| {
            Self::bundled()
                .map(std::sync::Arc::new)
                .map_err(|error| error.to_string())
        });
        match result {
            Ok(arc) => Some(std::sync::Arc::clone(arc)),
            Err(message) => {
                tracing::warn!("[STARMAP] shared bundled universe unavailable: {message}");
                None
            }
        }
    }

    /// Shared-base load with the local SDE overlay: clones
    /// the shared bundled graph, overlays, and returns the
    /// SHARED arc untouched when the overlay touched
    /// nothing (empty tables — the demo/test case), so the
    /// shared picker stays valid and no parse repeats.
    pub fn from_db_shared(conn: &rusqlite::Connection) -> AppResult<std::sync::Arc<Self>> {
        let base = Self::shared_bundled().ok_or_else(|| {
            crate::error::AppError::Message("bundled universe unavailable".into())
        })?;
        let mut graph = (*base).clone();
        match graph.overlay_db(conn) {
            Ok((0, 0)) => Ok(base),
            Ok((systems, gates)) => {
                tracing::info!(
                    "[STARMAP] SDE overlay applied systems_touched={} db_gates={}",
                    systems,
                    gates
                );
                Ok(std::sync::Arc::new(graph))
            }
            Err(error) => {
                tracing::warn!("[STARMAP] SDE overlay skipped ({error}); serving bundled universe");
                Ok(base)
            }
        }
    }

    /// Official releases supply the entire graph. Partial legacy mirrors
    /// overlay the bundled universe. A database failure keeps the bundle.
    pub fn from_db(conn: &rusqlite::Connection) -> AppResult<Self> {
        let mut graph = Self::bundled()?;
        match graph.overlay_db(conn) {
            Ok((systems, gates)) => {
                tracing::info!(
                    "[STARMAP] SDE overlay applied systems_touched={} db_gates={}",
                    systems,
                    gates
                );
            }
            Err(error) => {
                tracing::warn!("[STARMAP] SDE overlay skipped ({error}); serving bundled universe");
                return Self::bundled();
            }
        }
        Ok(graph)
    }

    fn overlay_db(&mut self, conn: &rusqlite::Connection) -> AppResult<(usize, usize)> {
        // The sync worker can publish between SELECTs on another connection.
        // Pin the metadata, systems and gates to the same read snapshot.
        let tx = conn.unchecked_transaction()?;
        // A complete CCP release is authoritative. Unioning its gates with the
        // embedded graph would silently restore removed routes.
        let complete = crate::sde::http_sync::local_meta(&tx, "release")?.is_some();
        if complete {
            self.nodes.clear();
            self.by_id.clear();
            self.gates.clear();
        }
        let mut touched = 0usize;
        {
            let mut stmt = tx.prepare(
                "SELECT system_id, name, region_id, security_status, x, y, z \
                 FROM sde_solar_systems",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(DbSystemRow {
                    system_id: row.get(0)?,
                    name: row.get(1)?,
                    region_id: row.get(2)?,
                    security: row.get(3)?,
                    x: row.get(4)?,
                    y: row.get(5)?,
                    z: row.get(6)?,
                })
            })?;
            for row in rows {
                let row = row?;
                let index = match self.by_id.get(&row.system_id) {
                    Some(&i) => i,
                    None => {
                        let (Some(x), Some(y), Some(z)) = (row.x, row.y, row.z) else {
                            continue;
                        };
                        let index = self.nodes.len() as u32;
                        self.nodes.push(SystemNode {
                            system_id: row.system_id,
                            name: row.name.clone(),
                            region_id: row.region_id.unwrap_or_default(),
                            security: row.security.unwrap_or_default() as f32,
                            position_m: [x, y, z],
                        });
                        self.by_id.insert(row.system_id, index);
                        index
                    }
                };
                let node = &mut self.nodes[index as usize];
                if !row.name.trim().is_empty() {
                    node.name = row.name;
                }
                if let Some(region_id) = row.region_id {
                    node.region_id = region_id;
                }
                if let Some(security) = row.security {
                    node.security = security as f32;
                }
                if let (Some(x), Some(y), Some(z)) = (row.x, row.y, row.z) {
                    if x.is_finite() && y.is_finite() && z.is_finite() {
                        node.position_m = [x, y, z];
                    }
                }
                touched += 1;
            }
        }
        let db_gates;
        {
            let mut stmt = tx.prepare(
                "SELECT system_id, destination_system_id FROM sde_stargates \
                 WHERE system_id IS NOT NULL AND destination_system_id IS NOT NULL",
            )?;
            let rows =
                stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
            let mut extra: Vec<(u32, u32)> = Vec::new();
            for row in rows {
                let (from, to) = row?;
                if let (Some(&a), Some(&b)) = (self.by_id.get(&from), self.by_id.get(&to)) {
                    if a != b {
                        extra.push(if a < b { (a, b) } else { (b, a) });
                    }
                }
            }
            db_gates = extra.len();
            if !extra.is_empty() || complete {
                let mut all = std::mem::take(&mut self.gates);
                all.extend(extra);
                all.sort_unstable();
                all.dedup();
                // Rebuild derived state (adjacency + framing).
                *self = Self::from_parts(std::mem::take(&mut self.nodes), all);
            }
        }
        tx.commit()?;
        Ok((touched, db_gates))
    }

    pub fn nodes(&self) -> &[SystemNode] {
        &self.nodes
    }

    pub fn gates(&self) -> &[(u32, u32)] {
        &self.gates
    }

    pub fn node(&self, index: u32) -> Option<&SystemNode> {
        self.nodes.get(index as usize)
    }

    pub fn index_of(&self, system_id: i64) -> Option<u32> {
        self.by_id.get(&system_id).copied()
    }

    pub fn gate_neighbors(&self, index: u32) -> &[u32] {
        self.adjacency
            .get(index as usize)
            .map_or(&[], |neighbors| neighbors.as_slice())
    }

    pub fn centroid_ly(&self) -> Vec3 {
        self.centroid_ly
    }

    pub fn radius_ly(&self) -> f32 {
        self.radius_ly
    }

    /// Centroid of known space (`region_id < 11_000_000`)
    /// in light-years: the default camera target. Falls
    /// back to the whole-universe centroid when the graph
    /// carries no K-space systems at all.
    pub fn kspace_centroid_ly(&self) -> Vec3 {
        self.kspace_centroid_ly
    }

    /// Radius of known space around
    /// [`Self::kspace_centroid_ly`] in light-years: the
    /// default camera framing distance derives from it.
    pub fn kspace_radius_ly(&self) -> f32 {
        self.kspace_radius_ly
    }

    /// Case-insensitive name search, prefix matches first,
    /// then substring matches, alphabetical within a tier.
    /// Returns node indices (never raw IDs for display).
    pub fn search_by_name(&self, query: &str, limit: usize) -> Vec<u32> {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut prefix: Vec<u32> = Vec::new();
        let mut substring: Vec<u32> = Vec::new();
        for (index, node) in self.nodes.iter().enumerate() {
            let lower = node.name.to_ascii_lowercase();
            if lower.starts_with(&query) {
                prefix.push(index as u32);
            } else if lower.contains(&query) {
                substring.push(index as u32);
            }
        }
        let by_name = |a: &u32, b: &u32| {
            self.nodes[*a as usize]
                .name
                .cmp(&self.nodes[*b as usize].name)
        };
        prefix.sort_by(by_name);
        substring.sort_by(by_name);
        prefix.extend(substring);
        prefix.truncate(limit);
        // No per-call logging (#645 repair, P3): the view
        // calls this every frame while a search field has
        // text, so a debug line here spammed the log at
        // display rate. The view logs once per query change.
        prefix
    }
}

struct DbSystemRow {
    system_id: i64,
    name: String,
    region_id: Option<i64>,
    security: Option<f64>,
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
}

/// Parse `system_id|name|region_id|security|x|y|z` rows
/// (`#` comment lines skipped). Strict on purpose: a
/// corrupt bundled asset fails loudly in tests instead of
/// silently plotting a partial galaxy.
pub fn parse_systems_psv(body: &str) -> AppResult<Vec<SystemNode>> {
    let mut nodes = Vec::new();
    for (line_no, line) in body.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('|').collect();
        if fields.len() != 7 {
            return Err(AppError::Message(format!(
                "[STARMAP] universe systems row {} has {} fields, expected 7",
                line_no + 1,
                fields.len()
            )));
        }
        let parse_i64 = |field: &str, what: &str| -> AppResult<i64> {
            field.trim().parse::<i64>().map_err(|_| {
                AppError::Message(format!(
                    "[STARMAP] universe systems row {}: bad {what}",
                    line_no + 1
                ))
            })
        };
        let parse_f64 = |field: &str, what: &str| -> AppResult<f64> {
            let value = field.trim().parse::<f64>().map_err(|_| {
                AppError::Message(format!(
                    "[STARMAP] universe systems row {}: bad {what}",
                    line_no + 1
                ))
            })?;
            if value.is_finite() {
                Ok(value)
            } else {
                Err(AppError::Message(format!(
                    "[STARMAP] universe systems row {}: non-finite {what}",
                    line_no + 1
                )))
            }
        };
        nodes.push(SystemNode {
            system_id: parse_i64(fields[0], "system id")?,
            name: fields[1].trim().to_string(),
            region_id: parse_i64(fields[2], "region id")?,
            security: parse_f64(fields[3], "security")? as f32,
            position_m: [
                parse_f64(fields[4], "x")?,
                parse_f64(fields[5], "y")?,
                parse_f64(fields[6], "z")?,
            ],
        });
    }
    if nodes.is_empty() {
        return Err(AppError::Message(
            "[STARMAP] universe systems extract is empty".to_string(),
        ));
    }
    Ok(nodes)
}

/// Parse `from_id|to_id` stargate adjacencies into sorted,
/// deduplicated undirected node-index pairs. Unknown ids
/// are dropped (the extract and DB may legitimately skew).
pub fn parse_jumps_psv(body: &str, by_id: &HashMap<i64, u32>) -> Vec<(u32, u32)> {
    let mut gates = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((from, to)) = line.split_once('|') else {
            continue;
        };
        let (Ok(from), Ok(to)) = (from.trim().parse::<i64>(), to.trim().parse::<i64>()) else {
            continue;
        };
        if let (Some(&a), Some(&b)) = (by_id.get(&from), by_id.get(&to)) {
            if a != b {
                gates.push(if a < b { (a, b) } else { (b, a) });
            }
        }
    }
    gates.sort_unstable();
    gates.dedup();
    gates
}

/// Deterministic synthetic universe for performance tests
/// only (LCG scatter in a galactic disc, nearest-neighbor
/// style gate chains). Never used by shipped code paths.
#[cfg(test)]
pub(crate) fn synthetic_universe(star_count: usize, gate_count: usize) -> UniverseGraph {
    let mut state: u64 = 0x5EED_6450_1234_5678;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((state >> 33) as f64) / (1u64 << 31) as f64
    };
    // Realistic galactic scale (CCP positions reach
    // ~5e17 m; ~47 ly half-extent keeps fixture density
    // close to the shipped universe).
    let extent_m = 4.5e17;
    let mut nodes = Vec::with_capacity(star_count);
    for index in 0..star_count {
        nodes.push(SystemNode {
            system_id: 40_000_000 + index as i64,
            name: format!("Synthetic {index}"),
            region_id: 10_000_001,
            security: (next() * 2.0 - 0.6) as f32,
            position_m: [
                (next() * 2.0 - 1.0) * extent_m,
                (next() * 2.0 - 1.0) * extent_m * 0.25,
                (next() * 2.0 - 1.0) * extent_m,
            ],
        });
    }
    let mut gates = Vec::with_capacity(gate_count);
    if star_count > 1 {
        // Ring offsets 1, 2, 3, ... keep pairs unique
        // (offsets stay far below star_count/2 for the
        // fixture sizes in use).
        for index in 0..gate_count {
            let a = index % star_count;
            let offset = 1 + (index / star_count) % (star_count - 1);
            let b = (a + offset) % star_count;
            let (a, b) = (a as u32, b as u32);
            gates.push(if a < b { (a, b) } else { (b, a) });
        }
        gates.sort_unstable();
        gates.dedup();
    }
    UniverseGraph::from_parts(nodes, gates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_universe_is_real_and_complete() {
        let graph = UniverseGraph::bundled().expect("bundled universe parses");
        // CCP SDE New Eden + J-space + Pochven + abyssal
        // systems. Bounds are loose so an SDE refresh that
        // adds systems does not churn this test.
        assert!(
            graph.nodes().len() >= 8_400,
            "expected full universe, got {}",
            graph.nodes().len()
        );
        assert!(
            graph.gates().len() >= 6_500,
            "expected stargate network, got {}",
            graph.gates().len()
        );
        let jita = graph.index_of(30_000_142).expect("Jita present");
        let jita_node = graph.node(jita).expect("Jita node");
        assert_eq!(jita_node.name, "Jita");
        assert_eq!(jita_node.region_id, 10_000_002);
        assert!((jita_node.security - 0.946).abs() < 0.01);
        // ESI cross-checked coordinates (2026-11-28).
        assert!((jita_node.position_m[0] - (-1.29064861735e17)).abs() < 1.0e6);
        assert!((jita_node.position_m[1] - 6.075530691e16).abs() < 1.0e6);
        assert!((jita_node.position_m[2] - 1.1746922706e17).abs() < 1.0e6);
        // Every gate endpoint resolves inside the node set.
        for &(a, b) in graph.gates() {
            assert!(graph.node(a).is_some() && graph.node(b).is_some());
            assert_ne!(a, b);
        }
        // Jita<->Perimeter gate exists in the real network.
        let perimeter = graph.index_of(30_000_144).expect("Perimeter present");
        assert!(graph.gate_neighbors(jita).contains(&perimeter));
        assert!(graph.radius_ly() > 10.0, "galaxy spans tens of ly");
        assert!(graph.centroid_ly().is_finite());
    }

    #[test]
    fn search_by_name_prefix_first_and_never_empty_query() {
        let graph = UniverseGraph::bundled().expect("bundled");
        assert!(graph.search_by_name("", 8).is_empty());
        assert!(graph.search_by_name("   ", 8).is_empty());
        let hits = graph.search_by_name("jita", 8);
        assert_eq!(graph.node(hits[0]).expect("hit").name, "Jita");
        let capped = graph.search_by_name("a", 3);
        assert_eq!(capped.len(), 3);
    }

    #[test]
    fn parse_systems_rejects_corrupt_rows() {
        assert!(parse_systems_psv("").is_err());
        assert!(parse_systems_psv("1|Only|3\n").is_err());
        assert!(parse_systems_psv("x|Name|1|0.5|0|0|0\n").is_err());
        assert!(parse_systems_psv("1|Name|1|0.5|NaN|0|0\n").is_err());
        let ok = parse_systems_psv("# header\n1|Name|10000001|0.5|1e16|0|0\n").expect("one row");
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].name, "Name");
    }

    #[test]
    fn db_overlay_refreshes_without_shrinking_the_universe() {
        let conn = crate::storage::db::open_in_memory().expect("in-memory db opens");
        conn.execute(
            "INSERT INTO sde_solar_systems (system_id, name, region_id, security_status, x, y, z) \
             VALUES (30000142, 'Jita', 10000002, 0.5, 1.0e16, 2.0e16, 3.0e16)",
            [],
        )
        .expect("seed synced row");
        conn.execute(
            "INSERT INTO sde_stargates (stargate_id, name, system_id, destination_stargate_id, destination_system_id) \
             VALUES (50000001, '', 30000142, 50000002, 30000144)",
            [],
        )
        .expect("seed synced gate");
        let graph = UniverseGraph::from_db(&conn).expect("overlay load");
        // Full bundled universe still present.
        assert!(graph.nodes().len() >= 8_400);
        let jita = graph
            .node(graph.index_of(30_000_142).expect("Jita"))
            .expect("node");
        assert_eq!(jita.security, 0.5, "synced security wins");
        assert_eq!(
            jita.position_m,
            [1.0e16, 2.0e16, 3.0e16],
            "synced position wins"
        );
        // Systems the DB does not know keep extract data.
        let amarr = graph
            .node(graph.index_of(30_002_187).expect("Amarr"))
            .expect("node");
        assert!((amarr.security - 0.949).abs() < 0.01);
    }

    #[test]
    fn kspace_frame_sits_inside_new_eden_not_the_wormhole_average() {
        // P1-1 regression: the whole-universe centroid is
        // dragged hundreds of light-years into empty space
        // by the wormhole cluster; the K-space centroid
        // must sit inside the gate-connected galaxy (well
        // within one K-space radius of Jita) and the
        // K-space radius must describe New Eden, not the
        // ~938 ly whole-universe span.
        let graph = UniverseGraph::bundled().expect("bundled");
        let jita = graph
            .node(graph.index_of(30_000_142).expect("Jita"))
            .expect("node")
            .position_ly();
        let kspace_to_jita = (graph.kspace_centroid_ly() - jita).length();
        assert!(
            kspace_to_jita < graph.kspace_radius_ly(),
            "K-space centroid is {kspace_to_jita:.1} ly from Jita, radius {:.1}",
            graph.kspace_radius_ly()
        );
        assert!(
            graph.kspace_radius_ly() < 150.0,
            "K-space radius {:.1} ly still describes the wormhole span",
            graph.kspace_radius_ly()
        );
        assert!(
            graph.radius_ly() > graph.kspace_radius_ly() * 2.0,
            "whole-universe radius {:.1} should dwarf the K-space radius {:.1}",
            graph.radius_ly(),
            graph.kspace_radius_ly()
        );
    }

    #[test]
    fn security_bands_and_wormhole_space() {
        let node = |security: f32, region_id: i64| SystemNode {
            system_id: 1,
            name: "Test".to_string(),
            region_id,
            security,
            position_m: [0.0, 0.0, 0.0],
        };
        assert_eq!(node(0.9, 10_000_002).security_band(), "High security");
        assert_eq!(node(0.3, 10_000_002).security_band(), "Low security");
        assert_eq!(node(-0.4, 10_000_002).security_band(), "Null security");
        assert_eq!(node(-1.0, 11_000_001).security_band(), "Wormhole space");
        assert!(HeatmapMode::Security.data_available());
        assert!(!HeatmapMode::Activity.data_available());
        assert!(!HeatmapMode::Sovereignty.data_available());
        assert!(!HeatmapMode::CostIndex.data_available());
        assert!(HeatmapMode::Contested.data_available());
    }
}
