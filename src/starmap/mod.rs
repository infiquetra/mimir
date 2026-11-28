//! Star Map domain core (#645): the New Eden universe
//! graph, capital jump planner, spatial picking, and
//! the autopilot waypoint guardrail. Pure Rust domain
//! logic — the GPU canvas lives in
//! `src/ui/canvases/star_map_wgpu.rs`, the view in
//! `src/ui/starmap.rs`. Every tracing line here uses the
//! `[STARMAP]` tag.

pub mod graph;
pub mod jump_planner;
pub mod picking;

pub use graph::{HeatmapMode, SystemNode, UniverseGraph};
pub use jump_planner::{
    distance_ly, plan_route, plan_route_with_objective, JumpPreset, JumpRoute, JumpShip, PlanError,
    PlanObjective,
};
pub use picking::{default_camera, Camera3d, StarPicker};

/// Autopilot waypoint guardrail (#645, DECISIONS
/// 2026-09-08): `Set Waypoint` / `Add Waypoint` writes
/// through `esi-ui.write_waypoint.v1` may only fire
/// after an explicit in-app confirmation AND a verified
/// scope grant. Unconfirmed clicks, ungranted pilots,
/// and demo mode are hard refusals (never auto-fire).
pub mod waypoint_guard {
    /// ESI scope required to write autopilot waypoints.
    pub const WAYPOINT_SCOPE: &str = "esi-ui.write_waypoint.v1";
    /// ESI scope required to read the pilot's live location.
    pub const LOCATION_SCOPE: &str = "esi-location.read_location.v1";

