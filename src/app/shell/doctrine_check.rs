//! Doctrine self-check plumbing (#696). Only an explicit action starts
//! work. Demo mode reads the bundled pilots and never opens the database.
use super::MimirApp;
use crate::{
    app::{
        doctrine_check::{audit, Action, Secret, Slot},
        fit_training::PilotSnapshot,
    },
    esi::endpoints,
    storage::{coverage::Source, repositories},
};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
};
use tracing::instrument::WithSubscriber;

/// Settings key for the random secret behind reply keys. The value is a
/// local pseudonym seed, not a credential, and is never logged.
const SECRET_SETTING: &str = "doctrine_reply_secret";
const NO_RULES: &str = "Fitting rules are unavailable";

fn decode(text: &str) -> Option<[u8; 32]> {
    let mut bytes = [0_u8; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

impl MimirApp {
    pub(super) fn drain_doctrine_check(&mut self) {
        let action = self.state.doctrine.action.take();
        if action.is_none() && !self.state.doctrine.open && self.state.doctrine.pending.is_none() {
            return;
        }
        let types = self.fitting_types.clone();
        match action {
            Some(Action::Clear) => self.state.doctrine.clear(),
            Some(Action::Pin) => {
                let organizer = &mut self.state.doctrine.organizer;
                organizer.notice = Some(match types.as_deref().map(|t| organizer.pin(t)) {
                    None => NO_RULES.into(),
                    Some(Ok(0)) => "Revision pinned".into(),
                    Some(Ok(1)) => "Revision pinned · 1 earlier reply no longer applies".into(),
                    Some(Ok(n)) => {
                        format!("Revision pinned · {n} earlier replies no longer apply")
                    }
                    Some(Err(reason)) => reason.message(),
                });
            }
            Some(Action::Check) => match types.as_deref().map(|t| self.state.doctrine.import(t)) {
                None => self.state.doctrine.notice = Some(NO_RULES.into()),
                Some(Err(reason)) => self.state.doctrine.notice = Some(reason.message()),
                Some(Ok(())) => self.read_doctrine_pilots(),
            },
            // Demo mode never writes to disk.
            Some(Action::SavePlan) => {
                let organizer = &mut self.state.doctrine.organizer;
                organizer.notice = Some(match organizer.tally.plan() {
                    _ if self.state.demo => "Demo mode does not write files".into(),
                    None => "Pin a doctrine revision first".into(),
                    Some(plan) => {
                        let folder = crate::storage::db::app_data_dir().join("doctrine-plans");
                        match crate::app::doctrine_check::save_plan(&folder, plan) {
                            Ok(name) => format!("Plan file saved · doctrine-plans/{name}"),
                            Err(reason) => reason.into(),
                        }
                    }
                });
            }
            Some(Action::Recheck) if self.state.doctrine.pack.is_some() => {
                self.read_doctrine_pilots();
            }
            Some(Action::Recheck) | None => {}
        }
        let landed = self
            .state
            .doctrine
            .pending
            .as_ref()
            .and_then(|slot| slot.lock().ok()?.take());
        if let Some(pilots) = landed {
            let doctrine = &mut self.state.doctrine;
            doctrine.pending = None;
            doctrine.loading = false;
            doctrine.audit = None;
            if !self.state.demo {
                tracing::debug!("[FITTING] doctrine pilots read count={}", pilots.len());
                doctrine.pilots = pilots;
            }
        }
        let doctrine = &self.state.doctrine;
        if doctrine.pack.is_none() || doctrine.loading {
            return;
        }
        self.ensure_doctrine_secret();
        if self.state.doctrine.audit.is_none()
            || self.state.doctrine.inputs != self.doctrine_inputs()
        {
            self.recompute_doctrine();
        }
    }

    /// Anything the audit reads that can change under an open panel.
    fn doctrine_inputs(&self) -> u64 {
        let app = &self.state;
        let mut hash = std::hash::DefaultHasher::new();
        (
            app.demo,
            self.fitting_types.is_some(),
            self.dogma_catalogue.is_some(),
        )
            .hash(&mut hash);
        for pilot in &app.characters {
            let id = pilot.character_id;
            id.hash(&mut hash);
            if !app.demo {
                app.source_current(id, Source::Skills).hash(&mut hash);
                app.source_current(id, Source::Assets).hash(&mut hash);
            }
        }
        if let Some(stock) = app.pantry.as_ready() {
            stock.fingerprint.hash(&mut hash);
            stock.observed.hash(&mut hash);
        }
        app.station_ledger.as_ref().map(Vec::len).hash(&mut hash);
        hash.finish()
    }

    fn read_doctrine_pilots(&mut self) {
        let ids: Vec<i64> = self
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        let doctrine = &mut self.state.doctrine;
        doctrine.pilots.clear();
        doctrine.audit = None;
        doctrine.pending = None;
        doctrine.loading = false;
        doctrine.reply.consent = false;
        if self.state.demo {
            if let Some(bundle) = &self.demo_bundle {
                for id in ids {
                    if let Some(data) = bundle.character_data(id) {
                        doctrine.pilots.insert(
                            id,
                            PilotSnapshot {
                                skills: Some(data.skills.clone()),
                                queue: Some(data.queue.clone()),
                                attributes: data
                                    .detail
                                    .as_ref()
                                    .and_then(|d| d.attributes.as_ref().ok().cloned()),
                            },
                        );
                    }
                }
            }
            tracing::debug!("[DEMO] doctrine self-check uses bundled pilots");
            return;
        }
        if self.state.offline || self.backends.is_none() || self.runtime.is_none() {
            doctrine.notice = Some("Offline · connect to check current skills and queues".into());
            return;
        }
        for &id in &ids {
            self.schedule_read(id, Source::Skills);
            self.schedule_read(id, Source::Assets);
        }
        let (Some(backends), Some(runtime)) = (&self.backends, &self.runtime) else {
            return;
        };
        let slot: Slot = Arc::new(Mutex::new(None));
        let doctrine = &mut self.state.doctrine;
        doctrine.pending = Some(slot.clone());
        doctrine.loading = true;
        let tx = self.tx.clone();
        let esi = backends.esi.clone();
        tracing::debug!("[FITTING] reading doctrine pilots count={}", ids.len());
        runtime.spawn(async move {
            let mut pilots = BTreeMap::new();
            for id in ids {
                // The shared client traces endpoint paths, which include the
                // character number. Keep this read count-only in the log.
                let data = async {
                    PilotSnapshot {
                        // Skills arrive through the coverage grant checks.
                        skills: None,
                        queue: endpoints::get_skill_queue(&esi, id).await.ok(),
                        attributes: endpoints::get_attributes(&esi, id).await.ok(),
                    }
                }
                .with_subscriber(tracing::subscriber::NoSubscriber::default())
                .await;
                pilots.insert(id, data);
            }
            // A cleared or restarted check dropped its side of the slot.
            if let Ok(mut landed) = slot.lock() {
                *landed = Some(pilots);
            }
            tx.request_repaint();
        });
    }

    fn recompute_doctrine(&mut self) {
        let Some(pack) = self.state.doctrine.pack.clone() else {
            return;
        };
        let (Some(types), Some(dogma)) = (self.fitting_types.clone(), self.dogma_catalogue.clone())
        else {
            self.state.doctrine.notice = Some(NO_RULES.into());
            self.state.doctrine.inputs = self.doctrine_inputs();
            return;
        };
        let mut pilots = std::mem::take(&mut self.state.doctrine.pilots);
        if !self.state.demo {
            for pilot in &self.state.characters {
                let id = pilot.character_id;
                let skills = self
                    .state
                    .source_current(id, Source::Skills)
                    .then(|| self.state.coverage.skills.get(&id).cloned())
                    .flatten();
                pilots.entry(id).or_default().skills = skills;
            }
        }
        let result = audit(
            &self.state,
            &pack,
            &pilots,
            &self.sde,
            &dogma,
            &types,
            &self.resolver,
        );
        let inputs = self.doctrine_inputs();
        let doctrine = &mut self.state.doctrine;
        doctrine.pilots = pilots;
        doctrine.inputs = inputs;
        if doctrine
            .selected
            .is_none_or(|key| !result.cells.contains_key(&key))
        {
            doctrine.selected = result.cells.keys().next().copied();
        }
        if doctrine.notice.as_deref() == Some(NO_RULES) {
            doctrine.notice = None;
        }
        doctrine.audit = Some(Arc::new(result));
    }

    /// Demo mode uses a fixed in-memory secret. Live mode creates one
    /// random secret per install and keeps it in local settings.
    fn ensure_doctrine_secret(&mut self) {
        if self.state.doctrine.secret.is_some() {
            return;
        }
        self.state.doctrine.secret = if self.state.demo {
            Some(Secret(
                Sha256::digest(b"vardis demo doctrine reply secret").into(),
            ))
        } else {
            self.backends.as_ref().and_then(|backends| {
                let conn = backends.db.lock().ok()?;
                let held = repositories::get_setting(&conn, SECRET_SETTING).ok()?;
                if let Some(bytes) = held.as_deref().and_then(decode) {
                    return Some(Secret(bytes));
                }
                let mut bytes = [0_u8; 32];
                rand::thread_rng().fill_bytes(&mut bytes);
                let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                repositories::set_setting(&conn, SECRET_SETTING, &text).ok()?;
                tracing::debug!("[DB] created local doctrine reply secret");
                Some(Secret(bytes))
            })
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::doctrine_check::{Skills, Staging, Stock, EXAMPLE_PACK},
        fitting::doctrine::{ReadinessTier, Tally},
    };

    fn demo() -> MimirApp {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(vec![])), None, None);
        app.fitting_types = crate::names::FittingTypes::shared_bundled();
        app.dogma_catalogue = crate::fitting::dogma_catalogue::shared_bundled_dogma();
        app
    }

    #[test]
    fn fleet_fit_check_waits_for_fitting_rules_then_completes() {
        let mut app = demo();
        let rules = app.dogma_catalogue.take();
        app.state.doctrine.open = true;
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
        assert!(app.state.doctrine.pack.is_some() && app.state.doctrine.audit.is_none());
        assert_eq!(app.state.doctrine.notice.as_deref(), Some(NO_RULES));
        app.dogma_catalogue = rules;
        app.drain_doctrine_check();
        assert!(app.state.doctrine.current().is_some());
        assert_eq!(app.state.doctrine.notice, None);
    }

    #[test]
    fn fleet_fit_check_demo_one_click_audits_every_linked_pilot_offline() {
        let mut app = demo();
        assert!(app.backends.is_none(), "demo never opens storage");
        let ids: Vec<i64> = app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        assert_eq!(ids.len(), 2);
        app.state.doctrine.open = true;
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        assert!(app.has_pending_work());
        app.drain_doctrine_check();
        assert!(!app.has_pending_work());
        let doctrine = &app.state.doctrine;
        let (pack, result) = doctrine.current().expect("one drain completes the check");
        assert_eq!(pack.roles.len(), 2);
        assert_eq!(result.pilots, ids);
        assert!(matches!(result.staging, Staging::Named(_)));
        // The first demo pilot holds a bare Rifter at the staging station.
        let tackle = result.cell(0, ids[0]).unwrap();
        assert!(matches!(
            &tackle.fits[0].stock,
            Stock::Missing { multibuy, units: 1, .. } if multibuy == "Damage Control II x1"
        ));
        let scout = result.cell(1, ids[0]).unwrap().chosen();
        assert!(matches!(scout.stock, Stock::Ready { .. }));
        // The second keeps its Rifter elsewhere.
        let away = result.cell(1, ids[1]).unwrap().chosen();
        assert!(matches!(
            &away.stock,
            Stock::Missing { multibuy, .. } if multibuy == "Rifter x1"
        ));
        // The bundled demo queues ended before the demo clock, so the
        // training estimate declines to guess and no tier is claimed.
        assert_eq!(
            scout.skills,
            Skills::Unknown("Queue dates are out of date. Refresh pilot skills.".into())
        );
        assert_eq!(result.best_tier(1), None);
        assert_eq!(doctrine.selected, Some((0, ids[0])));
        let now = app.state.now_utc().timestamp();
        app.state.doctrine.reply.role = Some("Scout".into());
        assert!(app.state.doctrine.reply_token(now).is_none());

        // With an empty queue the same pilots get a dated skill gap, and
        // the reply names the role and one tier, never a pilot.
        for pilot in app.state.doctrine.pilots.values_mut() {
            pilot.queue = Some(vec![]);
        }
        app.state.doctrine.audit = None;
        app.drain_doctrine_check();
        let token = app.state.doctrine.reply_token(now).unwrap();
        assert_eq!(token.readiness_tier, ReadinessTier::SkillGap);
        assert_eq!(Some(token.readiness_tier), result_tier(&app, 1));
        let text = token.render();
        for pilot in &app.state.characters {
            assert!(!text.contains(&pilot.name));
            assert!(!text.contains(&pilot.character_id.to_string()));
        }
        // The organizer side counts it once.
        app.state.doctrine.organizer.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Pin);
        app.drain_doctrine_check();
        let organizer = &mut app.state.doctrine.organizer;
        assert_eq!(organizer.notice.as_deref(), Some("Revision pinned"));
        organizer.reply.clone_from(&text);
        organizer.add_reply(now);
        organizer.reply = text;
        organizer.add_reply(now);
        assert_eq!(
            organizer.notice.as_deref(),
            Some("Reply already counted. Nothing was added.")
        );
        let seats = organizer.tally.seats(now);
        assert_eq!(seats[1].ready + seats[1].preparing, 1);
        assert_eq!(seats[0].vacant, 3);
    }

    fn result_tier(app: &MimirApp, role: usize) -> Option<ReadinessTier> {
        app.state.doctrine.audit.as_deref()?.best_tier(role)
    }

    #[test]
    fn fleet_fit_check_refused_pack_and_clear_leave_no_partial_state() {
        let mut app = demo();
        app.state.doctrine.open = true;
        app.state.doctrine.paste = "# Role: Tackle x0\n[Rifter, Tackle]".into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
        let doctrine = &app.state.doctrine;
        assert!(doctrine.pack.is_none() && doctrine.audit.is_none());
        assert!(doctrine.secret.is_none() && doctrine.pilots.is_empty());
        assert_eq!(
            doctrine.notice.as_deref(),
            Some("Line 1: seats must be between 1 and 256.")
        );
        app.state.doctrine.paste = EXAMPLE_PACK.into();
        app.state.doctrine.action = Some(Action::Check);
        app.drain_doctrine_check();
        app.state.doctrine.organizer.tally = {
            let mut tally = Tally::default();
            tally
                .pin(app.state.doctrine.pack.as_deref().unwrap().clone())
                .unwrap();
            tally
        };
        app.state.doctrine.action = Some(Action::Clear);
        app.drain_doctrine_check();
        let doctrine = &app.state.doctrine;
        assert!(doctrine.pack.is_none() && doctrine.audit.is_none() && doctrine.open);
        assert!(doctrine.organizer.tally.plan().is_some());
        app.state.doctrine.action = Some(Action::SavePlan);
        app.drain_doctrine_check();
        assert_eq!(
            app.state.doctrine.organizer.notice.as_deref(),
            Some("Demo mode does not write files")
        );
        // Leaving demo mode drops the demo secret and the organizer plan.
        app.state.clear_for_demo_exit();
        assert!(app.state.doctrine.secret.is_none());
        assert!(app.state.doctrine.organizer.tally.plan().is_none());
    }

    #[test]
    fn fleet_fit_check_secret_text_round_trips_and_rejects_bad_lengths() {
        let bytes = [0xab_u8; 32];
        let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(decode(&text), Some(bytes));
        assert_eq!(decode(&text[2..]), None);
        assert_eq!(decode(&"zz".repeat(32)), None);
    }
}
