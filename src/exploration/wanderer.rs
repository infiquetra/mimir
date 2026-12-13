//! Wanderer is a private, temporary read overlay. Only a complete map read
//! plus reciprocal signature evidence can produce two traversable directions.
pub mod transport;

use super::{notebook::valid_signature_id, router::RouterEdge};
use crate::{
    corporation::parse_esi_instant, names::exploration_ref::ExplorationRef, starmap::UniverseGraph,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use transport::Error;

const REPORT_LIFE: i64 = 3600;
const MAX_CONNECTIONS: usize = 1024;

// Neither endpoint is paginated in the pinned provider revision. Do not
// silently accept a new envelope, next page, partial flag or error field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Map {
    systems: Vec<System>,
    connections: Vec<Connection>,
}

#[derive(Deserialize)]
struct System {
    solar_system_id: i64,
    visible: bool,
}

#[derive(Deserialize, PartialEq)]
struct Connection {
    id: String,
    solar_system_source: i64,
    solar_system_target: i64,
    #[serde(rename = "type")]
    kind: u8,
    time_status: u8,
    mass_status: u8,
    ship_size_type: u8,
    inserted_at: String,
    updated_at: String,
    expires_at: Option<String>,
    verified: Option<bool>,
    map_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signatures {
    data: Vec<Signature>,
}

#[derive(Deserialize, PartialEq)]
struct Signature {
    solar_system_id: i64,
    linked_system_id: Option<i64>,
    eve_id: String,
    group: Option<String>,
    #[serde(rename = "type")]
    code: Option<String>,
    updated_at: Option<String>,
    deleted: Option<bool>,
    verified: Option<bool>,
    map_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclusion {
    Conflicting,
    Unverified,
    Expired,
    Restricted,
    Duplicate,
}

#[derive(Clone, PartialEq)]
pub struct Report {
    pub from: i64,
    pub to: i64,
    pub observed: Option<i64>,
    latest: Option<i64>,
    pub reduced: bool,
    evidence: Result<[RouterEdge; 2], Exclusion>,
}

impl Report {
    /// A matching older source keeps its own provenance. A signature
    /// pointing somewhere else is a conflict even with different endpoints.
    pub fn eligible(
        &self,
        graph: &UniverseGraph,
        existing: &[RouterEdge],
        now: i64,
    ) -> Result<&[RouterEdge; 2], Exclusion> {
        use Exclusion::*;
        let pair = self.evidence.as_ref().map_err(|reason| *reason)?;
        if pair[0].is_expired(now) || self.latest.is_none_or(|t| t > now) {
            return Err(Expired);
        }
        if graph.system_name(self.from).is_none() || graph.system_name(self.to).is_none() {
            return Err(Unverified);
        }
        let mut duplicate = false;
        for other in existing.iter().filter(|e| e.verified && !e.is_expired(now)) {
            for candidate in pair {
                if other.from_id != candidate.from_id {
                    continue;
                }
                if other.to_id == candidate.to_id {
                    duplicate = true;
                    if other.signature.is_some() && other.signature != candidate.signature {
                        return Err(Conflicting);
                    }
                } else if other.signature == candidate.signature {
                    return Err(Conflicting);
                }
            }
        }
        if duplicate {
            return Err(Duplicate);
        }
        Ok(pair)
    }

