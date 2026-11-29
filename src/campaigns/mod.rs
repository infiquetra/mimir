//! Campaigns (#650): faction-warfare frontlines and
//! sovereignty campaign trackers over the public ESI
//! `/fw/systems/`, `/fw/stats/`, and
//! `/sovereignty/campaigns/` lists. Structs bind
//! strictly to the published OpenAPI 3.1 field sets —
//! required fields are required, so schema drift fails
//! the fetch (prior snapshot + error badge cover it)
//! instead of rendering silent zeroes. Legion
//! Freelance jobs/standings and Fractured Skies client
//! progress are not exposed by ESI and are badged
//! "In-Client Telemetry Only" in the UI; nothing here
//! invents them. Every tracing line uses `[CAMPAIGNS]`.
use serde::Deserialize;
use std::collections::HashMap;

pub const TELEMETRY_ONLY_BADGE: &str = "In-Client Telemetry Only";
pub const STALE_THRESHOLD_SECS: i64 = 900;
/// Minimum spacing after a failed fetch before retry:
/// transient 5xx/420 keeps the prior snapshot and must
/// never turn the per-frame drain into a retry loop.
pub const RETRY_BACKOFF_SECS: i64 = 60;

/// Whether a campaigns fetch may spawn: first load,
/// or refresh once the snapshot is stale — always
/// honoring the failure backoff.
pub fn campaigns_fetch_due(
    snapshot_fetched_at: Option<i64>,
    failed_at: Option<i64>,
    now_unix: i64,
) -> bool {
    if failed_at.is_some_and(|failed| now_unix - failed < RETRY_BACKOFF_SECS) {
        return false;
    }
    match snapshot_fetched_at {
        None => true,
        Some(fetched) => is_stale(now_unix, fetched),
    }
}

