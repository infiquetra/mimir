//! Star Map domain core (#645): the New Eden universe
//! graph, capital jump planner, spatial picking, and
//! the autopilot waypoint guardrail. Pure Rust domain
//! logic — the GPU canvas lives in
//! `src/ui/canvases/star_map_wgpu.rs`, the view in
//! `src/ui/starmap.rs`. Every tracing line here uses the
//! `[STARMAP]` tag.

pub mod graph;
pub mod intel_fusion;
pub mod jump_planner;
pub mod picking;
pub mod trip_risk;

pub use graph::{HeatmapMode, SystemNode, UniverseGraph};
pub use intel_fusion::{IntelParser, IntelReport, IntelState};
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
            let stars = build_star_instances(&graph, HeatmapMode::Security, None, None, None);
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
        let stars = build_star_instances(&graph, HeatmapMode::Security, None, None, None);
        assert_eq!(stars.len(), graph.nodes().len());
        for star in &stars {
            assert!(star.position.iter().all(|v| v.is_finite()));
            assert!(star.color.iter().all(|v| v.is_finite()));
            assert!(star.size_px > 0.0);
        }
        // Selection enlarges exactly one star.
        let selected = stars.iter().filter(|s| s.selected()).count();
        assert_eq!(selected, 0);
        let stars = build_star_instances(&graph, HeatmapMode::Security, Some(7), None, None);
        assert_eq!(stars.iter().filter(|s| s.selected()).count(), 1);
        assert!(stars.iter().all(|s| s.threat == 0.0), "quiet without intel");
        // #647: a threat map lands on exactly the named system.
        let hot_id = graph.nodes()[3].system_id;
        let threats: std::collections::HashMap<i64, f32> = [(hot_id, 0.9)].into_iter().collect();
        let stars = build_star_instances(&graph, HeatmapMode::Security, None, None, Some(&threats));
        assert_eq!(stars[3].threat, 0.9);
        assert_eq!(stars.iter().filter(|s| s.threat > 0.0).count(), 1);
    }
}

#[cfg(test)]
mod threat_decay {
    use super::intel_fusion::tests::{fixture_graph, NOW};
    use super::intel_fusion::*;
    use std::collections::HashMap;

    fn report(at_unix: i64, clear: bool) -> IntelReport {
        IntelReport {
            system_id: 30_005_196,
            system_name: "Ahbazon".to_string(),
            gate_system_name: None,
            ships: vec!["Machariel".to_string()],
            hostile_count: None,
            clear,
            gatecamp: !clear,
            smartbomb: false,
            dictor: false,
            source: IntelSource::Chat,
            channel: Some("Intel".to_string()),
            at_unix,
        }
    }

    #[test]
    fn decay_windows_match_five_fifteen_thirty_boundaries() {
        assert_eq!(decay_weight(0), 1.0);
        // 5m: 0.5^(300/450) = 0.62996..., 15m: 0.25, 30m: 0.0625.
        assert!((decay_weight(300) - 0.629_960_5).abs() < 1e-6);
        assert!((decay_weight(900) - 0.25).abs() < 1e-9);
        assert!((decay_weight(1800) - 0.0625).abs() < 1e-9);
        assert_eq!(decay_weight(1801), 0.0, "past 30m window is exactly zero");
        assert_eq!(decay_weight(-60), 0.0, "future stamps never contribute");
        let mut state = IntelState::default();
        state.ingest(report(NOW, false));
        let severity = report(NOW, false).severity();
        for (age, weight) in [
            (0, 1.0),
            (300, decay_weight(300)),
            (900, 0.25),
            (1800, 0.0625),
        ] {
            let score = f64::from(state.score(30_005_196, NOW + age));
            assert!(
                (score - severity * weight).abs() < 1e-6,
                "age {age}: score {score} != severity*weight {}",
                severity * weight
            );
        }
        assert_eq!(state.score(30_005_196, NOW + 1801), 0.0);
        assert_eq!(state.score(30_005_196, NOW - 10), 0.0);
        assert!(state.threat_map(NOW + 1801).is_empty());
    }

