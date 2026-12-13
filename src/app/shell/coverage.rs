//! Private decision inputs have independent lifetimes. A failed history,
//! wallet or queue request must never prevent an asset revocation landing.
use super::*;
use crate::{
    app::coverage::{complete, denied, Ticket},
    error::{AppError, EsiError},
    esi::{
        endpoints::coverage::{self as reads, Read},
        models::{IndustryJob, RegionalOrder},
    },
    pantry::{indexer::PantryItem, PantrySnapshot},
    storage::coverage::{self as store, Record, Source, Status},
};
use rusqlite::Connection;

#[cfg(test)]
mod tests;

const PRIVATE: [Source; 3] = [Source::Skills, Source::Assets, Source::Jobs];

fn granted(conn: &Connection, id: i64, source: Source) -> bool {
    source.scope().is_none_or(|needed| {
        repositories::get_token_meta(conn, id)
            .ok()
            .flatten()
            .is_some_and(|m| m.scopes.split_whitespace().any(|s| s == needed))
    })
}

fn current(conn: &Connection, t: &Ticket) -> bool {
    !t.cancelled()
        && repositories::get_character(conn, t.owner)
            .ok()
            .flatten()
            .is_some()
        && repositories::corp_grant_generation(conn, t.owner).ok() == Some(t.grant)
        && granted(conn, t.owner, t.source)
}

enum Payload {
    Skills(CharacterSkills),
    Assets(AssetsData),
    Jobs(Vec<IndustryJob>),
    Orders(Vec<RegionalOrder>),
}

impl Payload {
    fn count(&self) -> usize {
        match self {
            Self::Skills(v) => v.skills.len(),
            Self::Assets(v) => v.items.len(),
            Self::Jobs(v) => v.len(),
            Self::Orders(v) => v.len(),
        }
    }
    fn encode(&self) -> serde_json::Result<String> {
        match self {
            Self::Skills(v) => serde_json::to_string(v),
            Self::Assets(v) => serde_json::to_string(&v.items),
            Self::Jobs(v) => serde_json::to_string(v),
            Self::Orders(v) => serde_json::to_string(v),
        }
    }
    fn restore(db: &Connection, r: &Record) -> Option<Self> {
        let json = store::payload(db, r.owner, r.source).ok()??;
        let data = match r.source {
            Source::Skills => Self::Skills(serde_json::from_str(&json).ok()?),
            Source::Assets => Self::Assets(AssetsData {
                items: serde_json::from_str(&json).ok()?,
                ..Default::default()
            }),
            Source::Jobs => Self::Jobs(serde_json::from_str(&json).ok()?),
            Source::Market { .. } => Self::Orders(serde_json::from_str(&json).ok()?),
        };
        (data.count() == r.count).then_some(data)
    }
}

pub(super) struct Outcome {
    ticket: Ticket,
    record: Record,
    payload: Option<Payload>,
}

fn blank(owner: i64, source: Source, status: Status, now: i64) -> Record {
    Record {
        owner,
        source,
        status,
        requested_at: now,
        completed_at: now,
        pages: 0,
        expected: None,
        observed_at: None,
        expires_at: None,
        retry_at: None,
        etag: None,
        count: 0,
    }
}