    pub fn deadline(&self) -> Option<i64> {
        self.evidence.as_ref().ok()?.first()?.eligible_until
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub reports: Vec<Report>,
    pub duplicates: usize,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("reports", &self.reports.len())
            .finish()
    }
}

type Pair = (i64, i64);

impl Snapshot {
    pub fn parse(
        map_id: &str,
        combined: &[u8],
        signatures: &[u8],
        reference: &ExplorationRef,
    ) -> Result<Self, Error> {
        let map: Map = serde_json::from_slice(combined).map_err(|_| Error::Unsupported)?;
        let sigs: Signatures =
            serde_json::from_slice(signatures).map_err(|_| Error::Unsupported)?;
        if !transport::valid_map(map_id)
            || map.connections.len() > MAX_CONNECTIONS
            || map.systems.len() > 4096
            || sigs.data.len() > 8192
        {
            return Err(Error::Unsupported);
        }
        let mut systems = HashMap::new();
        for system in map.systems {
            if systems
                .insert(system.solar_system_id, system.visible)
                .is_some()
            {
                return Err(Error::Unsupported);
            }
        }
        let mut by_signature = HashMap::new();
        let mut by_direction = HashMap::new();
        let mut conflicts = HashSet::new();
        for sig in &sigs.data {
            if sig.map_id.as_deref().is_some_and(|id| id != map_id) {
                return Err(Error::Revoked);
            }
            if sig.deleted == Some(true) {
                continue;
            }
            let origin = sig.solar_system_id;
            // An unlinked duplicate must not erase a contradictory link.
            if let Some(prev) = by_signature
                .insert((origin, &sig.eve_id), sig)
                .filter(|prev| *prev != sig)
            {
                for dest in [prev.linked_system_id, sig.linked_system_id]
                    .into_iter()
                    .flatten()
                {
                    conflicts.insert((origin, dest));
                }
            }
            if let Some(dest) = sig.linked_system_id {
                if by_direction
                    .insert((origin, dest), sig)
                    .is_some_and(|prev| prev != sig)
                {
                    conflicts.insert((origin, dest));
                }
            }
        }
        let mut ids = HashMap::new();
        let mut links = BTreeMap::new();
        let mut snapshot = Self::default();
        for link in &map.connections {
            if link.map_id.as_deref().is_some_and(|id| id != map_id) {
                return Err(Error::Revoked);
            }
            let (a, b) = (link.solar_system_source, link.solar_system_target);
            if !systems.contains_key(&a) || !systems.contains_key(&b) {
                return Err(Error::Unsupported);
            }
            let pair = (a.min(b), a.max(b));
            if let Some(previous) = ids.insert(&link.id, pair).filter(|p| *p != pair) {
                conflicts.extend([previous, pair]);
            }
            if let Some(prev) = links.insert(pair, link) {
                if prev != link {
                    conflicts.insert(pair);
                } else {
                    snapshot.duplicates += 1;
                }
            }
        }
        for ((a, b), link) in links {
            let evidence = if conflicts.contains(&(a, b)) || conflicts.contains(&(b, a)) {
                Err(Exclusion::Conflicting)
            } else if a == b || !systems[&a] || !systems[&b] || !transport::valid_map(&link.id) {
                Err(Exclusion::Unverified)
            } else {
                link.paired(a, b, &by_direction, reference)
            };
            let observed = evidence
                .as_ref()
                .ok()
                .and_then(|edges| edges[0].observed_at)
                .or_else(|| parse_esi_instant(&link.updated_at));
            let latest = [(a, b), (b, a)]
                .iter()
                .filter_map(|key| by_direction.get(key))
                .filter_map(|sig| sig.updated_at.as_deref().and_then(parse_esi_instant))
                .chain(parse_esi_instant(&link.updated_at))
                .max();
            snapshot.reports.push(Report {
                from: a,
                to: b,
                observed,
                latest,
                reduced: link.mass_status == 1,
                evidence,
            });
        }
        Ok(snapshot)
    }
}

impl Connection {
    fn paired(
        &self,
        a: i64,
        b: i64,
        signatures: &HashMap<Pair, &Signature>,
        reference: &ExplorationRef,
    ) -> Result<[RouterEdge; 2], Exclusion> {
        use Exclusion::*;
        if self.kind != 0 || self.verified == Some(false) {
            return Err(Unverified);
        }
        if self.time_status != 0 || self.mass_status > 1 || self.ship_size_type > 4 {
            return Err(Restricted);
        }
        let mut observed = parse_esi_instant(&self.updated_at).ok_or(Unverified)?;
        let created = parse_esi_instant(&self.inserted_at).ok_or(Unverified)?;
        let mut forward = None;
        let mut directions = [
            RouterEdge::k162_unpaired(a, b, None),
            RouterEdge::k162_unpaired(b, a, None),
        ];
        for edge in &mut directions {
            let sig = signatures
                .get(&(edge.from_id, edge.to_id))
                .ok_or(Unverified)?;
            if !valid_signature_id(&sig.eve_id)
                || sig.group.as_deref() != Some("Wormhole")
                || sig.verified == Some(false)
            {
                return Err(Unverified);
            }
            let at = sig
                .updated_at
                .as_deref()
                .and_then(parse_esi_instant)
                .ok_or(Unverified)?;
            observed = observed.min(at);
            let code = sig.code.as_deref().ok_or(Unverified)?;
            if code != "K162" && forward.replace(code).is_some() {
                return Err(Conflicting);
            }
            edge.wormhole_code = Some(code.to_owned());
            edge.signature = Some(sig.eve_id.clone());
        }
        let code = forward.ok_or(Unverified)?;
        let variants = reference.variants_for_code(code).ok_or(Unverified)?;
        let [index] = variants else {
            return Err(Unverified);
        };
        let kind = &reference.types[*index];
        let lifetime = kind
            .lifetime_seconds()
            .filter(|v| *v > 0)
            .ok_or(Unverified)?;
        let mut end = created.saturating_add(lifetime);
        if let Some(expiry) = &self.expires_at {
            end = end.min(parse_esi_instant(expiry).ok_or(Unverified)?);
        }
        if created > parse_esi_instant(&self.updated_at).ok_or(Unverified)? {
            return Err(Unverified);
        }
        for edge in &mut directions {
            edge.observed_at = Some(observed);
            edge.eligible_until = Some(end.min(observed.saturating_add(REPORT_LIFE)));
            edge.expires_at = Some(end);
            if edge.wormhole_code.as_deref() == Some("K162") {
                edge.paired_forward_code = Some(code.to_owned());
            }
            // Narrow provider size classes can restrict a route even when
            // the catalogue would otherwise admit a larger hull.
            edge.shared_limit = Some(match self.ship_size_type {
                0 | 1 => super::router::ShipClass::Frigate,
                2 | 3 => super::router::ShipClass::Battleship,
                _ => super::router::ShipClass::Capital,
            });
            edge.max_jump_mass_kg = kind.raw_jump_mass_kg.map(|kg| kg as i64);
        }
        Ok(directions)
    }
}