    #[test]
    fn clear_resets_and_reports_stack_without_exceeding_one() {
        let mut state = IntelState::default();
        state.ingest(report(NOW, false));
        let single = state.score(30_005_196, NOW);
        state.ingest(report(NOW, false));
        let stacked = state.score(30_005_196, NOW);
        assert!(stacked > single && stacked <= 1.0);
        state.ingest(report(NOW + 60, true));
        assert_eq!(
            state.score(30_005_196, NOW + 60),
            0.0,
            "clr resets everything at or before it"
        );
        state.ingest(report(NOW + 120, false));
        assert!(
            state.score(30_005_196, NOW + 120) > 0.0,
            "new sighting after clr counts"
        );
        let feed = state.feed(NOW + 120);
        assert_eq!(feed.len(), 1);
        assert!(!feed[0].report.clear && feed[0].score > 0.0);
        assert_eq!(threat_band(0.9), "Critical");
        assert_eq!(threat_band(0.5), "Elevated");
        assert_eq!(threat_band(0.25), "Watch");
        assert_eq!(threat_band(0.05), "Fading");
        assert_eq!(threat_band(0.0), "Clear");
    }

    #[test]
    fn avoid_threatened_reroutes_around_red_alert_system() {
        use crate::exploration::router::{
            find_route, find_route_with_threats, RouteMode, RouterEdge, SystemNode,
        };
        // Diamond: 1 -> 2 (threatened) -> 4 vs 1 -> 3 -> 4.
        let nodes: Vec<SystemNode> = (1..=4)
            .map(|id| SystemNode {
                system_id: id,
                name: format!("Sys{id}"),
                security: Some(0.9),
                wormhole_class: None,
            })
            .collect();
        let edges = vec![
            RouterEdge::stargate(1, 2),
            RouterEdge::stargate(2, 4),
            RouterEdge::stargate(1, 3),
            RouterEdge::stargate(3, 4),
        ];
        let plain = find_route(&nodes, &edges, 1, 4, RouteMode::Shortest, None, NOW).unwrap();
        assert_eq!(
            plain.system_ids,
            vec![1, 2, 4],
            "baseline takes either arm by id"
        );
        let threats: HashMap<i64, f32> = [(2, 0.9)].into_iter().collect();
        let off = find_route_with_threats(
            &nodes,
            &edges,
            1,
            4,
            RouteMode::Shortest,
            None,
            NOW,
            &threats,
            false,
        )
        .unwrap();
        assert_eq!(off.system_ids, vec![1, 2, 4], "toggle off ignores threats");
        assert_eq!(off.cost.threat_penalty, 0);
        let on = find_route_with_threats(
            &nodes,
            &edges,
            1,
            4,
            RouteMode::Shortest,
            None,
            NOW,
            &threats,
            true,
        )
        .unwrap();
        assert_eq!(
            on.system_ids,
            vec![1, 3, 4],
            "0.9-threat system routed around"
        );
        // A threat map built from live intel state feeds the same weights.
        let mut state = IntelState::default();
        let mut hot = report(NOW, false);
        hot.system_id = 30_002_813;
        hot.system_name = "Tama".to_string();
        state.ingest(hot);
        let _ = fixture_graph();
        assert!(state.threat_map(NOW)[&30_002_813] > 0.0);
    }