impl Outcome {
    fn from_read<T>(
        ticket: Ticket,
        read: Read<T>,
        wrap: impl FnOnce(T) -> Payload,
        now: i64,
    ) -> Self {
        let mut record = ticket
            .prior
            .clone()
            .unwrap_or_else(|| blank(ticket.owner, ticket.source, Status::Failed, now));
        record.pages = read.pages;
        record.expected = read.expected;
        record.requested_at = ticket.requested_at;
        record.completed_at = now;
        record.retry_at = None;
        let payload = match read.result {
            Ok(rows) if read.pages > 0 && read.expected.is_none_or(|n| n == read.pages) => {
                let data = wrap(rows);
                record.count = data.count();
                record.status = if record.count == 0 {
                    Status::GenuineEmpty
                } else {
                    Status::Complete
                };
                record.observed_at = Some(now);
                record.expires_at = read.expires_at;
                record.etag = read.etag;
                Some(data)
            }
            Err(AppError::Esi(
                EsiError::Unauthorized
                | EsiError::Reauthorize
                | EsiError::RefreshRejected
                | EsiError::NoTokens(_)
                | EsiError::Status(401 | 403),
            )) if ticket.source.scope().is_some() => {
                record.status = Status::Revoked;
                record.observed_at = None;
                record.expires_at = None;
                record.etag = None;
                record.count = 0;
                None
            }
            Err(AppError::Esi(
                EsiError::RateLimited { reset_secs } | EsiError::ErrorLimitExhausted { reset_secs },
            )) => {
                record.retry_at = Some(now.saturating_add(reset_secs.max(1) as i64));
                record.status = Status::WaitingToRetry;
                None
            }
            _ if read.pages > 0 => {
                record.status = Status::Partial;
                None
            }
            Err(AppError::Esi(EsiError::Http(_))) => {
                record.status = Status::Offline;
                None
            }
            _ => {
                record.status = Status::Failed;
                None
            }
        };
        Self {
            ticket,
            record,
            payload,
        }
    }

    async fn fetch(ticket: Ticket, esi: &EsiClient, clock: impl Fn() -> i64) -> Self {
        let owner = ticket.owner;
        match ticket.source {
            Source::Skills => Self::from_read(
                ticket,
                reads::skills(esi, owner).await,
                Payload::Skills,
                clock(),
            ),
            Source::Jobs => Self::from_read(
                ticket,
                reads::jobs(esi, owner).await,
                Payload::Jobs,
                clock(),
            ),
            Source::Market { region, type_id } => Self::from_read(
                ticket,
                reads::orders(esi, region, type_id).await,
                Payload::Orders,
                clock(),
            ),
            Source::Assets => {
                let read = reads::assets(esi, owner).await;
                let mut outcome = Self::from_read(
                    ticket,
                    read,
                    |items| {
                        Payload::Assets(AssetsData {
                            items,
                            ..Default::default()
                        })
                    },
                    clock(),
                );
                if let Some(Payload::Assets(data)) = &mut outcome.payload {
                    let mut ids: Vec<_> = data
                        .items
                        .iter()
                        .filter(|i| i.is_singleton)
                        .map(|i| i.item_id)
                        .collect();
                    ids.sort_unstable();
                    ids.dedup();
                    for chunk in ids.chunks(1000) {
                        if outcome.ticket.cancelled() {
                            break;
                        }
                        if let Ok(names) = endpoints::get_asset_names(esi, owner, chunk).await {
                            for n in names {
                                let name = n.name.trim();
                                if !name.is_empty() && name != "None" {
                                    data.custom_names.insert(n.item_id, name.to_owned());
                                }
                            }
                        }
                    }
                }
                outcome
            }
        }
    }

    // The same lock serializes token metadata, character deletion and the
    // snapshot transaction. Check the grant inside it, after all awaits.
    fn persist(&mut self, db: &Mutex<Connection>) {
        let encoded = self.payload.as_ref().map(Payload::encode).transpose();
        let saved = db.lock().is_ok_and(|conn| {
            current(&conn, &self.ticket)
                && encoded
                    .is_ok_and(|body| store::save(&conn, &self.record, body.as_deref()).is_ok())
        });
        if !saved && !denied(self.record.status) {
            self.payload = None;
            let mut old = self.ticket.prior.clone().unwrap_or_else(|| {
                blank(
                    self.ticket.owner,
                    self.ticket.source,
                    Status::Failed,
                    self.ticket.requested_at,
                )
            });
            old.status = Status::Failed;
            old.requested_at = self.ticket.requested_at;
            old.completed_at = self.record.completed_at;
            old.retry_at = self.record.retry_at;
            self.record = old;
        }
    }
}

