//! Only explicit session actions start work. A pending read belongs to the
//! current goal and cannot survive a switch, changed selection, or denial.
use super::{BackendMsg, MimirApp};
use crate::{
    app::{
        basket::Pending,
        fit_training::PilotSnapshot,
        session::{self, Action, Checkpoint, Planner, SavedGoal, Step, Training},
        state::AppState,
    },
    error::{AppError, AppResult, EsiError},
    esi::endpoints::{
        self,
        basket::{BasketClient, MAX_TYPES},
    },
    industry_dag::make_vs_buy::basket::Snapshot,
    storage::{coverage::Source, repositories, session as store},
};
use rusqlite::Connection;
use std::{collections::BTreeMap, sync::Arc};
use tracing::instrument::WithSubscriber;

#[cfg(test)]
mod tests;

const FIRST_READ: &str =
    "publicData esi-skills.read_skills.v1 esi-skills.read_skillqueue.v1 esi-assets.read_assets.v1";

pub(super) fn denied(error: &AppError) -> bool {
    crate::corporation::authority::is_capability_denial(error)
        || crate::corporation::authority::is_refresh_rejected(error)
        || matches!(
            error,
            AppError::Esi(EsiError::Unauthorized | EsiError::NoTokens(_) | EsiError::Status(401))
        )
}

pub(super) enum Evidence {
    Queues(BTreeMap<i64, (i64, Result<Training, bool>)>),
    Quotes(Snapshot),
}

fn reload(app: &mut AppState, conn: &Connection, owner: i64) -> AppResult<()> {
    let mut goals = Vec::new();
    for record in store::list(conn, owner)? {
        let Ok(prior) = serde_json::from_str::<Checkpoint>(&record.payload) else {
            continue;
        };
        if !prior.goal.valid()
            || prior.at <= 0
            || !prior.goal.pilots.keys().eq(record.pilots.iter())
            || !prior.basis.keys().eq(record.pilots.iter())
            || !record
                .pilots
                .iter()
                .all(|id| app.characters.iter().any(|c| c.character_id == *id))
            || record
                .claim
                .is_some_and(|(id, _)| !record.pilots.contains(&id))
        {
            continue;
        }
        goals.push(SavedGoal {
            id: record.id,
            claim: record.claim,
            prior,
        });
    }
    app.station_ledger = Some(repositories::station_reservations(conn)?);
    app.session.saved = goals;
    if app.session.current.is_some() && app.session.previous().is_none() {
        app.session = Planner {
            open: true,
            saved: std::mem::take(&mut app.session.saved),
            ..Default::default()
        };
    }
    Ok(())
}

fn unavailable() -> AppError {
    AppError::Message("Recheck the session goal.".into())
}

impl MimirApp {
    pub(super) fn reload_session_ledger(&mut self) {
        if !self.state.demo {
            self.state.station_ledger = self
                .backends
                .as_ref()
                .and_then(|b| repositories::station_reservations(&*b.db.lock().ok()?).ok());
        }
    }