    #[test]
    fn fading_threat_never_buys_a_long_detour_and_hot_threat_is_bounded() {
        use crate::exploration::router::{
            find_route_with_threats, threat_penalty, RouteMode, RouterEdge, SystemNode,
        };
        // Band quantization (#647 repair): Fading is free.
        assert_eq!(threat_penalty(0.02), 0);
        assert_eq!(threat_penalty(0.24), 0);
        assert_eq!(threat_penalty(0.25), 2);
        assert_eq!(threat_penalty(0.60), 5);
        assert_eq!(threat_penalty(0.90), 10);
        // Asymmetric arms: 1 -> 2 (threatened) -> 5 is two
        // jumps; the clean arm 1 -> 3 -> 4 -> 5 is three.
        let nodes: Vec<SystemNode> = (1..=5)
            .map(|id| SystemNode {
                system_id: id,
                name: format!("Sys{id}"),
                security: Some(0.9),
                wormhole_class: None,
            })
            .collect();
        let edges = vec![
            RouterEdge::stargate(1, 2),
            RouterEdge::stargate(2, 5),
            RouterEdge::stargate(1, 3),
            RouterEdge::stargate(3, 4),
            RouterEdge::stargate(4, 5),
        ];
        let route = |score: f32| {
            let threats: HashMap<i64, f32> = [(2, score)].into_iter().collect();
            find_route_with_threats(
                &nodes,
                &edges,
                1,
                5,
                RouteMode::Shortest,
                None,
                NOW,
                &threats,
                true,
            )
            .unwrap()
            .system_ids
        };
        // 2% Fading: ignored entirely, short arm stands.
        assert_eq!(route(0.02), vec![1, 2, 5]);
        // Watch band (2 jump-equivalents) makes the clean
        // 3-jump arm cheaper than 2 + 2 effective.
        assert_eq!(route(0.30), vec![1, 3, 4, 5]);
    }
}

#[cfg(test)]
mod intel_privacy {

    use super::intel_fusion::tests::{fixture_graph, parser, NOW};
    use super::intel_fusion::*;
    use crate::config::EveConfig;
    use crate::daemon::{LogEvent, LogEventKind, LogSource};

    #[test]
    fn raw_chat_line_and_speaker_never_persist_in_state() {
        let raw = "Ahbazon Machariel secret-fleet-password on the hykkota gate";
        let event = LogEvent {
            source: LogSource::ChatLog,
            kind: LogEventKind::Chat,
            timestamp: None,
            listener: Some("Listener Name".to_string()),
            channel: Some("Corp Intel".to_string()),
            speaker: Some("Secret Pilot Name".to_string()),
            body: raw.to_string(),
        };
        let mut state = IntelState::default();
        let report = parser().parse_event(&event, NOW).expect("parses");
        state.ingest(report);
        let debug = format!("{state:?}");
        for forbidden in [
            "secret-fleet-password",
            "Secret Pilot Name",
            "Listener Name",
            raw,
        ] {
            assert!(
                !debug.contains(forbidden),
                "intel state leaked `{forbidden}` into Debug output"
            );
        }
        // Only derived names survive.
        assert!(debug.contains("Ahbazon") && debug.contains("Machariel"));
        let feed_debug = format!("{:?}", state.feed(NOW));
        assert!(!feed_debug.contains("secret-fleet-password"));
    }

    struct CountingTransport {
        calls: std::sync::atomic::AtomicUsize,
        seen_urls: std::sync::Mutex<Vec<String>>,
        seen_agents: std::sync::Mutex<Vec<String>>,
    }

