//! Keep the selected colony's forecast in step with its detail
//! (#694). The view only reads the result and sets preview and
//! horizon choices; the simulation never runs inside a paint.

use super::MimirApp;
use crate::app::state::PlanetSelection;

impl MimirApp {
    /// Stamp the moment a colony detail arrived from its source,
    /// so the forecast knows how old its observation is.
    pub(super) fn note_colony_observed(&mut self, selection: PlanetSelection, ok: bool) {
        let now = self.state.now_utc().timestamp();
        self.state.colony_forecast.observed(selection, ok, now);
    }

    pub(super) fn drain_colony_forecast(&mut self) {
        let now = self.state.now_utc().timestamp();
        let state = &mut self.state;
        if state.colony_forecast.sync(
            &state.planetary,
            state.active_character_id,
            state.planetary_selected_planet_id,
            self.planet_schematics.as_deref(),
            now,
        ) {
            tracing::debug!("[PI] colony forecast refreshed demo={}", state.demo);
        }
    }
}
