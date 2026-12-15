//! Local, opt-in deadlines. Each claim is committed to the in-app inbox before
//! the system receives an immediate notification. No OS timers to revoke.
pub mod calendar;
mod delivery;
mod evidence;
pub mod notify;
#[cfg(test)]
mod tests;

use super::state::{AppState, View};
use crate::{error::AppResult, storage::repositories as repo};
use chrono::{DateTime, Local, Timelike};
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const SETTINGS: &str = "deadline_options";

// A queue endpoint refusal is independent of the skills coverage record.
// Remove the saved observation and pending receipts together, even while
// the UI is asleep. No quiet-hour catch-up is allowed for a refused source.
pub(super) fn queue_refused(db: &Connection, owner: i64, grant: i64) -> AppResult<bool> {
    let tx = db.unchecked_transaction()?;
    // A delayed refusal from before a new login cannot erase a newer plan.
    if repo::corp_grant_generation(&tx, owner)? != grant {
        return Ok(false);
    }
    crate::storage::session::forget(&tx, owner)?;
    tx.execute("DELETE FROM skill_queue WHERE character_id=?1", [owner])?;
    if let Some(json) = repo::deadline_ledger(&tx, owner)? {
        let mut p: Pilot = serde_json::from_str(&json)?;
        p.entries
            .retain(|_, d| !matches!(d.kind, Kind::Queue | Kind::Skill));
        repo::save_deadline_ledger(&tx, owner, &serde_json::to_string(&p)?)?;
    }
    tx.commit()?;
    Ok(true)
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum Kind {
    Skill,
    Queue,
    Job,
    Colony,
    Reported,
    Modeled,
    /// One coalesced colony visit at the first stall it fixes
    /// (#694). It rides on the `Colony` subscription and has no
    /// toggle of its own, so it is not in [`Kind::ALL`].
    Visit,
}

/// What a colony visit is first needed for. Kept on the reminder
/// so every reader names the real cause.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum Cause {
    Expiry,
    Starvation,
    Overflow,
}

impl Cause {
    /// Sentence start for "… {time}".
    pub fn label(self) -> &'static str {
        match self {
            Self::Expiry => "Extractor expires",
            Self::Starvation => "Factory starves",
            Self::Overflow => "Storage overflows",
        }
    }
}

impl From<super::colony_forecast::StallKind> for Cause {
    fn from(kind: super::colony_forecast::StallKind) -> Self {
        use super::colony_forecast::StallKind;
        match kind {
            StallKind::ExtractorExpiry => Self::Expiry,
            StallKind::InputStarvation => Self::Starvation,
            StallKind::OutputOverflow => Self::Overflow,
        }
    }
}

impl Kind {
    /// The kinds a pilot can subscribe to.
    pub const ALL: [Self; 6] = [
        Self::Skill,
        Self::Queue,
        Self::Job,
        Self::Colony,
        Self::Reported,
        Self::Modeled,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Skill => "Skill finish",
            Self::Queue => "Queue ends",
            Self::Job => "Industry job",
            Self::Colony => "Extractor expiry",
            Self::Reported => "Reported fuel expiry",
            Self::Modeled => "Modeled fuel estimate",
            Self::Visit => "Colony visit",
        }
    }
    /// The name on the subscription toggle. The colony toggle
    /// switches extractor expiries and forecast visits together.
    pub fn toggle_label(self) -> &'static str {
        match self {
            Self::Colony => "Extractor expiry \u{00b7} colony visits",
            kind => kind.label(),
        }
    }
    /// The subscription that switches this kind on.
    pub fn subscription(self) -> Self {
        match self {
            Self::Visit => Self::Colony,
            kind => kind,
        }
    }
    pub fn view(self) -> View {
        match self {
            Self::Skill | Self::Queue => View::Skills,
            Self::Job => View::Industry,
            Self::Colony | Self::Visit => View::Planets,
            Self::Reported | Self::Modeled => View::Corporation,
        }
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::Skill => "One queued skill level finishes.",
            Self::Queue => "The last queued skill finishes.",
            Self::Job => "A production job reaches its scheduled end.",
            Self::Colony => "An observed extractor program ends.",
            Self::Reported => "Reported by the structure service. Verify current stock.",
            Self::Modeled => {
                "Projection from observed Metenox stock and assumed burn rates. Verify in game."
            }
            Self::Visit => {
                "Forecast first extractor expiry, factory stall or storage overflow this colony visit fixes. Verify in game."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Options {
    pub lead_minutes: u16,
    pub quiet_start: u8,
    pub quiet_end: u8,
    pub local: bool,
    pub system: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            lead_minutes: 15,
            quiet_start: 22,
            quiet_end: 7,
            local: true,
            system: false,
        }
    }
}