    impl KillsTransport for CountingTransport {
        async fn get(&self, url: &str, user_agent: &str) -> Result<KillsResponse, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.seen_urls.lock().unwrap().push(url.to_string());
            self.seen_agents
                .lock()
                .unwrap()
                .push(user_agent.to_string());
            Ok(KillsResponse {
                body: r#"[{"system_id":30005196,"ship_kills":14,"npc_kills":2,"pod_kills":3},
                    {"system_id":30000142,"ship_kills":1,"npc_kills":0,"pod_kills":0}]"#
                    .to_string(),
                expires_unix: Some(1_800_003_600),
            })
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn kills_lookup_is_rate_limited_and_carries_no_chat() {
        // The production spawn and this test run the
        // same fetch_system_kills + KillsRateLimit
        // (#647 repair).
        let transport = CountingTransport {
            calls: std::sync::atomic::AtomicUsize::new(0),
            seen_urls: Default::default(),
            seen_agents: Default::default(),
        };
        let mut limit = KillsRateLimit::default();
        assert!(limit.may_fetch(false, false, NOW));
        let generation = limit.begin_fetch(NOW);
        let (kills, expires) = block_on(fetch_system_kills(&transport)).expect("first fetch");
        assert_eq!(kills.len(), 2);
        assert_eq!(expires, Some(1_800_003_600));
        assert!(limit.is_current(generation));
        limit.expires_unix = expires;
        // Inside the 60s floor: no fetch.
        assert!(!limit.may_fetch(false, false, NOW + 30));
        // Past 60s but before Expires: still no fetch.
        assert!(!limit.may_fetch(false, false, NOW + 120));
        // At Expires the lookup runs again.
        assert!(limit.may_fetch(false, false, 1_800_003_600));
        let second_generation = limit.begin_fetch(1_800_003_600);
        assert!(!limit.is_current(generation), "stale landing must drop");
        assert!(limit.is_current(second_generation));
        block_on(fetch_system_kills(&transport)).expect("second fetch");
        assert_eq!(transport.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        for url in transport.seen_urls.lock().unwrap().iter() {
            assert!(url.contains("/universe/system_kills/"), "url: {url}");
            assert!(
                !url.contains("30005196"),
                "no system id, let alone chat text: {url}"
            );
        }
        for agent in transport.seen_agents.lock().unwrap().iter() {
            assert_eq!(agent, EveConfig::USER_AGENT);
            assert!(agent.starts_with("Vardis/"));
        }
        assert!(
            !may_fetch_kills(true, false, None, None, NOW),
            "demo never fetches"
        );
        assert!(
            !may_fetch_kills(false, true, None, None, NOW),
            "single flight"
        );
        assert!(may_fetch_kills(false, false, None, None, NOW));
        assert_eq!(
            parse_http_expires("Sun, 29 Nov 2026 02:41:28 GMT"),
            Some(1_795_920_088)
        );
        assert_eq!(parse_http_expires("not a date"), None);
        assert!(parse_system_kills("not json").is_err());
        assert!(parse_system_kills("[]").expect("empty ok").is_empty());
    }

    #[test]
    fn kills_snapshots_become_derived_feed_records() {
        let graph = fixture_graph();
        let mut state = IntelState::default();
        let kills = parse_system_kills(
            r#"[{"system_id":30005196,"ship_kills":14,"npc_kills":2,"pod_kills":3},
                {"system_id":30000142,"ship_kills":1,"npc_kills":0,"pod_kills":0},
                {"system_id":39999999,"ship_kills":99,"npc_kills":0,"pod_kills":0}]"#,
        )
        .expect("kills fixture");
        state.apply_kills(&kills, &graph, NOW);
        // Replaceable snapshot (#647 repair): the chat
        // ring stays EMPTY, the snapshot holds Ahbazon
        // only (Jita 1 kill untracked, unknown id out),
        // and re-applying the identical hourly snapshot
        // changes nothing — no stack, no eviction.
        assert!(state.reports().is_empty());
        assert_eq!(state.kills_snapshot_len(), 1);
        let once = state.score(30_005_196, NOW);
        assert!(once > 0.0);
        for _ in 0..4 {
            state.apply_kills(&kills, &graph, NOW);
        }
        assert_eq!(
            state.score(30_005_196, NOW),
            once,
            "identical polls must not stack"
        );
        assert!(state.reports().is_empty());
        assert_eq!(state.kills_snapshot_len(), 1);
        let feed = state.feed(NOW);
        assert_eq!(feed.len(), 1);
        assert_eq!(feed[0].report.system_name, "Ahbazon");
        assert_eq!(feed[0].report.source, IntelSource::SystemKills);
        assert_eq!(feed[0].report.hostile_count, Some(14));
        // Zero-ship-kill rows never re-raise, even tracked.
        let zero = parse_system_kills(
            r#"[{"system_id":30005196,"ship_kills":0,"npc_kills":40,"pod_kills":0}]"#,
        )
        .expect("zero kills fixture");
        state.apply_kills(&zero, &graph, NOW + 60);
        assert_eq!(state.kills_snapshot_len(), 0);
        assert_eq!(state.score(30_005_196, NOW + 60), 0.0);
        state.seed_demo(NOW);
        assert!(state.feed(NOW).len() >= 3, "demo seed feeds");
        assert!(state.channels().contains(&"Demo Intel".to_string()));
    }
}
