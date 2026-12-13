//! Per-pilot evidence for decisions made from ESI data.

use super::state::AppState;
use crate::storage::coverage::{Record, Source, Status};
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

type Key = (i64, Source);

#[derive(Default)]
pub struct Coverage {
    #[cfg(test)]
    pub(crate) clock: Option<i64>,
    pub records: BTreeMap<Key, Record>,
    pub action: Option<Key>,
    pub(crate) recovering: Option<Key>,
    pub(crate) queue: Option<Vec<crate::esi::models::SkillQueueItem>>,
    pub(crate) skills: BTreeMap<i64, crate::esi::models::CharacterSkills>,
    pending: BTreeMap<Key, Arc<()>>,
}

impl std::fmt::Debug for Coverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Coverage")
            .field("records", &self.records.len())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

// Removing an entry also invalidates the worker's weak reference. Even
// removing and re-linking the same pilot cannot reuse a pending request.
pub(crate) struct Ticket {
    pub owner: i64,
    pub source: Source,
    pub grant: i64,
    pub requested_at: i64,
    pub prior: Option<Record>,
    token: Weak<()>,
}

impl Ticket {
    pub fn cancelled(&self) -> bool {
        self.token.strong_count() == 0
    }
}

pub fn complete(status: Status) -> bool {
    matches!(status, Status::Complete | Status::GenuineEmpty)
}

pub fn denied(status: Status) -> bool {
    matches!(status, Status::MissingScope | Status::Revoked)
}

impl Coverage {
    pub fn pending(&self, owner: i64, source: Source) -> bool {
        self.pending.contains_key(&(owner, source))
    }

    pub(crate) fn begin(
        &mut self,
        owner: i64,
        source: Source,
        now: i64,
        grant: i64,
    ) -> Option<Ticket> {
        let key = (owner, source);
        let prior = self.records.get(&key);
        if self.pending.contains_key(&key)
            || prior.is_some_and(|r| {
                r.retry_at.is_some_and(|t| t > now)
                    || (complete(r.status)
                        && r.observed_at.is_some()
                        && r.expires_at.is_some_and(|t| t > now))
            })
        {
            return None;
        }
        let guard = Arc::new(());
        let token = Arc::downgrade(&guard);
        self.pending.insert(key, guard);
        Some(Ticket {
            owner,
            source,
            grant,
            requested_at: now,
            prior: prior.cloned(),
            token,
        })
    }

    pub(crate) fn accepts(&self, ticket: &Ticket) -> bool {
        self.pending
            .get(&(ticket.owner, ticket.source))
            .is_some_and(|guard| ticket.token.ptr_eq(&Arc::downgrade(guard)))
    }
    pub(crate) fn finish(&mut self, ticket: &Ticket) {
        if self.accepts(ticket) {
            self.pending.remove(&(ticket.owner, ticket.source));
        }
    }
    pub(crate) fn cancel(&mut self) {
        self.queue = None;
        self.pending.clear();
        self.action = None;
        self.recovering = None;
    }
    pub(crate) fn forget(&mut self, owner: i64) {
        self.skills.remove(&owner);
        self.pending.retain(|(id, _), _| *id != owner);
        self.records.retain(|(id, _), _| *id != owner);
        self.action = self.action.filter(|(id, _)| *id != owner);
        self.recovering = self.recovering.filter(|(id, _)| *id != owner);
    }
}

impl AppState {
    pub fn coverage_status(&self, owner: i64, source: Source) -> Status {
        let Some(r) = self.coverage.records.get(&(owner, source)) else {
            return if self.offline {
                Status::Offline
            } else {
                Status::Failed
            };
        };
        let now = self.now_utc().timestamp();
        #[cfg(test)]
        let now = self.coverage.clock.unwrap_or(now);
        match r.status {
            Status::WaitingToRetry if r.retry_at.is_none_or(|t| t <= now) => Status::Stale,
            status if !complete(status) => status,
            _ if self.offline => Status::Offline,
            _ if r.observed_at.is_none() || r.expires_at.is_none_or(|t| t <= now) => Status::Stale,
            status => status,
        }
    }

    pub fn source_current(&self, owner: i64, source: Source) -> bool {
        !self.coverage.pending(owner, source) && complete(self.coverage_status(owner, source))
    }

    pub fn book_current(&self, region: i64, type_id: i64) -> bool {
        self.demo
            || self
                .active_character_id
                .is_some_and(|owner| self.source_current(owner, Source::Market { region, type_id }))
    }

    pub fn selected_book_current(&self) -> bool {
        self.market.as_ready().is_none_or(|m| {
            m.public_orders.is_err()
                || self.book_current(m.selection.region_id, m.selection.type_id)
        })
    }

    pub fn assets_exact(&self) -> bool {
        (self.demo && self.coverage.records.is_empty())
            || (!self.characters.is_empty()
                && self
                    .pantry
                    .as_ready()
                    .is_some_and(|p| p.step_up_character_ids.is_empty())
                && self
                    .characters
                    .iter()
                    .all(|c| self.source_current(c.character_id, Source::Assets)))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_coverage_switch_removal_and_same_pilot_relink_fence_pending_reads() {
        let mut state = AppState::default();
        for id in [1, 2, 3] {
            state
                .characters
                .push(crate::storage::repositories::CharacterRow {
                    character_id: id,
                    name: "Pilot".into(),
                    corporation_id: 1,
                    alliance_id: None,
                    is_active: id == 1,
                });
        }
        state.set_active_character(1);
        let old = state.coverage.begin(1, Source::Assets, 10, 1).unwrap();
        assert!(state.coverage.begin(1, Source::Assets, 10, 1).is_none());
        state.set_active_character(2);
        assert!(!state.coverage.accepts(&old));
        let late = state.coverage.begin(2, Source::Assets, 10, 1).unwrap();
        state.remove_character(2);
        assert!(!state.coverage.accepts(&late));
        let renewed = state.coverage.begin(2, Source::Assets, 11, 1).unwrap();
        assert!(state.coverage.accepts(&renewed));
        assert!(!state.coverage.accepts(&late));
        state.reset_for_mode_switch();
        assert!(!state.coverage.accepts(&renewed));
    }
}
