//! Campaigns (#650): FW + sovereignty campaign snapshot, honest ratios.
use serde::Deserialize;
use std::collections::HashMap;

pub const TELEMETRY_ONLY_BADGE: &str = "In-Client Telemetry Only";
pub const STALE_THRESHOLD_SECS: i64 = 900;

pub fn clamp_ratio(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct FwSystem {
    pub solar_system_id: i64,
    #[serde(default)]
    pub occupier_faction_id: Option<i64>,
    #[serde(default)]
    pub owner_faction_id: Option<i64>,
    #[serde(default)]
    pub contested: Option<String>,
    #[serde(default)]
    pub victory_points: Option<i64>,
    #[serde(default)]
    pub victory_points_threshold: Option<i64>,
}
impl FwSystem {
    pub fn victory_ratio(&self) -> f64 {
        match (self.victory_points, self.victory_points_threshold) {
            (Some(vp), Some(th)) if th > 0 => clamp_ratio(vp as f64 / th as f64),
            _ => 0.0,
        }
    }
    pub fn is_contested(&self) -> bool {
        self.contested
            .as_deref()
            .map(|c| c != "uncontested")
            .unwrap_or(false)
    }
}
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct FwPeriod {
    #[serde(default)]
    pub yesterday: Option<i64>,
    #[serde(default)]
    pub last_week: Option<i64>,
    #[serde(default)]
    pub total: Option<i64>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct FwFactionStats {
    pub faction_id: i64,
    #[serde(default)]
    pub pilots: Option<i64>,
    #[serde(default)]
    pub systems_controlled: Option<i64>,
    #[serde(default)]
    pub victory_points: Option<FwPeriod>,
    #[serde(default)]
    pub kills: Option<FwPeriod>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SovCampaignParticipant {
    pub faction_id: i64,
    #[serde(default)]
    pub score: Option<f64>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SovCampaign {
    pub campaign_id: i64,
    #[serde(default)]
    pub constellation_id: Option<i64>,
    #[serde(default)]
    pub event_type: Option<String>,
    #[serde(default)]
    pub solar_system_id: Option<i64>,
    #[serde(default)]
    pub source_faction_id: Option<i64>,
    #[serde(default)]
    pub start_time: Option<String>,
    #[serde(default)]
    pub structure_id: Option<i64>,
    #[serde(default)]
    pub participants: Vec<SovCampaignParticipant>,
}
impl SovCampaign {
    pub fn attacker_score_ratio(&self) -> f64 {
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
}

pub fn staleness_label(now_unix: i64, fetched_at_unix: i64) -> String {
    let age = (now_unix - fetched_at_unix).max(0);
    if age > STALE_THRESHOLD_SECS {
        format!("stale — updated {age}s ago")
    } else {
        format!("updated {age}s ago")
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
}

pub fn demo_snapshot(now_unix: i64) -> CampaignSnapshot {
    CampaignSnapshot {
        fw_systems: vec![
            FwSystem {
                solar_system_id: 30000142,
                occupier_faction_id: Some(500001),
                owner_faction_id: Some(500001),
                contested: Some("contested".into()),
                victory_points: Some(2400),
                victory_points_threshold: Some(3000),
            },
            FwSystem {
                solar_system_id: 30002659,
                occupier_faction_id: Some(500002),
                owner_faction_id: Some(500002),
                contested: Some("vulnerable".into()),
                victory_points: Some(600),
                victory_points_threshold: Some(3000),
            },
        ],
        fw_stats: vec![],
        sov_campaigns: vec![],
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
        let v: Vec<SovCampaign> = serde_json::from_str(r#"[{"campaign_id":1,"solar_system_id":30000142,"participants":[{"faction_id":500001,"score":0.75},{"faction_id":500002,"score":0.25}]}]"#).unwrap();
        assert_eq!(v[0].attacker_score_ratio(), 0.75);
        let s: FwSystem = serde_json::from_str(r#"{"solar_system_id":1}"#).unwrap();
        assert_eq!(s.victory_ratio(), 0.0);
        assert!(!s.is_contested());
    }
    #[test]
    fn campaigns_clamp_out_of_range() {
        assert_eq!(clamp_ratio(1.7), 1.0);
        assert_eq!(clamp_ratio(-0.2), 0.0);
        assert_eq!(clamp_ratio(f64::NAN), 0.0);
        let s = FwSystem {
            solar_system_id: 1,
            occupier_faction_id: None,
            owner_faction_id: None,
            contested: Some("contested".into()),
            victory_points: Some(9999),
            victory_points_threshold: Some(3000),
        };
        assert_eq!(s.victory_ratio(), 1.0);
    }
    #[test]
    fn campaigns_weights_and_staleness() {
        let snap = demo_snapshot(1000);
        let w = snap.contested_weights();
        assert!((w[&30000142] - 0.8).abs() < 1e-6);
        assert_eq!(staleness_label(1010, 1000), "updated 10s ago");
        assert!(is_stale(3000, 1000));
        assert_eq!(snap.top_contested(1)[0].solar_system_id, 30000142);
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
        assert_eq!(t.snapshot.as_ref().unwrap().fw_systems.len(), 2);
        assert!(t.last_error.is_some());
        // refresh-unaffected contract: tracker error does not clear snapshot
        t.on_error("ESI 420".into(), 1200);
        assert!(t.snapshot.is_some());
    }
}
