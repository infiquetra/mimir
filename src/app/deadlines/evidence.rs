//! Read existing authorized observations. Subscribing never initiates an ESI read.
use super::*;
use crate::{
    app::colony_forecast::trusted_observation,
    app::coverage::denied,
    config::EveConfig,
    corporation::{
        authority,
        fuel_clocks::{is_metenox, metenox_endurance, observed_fuel_bay},
        parse_esi_instant, CorpCapability, PanelPayload,
    },
    esi::models::IndustryJob,
    storage::coverage::{self, Source},
};

const LOST: &str = "Access missing or revoked · reminders removed";
const UNKNOWN: &str = "No known deadline · check the source";
const UNREAD: &str = "No colony read in 72 h · reminders paused · open Planets";

impl Pilot {
    fn withdraw(&mut self, kind: Kind, why: &'static str) {
        self.problems.insert(kind, why);
        // Revocation removes even the redacted calendar times. Never re-export
        // a previously visible event through a cancelled calendar record.
        // A colony visit goes with the colony subscription it rides on.
        self.entries.retain(|_, d| d.kind.subscription() != kind);
    }

    fn replace(
        &mut self,
        kind: Kind,
        now: i64,
        values: Vec<(String, Option<i64>)>,
        observed: Option<i64>,
        prefix: Option<&str>,
    ) {
        let mut seen = BTreeSet::new();
        let mut unknown = BTreeSet::new();
        for (key, end) in values {
            let Some(at) = end.filter(|&v| v > 0 && v <= 253402300799) else {
                self.problems
                    .insert(kind, "Missing or paused deadline · skipped");
                unknown.insert(key);
                continue;
            };
            // A new subscription is not an alarm for historical jobs.
            if at < now && !self.entries.contains_key(&key) {
                continue;
            }
            seen.insert(key.clone());
            let d = self.entries.entry(key).or_insert(Deadline {
                kind,
                at,
                observed,
                phase: Phase::Pending,
                cancelled: false,
                sequence: 0,
                attempt: 0,
                cause: None,
            });
            if d.at != at || d.cancelled {
                d.sequence = d.sequence.saturating_add(1);
                if d.at != at {
                    d.phase = Phase::Pending;
                }
                d.cancelled = false;
                d.at = at;
            }
            d.observed = observed;
        }
        for (key, d) in &mut self.entries {
            if d.kind == kind
                && !d.cancelled
                && prefix.is_none_or(|p| key.starts_with(p))
                && !seen.contains(key)
            {
                // A finished skill or job can disappear from the next
                // authorized list before wake. Keep its dated reminder
                // through quiet hours, unless explicitly paused or revoked.
                if matches!(kind, Kind::Queue | Kind::Skill | Kind::Job)
                    && !unknown.contains(key)
                    && d.at <= now
                    && (d.at >= now - 86400
                        || d.phase.in_app()
                        || matches!(d.phase, Phase::Snoozed(_)))
                {
                    continue;
                }
                d.cancelled = true;
                d.sequence = d.sequence.saturating_add(1);
            }
        }
    }