    fn persist_session(&mut self, owner: i64, action: Action) -> AppResult<()> {
        let app = &mut self.state;
        if app.demo || app.active_character_id != Some(owner) {
            return Err(unavailable());
        }
        let conn = self
            .backends
            .as_ref()
            .ok_or_else(unavailable)?
            .db
            .lock()
            .map_err(|_| unavailable())?;
        match action {
            Action::List => {}
            Action::Delete(id) => {
                store::delete(&conn, owner, id)?;
                app.session.notice = Some("Goal deleted · local claim released");
            }
            Action::Save { reserve } => {
                let p = &app.session;
                if p.previous().is_some_and(|s| s.claim.is_some())
                    || !p.goal.valid()
                    || p.loading()
                    || p.goal.pilots.keys().any(|id| p.queue_denied.contains(id))
                {
                    return Err(unavailable());
                }
                let (types, dogma) = self
                    .fitting_types
                    .as_deref()
                    .zip(self.dogma_catalogue.as_deref())
                    .ok_or_else(unavailable)?;
                let names = session::station_names(app, types, &p.goal, &self.resolver);
                let report = session::evaluate(app, p, &self.sde, dogma, &names);
                let payload = serde_json::to_string(&report.checkpoint(&p.goal))?;
                let draft;
                let claim = if reserve {
                    let Some(Step::Prepare(pilot)) = report.next else {
                        return Err(unavailable());
                    };
                    draft = p.draft(app, pilot);
                    if !report.pilots[&pilot]
                        .station
                        .as_ref()
                        .is_some_and(|s| !s.reservation.claims.is_empty())
                    {
                        return Err(unavailable());
                    }
                    Some(store::Reserve {
                        draft: &draft,
                        snapshot: app.pantry.as_ready().ok_or_else(unavailable)?,
                        expected: app.station_ledger.as_deref().ok_or_else(unavailable)?,
                        names: &names,
                    })
                } else {
                    None
                };
                let pilots = p.goal.pilots.keys().copied().collect();
                let id = store::save(&conn, owner, &pilots, &payload, claim)?;
                app.session.current = Some(id);
                app.session.notice = Some(if reserve {
                    "Saved with local stock reserved"
                } else {
                    "Saved on this device"
                });
            }
            _ => return Err(unavailable()),
        }
        reload(app, &conn, owner)
    }

    pub(super) fn drain_session(&mut self) {
        let Some(action) = self.state.session.action.take() else {
            return;
        };
        if self.state.demo || self.state.session.example.is_some() {
            return;
        }
        if action == Action::SignIn
            && self.state.characters.is_empty()
            && !self.state.session.goal.parts.is_empty()
        {
            self.login_with_scopes(Some(FIRST_READ));
            return;
        }
        let Some(owner) = self.state.active_character_id else {
            return;
        };
        if matches!(
            action,
            Action::List | Action::Save { .. } | Action::Delete(_)
        ) {
            if self.persist_session(owner, action).is_err() {
                self.state.session.notice =
                    Some("Could not update goals · check permissions and reload");
                if action == Action::List {
                    self.state.session.saved.clear();
                    self.state.session.current = None;
                }
                tracing::warn!("[UI] session storage unavailable");
            }
            return;
        }
        if !self.state.session.goal.valid() || self.state.session.loading() {
            return;
        }
        self.state.session.notice = None;
        self.state.session.detail = None;
        let ticket = Arc::new(());
        let request = ticket.clone();
        let tx = self.tx.clone();
        let task = match action {
            Action::Check => {
                let pilots = self
                    .state
                    .session
                    .goal
                    .pilots
                    .iter()
                    .filter(|(_, choice)| !choice.deferred)
                    .map(|(&id, _)| id)
                    .collect::<Vec<_>>();
                self.state.session.queues.clear();
                for &id in &pilots {
                    for source in [Source::Skills, Source::Assets] {
                        self.schedule_read(id, source);
                    }
                }
                let (Some(runtime), Some(b)) = (&self.runtime, &self.backends) else {
                    self.state.session.notice =
                        Some("Pilot checks unavailable · connect to refresh");
                    return;
                };
                let Ok(conn) = b.db.lock() else { return };
                let mut grants = Vec::new();
                for id in pilots {
                    if !self.state.characters.iter().any(|c| c.character_id == id) {
                        continue;
                    }
                    let allowed = repositories::get_token_meta(&conn, id)
                        .ok()
                        .flatten()
                        .is_some_and(|m| {
                            m.scopes
                                .split_whitespace()
                                .any(|s| s == session::QUEUE_SCOPE)
                        });
                    if !allowed {
                        self.state.session.queue_denied.insert(id);
                    } else if super::coverage::allow_queue(&conn, id) {
                        if let Ok(g) = repositories::corp_grant_generation(&conn, id) {
                            grants.push((id, g))
                        }
                    }
                }
                if grants.is_empty() {
                    return;
                }
                let esi = b.esi.clone();
                runtime.spawn(
                    async move {
                        let mut rows = BTreeMap::new();
                        for (id, grant) in grants {
                            let at = chrono::Utc::now().timestamp();
                            let result = match endpoints::get_skill_queue(&esi, id).await {
                                Ok(queue) => match endpoints::get_attributes(&esi, id).await {
                                    Err(e) if denied(&e) => Err(true),
                                    attributes => Ok(Training {
                                        at,
                                        data: PilotSnapshot {
                                            skills: None,
                                            queue: Some(queue),
                                            attributes: attributes.ok(),
                                        },
                                    }),
                                },
                                Err(e) => Err(denied(&e)),
                            };
                            rows.insert(id, (grant, result));
                        }
                        tx.send(BackendMsg::SessionChecked(request, Evidence::Queues(rows)));
                    }
                    .with_subscriber(tracing::subscriber::NoSubscriber::default()),
                )
            }
            Action::Prices => {
                let Some((types, dogma)) = self
                    .fitting_types
                    .as_deref()
                    .zip(self.dogma_catalogue.as_deref())
                else {
                    return;
                };
                let p = &self.state.session;
                let Some(hub) = session::hub(p.goal.station) else {
                    return;
                };
                let names = session::station_names(&self.state, types, &p.goal, &self.resolver);
                let types = session::evaluate(&self.state, p, &self.sde, dogma, &names).shortages();
                if types.is_empty() || types.len() > MAX_TYPES {
                    self.state.session.notice =
                        Some("Check shortage quantities · at most 32 types per refresh");
                    return;
                }
                if self.basket_client.is_none() {
                    self.basket_client = BasketClient::new()
                }
                let (Some(runtime), Some(client)) = (&self.runtime, self.basket_client.clone())
                else {
                    return;
                };
                self.state.session.quotes = None;
                runtime.spawn(async move {
                    let snap = session::pricing::fetch(client, hub, types).await;
                    tx.send(BackendMsg::SessionChecked(request, Evidence::Quotes(snap)));
                })
            }
            _ => return,
        };
        self.state.session.pending = Some(Pending { ticket, task });
        tracing::debug!("[UI] started requested session check");
    }