impl Options {
    fn quiet(&self, now: i64) -> bool {
        let Some(t) = DateTime::from_timestamp(now, 0) else {
            return true;
        };
        let hour = if self.local {
            t.with_timezone(&Local).hour()
        } else {
            t.hour()
        } as u8;
        if self.quiet_start > self.quiet_end {
            hour >= self.quiet_start || hour < self.quiet_end
        } else {
            (self.quiet_start..self.quiet_end).contains(&hour)
        }
    }
    // Walk real minutes, including both occurrences of a repeated wall hour.
    // Never construct a nonexistent or ambiguous local end time.
    pub fn next_allowed(&self, now: i64) -> i64 {
        if !self.quiet(now) {
            return now;
        }
        let start = now - now.rem_euclid(60);
        (1..=26 * 60)
            .map(|minute| start + minute * 60)
            .find(|&t| !self.quiet(t))
            .unwrap_or(i64::MAX)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    Pending,
    Snoozed(i64),
    Inbox,
    Accepted,
    Denied,
    Unavailable,
    Acknowledged,
}
impl Phase {
    pub fn in_app(self) -> bool {
        matches!(
            self,
            Self::Inbox | Self::Accepted | Self::Denied | Self::Unavailable
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deadline {
    pub kind: Kind,
    pub at: i64,
    pub observed: Option<i64>,
    pub phase: Phase,
    pub cancelled: bool,
    sequence: u32,
    attempt: u64,
    /// A colony visit's first cause. Absent on every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}
impl Deadline {
    /// What a colony reminder is for: a visit's recorded cause, or
    /// the expiry an extractor reminder always is.
    pub fn colony_cause(&self) -> Option<Cause> {
        match self.kind {
            Kind::Colony => Some(Cause::Expiry),
            Kind::Visit => self.cause,
            _ => None,
        }
    }

    pub fn due(&self, opts: &Options) -> Option<i64> {
        if self.cancelled {
            return None;
        }
        match self.phase {
            Phase::Pending => Some(self.at.saturating_sub(i64::from(opts.lead_minutes) * 60)),
            Phase::Snoozed(at) => Some(at),
            _ => None,
        }
    }
}

#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pilot {
    pub enabled: BTreeSet<Kind>,
    pub entries: BTreeMap<String, Deadline>,
    // Opaque, per-subscription namespace prevents guessing a pilot from a UID.
    namespace: String,
    grant: i64,
    #[serde(skip)]
    pub problems: BTreeMap<Kind, &'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    owner: i64,
    key: String,
    sequence: u32,
    attempt: u64,
    phase: Phase,
}
impl Claim {
    fn matches(&self, d: &Deadline) -> bool {
        !d.cancelled
            && self.sequence == d.sequence
            && self.attempt == d.attempt
            && self.phase == d.phase
    }
}
pub enum Action {
    Toggle(i64, Kind, bool),
    Options(Options),
    Snooze(Vec<Claim>),
    Acknowledge(Vec<Claim>),
    Result(Vec<Claim>, notify::Outcome),
    Permit,
    Preview,
    Export,
}

#[derive(Default)]
pub struct Digest {
    pub pilots: BTreeMap<i64, Pilot>,
    pub options: Options,
    pub action: Option<Action>,
    pub open: bool,
    pub private_alert: bool,
    pub private_calendar: bool,
    pub path: String,
    pub preview: Option<(i64, String)>,
    pub message: Option<&'static str>,
    pub permission: Option<notify::Outcome>,
    worker: Option<delivery::Worker>,
    checked: Option<i64>,
    wake: Option<i64>,
}

impl std::fmt::Debug for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Digest")
            .field("subscriptions", &self.pilots.len())
            .finish_non_exhaustive()
    }
}

pub(crate) fn name(app: &AppState, owner: i64) -> String {
    use crate::ui::corporation::{line_exposes_raw_id, sanitize_eve_text};
    app.characters
        .iter()
        .find(|p| p.character_id == owner)
        .map(|p| sanitize_eve_text(&p.name))
        .filter(|s| !s.is_empty() && !line_exposes_raw_id(s))
        .unwrap_or_else(|| "Linked pilot".into())
}

impl Digest {
    pub(super) fn invalidate(&mut self) {
        self.checked = None;
        self.preview = None;
        self.private_calendar = false;
        self.worker = None;
    }
    pub fn forget(&mut self, owner: i64) {
        self.pilots.remove(&owner);
        self.invalidate();
        self.action = None;
    }
    pub fn inbox_count(&self) -> usize {
        self.pilots
            .values()
            .flat_map(|p| p.entries.values())
            .filter(|d| !d.cancelled && d.phase.in_app())
            .count()
    }
    pub fn inbox(&self) -> Vec<Claim> {
        self.pilots
            .iter()
            .flat_map(|(&owner, p)| {
                p.entries
                    .iter()
                    .filter(|(_, d)| !d.cancelled && d.phase.in_app())
                    .map(move |(key, d)| Claim {
                        owner,
                        key: key.clone(),
                        attempt: d.attempt,
                        sequence: d.sequence,
                        phase: d.phase,
                    })
            })
            .collect()
    }
    fn body(&self, app: &AppState, group: &[Claim]) -> String {
        let mut counts = BTreeMap::new();
        let mut names = BTreeSet::new();
        for c in group {
            let d = &self.pilots[&c.owner].entries[&c.key];
            *counts.entry(d.kind).or_insert(0usize) += 1;
            if self.private_alert {
                names.insert(name(app, c.owner));
            }
        }
        let mut parts: Vec<_> = counts
            .iter()
            .map(|(k, count)| format!("{count} × {}", k.label()))
            .collect();
        parts.extend(names.into_iter().take(3));
        parts.push("Review in Vardis → Dashboard".into());
        parts.join(" · ")
    }
    fn calendar(&self, app: &AppState, now: i64) -> Result<String, &'static str> {
        let mut events = Vec::new();
        for (&owner, p) in &self.pilots {
            for (key, d) in &p.entries {
                let mut description = d.kind.reason().to_owned();
                if let Some(observed) = d.observed {
                    description.push_str(&format!(
                        " Observed {}.",
                        crate::corporation::format_observed_at(observed)
                    ));
                }
                events.push(calendar::Event {
                    key: format!("{}:{key}", p.namespace),
                    at: d.at,
                    sequence: d.sequence,
                    cancelled: d.cancelled,
                    title: d.kind.label().into(),
                    description,
                    private: self.private_calendar.then(|| name(app, owner)),
                });
            }
        }
        calendar::render(&events, now, self.private_calendar)
    }