pub fn clamp_ratio(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

/// One `/fw/systems/` row. Every field is required in
/// the published schema, so none is `Option` here:
/// drift must fail the fetch visibly, never render as
/// a silent zero (#650 repair).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct FwSystem {
    pub solar_system_id: i64,
    pub occupier_faction_id: i64,
    pub owner_faction_id: i64,
    pub contested: String,
    pub victory_points: i64,
    pub victory_points_threshold: i64,
}
impl FwSystem {
    pub fn victory_ratio(&self) -> f64 {
        if self.victory_points_threshold > 0 {
            clamp_ratio(self.victory_points as f64 / self.victory_points_threshold as f64)
        } else {
            0.0
        }
    }
    /// Only the published live-contest values count:
    /// `captured` is a finished system, `uncontested`
    /// is quiet — neither is a live frontline.
    pub fn is_contested(&self) -> bool {
        matches!(self.contested.as_str(), "contested" | "vulnerable")
    }
}
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct FwPeriod {
    pub yesterday: i64,
    pub last_week: i64,
    pub total: i64,
}
/// One `/fw/stats/` row (all fields published-required).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct FwFactionStats {
    pub faction_id: i64,
    pub pilots: i64,
    pub systems_controlled: i64,
    pub victory_points: FwPeriod,
    pub kills: FwPeriod,
}
/// Strictly the published `/sovereignty/campaigns/`
/// participant shape: `alliance_id` + `score`
/// (freeport events only). An earlier draft modeled a
/// `faction_id` here — no such key exists, and as a
/// required field it would have failed every real
/// response (#650 rebase fix).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SovCampaignParticipant {
    pub alliance_id: i64,
    #[serde(default)]
    pub score: Option<f64>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SovCampaign {
    pub campaign_id: i64,
    /// Defense events only; already a 0..1 fraction.
    #[serde(default)]
    pub attackers_score: Option<f64>,
    #[serde(default)]
    pub constellation_id: Option<i64>,
    /// Defense events only.
    #[serde(default)]
    pub defender_id: Option<i64>,
    #[serde(default)]
    pub defender_score: Option<f64>,
    #[serde(default)]
    pub event_type: Option<String>,
    #[serde(default)]
    pub solar_system_id: Option<i64>,
    #[serde(default)]
    pub start_time: Option<String>,
    #[serde(default)]
    pub structure_id: Option<i64>,
    #[serde(default)]
    pub participants: Vec<SovCampaignParticipant>,
}
impl SovCampaign {
    /// Attacker progress in `0.0..=1.0`: the published
    /// `attackers_score` on defense events; on freeport
    /// events the leading participant's share of the
    /// total score. No score data reads as 0.
    pub fn attacker_score_ratio(&self) -> f64 {
        if let Some(score) = self.attackers_score {
            return clamp_ratio(score);
        }
        let total: f64 = self.participants.iter().filter_map(|p| p.score).sum();
        if total <= 0.0 {
            return 0.0;
        }
        let max = self
            .participants
            .iter()
            .filter_map(|p| p.score)
            .fold(0.0f64, f64::max);
        clamp_ratio(max / total)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CampaignSnapshot {
    pub fw_systems: Vec<FwSystem>,
    pub fw_stats: Vec<FwFactionStats>,
    pub sov_campaigns: Vec<SovCampaign>,
    pub fetched_at_unix: i64,
}
impl CampaignSnapshot {
    /// Pure contested weights [0,1] by solar_system_id for starmap heatmap.
    pub fn contested_weights(&self) -> HashMap<i64, f32> {
        self.fw_systems
            .iter()
            .map(|s| (s.solar_system_id, s.victory_ratio() as f32))
            .collect()
    }
    pub fn top_contested(&self, n: usize) -> Vec<&FwSystem> {
        let mut v: Vec<&FwSystem> = self
            .fw_systems
            .iter()
            .filter(|s| s.is_contested())
            .collect();
        v.sort_by(|a, b| {
            b.victory_ratio()
                .partial_cmp(&a.victory_ratio())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v.truncate(n);
        v
    }
    /// Hottest sovereignty campaigns by attacker
    /// progress (Command Deck rows), progress first.
    pub fn top_sov_campaigns(&self, n: usize) -> Vec<&SovCampaign> {
        let mut v: Vec<&SovCampaign> = self.sov_campaigns.iter().collect();
        v.sort_by(|a, b| {
            b.attacker_score_ratio()
                .partial_cmp(&a.attacker_score_ratio())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v.truncate(n);
        v
    }
}

/// Display name for an FW faction id. The six
/// faction-warfare factions are fixed game data; any
/// other id is "Unknown Faction" — never rendered raw.
pub fn faction_name(faction_id: i64) -> &'static str {
    match faction_id {
        500001 => "Caldari State",
        500002 => "Minmatar Republic",
        500003 => "Amarr Empire",
        500004 => "Gallente Federation",
        500010 => "Guristas Pirates",
        500011 => "Angel Cartel",
        _ => "Unknown Faction",
    }
}

/// Relative snapshot age in intel-feed style (`just
/// now`, `5m ago`, `1h 2m ago`), never raw seconds.
fn age_label(age_secs: i64) -> String {
    let age = age_secs.max(0);
    if age < 60 {
        "just now".to_string()
    } else if age < 3600 {
        format!("{}m ago", age / 60)
    } else if age % 3600 < 60 {
        format!("{}h ago", age / 3600)
    } else {
        format!("{}h {}m ago", age / 3600, (age % 3600) / 60)
    }
}

pub fn staleness_label(now_unix: i64, fetched_at_unix: i64) -> String {
    let age = (now_unix - fetched_at_unix).max(0);
    if age > STALE_THRESHOLD_SECS {
        format!("stale — updated {}", age_label(age))
    } else {
        format!("updated {}", age_label(age))
    }
}
pub fn is_stale(now_unix: i64, fetched_at_unix: i64) -> bool {
    (now_unix - fetched_at_unix).max(0) > STALE_THRESHOLD_SECS
}

/// Error-isolation tracker: 5xx/420 keeps prior snapshot.
#[derive(Debug, Clone, Default)]
pub struct CampaignTracker {
    pub snapshot: Option<CampaignSnapshot>,
    pub last_error: Option<String>,
    pub failed_at_unix: Option<i64>,
}
impl CampaignTracker {
    pub fn on_success(&mut self, snap: CampaignSnapshot) {
        tracing::info!(
            "[CAMPAIGNS] snapshot applied systems={}",
            snap.fw_systems.len()
        );
        self.snapshot = Some(snap);
        self.last_error = None;
        self.failed_at_unix = None;
    }
    pub fn on_error(&mut self, msg: String, now_unix: i64) {
        tracing::warn!("[CAMPAIGNS] fetch failed, keeping prior snapshot: {msg}");
        self.last_error = Some(msg);
        self.failed_at_unix = Some(now_unix);
    }
    /// Drop the snapshot wholesale (character/mode
    /// switch): public data refetches on the next drain,
    /// and demo inventions never bleed into live.
    pub fn clear(&mut self) {
        self.snapshot = None;
        self.last_error = None;
        tracing::debug!("[CAMPAIGNS] tracker cleared");
    }
}

pub fn demo_snapshot(now_unix: i64) -> CampaignSnapshot {
    // Real FW frontline systems from the bundled
    // universe (Tama, Amamake, Heydieles) so demo bars
    // resolve offline and teach true geography.
    CampaignSnapshot {
        fw_systems: vec![
            FwSystem {
                solar_system_id: 30002813, // Tama
                occupier_faction_id: 500004,
                owner_faction_id: 500001,
                contested: "contested".into(),
                victory_points: 2400,
                victory_points_threshold: 3000,
            },
            FwSystem {
                solar_system_id: 30002537, // Amamake
                occupier_faction_id: 500003,
                owner_faction_id: 500002,
                contested: "vulnerable".into(),
                victory_points: 600,
                victory_points_threshold: 3000,
            },
            FwSystem {
                solar_system_id: 30004979, // Heydieles
                occupier_faction_id: 500001,
                owner_faction_id: 500004,
                contested: "contested".into(),
                victory_points: 1500,
                victory_points_threshold: 3000,
            },
        ],
        fw_stats: vec![],
        sov_campaigns: vec![SovCampaign {
            campaign_id: 900001,
            attackers_score: Some(0.35),
            constellation_id: None,
            defender_id: None,
            defender_score: Some(0.65),
            event_type: Some("ihub_defense".into()),
            solar_system_id: Some(30002813),
            start_time: None,
            structure_id: None,
            participants: vec![],
        }],
        fetched_at_unix: now_unix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn campaigns_parse_fw_systems_unknown_keys_tolerated() {
        let v: Vec<FwSystem> = serde_json::from_str(r#"[{"solar_system_id":30000142,"occupier_faction_id":500001,"owner_faction_id":500001,"contested":"contested","victory_points":1500,"victory_points_threshold":3000,"unknown_future_key":true}]"#).unwrap();
        assert_eq!(v[0].victory_ratio(), 0.5);
    }
    #[test]
    fn campaigns_parse_sov_and_missing_fields_honest() {
        // Real published shapes: freeport participants
        // carry alliance_id; defense events carry the
        // score pair and no participants.
        let v: Vec<SovCampaign> = serde_json::from_str(r#"[{"campaign_id":1,"solar_system_id":30000142,"event_type":"station_freeport","participants":[{"alliance_id":99000001,"score":0.75},{"alliance_id":99000002,"score":0.25}]}]"#).unwrap();
        assert_eq!(v[0].attacker_score_ratio(), 0.75);
        let defense: Vec<SovCampaign> = serde_json::from_str(r#"[{"attackers_score":0.4,"campaign_id":32833,"constellation_id":20000125,"defender_id":1695357456,"defender_score":0.6,"event_type":"station_defense","solar_system_id":30000856,"start_time":"2016-10-29T14:34:40Z","structure_id":61001096}]"#).unwrap();
        assert_eq!(defense[0].attacker_score_ratio(), 0.4);
        assert!(defense[0].participants.is_empty());
        // Strict binding: a row missing published-required
        // fields must fail the fetch, never read as zeroes.
        assert!(serde_json::from_str::<FwSystem>(r#"{"solar_system_id":1}"#).is_err());
        assert!(serde_json::from_str::<FwSystem>(
            r#"{"solar_system_id":1,"occupier_faction_id":500001,"owner_faction_id":500001,"contested":"uncontested"}"#
        )
        .is_err());
        let captured: FwSystem = serde_json::from_str(
            r#"{"solar_system_id":30002813,"occupier_faction_id":500004,"owner_faction_id":500001,"contested":"captured","victory_points":3000,"victory_points_threshold":3000}"#,
        )
        .unwrap();
        assert!(!captured.is_contested(), "captured is finished, not live");
        assert_eq!(faction_name(500001), "Caldari State");
        assert_eq!(faction_name(500004), "Gallente Federation");
        assert_eq!(faction_name(999999), "Unknown Faction");
    }
    #[test]
    fn campaigns_clamp_out_of_range() {
        assert_eq!(clamp_ratio(1.7), 1.0);
        assert_eq!(clamp_ratio(-0.2), 0.0);
        assert_eq!(clamp_ratio(f64::NAN), 0.0);
        let s = FwSystem {
            solar_system_id: 1,
            occupier_faction_id: 500001,
            owner_faction_id: 500001,
            contested: "contested".into(),
            victory_points: 9999,
            victory_points_threshold: 3000,
        };
        assert_eq!(s.victory_ratio(), 1.0);
    }
    #[test]
    fn campaigns_fetch_due_honors_backoff_and_staleness() {
        assert!(campaigns_fetch_due(None, None, 1000), "first load runs");
        assert!(
            !campaigns_fetch_due(None, Some(1000), 1030),
            "failure backoff blocks the frame loop"
        );
        assert!(campaigns_fetch_due(
            None,
            Some(1000),
            1000 + RETRY_BACKOFF_SECS
        ));
        assert!(
            !campaigns_fetch_due(Some(1000), None, 1000 + STALE_THRESHOLD_SECS),
            "fresh snapshot does not refetch"
        );
        assert!(campaigns_fetch_due(
            Some(1000),
            None,
            1000 + STALE_THRESHOLD_SECS + 1
        ));
        assert!(
            !campaigns_fetch_due(Some(1000), Some(2000), 2030),
            "recent failure still backs off a stale snapshot"
        );
    }
    #[test]
    fn campaigns_weights_and_staleness() {
        let snap = demo_snapshot(1000);
        let w = snap.contested_weights();
        assert!((w[&30002813] - 0.8).abs() < 1e-6, "Tama demo weight");
        assert_eq!(staleness_label(1010, 1000), "updated just now");
        assert_eq!(staleness_label(1300, 1000), "updated 5m ago");
        assert_eq!(staleness_label(4600, 1000), "stale — updated 1h ago");
        assert!(is_stale(3000, 1000));
        assert_eq!(snap.top_contested(1)[0].solar_system_id, 30002813);
        assert_eq!(snap.top_contested(3).len(), 3);
        assert_eq!(snap.top_sov_campaigns(1)[0].campaign_id, 900001);
    }
}

#[cfg(test)]
mod error_isolation {
    use super::*;
    #[test]
    fn campaigns_error_isolation_keeps_snapshot() {
        let mut t = CampaignTracker::default();
        t.on_success(demo_snapshot(1000));
        t.on_error("ESI 503".into(), 1100);
        assert!(t.snapshot.is_some());
        assert_eq!(t.snapshot.as_ref().unwrap().fw_systems.len(), 3);
        assert!(t.last_error.is_some());
        // refresh-unaffected contract: tracker error does not clear snapshot
        t.on_error("ESI 420".into(), 1200);
        assert!(t.snapshot.is_some());
    }
}