    pub(super) fn land_session(&mut self, ticket: Arc<()>, evidence: Evidence) {
        let p = &mut self.state.session;
        if self.state.demo
            || !p
                .pending
                .as_ref()
                .is_some_and(|job| Arc::ptr_eq(&job.ticket, &ticket))
        {
            return;
        }
        p.pending = None;
        match evidence {
            Evidence::Quotes(snap) => {
                if session::hub(p.goal.station).is_some_and(|h| h.destination == snap.destination) {
                    p.quotes = Some(snap);
                }
            }
            Evidence::Queues(rows) => {
                let Some(b) = &self.backends else { return };
                let Ok(conn) = b.db.lock() else { return };
                for (id, (grant, result)) in rows {
                    if !p.goal.pilots.contains_key(&id)
                        || repositories::corp_grant_generation(&conn, id).ok() != Some(grant)
                        || !super::coverage::allow_queue(&conn, id)
                    {
                        p.revoke(id);
                        continue;
                    }
                    match result {
                        Ok(t) => {
                            p.queues.insert(id, t);
                            p.queue_denied.remove(&id);
                        }
                        Err(true) => {
                            if crate::app::deadlines::queue_refused(&conn, id, grant).is_err() {
                                tracing::warn!("[UI] could not clear refused session");
                            }
                            p.revoke_queue(id, self.state.active_character_id);
                            p.queue_denied.insert(id);
                            self.state.station_ledger =
                                repositories::station_reservations(&conn).ok();
                        }
                        Err(false) => p.notice = Some("Queue check failed · retry when connected"),
                    }
                }
            }
        }
        tracing::debug!("[UI] session check finished");
    }
}