fn unavailable(denied: bool) -> SectionError {
    SectionError {
        message: "No verified observation available.".to_owned(),
        needs_reauthorize: denied,
    }
}

fn stock_revision(conn: &Connection, r: &Record) -> Option<i64> {
    if r.source != Source::Assets || !complete(r.status) {
        return None;
    }
    repositories::asset_observation(conn, r.owner)
        .ok()
        .flatten()
        .filter(|(_, stamp)| Some(*stamp) == r.observed_at)
        .map(|(revision, _)| revision)
}

fn present(state: &mut AppState, r: Record, payload: Option<Payload>, revision: Option<i64>) {
    let owner = r.owner;
    let active = state.active_character_id == Some(owner);
    let blocked = denied(r.status);
    let source = r.source;
    if blocked && matches!(source, Source::Assets | Source::Skills) {
        state.session.revoke(owner);
    }
    if blocked
        && matches!(source, Source::Jobs | Source::Skills)
        && state.deadlines.pilots.contains_key(&owner)
    {
        state.deadlines.invalidate();
    }
    let observed = r
        .observed_at
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0));
    state.coverage.records.insert((owner, source), r);
    match source {
        Source::Assets => {
            if state.station.draft.owners.contains(&owner) {
                state.station.draft.moves.clear();
                state.station.action = None;
                state.station.message = Some("Stock changed. Review moves.");
            }
            state.shopping.invalidate_quotes();
            if state.shopping.already_shortage {
                state.shopping.clear_draft();
            }
            state.clear_pantry_advisor_state();
            if active {
                state.assets_needs_reauthorize = blocked;
            }
            if let Some(Payload::Assets(data)) = payload {
                let mut fresh = PantrySnapshot::new(
                    data.items
                        .iter()
                        .map(|a| PantryItem::from_asset(owner, a))
                        .collect(),
                    Vec::new(),
                );
                if let (Some(revision), Some(at)) = (revision, observed) {
                    fresh.observed.insert(owner, at.timestamp());
                    fresh.revisions.insert(owner, revision);
                }
                if let LoadState::Ready(snapshot) = &mut state.pantry {
                    snapshot.apply_refresh(owner, fresh);
                } else {
                    state.pantry = LoadState::Ready(fresh);
                }
                if active {
                    state.assets = LoadState::Ready(data);
                }
            } else if blocked {
                if !state.pantry.is_ready() {
                    state.pantry = LoadState::Ready(PantrySnapshot::default());
                }
                if let LoadState::Ready(snapshot) = &mut state.pantry {
                    snapshot.exclude_for_step_up(owner);
                }
                if active {
                    state.assets = LoadState::Error("Asset access required.".into());
                }
            } else {
                if let LoadState::Ready(snapshot) = &mut state.pantry {
                    snapshot.observed.remove(&owner);
                    snapshot.revisions.remove(&owner);
                }
                if active && !state.assets.is_ready() {
                    state.assets = LoadState::Error("No verified asset observation.".into());
                }
            }
        }
        Source::Skills => {
            let summary = state.summaries.entry(owner).or_default();
            if let Some(Payload::Skills(skills)) = payload {
                summary.total_sp = Some(skills.total_sp);
                state.coverage.skills.insert(owner, skills.clone());
                if let Some(review) = &mut state.fit_training {
                    review.pilots.entry(owner).or_default().skills = Some(skills.clone());
                }
                if active {
                    let queue = state
                        .coverage
                        .queue
                        .take()
                        .or_else(|| state.skills.as_ready().map(|d| d.queue.clone()))
                        .unwrap_or_default();
                    state.skills = LoadState::Ready(SkillsData { skills, queue });
                }
            } else {
                if let Some(review) = &mut state.fit_training {
                    review.pilots.remove(&owner);
                }
                if blocked {
                    state.coverage.skills.remove(&owner);
                    summary.total_sp = None;
                    summary.queue_len = None;
                    summary.training_skill_name = None;
                    summary.training_finish_date = None;
                    if active {
                        state.coverage.queue = None;
                    }
                }
                if active && (blocked || !state.skills.is_ready()) {
                    state.skills = LoadState::Error("No verified skills observation.".into());
                }
            }
        }
        Source::Jobs if active => {
            let jobs = match payload {
                Some(Payload::Jobs(jobs)) => Ok(IndustryJobsData {
                    jobs,
                    truncated: false,
                }),
                _ if !blocked && state.industry.as_ready().is_some_and(|v| v.jobs.is_ok()) => {
                    return
                }
                _ => Err(unavailable(blocked)),
            };
            if let LoadState::Ready(data) = &mut state.industry {
                data.jobs = jobs;
            } else {
                state.industry = LoadState::Ready(IndustryData {
                    jobs,
                    blueprints: Err(unavailable(false)),
                });
            }
        }
        Source::Market { region, type_id }
            if active
                && state.market_region_id == region
                && state.market_selected_type_id == Some(type_id) =>
        {
            let selection = MarketSelection {
                region_id: region,
                type_id,
                character_id: Some(owner),
                type_name: state
                    .market_selected_type_name
                    .clone()
                    .unwrap_or_else(|| "Unknown Item".into()),
            };
            if !state
                .market
                .as_ready()
                .is_some_and(|m| m.selection == selection)
            {
                state.market = LoadState::Ready(MarketData {
                    selection,
                    public_orders: Err(unavailable(false)),
                    history: Err(unavailable(false)),
                    character_orders: Err(unavailable(false)),
                });
            }
            if let LoadState::Ready(data) = &mut state.market {
                if let Some(Payload::Orders(orders)) = payload {
                    data.public_orders = Ok(PublicOrdersData {
                        orders,
                        truncated: false,
                    });
                }
                if let Some(time) = observed {
                    state.shopping.record_book(data, time);
                }
            }
        }
        _ => {}
    }
}

