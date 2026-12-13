//! A worker owns the credential and all three read requests. An event
//! invalidates the pair of REST responses before rereading either endpoint.
use super::{BackendMsg, MimirApp};
use crate::app::{chain::Status, scout::ActiveFetch};
use crate::exploration::wanderer::{
    transport::{self, Client, Error},
    Snapshot,
};
use std::{sync::Arc, time::Duration};
use tracing::instrument::WithSubscriber;

#[cfg(test)]
mod tests;

pub(super) enum Update {
    Ready(Snapshot, i64),
    Changed,
    Stop(Status),
}

impl MimirApp {
    pub(super) fn tick_chain(&mut self) {
        if !self.state.daemon_logs_enabled {
            self.state.chain.guard = Default::default();
            self.state.chain.verdict = Default::default();
        }
        if self.state.demo || self.state.active_character().is_none() {
            if self.state.chain.owner.is_some() {
                self.state.withdraw_chain(Status::Disconnected);
            }
            self.state.chain.connect = false;
            self.state.chain.forget = false;
            self.state.chain.key = String::new();
            return;
        }
        let now = self.state.now_utc().timestamp();
        let Some(pilot) = self.state.active_character_id else {
            return;
        };
        let chain = &mut self.state.chain;
        if chain.owner.is_some_and(|id| id != pilot) {
            self.state.withdraw_chain(Status::Disconnected);
            return;
        }
        if chain.expires.is_some_and(|end| now >= end) {
            self.state.withdraw_chain(Status::Failed(Error::Timeout));
            return;
        }
        if chain.refresh.is_some_and(|end| now >= end) {
            chain.refresh = chain.snapshot.as_ref().and_then(|s| {
                s.reports
                    .iter()
                    .filter_map(|r| r.deadline())
                    .filter(|t| *t > now)
                    .min()
            });
            chain.roll = None;
            chain
                .budgets
                .retain(|(edge, _)| edge.shared_limit.is_none());
            self.state.recheck_public_route();
            return;
        }
        let forget = std::mem::take(&mut chain.forget);
        if !std::mem::take(&mut chain.connect) && !forget {
            return;
        }
        let map = chain.map.clone();
        let entered = std::mem::take(&mut chain.key);
        if chain.pending.is_some() || !transport::valid_map(&map) {
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            chain.status = Status::Failed(Error::Unavailable);
            return;
        };
        let Some(reference) = self
            .state
            .exploration
            .as_ready()
            .map(|data| Arc::clone(&data.reference))
        else {
            chain.status = Status::Failed(Error::Unsupported);
            return;
        };
        chain.owner = Some(pilot);
        chain.status = Status::Connecting;
        let ticket = Arc::new(());
        let request = ticket.clone();
        let tx = self.tx.clone();
        #[cfg(test)]
        let endpoint = chain.endpoint.clone();
        #[cfg(test)]
        let clock = self.state.scout.clock;
        let worker = async move {
            let send = |update| {
                tx.send(BackendMsg::SharedChain {
                    ticket: request.clone(),
                    update,
                })
            };
            #[cfg(test)]
            let test = endpoint.is_some();
            #[cfg(not(test))]
            let test = false;
            let key = if test {
                Ok(Some(entered))
            } else {
                let account = map.clone();
                tokio::task::spawn_blocking(move || {
                    crate::auth::wanderer::credential(pilot, &account, entered, forget)
                })
                .await
                .unwrap_or(Err(()))
            };
            let key = match key {
                Ok(Some(key)) => key,
                Ok(None) => return send(Update::Stop(Status::Forgotten)),
                Err(()) => return send(Update::Stop(Status::KeyUnavailable)),
            };
            #[cfg(test)]
            let client = match endpoint {
                Some(url) => Client::test(&url, &map, &key),
                None => Client::new(&map, &key),
            };
            #[cfg(not(test))]
            let client = Client::new(&map, &key);
            drop(key);
            let result: Result<(), Error> = async {
                let client = client?;
                loop {
                    let started = chrono::Utc::now().timestamp();
                    #[cfg(test)]
                    let started = clock.unwrap_or(started);
                    let body = client.snapshot().await?;
                    let signatures = client.signatures().await?;
                    let snapshot = Snapshot::parse(&map, &body, &signatures, &reference)?;
                    send(Update::Ready(snapshot, started));
                    match client.changed().await {
                        Ok(()) => {
                            send(Update::Changed);
                            // Bound reconnections even if each stream immediately emits.
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                        Err(Error::Timeout) => continue,
                        Err(error) => return Err(error),
                    }
                }
            }
            .await;
            if let Err(error) = result {
                send(Update::Stop(Status::Failed(error)));
            }
        };
        let task = runtime.spawn(worker.with_current_subscriber());
        chain.pending = Some(ActiveFetch { ticket, task });
        tracing::debug!("[EXPLORE] starting read-only shared map");
    }

    pub(super) fn finish_chain(&mut self, ticket: Arc<()>, update: Update) {
        let now = self.state.now_utc().timestamp();
        let chain = &mut self.state.chain;
        if self.state.demo
            || chain.owner != self.state.active_character_id
            || !chain
                .pending
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(&p.ticket, &ticket))
        {
            return;
        }
        match update {
            Update::Stop(status) => self.state.withdraw_chain(status),
            Update::Changed => {
                chain.roll = None;
                chain
                    .budgets
                    .retain(|(edge, _)| edge.shared_limit.is_none());
                chain.status = Status::Connecting;
                chain.snapshot = None;
                chain.refresh = None;
                self.state.recheck_public_route();
            }
            Update::Ready(snapshot, started) => {
                // Includes request time. A machine resuming from sleep must
                // never revive private routes from an old worker delivery.
                if !(0..90).contains(&now.saturating_sub(started)) {
                    self.state.withdraw_chain(Status::Failed(Error::Timeout));
                    return;
                }
                chain.status = Status::Ready;
                chain.expires = Some(started + 90);
                chain.refresh = snapshot
                    .reports
                    .iter()
                    .filter_map(|r| r.deadline())
                    .filter(|t| *t > now)
                    .min();
                if chain.snapshot.as_ref() != Some(&snapshot) {
                    chain.roll = None;
                    chain
                        .budgets
                        .retain(|(edge, _)| edge.shared_limit.is_none());
                    chain.snapshot = Some(snapshot);
                    self.state.recheck_public_route();
                }
                tracing::debug!("[EXPLORE] shared map read complete");
            }
        }
    }
}