    pub(super) fn refresh(
        &mut self,
        app: &AppState,
        db: Option<&Connection>,
        c: &repo::CharacterRow,
        now: i64,
    ) -> AppResult<()> {
        let id = c.character_id;
        let active = app.active_character_id == Some(id);
        self.problems.clear();
        let mut withdrawn = 0usize;
        let mut unread = false;
        for d in self.entries.values_mut() {
            // Every colony reminder, extractor expiry or visit, rests on one
            // read of the colony. Once that read is older than the trusted
            // span, or was never dated, an undelivered reminder is withdrawn
            // even when the colony is not loaded to recompute it.
            let stale = d.kind.subscription() == Kind::Colony
                && matches!(d.phase, Phase::Pending | Phase::Snoozed(_))
                && !d.observed.is_some_and(|at| trusted_observation(at, now));
            unread |= stale && d.at > now;
            if (stale || !self.enabled.contains(&d.kind.subscription())) && !d.cancelled {
                d.cancelled = true;
                d.sequence = d.sequence.saturating_add(1);
                withdrawn += usize::from(stale);
            }
        }
        if withdrawn > 0 {
            tracing::debug!("[PI] colony reminders withdrawn: stale observation count={withdrawn}");
        }
        let meta = db
            .map(|db| repo::get_token_meta(db, id))
            .transpose()?
            .flatten();
        let has = |scope: &str| {
            app.demo
                || meta
                    .as_ref()
                    .is_some_and(|m| m.scopes.split_whitespace().any(|s| s == scope))
        };
        let records = db
            .map(|db| coverage::list(db, id))
            .transpose()?
            .unwrap_or_default();
        let allowed = |source: Source| {
            has(source.scope().unwrap_or_default())
                && !records
                    .iter()
                    .any(|r| r.source == source && denied(r.status))
                && !app
                    .coverage
                    .records
                    .get(&(id, source))
                    .is_some_and(|r| denied(r.status))
        };
        let grant = db
            .map(|db| repo::corp_grant_generation(db, id))
            .transpose()?
            .unwrap_or_default();
        if self.grant != grant {
            self.entries.retain(|_, d| {
                !matches!(
                    d.kind,
                    Kind::Colony | Kind::Visit | Kind::Modeled | Kind::Reported
                )
            });
            self.grant = grant;
        }

        if !allowed(Source::Skills) || !has("esi-skills.read_skillqueue.v1") {
            self.withdraw(Kind::Skill, LOST);
            self.withdraw(Kind::Queue, LOST);
        } else if self.enabled.contains(&Kind::Skill) || self.enabled.contains(&Kind::Queue) {
            let rows = if let Some(db) = db {
                repo::list_skill_queue(db, id)?
            } else {
                app.skills
                    .as_ready()
                    .filter(|_| active)
                    .map(|s| {
                        s.queue
                            .iter()
                            .map(|q| repo::SkillQueueRow {
                                character_id: id,
                                skill_id: q.skill_id,
                                finished_level: q.finished_level,
                                queue_position: q.queue_position,
                                finish_date: q.finish_date.clone(),
                                ..Default::default()
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let end =
                |q: &repo::SkillQueueRow| q.finish_date.as_deref().and_then(parse_esi_instant);
            if self.enabled.contains(&Kind::Skill) {
                self.replace(
                    Kind::Skill,
                    now,
                    rows.iter()
                        .map(|q| (format!("skill:{}:{}", q.skill_id, q.finished_level), end(q)))
                        .collect(),
                    None,
                    None,
                );
            }
            if self.enabled.contains(&Kind::Queue) {
                let last = rows.iter().max_by_key(|q| q.queue_position);
                self.replace(
                    Kind::Queue,
                    now,
                    last.map(|q| ("queue".into(), end(q))).into_iter().collect(),
                    None,
                    None,
                );
            }
        }

        if !allowed(Source::Jobs) {
            self.withdraw(Kind::Job, LOST);
        } else if self.enabled.contains(&Kind::Job) {
            let jobs: Vec<IndustryJob> = if let Some(db) = db {
                coverage::payload(db, id, Source::Jobs)?
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or_default()
            } else {
                app.industry
                    .as_ready()
                    .filter(|_| active)
                    .and_then(|i| i.jobs.as_ref().ok())
                    .map(|j| j.jobs.clone())
                    .unwrap_or_default()
            };
            self.replace(
                Kind::Job,
                now,
                jobs.iter()
                    .filter(|j| {
                        matches!(j.status.as_str(), "active" | "ready" | "paused") && j.job_id > 0
                    })
                    .map(|j| {
                        (
                            format!("job:{}", j.job_id),
                            if j.status == "paused" {
                                None
                            } else {
                                parse_esi_instant(&j.end_date)
                            },
                        )
                    })
                    .collect(),
                None,
                None,
            );
        }

        let planets = app.planetary.as_ready().filter(|_| active);
        if !has(EveConfig::PLANETS_SCOPES[0]) || planets.is_some_and(|p| p.needs_planetary_stepup())
        {
            self.withdraw(Kind::Colony, LOST);
        } else if self.enabled.contains(&Kind::Colony) {
            if let Some(p) = planets {
                if let Ok(colonies) = &p.colonies {
                    for (key, d) in &mut self.entries {
                        if d.kind.subscription() == Kind::Colony
                            && !d.cancelled
                            && !colonies.iter().any(|c| {
                                key.starts_with(&format!("pin:{}:", c.planet_id))
                                    || key.starts_with(&format!("visit:{}:", c.planet_id))
                            })
                        {
                            d.cancelled = true;
                            d.sequence = d.sequence.saturating_add(1);
                        }
                    }
                    if let Some(detail) = p.detail.as_ref().filter(|d| {
                        d.selection.character_id == id
                            && colonies
                                .iter()
                                .any(|c| c.planet_id == d.selection.planet_id)
                    }) {
                        // A read older than the trusted span refreshes nothing:
                        // the reminders it once dated stay withdrawn.
                        let observed = app.colony_forecast.first_seen(detail.selection, now);
                        if let Some(colony) = detail
                            .result
                            .as_ref()
                            .ok()
                            .filter(|_| trusted_observation(observed, now))
                        {
                            let planet = detail.selection.planet_id;
                            // Planets, reminders and the session planner read the
                            // same visits. The summary is absent for unverified
                            // routes or an incomplete detail, and a healthy colony
                            // has none: either way the entries below are withdrawn,
                            // so the next snapshot clears a resolved warning itself.
                            let summary = app.colony_forecast.visit_summary(id, planet, now);
                            let visits = summary.as_ref().map_or(&[][..], |s| &s.visits);
                            let prefix = format!("visit:{planet}:");
                            // Keyed by its own time, a visit keeps its place in
                            // the inbox while the colony is unchanged.
                            let key = |at: i64| format!("{prefix}{at}");
                            self.replace(
                                Kind::Visit,
                                now,
                                visits.iter().map(|v| (key(v.at()), Some(v.at()))).collect(),
                                Some(observed),
                                Some(&prefix),
                            );
                            for visit in visits {
                                if let Some(d) = self.entries.get_mut(&key(visit.at())) {
                                    d.cause = Some(visit.cause.into());
                                }
                            }
                            // An extractor expiry a live visit already fixes is
                            // not a second reminder.
                            let covered = |expiry: i64| {
                                visits.iter().any(|v| {
                                    v.covers(expiry)
                                        && self
                                            .entries
                                            .get(&key(v.at()))
                                            .is_some_and(|d| !d.cancelled)
                                })
                            };
                            let prefix = format!("pin:{planet}:");
                            let pins: Vec<(String, Option<i64>)> = colony
                                .pins
                                .iter()
                                .filter(|pin| pin.extractor_details.is_some())
                                .map(|pin| {
                                    (
                                        format!("{prefix}{}", pin.pin_id),
                                        pin.expiry_time.as_deref().and_then(parse_esi_instant),
                                    )
                                })
                                .filter(|(_, expiry)| !expiry.is_some_and(covered))
                                .collect();
                            self.replace(Kind::Colony, now, pins, Some(observed), Some(&prefix));
                        }
                    }
                }
            }
        }

        if [Kind::Reported, Kind::Modeled]
            .iter()
            .any(|k| self.enabled.contains(k) || self.entries.values().any(|d| d.kind == *k))
        {
            // Reuse the full corporation access check including revocations and
            // the one-hour offline lease. Expired evidence cannot trigger alerts.
            let auth = db
                .map(|db| authority::load_snapshot(db, id, Some(c.corporation_id)))
                .transpose()?;
            let panel = |cap| -> AppResult<Option<(PanelPayload, i64)>> {
                if let (Some(db), Some(auth)) = (db, auth.as_ref()) {
                    return Ok(authority::read_cached_payload(db, auth, cap, now)?
                        .map(|(p, at, _)| (p, at)));
                }
                Ok(app
                    .corporation
                    .as_ready()
                    .filter(|corp| corp.character_id == id)
                    .and_then(|corp| corp.panel(cap))
                    .and_then(|p| Some((p.payload.clone()?, p.fetched_at))))
            };
            let stale = "Stale fuel or missing access · check Corporation";
            if let Some((PanelPayload::CorpStructures(rows), stamp)) =
                panel(CorpCapability::CorpStructures)?
                    .filter(|(_, at)| *at > 0 && *at <= now && authority::lease_valid(*at, now))
            {
                if self.enabled.contains(&Kind::Reported) {
                    self.replace(
                        Kind::Reported,
                        now,
                        rows.iter()
                            .map(|s| {
                                (
                                    format!("reported:{}", s.structure_id),
                                    s.fuel_expires.as_deref().and_then(parse_esi_instant),
                                )
                            })
                            .collect(),
                        Some(stamp),
                        None,
                    );
                }
                if self.enabled.contains(&Kind::Modeled) {
                    if let Some((PanelPayload::CorpAssets(items), at)) =
                        panel(CorpCapability::CorpAssets)?.filter(|(_, at)| {
                            *at > 0 && *at <= now && authority::lease_valid(*at, now)
                        })
                    {
                        let ends = rows
                            .iter()
                            .filter(|s| is_metenox(s))
                            .map(|s| {
                                let bay = observed_fuel_bay(&items, s.structure_id, at);
                                let modeled = metenox_endurance(&bay);
                                let end = modeled
                                    .endurance_seconds
                                    .filter(|_| {
                                        modeled.fuel_blocks_seconds.is_some()
                                            && modeled.magmatic_gas_seconds.is_some()
                                    })
                                    .and_then(|seconds| at.checked_add(seconds));
                                (format!("model:{}", s.structure_id), end)
                            })
                            .collect();
                        self.replace(Kind::Modeled, now, ends, Some(at), None);
                    } else {
                        self.withdraw(Kind::Modeled, stale);
                    }
                }
            } else {
                self.withdraw(Kind::Reported, stale);
                self.withdraw(Kind::Modeled, stale);
            }
        }
        for &k in &self.enabled {
            // A visit rides on the colony subscription, so a colony with
            // only a visit still has a known deadline.
            if !self
                .entries
                .values()
                .any(|d| d.kind.subscription() == k && !d.cancelled)
            {
                self.problems
                    .entry(k)
                    .or_insert(if k == Kind::Colony && unread {
                        UNREAD
                    } else {
                        UNKNOWN
                    });
            }
        }
        self.problems.retain(|k, _| self.enabled.contains(k));
        Ok(())
    }
}
