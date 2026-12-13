//! The public feed belongs to this live session, independent of any pilot.
use super::state::{AppState, ExplorationRouteRequest};
use crate::exploration::{evescout::snapshot_edges, router::RouterEdge};
use std::sync::Arc;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ScoutStatus {
    #[default]
    Disabled,
    Refreshing,
    Ready,
    Unavailable,
    Throttled,
    Permission,
    Unsupported,
}

#[derive(Debug)]
pub(crate) struct ActiveFetch {
    pub ticket: Arc<()>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Drop for ActiveFetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Default)]
pub struct ScoutFeed {
    pub enabled: bool,
    pub status: ScoutStatus,
    pub retry_at: Option<i64>,
    pub(crate) pending: Option<ActiveFetch>,
    pub(crate) next_expiry: Option<i64>,
    pub(crate) last_route: Option<ExplorationRouteRequest>,
    #[cfg(test)]
    pub(crate) endpoint: Option<String>,
    #[cfg(test)]
    pub(crate) clock: Option<i64>,
}

impl AppState {
    pub fn public_edges(&self, now: i64) -> Vec<RouterEdge> {
        let offline_example = self.demo && !self.scout.enabled;
        if !(offline_example || self.scout.enabled && self.scout.status == ScoutStatus::Ready) {
            return Vec::new();
        }
        self.exploration_snapshot
            .as_ref()
            .map(|snapshot| snapshot_edges(snapshot, now, false))
            .unwrap_or_default()
    }

    /// Refresh only an explicit route that still matches the current inputs.
    /// A pending worker using the old edges cannot land after this revision.
    pub(crate) fn recheck_public_route(&mut self) {
        let request = self.exploration_route_request.or(self.scout.last_route);
        if request.is_none() && self.exploration_route_result.is_none() {
            return;
        }
        self.invalidate_gate_route();
        self.exploration_route_request = request;
    }

    pub(crate) fn disable_scout(&mut self) {
        self.scout.enabled = false;
        self.scout.pending = None;
        if self.scout.status != ScoutStatus::Throttled {
            self.scout.retry_at = None;
        }
        self.scout.next_expiry = None;
        self.scout.status = ScoutStatus::Disabled;
        self.exploration_snapshot = None;
        self.recheck_public_route();
    }
}
