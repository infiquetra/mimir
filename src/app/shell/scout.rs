//! One anonymous retrieval per cache window, even with both views open.
use super::{BackendMsg, MimirApp};
use crate::app::scout::{ActiveFetch, ScoutStatus};
use crate::exploration::evescout::{
    live::{self, FeedError},
    EveScoutSnapshot, EVESCOUT_TTL_SECS,
};
use std::sync::Arc;

impl MimirApp {
    pub(super) fn tick_scout(&mut self) {
        if self.state.demo {
            return;
        }
        if !self.state.scout.enabled {
            if self.state.scout.status != ScoutStatus::Disabled {
                self.state.disable_scout();
            }
            return;
        }
        let now = self.state.now_utc().timestamp();
        if self.state.scout.next_expiry.is_some_and(|end| now >= end) {
            self.schedule_expiry(now);
            self.state.recheck_public_route();
        }
        let feed = &mut self.state.scout;
        if feed.pending.is_some()
            || matches!(
                feed.status,
                ScoutStatus::Permission | ScoutStatus::Unsupported
            )
        {
            return;
        }
        if feed.retry_at.is_some_and(|retry| retry > now) {
            if feed.status == ScoutStatus::Disabled {
                feed.status = ScoutStatus::Throttled;
            }
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            feed.status = ScoutStatus::Unavailable;
            return;
        };
        let tx = self.tx.clone();
        let ticket = Arc::new(());
        let request = ticket.clone();
        #[cfg(test)]
        let endpoint = feed.endpoint.clone();
        let task = runtime.spawn(async move {
            #[cfg(test)]
            let result = match endpoint {
                Some(url) => live::fetch_test(&url, now).await,
                None => live::fetch().await,
            };
            #[cfg(not(test))]
            let result = live::fetch().await;
            tx.send(BackendMsg::ScoutFetched {
                ticket: request,
                result,
            });
        });
        feed.pending = Some(ActiveFetch { ticket, task });
        feed.status = ScoutStatus::Refreshing;
        tracing::debug!("[EXPLORE] refreshing public connections");
    }

    fn schedule_expiry(&mut self, now: i64) {
        self.state.scout.next_expiry =
            self.state
                .exploration_snapshot
                .as_ref()
                .and_then(|snapshot| {
                    snapshot
                        .connections
                        .iter()
                        .map(|row| row.fresh_until(snapshot.fetched_at))
                        .filter(|end| *end > now)
                        .min()
                });
    }

    pub(super) fn finish_scout(
        &mut self,
        ticket: Arc<()>,
        result: Result<EveScoutSnapshot, FeedError>,
    ) {
        let now = self.state.now_utc().timestamp();
        let feed = &mut self.state.scout;
        if self.state.demo
            || !feed.enabled
            || !feed
                .pending
                .as_ref()
                .is_some_and(|pending| Arc::ptr_eq(&ticket, &pending.ticket))
        {
            return;
        }
        feed.pending = None;
        feed.retry_at = Some(now.saturating_add(EVESCOUT_TTL_SECS));
        feed.next_expiry = None;
        match result {
            Ok(snapshot) => {
                // Publish complete snapshots, including a legitimately empty list.
                feed.status = ScoutStatus::Ready;
                self.state.exploration_snapshot = Some(snapshot);
                self.schedule_expiry(now);
            }
            Err(error) => {
                // Keep only the dated report for inspection. The routing layer
                // admits no public edges until another complete success.
                feed.status = match error {
                    FeedError::Throttled(wait) => {
                        let seconds = i64::try_from(wait)
                            .unwrap_or(i64::MAX)
                            .max(EVESCOUT_TTL_SECS);
                        feed.retry_at = Some(now.saturating_add(seconds));
                        ScoutStatus::Throttled
                    }
                    FeedError::Unavailable => ScoutStatus::Unavailable,
                    FeedError::Permission => ScoutStatus::Permission,
                    FeedError::Unsupported => ScoutStatus::Unsupported,
                };
            }
        }
        tracing::debug!(
            "[EXPLORE] public connections status={:?}",
            self.state.scout.status
        );
        self.state.recheck_public_route();
    }
}

#[cfg(test)]
mod tests;