// On startup and pilot changes, only restore a snapshot after checking
// current grants. Untimestamped legacy stock stays a subtotal.
pub(super) fn restore(db: &Connection, state: &mut AppState, owner: i64) {
    if state.demo {
        return;
    }
    let now = state.now_utc().timestamp();
    let mut records = store::list(db, owner).unwrap_or_default();
    for source in PRIVATE {
        if !granted(db, owner, source) {
            records.retain(|r| r.source != source);
            let missing = blank(owner, source, Status::MissingScope, now);
            if store::save(db, &missing, None).is_err() {
                tracing::warn!("[ESI] could not persist access change");
            }
            records.push(missing);
        }
    }
    for mut r in records {
        if let Source::Market { type_id, region } = r.source {
            if state.active_character_id != Some(owner)
                || state.market_region_id != region
                || state.market_selected_type_id != Some(type_id)
            {
                state.coverage.records.insert((owner, r.source), r);
                continue;
            }
        }
        let payload = if r.observed_at.is_some() && !denied(r.status) {
            let data = Payload::restore(db, &r);
            if data.is_none() {
                r.status = Status::Failed;
                r.observed_at = None;
            }
            data
        } else {
            None
        };
        let revision = stock_revision(db, &r);
        present(state, r, payload, revision);
    }
}

pub(super) fn allow_queue(conn: &Connection, id: i64) -> bool {
    granted(conn, id, Source::Skills)
        && repositories::get_token_meta(conn, id)
            .ok()
            .flatten()
            .is_some_and(|meta| {
                meta.scopes
                    .split_whitespace()
                    .any(|s| s == "esi-skills.read_skillqueue.v1")
            })
        && store::list(conn, id).is_ok_and(|records| {
            !records
                .iter()
                .any(|r| r.source == Source::Skills && denied(r.status))
        })
}

