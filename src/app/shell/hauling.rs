//! Haul plan upkeep (#695). Runs once a frame while the panel is open or
//! an action is waiting. It reads the universe, the name cache and the
//! item catalogue the shell already holds. It opens no storage and starts
//! no request, in demo or live.

use super::MimirApp;
use crate::app::hauling::{self, World};

impl MimirApp {
    pub(super) fn drain_hauling(&mut self) {
        if !self.state.hauling.open && self.state.hauling.action.is_none() {
            return;
        }
        let Some(graph) = self.state.gate_graph() else {
            self.state.hauling.action = None;
            self.state.hauling.notice = Some("Gate data unavailable.".to_string());
            return;
        };
        let Some(types) = self.fitting_types.clone() else {
            self.state.hauling.action = None;
            self.state.hauling.notice = Some("Item catalogue unavailable.".to_string());
            return;
        };
        // The map's range index is built when the Star Map first draws.
        // The bundled one stands in until then.
        let picker = self
            .starmap_picker
            .clone()
            .or_else(crate::starmap::StarPicker::shared_bundled);
        let world = World {
            graph: &graph,
            names: &self.resolver,
            types: &types,
            picker: picker.as_deref(),
        };
        hauling::refresh(&mut self.state, &world);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::hauling::{Action, GoodsRow};

    #[test]
    fn haul_feasibility_demo_plans_offline_and_touches_no_storage() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        // Closed and idle: nothing is worked out.
        app.drain_hauling();
        assert!(app.state.hauling.outcome.is_none());
        app.state.hauling.open = true;
        app.state.hauling.action = Some(Action::Example);
        app.drain_hauling();
        let outcome = app.state.hauling.outcome.clone().unwrap();
        assert_eq!(outcome.sheet.headline, "Feasible · 2 trips");
        assert!(outcome.sheet.destination.starts_with("Jita IV"));
        // No backend, no runtime and no request were needed or made.
        assert!(app.backends.is_none() && app.runtime.is_none());
        assert!(app.state.demo && app.state.exploration_route_request.is_none());
        // A second frame with nothing changed keeps the same result.
        app.drain_hauling();
        assert!(std::sync::Arc::ptr_eq(
            &outcome,
            app.state.hauling.outcome.as_ref().unwrap()
        ));
        // Leaving demo drops the plan with every other draft.
        app.state.reset_for_mode_switch();
        assert!(!app.state.hauling.open && app.state.hauling.outcome.is_none());
    }

    #[test]
    fn haul_feasibility_switching_pilot_drops_the_plan_with_the_station_draft() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        let pilot = app.state.active_character_id.unwrap();
        let Some(other) = app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .find(|id| *id != pilot)
        else {
            panic!("the demo roster has more than one pilot");
        };
        app.state.hauling.action = Some(Action::Example);
        app.state.hauling.open = true;
        app.drain_hauling();
        assert!(app.state.hauling.outcome.is_some());
        // Choosing the same pilot again keeps the plan.
        app.state.set_active_character(pilot);
        assert!(app.state.hauling.open);
        app.state.set_active_character(other);
        assert!(!app.state.hauling.open && app.state.hauling.goods.is_empty());
        assert!(app.state.hauling.outcome.is_none());
    }

    #[test]
    fn haul_feasibility_removing_a_pilot_drops_the_plan_built_from_their_stock() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        let pilot = app.state.active_character_id.unwrap();
        app.state.hauling.open_moves(
            60_003_760,
            [GoodsRow {
                kind: 2048,
                units: 5,
                station: 60_011_866,
            }],
        );
        app.drain_hauling();
        assert!(app.state.hauling.outcome.is_some());
        app.state.remove_character(pilot);
        assert!(app.state.hauling.goods.is_empty() && app.state.hauling.outcome.is_none());
    }
}
