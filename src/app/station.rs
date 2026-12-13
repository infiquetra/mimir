//! Station plan controls. The ledger survives pilot changes, approvals do not.
use super::state::{AppState, LoadState};
use crate::esi::models::CharacterFitting;
use crate::fitting::eft::ImportedFitting;
use crate::names::NameResolver;
use crate::pantry::readiness::{Reservation, StationDraft, StationPlan};
use crate::storage::repositories;

#[derive(Debug, Clone, Copy)]
pub enum StationAction {
    Reserve,
    Reconcile,
    Release,
}

#[derive(Debug, Default)]
pub struct StationEditor {
    pub draft: StationDraft,
    pub fit_name: String,
    pub action: Option<StationAction>,
    pub message: Option<&'static str>,
    pub browsing: bool,
}

impl StationEditor {
    pub fn open(&mut self, plan: StationPlan) {
        *self = Self::default();
        self.draft.owners.insert(plan.pilot);
        self.draft.plan = plan;
    }

    pub fn new_plan(&mut self, pilot: i64, ledger: &[Reservation]) {
        let number = ledger
            .iter()
            .filter(|r| r.plan.pilot == pilot)
            .map(|r| r.plan.number)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .unwrap_or_default();
        self.open(StationPlan {
            pilot,
            number,
            copies: 1,
            ..Default::default()
        });
    }

    pub fn choose_fit(&mut self, fit: &CharacterFitting, imported: Option<&ImportedFitting>) {
        self.fit_name = fit.name.clone();
        self.message = None;
        self.browsing = false;
        self.draft.moves.clear();
        self.draft.incomplete = imported.is_some_and(|draft| !draft.report.issues.is_empty());
        let plan = &mut self.draft.plan;
        plan.protected.clear();
        plan.hull = fit.ship_type_id;
        plan.per_copy.clear();
        plan.per_copy.insert(fit.ship_type_id, 1);
        for item in &fit.items {
            if item.quantity <= 0 || item.type_id <= 0 {
                self.draft.incomplete = true;
                continue;
            }
            let count = plan.per_copy.entry(item.type_id).or_default();
            match count.checked_add(item.quantity) {
                Some(total) => *count = total,
                _ => self.draft.incomplete = true,
            }
        }
        // Inline charges in an imported fit have no stack quantity. They
        // cannot be silently counted as zero or as a full magazine.
        self.draft.incomplete |=
            imported.is_some_and(|draft| draft.items.iter().any(|i| i.charge.is_some()));
        tracing::debug!(
            "[PANTRY] selected assembly recipe lines={}",
            plan.per_copy.len()
        );
    }
}

impl AppState {
    pub fn station_sources_current(&self) -> bool {
        self.demo
            || self
                .station
                .draft
                .owners
                .iter()
                .all(|&owner| self.source_current(owner, crate::storage::coverage::Source::Assets))
    }

    pub fn load_station_stock(&mut self, conn: &rusqlite::Connection) {
        let roster: Vec<_> = self
            .characters
            .iter()
            .map(|c| (c.character_id, c.name.clone()))
            .collect();
        self.pantry = match crate::pantry::read_snapshot(conn, &roster) {
            Ok(snapshot) => LoadState::Ready(snapshot),
            Err(_) => LoadState::Error("Could not load stockpile.".into()),
        };
        self.station_ledger = repositories::station_reservations(conn).ok();
    }

    pub fn plan_fitting(&mut self, fit: &CharacterFitting, imported: Option<&ImportedFitting>) {
        let Some(pilot) = self.active_character_id else {
            return;
        };
        self.station
            .new_plan(pilot, self.station_ledger.as_deref().unwrap_or_default());
        self.station.choose_fit(fit, imported);
        self.switch_view(super::state::View::Pantry);
    }

    pub fn apply_station_action(
        &mut self,
        action: StationAction,
        names: &NameResolver,
        conn: Option<&rusqlite::Connection>,
    ) {
        if !matches!(action, StationAction::Release) && !self.station_sources_current() {
            self.station.message = Some("Recheck stock coverage before reserving.");
            return;
        }
        let draft = &self.station.draft;
        let now = self.now_utc().timestamp();
        let (pilot, number) = draft.plan.key();
        let Some(ledger) = &mut self.station_ledger else {
            return;
        };
        if self.active_character_id != Some(pilot)
            || !self.characters.iter().any(|c| c.character_id == pilot)
            || draft
                .owners
                .iter()
                .any(|id| !self.characters.iter().any(|c| c.character_id == *id))
        {
            return;
        }
        let release = matches!(action, StationAction::Release);
        let reconcile = matches!(action, StationAction::Reconcile);
        let Some(stock) = self.pantry.as_ready() else {
            return;
        };
        self.station.message = Some("Stock or reservations changed. Review the plan again.");
        if self.demo {
            let replacement = if release {
                None
            } else {
                let Some(report) = draft
                    .evaluate(stock, ledger, names, now)
                    .filter(|r| r.reservable(reconcile))
                else {
                    return;
                };
                Some(report.reservation)
            };
            ledger.retain(|r| r.plan.key() != (pilot, number));
            ledger.extend(replacement);
            tracing::debug!("[PANTRY] updated in-memory demo plan");
        } else {
            let Some(conn) = conn else {
                self.station.message = Some("Storage busy. Try again.");
                return;
            };
            let result = if release {
                repositories::release_station_plan(conn, pilot, number, ledger)
            } else {
                repositories::reserve_station_plan(conn, draft, stock, ledger, names, reconcile)
            };
            match result {
                Ok(updated) => *ledger = updated,
                Err(_) => {
                    tracing::warn!("[PANTRY] reservation transaction refused");
                    self.station_ledger = repositories::station_reservations(conn).ok();
                    return;
                }
            }
        }
        self.station.message = Some(if release {
            "Reservation released"
        } else {
            "Reserved in Vardis"
        });
    }
}