    /// The two guarded autopilot actions.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WaypointAction {
        /// Replace the route (`clear_other_waypoints=true`).
        Set,
        /// Append to the route.
        Add,
    }

    impl WaypointAction {
        pub fn label(&self) -> &'static str {
            match self {
                WaypointAction::Set => "Set waypoint",
                WaypointAction::Add => "Add waypoint",
            }
        }

        /// ESI `POST /ui/autopilot/waypoint` flags:
        /// `(add_to_beginning, clear_other_waypoints)`.
        pub fn esi_flags(&self) -> (bool, bool) {
            match self {
                WaypointAction::Set => (false, true),
                WaypointAction::Add => (false, false),
            }
        }
    }

    /// Why a waypoint write must not fire.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WaypointError {
        /// No explicit confirmation happened yet.
        NotConfirmed,
        /// The write scope was never granted (step-up needed).
        ScopeNotGranted,
        /// Demo mode never writes to the game.
        DemoMode,
    }

    impl WaypointError {
        pub fn label(&self) -> &'static str {
            match self {
                WaypointError::NotConfirmed => {
                    "Waypoint not sent: confirm the autopilot change first."
                }
                WaypointError::ScopeNotGranted => {
                    "Waypoint needs one more EVE permission (esi-ui.write_waypoint.v1)."
                }
                WaypointError::DemoMode => "Demo mode never sends autopilot waypoints to the game.",
            }
        }
    }

    /// The whole guardrail, pure: demo refuses first,
    /// then missing confirmation, then missing grant.
    /// Only confirmed + granted + live returns `Ok`.
    pub fn authorize_waypoint(
        confirmed: bool,
        granted_scopes: &[String],
        demo: bool,
    ) -> Result<(), WaypointError> {
        if demo {
            tracing::warn!("[STARMAP] waypoint refused: demo mode");
            return Err(WaypointError::DemoMode);
        }
        if !confirmed {
            tracing::debug!("[STARMAP] waypoint refused: not confirmed");
            return Err(WaypointError::NotConfirmed);
        }
        if !granted_scopes.iter().any(|scope| scope == WAYPOINT_SCOPE) {
            tracing::info!("[STARMAP] waypoint refused: write scope not granted");
            return Err(WaypointError::ScopeNotGranted);
        }
        tracing::info!("[STARMAP] waypoint authorized (confirmed, scope granted)");
        Ok(())
    }

    /// Live-location link state for the non-blocking
    /// pill: the map and planner work fully from manual
    /// origin search either way.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LocationLink {
        Linked,
        NeedsScope,
        Demo,
    }

    pub fn location_link(granted_scopes: &[String], demo: bool) -> LocationLink {
        if demo {
            LocationLink::Demo
        } else if granted_scopes.iter().any(|scope| scope == LOCATION_SCOPE) {
            LocationLink::Linked
        } else {
            LocationLink::NeedsScope
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scopes(items: &[&str]) -> Vec<String> {
            items.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn unconfirmed_or_ungranted_or_demo_never_authorizes() {
            let granted = scopes(&[WAYPOINT_SCOPE]);
            // Granted but not confirmed: a stray click is a no-op.
            assert_eq!(
                authorize_waypoint(false, &granted, false),
                Err(WaypointError::NotConfirmed)
            );
            // Confirmed but the scope was never granted.
            assert_eq!(
                authorize_waypoint(true, &scopes(&["esi-skills.read_skills.v1"]), false),
                Err(WaypointError::ScopeNotGranted)
            );
            assert_eq!(
                authorize_waypoint(true, &[], false),
                Err(WaypointError::ScopeNotGranted)
            );
            // Demo refuses even a confirmed, granted request.
            assert_eq!(
                authorize_waypoint(true, &granted, true),
                Err(WaypointError::DemoMode)
            );
            // Only confirmed + granted + live passes.
            assert_eq!(authorize_waypoint(true, &granted, false), Ok(()));
        }

        #[test]
        fn location_link_is_non_blocking_without_scope() {
            assert_eq!(
                location_link(&scopes(&[LOCATION_SCOPE]), false),
                LocationLink::Linked
            );
            assert_eq!(location_link(&[], false), LocationLink::NeedsScope);
            assert_eq!(
                location_link(&scopes(&[LOCATION_SCOPE]), true),
                LocationLink::Demo
            );
            assert_eq!(WaypointAction::Set.esi_flags(), (false, true));
            assert_eq!(WaypointAction::Add.esi_flags(), (false, false));
        }
    }
}

/// CPU render preparation budgets and shader validation
/// (acceptance: instance buffers for 8,000 stars +
/// 14,000 gates in < 1.5 ms, best-of-N capability runs,
/// and `star_map.wgsl` validated by `naga`).
#[cfg(test)]
mod render_prep {
    use std::time::Instant;

    use crate::starmap::graph::{synthetic_universe, HeatmapMode};
    use crate::ui::canvases::star_map_wgpu::{
        build_gate_instances, build_star_instances, STAR_MAP_WGSL,
    };

    #[test]
    fn instance_prep_for_8000_stars_and_14000_gates_under_budget() {
        let graph = synthetic_universe(8_000, 14_000);
        assert_eq!(graph.nodes().len(), 8_000);
        assert!(graph.gates().len() >= 13_000, "gate fixture size");
        let mut best = std::time::Duration::MAX;
        let mut sizes = (0, 0);
        for _ in 0..25 {
            let started = Instant::now();
            let stars = build_star_instances(&graph, HeatmapMode::Security, None, None);
            let gates = build_gate_instances(&graph);
            best = best.min(started.elapsed());
            sizes = (stars.len(), gates.len());
        }
        assert_eq!(sizes.0, 8_000);
        assert_eq!(sizes.1, graph.gates().len());
        // Capability budget from the issue: <1.5 ms in an
        // optimized build. The release number is the real
        // gate (CI runs `cargo test --release --lib
        // starmap::`, #645 repair P2-2); the debug bound
        // is only a regression trip-wire because debug
        // iterator/allocation overhead runs several times
        // slower.
        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(8)
        } else {
            std::time::Duration::from_micros(1_500)
        };
        eprintln!("[STARMAP] instance prep 8000 stars + gates best={best:?} budget={budget:?}");
        assert!(
            best < budget,
            "instance prep took {best:?} (best of 25), budget {budget:?}"
        );
    }

    #[test]
    fn star_map_shader_validates_with_naga() {
        let module =
            naga::front::wgsl::parse_str(STAR_MAP_WGSL).expect("star_map.wgsl parses as WGSL");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        validator
            .validate(&module)
            .expect("star_map.wgsl passes naga validation");
        let entry_points: Vec<&str> = module
            .entry_points
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        for expected in [
            "star_vs",
            "star_fs",
            "gate_vs",
            "gate_fs",
            "sphere_vs",
            "sphere_fs",
        ] {
            assert!(
                entry_points.contains(&expected),
                "missing WGSL entry point {expected}"
            );
        }
    }

    #[test]
    fn bundled_universe_prep_is_finite_and_colored() {
        let graph = crate::starmap::UniverseGraph::bundled().expect("bundled");
        let stars = build_star_instances(&graph, HeatmapMode::Security, None, None);
        assert_eq!(stars.len(), graph.nodes().len());
        for star in &stars {
            assert!(star.position.iter().all(|v| v.is_finite()));
            assert!(star.color.iter().all(|v| v.is_finite()));
            assert!(star.size_px > 0.0);
        }
        // Selection enlarges exactly one star.
        let selected = stars.iter().filter(|s| s.selected()).count();
        assert_eq!(selected, 0);
        let stars = build_star_instances(&graph, HeatmapMode::Security, Some(7), None);
        assert_eq!(stars.iter().filter(|s| s.selected()).count(), 1);
    }
}