impl MimirApp {
    pub(super) fn renew_coverage(&mut self, id: i64) {
        self.state.session.revoke(id);
        self.reload_session_ledger();
        self.state.deadlines.invalidate();
        self.state.coverage.forget(id);
        self.refresh_generation.remove(&id);
        self.state.fit_training = None;
        if let Some(b) = &self.backends {
            if let Ok(db) = b.db.lock() {
                restore(&db, &mut self.state, id);
            }
        }
    }
    // A retry only checks the selected pilot and endpoint. It never opens
    // the sign-in flow, even if a refresh discovers missing access.
    pub(super) fn schedule_read(&mut self, owner: i64, source: Source) -> bool {
        if self.state.demo
            || !self
                .state
                .characters
                .iter()
                .any(|c| c.character_id == owner)
            || self.state.coverage.pending(owner, source)
        {
            return false;
        }
        let (Some(backends), Some(runtime)) = (&self.backends, &self.runtime) else {
            return false;
        };
        let now = self.state.now_utc().timestamp();
        let db = backends.db.clone();
        let ticket = {
            let Ok(conn) = db.lock() else {
                return false;
            };
            if !granted(&conn, owner, source) {
                let record = blank(owner, source, Status::MissingScope, now);
                if store::save(&conn, &record, None).is_err() {
                    tracing::warn!("[ESI] could not persist missing access");
                }
                present(&mut self.state, record, None, None);
                return false;
            }
            let Ok(grant) = repositories::corp_grant_generation(&conn, owner) else {
                return false;
            };
            let Some(t) = self.state.coverage.begin(owner, source, now, grant) else {
                if matches!(source, Source::Market { .. }) {
                    if let Some(r) = self.state.coverage.records.get(&(owner, source)).cloned() {
                        let cached = Payload::restore(&conn, &r);
                        present(&mut self.state, r, cached, None);
                    }
                }
                return false;
            };
            t
        };
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        tracing::debug!("[ESI] refreshing one decision source");
        runtime.spawn(async move {
            let mut outcome = Outcome::fetch(ticket, &esi, || chrono::Utc::now().timestamp()).await;
            tokio::task::spawn_blocking(move || {
                outcome.persist(&db);
                tx.send(BackendMsg::DecisionRead(Box::new(outcome)));
            });
        });
        true
    }

    pub(super) fn land_read(&mut self, outcome: Outcome) {
        let Outcome {
            ticket,
            record,
            payload,
        } = outcome;
        if self.state.demo || !self.state.coverage.accepts(&ticket) {
            return;
        }
        let owner = ticket.owner;
        let Some(backends) = &self.backends else {
            return;
        };
        let Ok(conn) = backends.db.lock() else {
            return;
        };
        let accept = current(&conn, &ticket);
        self.state.coverage.finish(&ticket);
        if !self
            .state
            .characters
            .iter()
            .any(|c| c.character_id == owner)
        {
            return;
        }
        if !accept {
            tracing::debug!("[ESI] discarded result from an earlier grant");
            self.state.coverage.forget(owner);
            restore(&conn, &mut self.state, owner);
            return;
        }
        let revision = stock_revision(&conn, &record);
        if denied(record.status) && matches!(record.source, Source::Skills | Source::Assets) {
            self.state.station_ledger = repositories::station_reservations(&conn).ok();
        }
        drop(conn);
        tracing::debug!(status=?record.status,pages=record.pages,"[ESI] decision check finished");
        if complete(record.status) {
            self.state.offline = false;
        }
        present(&mut self.state, record, payload, revision);
        self.schedule_name_resolution();
    }

    pub(super) fn drain_coverage(&mut self) {
        let Some((owner, source)) = self.state.coverage.action.take() else {
            return;
        };
        if self.state.demo
            || !self
                .state
                .characters
                .iter()
                .any(|c| c.character_id == owner)
        {
            return;
        }
        if denied(self.state.coverage_status(owner, source)) {
            if let Some(required) = source.scope() {
                if !self.state.auth.is_busy() && self.backends.is_some() && self.runtime.is_some() {
                    self.state.coverage.recovering = Some((owner, source));
                    self.start_stepup_login(StepUpRequest::new(owner, &[required]));
                }
            }
        } else {
            self.schedule_read(owner, source);
        }
    }
}
