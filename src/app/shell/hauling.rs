//! Haul plan upkeep (#695). Runs once a frame while the panel is open or
//! an action is waiting. It reads the universe, the name cache and the
//! item catalogue the shell already holds. It opens no storage and starts
//! no request, in demo or live.

use super::MimirApp;
use crate::app::hauling::{self, World};
use std::sync::Arc;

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
        // A jump plan indexes systems by position, so the range index
        // must be the one built from this very map. The shell builds the
        // pair together. If the map it built from is no longer the one
        // in use, the index is withheld and the jump plan waits: a
        // bundled index is never set beside a synced map.
        self.ensure_starmap_universe();
        let picker = match (&self.starmap_universe, &self.starmap_picker) {
            (Some(built), Some(picker)) if Arc::ptr_eq(built, &graph) => Some(picker.clone()),
            _ => {
                tracing::debug!("[STARMAP] haul plan has no range index for the map in use");
                None
            }
        };
        let reference = match &self.state.exploration {
            crate::app::state::LoadState::Ready(data) => Some(data.reference.clone()),
            _ => None,
        };
        let world = World {
            graph: &graph,
            names: &self.resolver,
            types: &types,
            picker: picker.as_deref(),
            reference: match reference.as_deref() {
                Some(reference) => Some(reference),
                None => hauling::bundled_reference(),
            },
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
        // The demo names give this trade hub station another system's
        // name. The route follows the name the pilot reads, and the
        // clash with the hub table is said, not hidden.
        assert_eq!(
            outcome.sheet.notes,
            ["The name on record for Amarr VIII (Oris) - Emperor Family Academy places it in a different system than the trade hub table does. The name was used."]
        );
        assert!(outcome.sheet.trips[0].legs[1]
            .route
            .starts_with("Amarr → Jita"));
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
    fn haul_feasibility_jump_plan_never_pairs_a_range_index_with_another_map() {
        use crate::app::hauling::Travel;
        let mut app = MimirApp::new(true, Default::default(), None, None);
        app.state.hauling.open = true;
        app.state.hauling.action = Some(Action::Example);
        app.state.hauling.travel = Travel::JumpDrive;
        // The shell builds the map and its range index together, and
        // the plan is worked out on that pair. Jita is high security,
        // so the jump planner refuses it: that refusal is the proof it
        // ran.
        app.drain_hauling();
        let built = app.starmap_universe.clone().unwrap();
        assert!(Arc::ptr_eq(&built, &app.state.gate_graph().unwrap()));
        let outcome = app.state.hauling.outcome.clone().unwrap();
        assert!(outcome.sheet.blocks[0].contains("destination cannot be jumped to"));
        // The shell is left holding a pair built from some other map,
        // as after a sync that the Star Map has not yet redrawn for.
        let other = Arc::new((*built).clone());
        app.starmap_universe = Some(other);
        app.state.hauling.outcome = None;
        app.drain_hauling();
        // The index is withheld and the jump plan waits. It is not
        // worked out on an index whose positions mean another map.
        assert!(app.state.hauling.outcome.is_none());
        // By stargate no index is needed and the plan goes ahead.
        app.state.hauling.travel = Travel::Gates;
        app.drain_hauling();
        assert!(app.state.hauling.outcome.is_some());
        // Once the pair is rebuilt for the map in use, so does the
        // jump plan.
        app.starmap_universe = None;
        app.starmap_picker = None;
        app.state.hauling.travel = Travel::JumpDrive;
        app.drain_hauling();
        assert!(app.state.hauling.outcome.is_some());
        assert!(Arc::ptr_eq(
            app.starmap_universe.as_ref().unwrap(),
            &app.state.gate_graph().unwrap()
        ));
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
                assembled: 0,
            }],
        );
        app.drain_hauling();
        assert!(app.state.hauling.outcome.is_some());
        app.state.remove_character(pilot);
        assert!(app.state.hauling.goods.is_empty() && app.state.hauling.outcome.is_none());
    }
}
