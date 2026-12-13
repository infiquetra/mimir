//! Pilot-bound shared map. Dropping the pending handle aborts the subscription.
use super::{scout::ActiveFetch, state::AppState};
use crate::{
    daemon::fsevents_logs::{JumpGuard, JumpVerdict},
    exploration::{
        rolling::Draft,
        router::RouterEdge,
        wanderer::{transport::Error, Snapshot},
    },
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Disconnected,
    Connecting,
    Ready,
    KeyUnavailable,
    Forgotten,
    Failed(Error),
}

#[derive(Default)]
pub struct Chain {
    pub open: bool,
    pub(crate) map: String,
    pub(crate) key: String,
    pub(crate) connect: bool,
    pub(crate) forget: bool,
    pub status: Status,
    pub(crate) pending: Option<ActiveFetch>,
    pub(crate) owner: Option<i64>,
    pub(crate) snapshot: Option<Snapshot>,
    pub(crate) expires: Option<i64>,
    pub(crate) refresh: Option<i64>,
    pub(crate) guard: JumpGuard,
    pub(crate) verdict: JumpVerdict,
    pub(crate) roll: Option<RouterEdge>,
    pub(crate) budgets: Vec<(RouterEdge, Draft)>,
    #[cfg(test)]
    pub(crate) endpoint: Option<String>,
}

impl std::fmt::Debug for Chain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chain")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// The subway strips use the same verified reports as the route worker.
    /// Keep them out of exploration_chain_edges, which belongs to the notebook.
    pub(crate) fn charted_edges(&self, now: i64, public: &[RouterEdge]) -> Vec<RouterEdge> {
        let mut edges = self.active_chain_edges().to_vec();
        let Some(snapshot) = self.shared_snapshot(now) else {
            return edges;
        };
        let Some(graph) = self.gate_graph() else {
            return edges;
        };
        let mut existing = edges.clone();
        existing.extend_from_slice(public);
        for report in &snapshot.reports {
            if let Ok(pair) = report.eligible(&graph, &existing, now) {
                edges.extend_from_slice(pair);
            }
        }
        edges
    }

    pub(crate) fn shared_snapshot(&self, now: i64) -> Option<&Snapshot> {
        let chain = &self.chain;
        if self.demo
            || self.active_character_id.is_none()
            || chain.owner != self.active_character_id
            || chain.status != Status::Ready
            || chain.expires.is_none_or(|end| now >= end)
        {
            return None;
        }
        chain.snapshot.as_ref()
    }

    pub(crate) fn withdraw_chain(&mut self, status: Status) {
        let chain = &mut self.chain;
        chain.pending = None;
        chain.key = String::new();
        chain.snapshot = None;
        chain.roll = None;
        chain.budgets.clear();
        chain.owner = None;
        chain.expires = None;
        chain.refresh = None;
        chain.connect = false;
        chain.forget = false;
        chain.status = status;
        self.recheck_public_route();
        tracing::debug!("[EXPLORE] shared map withdrawn status={status:?}");
    }

    pub(crate) fn observe_fix(&mut self, location: Option<&crate::esi::models::CharacterLocation>) {
        if self.demo || !self.daemon_logs_enabled {
            return;
        }
        let graph = self.gate_graph();
        let current = location
            .filter(|loc| loc.docked_location_id().is_none())
            .and_then(|loc| graph.as_ref()?.system_name(loc.solar_system_id));
        let pilot = self
            .active_character()
            .map(|row| row.name.clone())
            .unwrap_or_default();
        self.chain.verdict = self
            .chain
            .guard
            .fix(&pilot, current, self.now_utc().timestamp());
    }
}
