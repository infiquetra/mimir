//! Keep the order schedule in step with what the app has read
//! (#693). The view only reads the result and sets options; the
//! scheduler never runs inside a paint.

use super::MimirApp;
use crate::app::state::{BlueprintsData, IndustryData, IndustryJobsData, LoadState};
use crate::esi::models::IndustryJob;
use crate::storage::coverage::{payload, Source};

impl MimirApp {
    pub(super) fn drain_slot_scheduler(&mut self) {
        let now = self.state.now_utc().timestamp();
        let state = &mut self.state;
        let mut noted = 0;
        if state.demo {
            // The demo bundle carries every demo pilot's industry,
            // so the schedule can show two pilots without a switch.
            for (&id, data) in self.demo_bundle.iter().flat_map(|bundle| &bundle.data) {
                state.slot_scheduler.note_skills(id, &data.skills);
                if state.active_character_id == Some(id) {
                    continue;
                }
                if let Some(industry) = &data.industry {
                    let composed = IndustryData {
                        jobs: Ok(IndustryJobsData {
                            jobs: industry.jobs.clone(),
                            truncated: industry.jobs_truncated,
                        }),
                        blueprints: Ok(BlueprintsData {
                            blueprints: industry.blueprints.clone(),
                            truncated: industry.blueprints_truncated,
                        }),
                    };
                    if !state.slot_scheduler.knows(id) {
                        noted += usize::from(
                            state.slot_scheduler.note_industry(id, &composed, now, now),
                        );
                    }
                }
            }
        }
        if let (Some(id), LoadState::Ready(industry)) = (state.active_character_id, &state.industry)
        {
            // A list with no known read time is kept but counts as
            // stale, never as fresh.
            let (jobs_at, blueprints_at) = if state.demo {
                (now, now)
            } else {
                (
                    state
                        .coverage
                        .records
                        .get(&(id, Source::Jobs))
                        .and_then(|record| record.observed_at)
                        .unwrap_or(0),
                    state.basket.pilot_data_at.unwrap_or(0),
                )
            };
            noted += usize::from(state.slot_scheduler.note_industry(
                id,
                industry,
                jobs_at,
                blueprints_at,
            ));
        }
        if noted > 0 {
            tracing::debug!(
                "[INDUSTRY] order schedule noted industry lists pilots={noted} demo={}",
                state.demo
            );
        }
        // The other pilots' job lists are refreshed in the background
        // and kept in the coverage store. Live mode only: the demo
        // has no backends and never opens the store.
        let backends = self.backends.as_ref();
        state.refresh_scheduled_jobs(&|id| {
            let db = backends?.db.lock().ok()?;
            let body = payload(&db, id, Source::Jobs).ok()??;
            serde_json::from_str::<Vec<IndustryJob>>(&body).ok()
        });
        let sde = &self.sde;
        state.sync_slot_scheduler(
            self.industry_data.as_deref(),
            &|skill| sde.skill_name_quiet(skill),
            now,
        );
    }
}
