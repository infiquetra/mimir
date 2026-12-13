use super::*;
use std::{
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

type Db = Arc<Mutex<Connection>>;
pub(super) struct Worker {
    claims: Vec<Claim>,
    _valid: Arc<()>,
    reply: mpsc::Receiver<notify::Outcome>,
}

// The OS settings callback can take seconds. Recheck the committed receipts,
// coverage, grants and fuel leases after it returns. Never hold a database lock
// while waiting for a platform callback or permission prompt.
pub(super) fn current(db: &Connection, claims: &[Claim], now: i64) -> AppResult<bool> {
    let opts: Options = repo::get_setting(db, SETTINGS)?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    if !opts.system || opts.quiet(now) {
        return Ok(false);
    }
    let mut pilots = BTreeMap::new();
    for claim in claims {
        if let std::collections::btree_map::Entry::Vacant(slot) = pilots.entry(claim.owner) {
            let (Some(row), Some(json)) = (
                repo::get_character(db, claim.owner)?,
                repo::deadline_ledger(db, claim.owner)?,
            ) else {
                return Ok(false);
            };
            let mut p: Pilot = serde_json::from_str(&json)?;
            p.refresh(&AppState::default(), Some(db), &row, now)?;
            slot.insert(p);
        }
        if !pilots[&claim.owner]
            .entries
            .get(&claim.key)
            .is_some_and(|d| claim.matches(d))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Digest {
    pub fn busy(&self) -> bool {
        self.worker.is_some()
    }

    fn start(&mut self, app: &AppState, db: &Db, claims: Vec<Claim>, ctx: &egui::Context) {
        if app.demo || self.busy() {
            return;
        }
        let valid = Arc::new(());
        let token = Arc::downgrade(&valid);
        let body = self.body(app, &claims);
        let batch = claims.clone();
        let db = db.clone();
        let (send, reply) = mpsc::channel();
        let ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("local-reminders".into())
            .spawn(move || {
                let outcome = if batch.is_empty() {
                    if token.upgrade().is_none() {
                        return;
                    }
                    notify::request_permission()
                } else {
                    notify::post(&body, || {
                        db.lock().is_ok_and(|db| {
                            current(&db, &batch, chrono::Utc::now().timestamp()).unwrap_or(false)
                        }) && token.upgrade().is_some()
                    })
                };
                let _ = send.send(outcome);
                ctx.request_repaint();
            });
        if worker.is_err() {
            self.message = Some("System alerts unavailable · use the in-app digest");
            return;
        }
        self.worker = Some(Worker {
            claims,
            _valid: valid,
            reply,
        });
    }

    fn receive(&mut self) {
        if self.action.is_some() {
            return;
        }
        let Some(worker) = &self.worker else {
            return;
        };
        let result = match worker.reply.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => notify::Outcome::Unavailable,
            Err(mpsc::TryRecvError::Empty) => return,
        };
        if worker.claims.is_empty() {
            self.permission = Some(result);
            if result == notify::Outcome::Accepted {
                self.action = Some(Action::Options(Options {
                    system: true,
                    ..self.options
                }));
            }
        } else {
            self.action = Some(Action::Result(worker.claims.clone(), result));
        }
        self.worker = None;
        tracing::debug!(?result, "[UI] local reminder service replied");
    }
}

impl AppState {
    /// Called by the shell's logic pass, including when hidden in the tray.
    pub fn update_deadlines(&mut self, live: Option<&Db>, landed: bool, ctx: &egui::Context) {
        let now = self.now_utc().timestamp();
        let mut digest = std::mem::take(&mut self.deadlines);
        let db = live.filter(|_| !self.demo);
        digest.receive();
        let permit = matches!(digest.action, Some(Action::Permit));
        let due = digest.wake.is_some_and(|t| t <= now);
        let changed = landed && !digest.pilots.is_empty();
        let periodic = digest.checked.is_none_or(|t| {
            now < t || ((!digest.pilots.is_empty() || digest.message.is_some()) && now - t >= 30)
        });
        if (self.demo || db.is_some()) && (periodic || changed || due || digest.action.is_some()) {
            let result = if let Some(db) = db {
                match db.lock() {
                    Ok(mut conn) => digest.sync(self, Some(&mut conn), now),
                    Err(_) => Err(crate::error::AppError::Message(
                        "Storage unavailable".into(),
                    )),
                }
            } else {
                digest.sync(self, None, now)
            };
            match result {
                Ok(claims) => {
                    if digest.worker.as_ref().is_some_and(|w| {
                        !w.claims.is_empty()
                            && (!digest.options.system
                                || !w.claims.iter().all(|c| {
                                    digest
                                        .pilots
                                        .get(&c.owner)
                                        .and_then(|p| p.entries.get(&c.key))
                                        .is_some_and(|d| c.matches(d))
                                }))
                    }) {
                        digest.worker = None;
                    }
                    if let Some(db) = db {
                        if permit {
                            digest.start(self, db, Vec::new(), ctx);
                        } else if digest.options.system && !claims.is_empty() {
                            digest.start(self, db, claims, ctx);
                        }
                    }
                }
                Err(_) => {
                    tracing::warn!("[UI] local reminder state unavailable");
                    digest = Digest {
                        checked: Some(now),
                        open: digest.open,
                        message: Some("Reminders paused · local storage unavailable"),
                        ..Digest::default()
                    };
                }
            }
        }
        if !self.demo && !digest.pilots.is_empty() {
            let interval = digest.wake.map_or(30, |t| (t - now).clamp(1, 30));
            ctx.request_repaint_after(Duration::from_secs(interval as u64));
        }
        self.deadlines = digest;
    }
}