    // Load, reconcile, apply commands and reserve the due group in one immediate
    // transaction. Re-reading inside the writer lock also fences a second window.
    fn sync(
        &mut self,
        app: &AppState,
        db: Option<&mut Connection>,
        now: i64,
    ) -> AppResult<Vec<Claim>> {
        let tx = if app.demo {
            None
        } else {
            let db = db.ok_or_else(|| {
                crate::error::AppError::Message("Local storage unavailable".into())
            })?;
            Some(db.transaction_with_behavior(TransactionBehavior::Immediate)?)
        };
        let action = self.action.take();
        if let Some(tx) = &tx {
            self.options = repo::get_setting(tx, SETTINGS)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?
                .unwrap_or_default();
        }
        if let Some(Action::Options(opts)) = &action {
            self.options = *opts;
            if let Some(tx) = &tx {
                repo::set_setting(tx, SETTINGS, &serde_json::to_string(opts)?)?;
            }
        }
        let mut due = Vec::new();
        let mut pilots = BTreeMap::new();
        let allowed = self.options.next_allowed(now);
        self.wake = None;
        for c in &app.characters {
            let id = c.character_id;
            let old = if let Some(tx) = &tx {
                if repo::get_character(tx, id)?.is_none() {
                    continue;
                }
                repo::deadline_ledger(tx, id)?
            } else {
                None
            };
            let mut p: Pilot = if app.demo {
                self.pilots.remove(&id).unwrap_or_default()
            } else {
                old.as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or_default()
            };
            if let Some(Action::Toggle(owner, kind, on)) = &action {
                if *owner == id {
                    if *on {
                        p.enabled.insert(*kind);
                    } else {
                        p.enabled.remove(kind);
                    }
                }
            }
            if p.enabled.is_empty() && p.entries.is_empty() && old.is_none() {
                continue;
            }
            if p.namespace.is_empty() {
                p.namespace = format!("{:032x}", rand::random::<u128>());
            }
            p.refresh(app, tx.as_deref(), c, now)?;
            if let Some(
                Action::Snooze(items) | Action::Acknowledge(items) | Action::Result(items, _),
            ) = &action
            {
                for claim in items.iter().filter(|c| c.owner == id) {
                    let Some(d) = p.entries.get_mut(&claim.key).filter(|d| claim.matches(d)) else {
                        continue;
                    };
                    d.phase = match &action {
                        Some(Action::Snooze(_)) => Phase::Snoozed(now + 900),
                        Some(Action::Result(_, notify::Outcome::Accepted)) => Phase::Accepted,
                        Some(Action::Result(_, notify::Outcome::Denied)) => Phase::Denied,
                        Some(Action::Result(_, notify::Outcome::Unavailable)) => Phase::Unavailable,
                        _ => Phase::Acknowledged,
                    };
                }
            }
            for (key, d) in &mut p.entries {
                let Some(at) = d.due(&self.options) else {
                    continue;
                };
                let when = at.max(allowed);
                if when <= now {
                    // Re-linking the same owner or re-granting access must
                    // never make an old notification callback valid again.
                    d.attempt = rand::random();
                    d.phase = Phase::Inbox;
                    due.push(Claim {
                        owner: id,
                        key: key.clone(),
                        sequence: d.sequence,
                        attempt: d.attempt,
                        phase: d.phase,
                    });
                } else {
                    self.wake = Some(self.wake.map_or(when, |next| next.min(when)));
                }
            }
            if let Some(tx) = &tx {
                let json = serde_json::to_string(&p)?;
                if Some(&json) != old.as_ref() {
                    repo::save_deadline_ledger(tx, id, &json)?;
                }
            }
            pilots.insert(id, p);
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        self.pilots = pilots;
        self.checked = Some(now);
        if !due.is_empty() {
            tracing::debug!(count = due.len(), "[UI] grouped local reminders in inbox");
        }
        if let Some((stamp, bytes)) = &self.preview {
            if self.calendar(app, *stamp).as_ref() != Ok(bytes) {
                self.preview = None;
                self.message = Some("Deadlines changed. Preview the calendar again.");
            }
        }
        match action {
            Some(Action::Preview) => match self.calendar(app, now) {
                Ok(content) => {
                    self.preview = Some((now, content));
                    self.message = None;
                }
                Err(msg) => {
                    self.preview = None;
                    self.message = Some(msg);
                }
            },
            Some(Action::Export) if !app.demo => {
                if let Some((_, bytes)) = &self.preview {
                    let path = std::path::Path::new(&self.path);
                    self.message = Some(
                        if path.is_absolute()
                            && path.extension().is_some_and(|ext| ext == "ics")
                            && calendar::write_new(path, bytes).is_ok()
                        {
                            self.preview = None;
                            self.private_calendar = false;
                            self.path.clear();
                            "Saved a private calendar snapshot."
                        } else {
                            "Choose a new absolute .ics path without symbolic links."
                        },
                    );
                }
            }
            _ => {}
        }
        Ok(due)
    }
}
