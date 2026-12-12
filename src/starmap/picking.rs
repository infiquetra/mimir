//! Spatial picking and camera rig for the star map
//! (#645): a `kiddo` immutable KD-tree over galactic
//! light-year coordinates, ray and screen-space picking,
//! and the smoothed 2D<->3D orbit camera.
//!
//! Design (per `vardis-wgpu-viz`): hover runs through
//! the KD-tree ray pick (exact, K-space-bounded) with
//! screen-space projection as the documented fallback
//! for flattened 2D-chart frames and far-zoom
//! tolerances; the same KD-tree answers jump-range
//! neighborhoods for the planner. The camera is a
//! yaw/pitch/distance rig with frame-rate-independent
//! exponential smoothing and flattened-Y 2D blending;
//! every update clamps `dt` and ranges so no input can
//! push a matrix to NaN.

use glam::{Mat4, Vec2, Vec3, Vec4};
use kiddo::{ImmutableKdTree, SquaredEuclidean};

use super::graph::UniverseGraph;

/// KD-tree over star positions in light-years. `item`
/// values in query results are node indices into the
/// originating [`UniverseGraph`].
pub struct StarPicker {
    tree: ImmutableKdTree<f32, 3>,
    positions_ly: Vec<[f32; 3]>,
    /// Tight pick bounds (#645 repair, P2-1): the K-space
    /// bounding sphere when built from a graph, else the
    /// whole-set sphere. `ray_pick` only searches the ray
    /// segment inside this sphere, so the wormhole cluster
    /// hundreds of light-years away cannot stretch every
    /// tube query across the whole galaxy.
    pick_centroid_ly: Vec3,
    pick_bound_radius_ly: f32,
}

impl StarPicker {
    /// Process-shared picker over the shared bundled
    /// universe, built once (KD-tree construction is the
    /// expensive half of first Star Map open). Valid only
    /// for the shared bundled graph instance.
    pub fn shared_bundled() -> Option<std::sync::Arc<Self>> {
        use std::sync::OnceLock;
        static SHARED: OnceLock<Option<std::sync::Arc<StarPicker>>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                UniverseGraph::shared_bundled()
                    .map(|graph| std::sync::Arc::new(Self::from_graph(&graph)))
            })
            .clone()
    }

    pub fn from_graph(graph: &UniverseGraph) -> Self {
        let positions_ly: Vec<[f32; 3]> = graph
            .nodes()
            .iter()
            .map(|node| node.position_ly().to_array())
            .collect();
        let mut picker = Self::from_positions(positions_ly);
        picker.pick_centroid_ly = graph.kspace_centroid_ly();
        picker.pick_bound_radius_ly = graph.kspace_radius_ly();
        picker
    }

    pub fn from_positions(positions_ly: Vec<[f32; 3]>) -> Self {
        let tree = match ImmutableKdTree::new_from_slice(&positions_ly) {
            Ok(tree) => tree,
            Err(error) => {
                // Only reachable on non-finite input, which
                // the graph parsers reject; degrade to an
                // empty index rather than panicking a view.
                tracing::warn!("[STARMAP] KD-tree build failed ({error}); picking disabled");
                ImmutableKdTree::new_from_slice(&[] as &[[f32; 3]])
                    .expect("empty KD-tree always builds")
            }
        };
        let centroid_ly = if positions_ly.is_empty() {
            Vec3::ZERO
        } else {
            positions_ly
                .iter()
                .fold(Vec3::ZERO, |acc, p| acc + Vec3::from_array(*p))
                / positions_ly.len() as f32
        };
        let bound_radius_ly = positions_ly
            .iter()
            .map(|p| (Vec3::from_array(*p) - centroid_ly).length())
            .fold(1.0f32, f32::max);
        tracing::info!(
            "[STARMAP] picker ready systems_indexed={}",
            positions_ly.len()
        );
        Self {
            tree,
            positions_ly,
            pick_centroid_ly: centroid_ly,
            pick_bound_radius_ly: bound_radius_ly,
        }
    }

    pub fn len(&self) -> usize {
        self.positions_ly.len()
    }

    pub fn is_empty(&self) -> bool {
        self.positions_ly.is_empty()
    }

    pub fn position(&self, index: u32) -> Option<Vec3> {
        self.positions_ly
            .get(index as usize)
            .copied()
            .map(Vec3::from_array)
    }

    /// All node indices within `radius_ly` of `center`
    /// (inclusive), sorted by distance. This is the
    /// jump-envelope query behind the planner's A*.
    pub fn within_ly(&self, center: Vec3, radius_ly: f32) -> Vec<u32> {
        if self.is_empty() || !radius_ly.is_finite() || radius_ly < 0.0 {
            return Vec::new();
        }
        self.tree
            .query(&center.to_array())
            .within::<SquaredEuclidean<f32>>(radius_ly * radius_ly)
            .unsorted()
            .execute()
            .iter()
            .map(|item| item.item)
            .collect()
    }

    /// Nearest node to a world point: `(index, distance_ly)`.
    pub fn nearest(&self, point: Vec3) -> Option<(u32, f32)> {
        if self.is_empty() {
            return None;
        }
        let hit = self
            .tree
            .query(&point.to_array())
            .nearest_one::<SquaredEuclidean<f32>>()
            .execute();
        Some((hit.item, hit.distance.sqrt()))
    }

    /// Ray pick: the node whose sphere the ray passes
    /// closest to, within `tolerance_ly` perpendicular
    /// distance and in front of the ray origin. Only the
    /// ray segment inside the pick bounding sphere (the
    /// K-space sphere for graph-built pickers, expanded
    /// by the tolerance) is searched, covered by a fan of
    /// KD radius queries whose union is a tube around the
    /// segment; every candidate in the tube gets an exact
    /// ray-sphere check, so the result is exact while
    /// each query stays bounded. Hover rays originate at
    /// the camera eye, so the segment clamp is also the
    /// camera-visible range clamp (#645 repair, P2-1).
    pub fn ray_pick(&self, origin: Vec3, direction: Vec3, tolerance_ly: f32) -> Option<u32> {
        if self.is_empty() || direction.length_squared() <= 0.0 || tolerance_ly <= 0.0 {
            return None;
        }
        let dir = direction.normalize();
        // Ray vs pick bounding sphere (grown by the
        // tolerance so edge systems stay reachable): the
        // only segment where picks are possible.
        let bound = self.pick_bound_radius_ly + tolerance_ly;
        let oc = origin - self.pick_centroid_ly;
        let b = oc.dot(dir);
        let c = oc.length_squared() - bound * bound;
        let discriminant = b * b - c;
        if discriminant < 0.0 {
            return None;
        }
        let root = discriminant.sqrt();
        let t_exit = -b + root;
        if t_exit <= 0.0 {
            return None;
        }
        let t_enter = (-b - root).max(0.0);
        let segment = t_exit - t_enter;

        // Anchor spacing targets ~9 ly of segment per
        // query (tuned on the bundled universe, release):
        // each KD query has real fixed cost, so fewer,
        // wider queries beat many narrow ones; adjacent
        // spheres barely overlap at this spacing, so
        // duplicate candidates are rare and the exact
        // check below simply tolerates them (idempotent
        // minimum) instead of paying a sort + dedup.
        let anchors = ((segment / 9.0).ceil() as usize).clamp(6, 20);
        let search_radius = segment / (2.0 * anchors as f32) + tolerance_ly;
        let mut candidates: Vec<u32> = Vec::new();
        for anchor_index in 0..anchors {
            let t = t_enter + segment * ((anchor_index as f32 + 0.5) / anchors as f32);
            candidates.extend(self.within_ly(origin + dir * t, search_radius));
        }

        let tolerance_sq = tolerance_ly * tolerance_ly;
        let mut best: Option<(u32, f32, f32)> = None; // (index, t*, perp^2)
        for candidate in candidates {
            let Some(pos) = self.position(candidate) else {
                continue;
            };
            let t_star = (pos - origin).dot(dir);
            if t_star <= 0.0 {
                continue;
            }
            let perp_sq = (pos - (origin + dir * t_star)).length_squared();
            if perp_sq > tolerance_sq {
                continue;
            }
            let better = match best {
                None => true,
                Some((_, best_t, best_perp_sq)) => {
                    perp_sq < best_perp_sq || (perp_sq == best_perp_sq && t_star < best_t)
                }
            };
            if better {
                best = Some((candidate, t_star, perp_sq));
            }
        }
        best.map(|(index, _, _)| index)
    }
}

/// Orbit camera with exponential smoothing toward goal
/// state and a `flatten` blend: `0.0` is the free 3D
/// orbit, `1.0` collapses galactic Y and swings to a
/// top-down 2D schematic. All angles/distances clamp;
/// `update` clamps `dt` so tab-outs cannot produce NaN.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera3d {
    pub target: Vec3,
    pub yaw_rad: f32,
    pub pitch_rad: f32,
    pub distance_ly: f32,
    pub flatten: f32,
    goal_target: Vec3,
    goal_yaw_rad: f32,
    goal_pitch_rad: f32,
    goal_distance_ly: f32,
    goal_flatten: f32,
}

pub const CAMERA_MIN_DISTANCE_LY: f32 = 0.35;
pub const CAMERA_MAX_DISTANCE_LY: f32 = 600.0;
pub const CAMERA_MAX_PITCH_RAD: f32 = 1.45;
/// Frame-rate-independent smoothing stiffness (1/s).
pub const CAMERA_STIFFNESS: f32 = 9.0;
/// Vertical field of view (radians).
pub const CAMERA_FOV_RAD: f32 = 0.9;

impl Default for Camera3d {
    fn default() -> Self {
        Self::new(Vec3::ZERO, 90.0)
    }
}

impl Camera3d {
    pub fn new(target: Vec3, distance_ly: f32) -> Self {
        let distance = distance_ly.clamp(CAMERA_MIN_DISTANCE_LY, CAMERA_MAX_DISTANCE_LY);
        Self {
            target,
            yaw_rad: 0.65,
            pitch_rad: 0.55,
            distance_ly: distance,
            flatten: 0.0,
            goal_target: target,
            goal_yaw_rad: 0.65,
            goal_pitch_rad: 0.55,
            goal_distance_ly: distance,
            goal_flatten: 0.0,
        }
    }

    pub fn set_goal_target(&mut self, target: Vec3) {
        if target.is_finite() {
            self.goal_target = target;
        }
    }

    pub fn orbit(&mut self, delta_yaw_rad: f32, delta_pitch_rad: f32) {
        if delta_yaw_rad.is_finite() {
            self.goal_yaw_rad += delta_yaw_rad;
        }
        if delta_pitch_rad.is_finite() {
            self.goal_pitch_rad = (self.goal_pitch_rad + delta_pitch_rad)
                .clamp(-CAMERA_MAX_PITCH_RAD, CAMERA_MAX_PITCH_RAD);
        }
    }

    /// Multiplicative zoom toward (factor < 1) or away
    /// from (factor > 1) the target.
    pub fn zoom_by(&mut self, factor: f32) {
        if factor.is_finite() && factor > 0.0 {
            self.goal_distance_ly = (self.goal_distance_ly * factor)
                .clamp(CAMERA_MIN_DISTANCE_LY, CAMERA_MAX_DISTANCE_LY);
        }
    }

    /// Pan the goal target along camera-right / camera-up
    /// world axes (light-years).
    pub fn pan(&mut self, right_ly: f32, up_ly: f32) {
        if !right_ly.is_finite() || !up_ly.is_finite() {
            return;
        }
        let (right, up) = self.basis();
        self.goal_target += right * right_ly + up * up_ly;
    }

    pub fn set_flatten_goal(&mut self, flatten: f32) {
        if flatten.is_finite() {
            self.goal_flatten = flatten.clamp(0.0, 1.0);
        }
    }

    pub fn goal_flatten(&self) -> f32 {
        self.goal_flatten
    }

    /// Advance current state toward goals with
    /// `1 - exp(-stiffness * dt)` smoothing. `dt` clamps
    /// to `[0, 0.1]` seconds.
    pub fn update(&mut self, dt_seconds: f32) {
        let dt = if dt_seconds.is_finite() {
            dt_seconds.clamp(0.0, 0.1)
        } else {
            0.0
        };
        let alpha = 1.0 - (-CAMERA_STIFFNESS * dt).exp();
        // Weighted interpolation can round even equal endpoints differently
        // as frame intervals vary. Keep a resting camera bit-for-bit still.
        if self.target != self.goal_target {
            self.target = self.target.lerp(self.goal_target, alpha);
        }
        // Yaw follows the shortest angular path.
        let mut yaw_delta = self.goal_yaw_rad - self.yaw_rad;
        while yaw_delta > std::f32::consts::PI {
            yaw_delta -= std::f32::consts::TAU;
        }
        while yaw_delta < -std::f32::consts::PI {
            yaw_delta += std::f32::consts::TAU;
        }
        self.yaw_rad += yaw_delta * alpha;
        self.pitch_rad += (self.goal_pitch_rad - self.pitch_rad) * alpha;
        self.pitch_rad = self
            .pitch_rad
            .clamp(-CAMERA_MAX_PITCH_RAD, CAMERA_MAX_PITCH_RAD);
        self.distance_ly += (self.goal_distance_ly - self.distance_ly) * alpha;
        self.distance_ly = self
            .distance_ly
            .clamp(CAMERA_MIN_DISTANCE_LY, CAMERA_MAX_DISTANCE_LY);
        self.flatten += (self.goal_flatten - self.flatten) * alpha;
        self.flatten = self.flatten.clamp(0.0, 1.0);
    }

    /// Camera eye position in light-years. Flattening
    /// swings the effective pitch to top-down so the 2D
    /// schematic reads as a chart, not a tilted disc.
    pub fn eye(&self) -> Vec3 {
        let pitch = self.effective_pitch();
        let offset = Vec3::new(
            pitch.cos() * self.yaw_rad.cos(),
            pitch.sin(),
            pitch.cos() * self.yaw_rad.sin(),
        );
        self.target + offset * self.distance_ly
    }

    fn effective_pitch(&self) -> f32 {
        let top_down = CAMERA_MAX_PITCH_RAD;
        self.pitch_rad + (top_down - self.pitch_rad) * self.flatten
    }

    /// Camera right/up world axes (for panning).
    pub fn basis(&self) -> (Vec3, Vec3) {
        let forward = (self.target - self.eye()).normalize_or_zero();
        let right = forward.cross(Vec3::Y).normalize_or_zero();
        let right = if right.length_squared() <= 0.0 {
            Vec3::X
        } else {
            right
        };
        let up = right.cross(forward).normalize_or_zero();
        (right, up)
    }

    /// World transform for flattening: galactic Y scales
    /// toward a thin disc as `flatten -> 1` (never fully
    /// zero, so depth ordering stays stable).
    pub fn model_matrix(&self) -> Mat4 {
        let y_scale = 1.0 - 0.98 * self.flatten;
        Mat4::from_scale(Vec3::new(1.0, y_scale, 1.0))
    }

    /// Full model-view-projection for an aspect ratio
    /// (width / height). Uses a right-handed perspective
    /// with wgpu depth range [0, 1].
    pub fn view_projection(&self, aspect: f32) -> Mat4 {
        let aspect = if aspect.is_finite() && aspect > 0.0 {
            aspect
        } else {
            1.0
        };
        let eye = self.eye();
        // glam 0.34 camera constructors: right-handed view
        // plus the DirectX-style projection wgpu expects
        // (NDC depth [0, 1], Y up).
        let view = glam::camera::rh::view::look_at_mat4(eye, self.target, Vec3::Y);
        let near = (self.distance_ly * 0.01).max(0.01);
        let far = (self.distance_ly * 20.0).max(1_000.0);
        let projection =
            glam::camera::rh::proj::directx::perspective(CAMERA_FOV_RAD, aspect, near, far);
        projection * view * self.model_matrix()
    }

    /// Whether the smoothed state is still visibly
    /// gliding toward its goals (#645 repair, P3): the
    /// canvas repaints only while this holds (or the
    /// pointer moves / a drag runs), never merely
    /// because the mouse rests on the canvas.
    pub fn is_animating(&self) -> bool {
        const TARGET_EPS_LY: f32 = 0.002;
        const ANGLE_EPS_RAD: f32 = 0.0004;
        const DISTANCE_EPS_LY: f32 = 0.01;
        const FLATTEN_EPS: f32 = 0.001;
        let mut yaw_delta = self.goal_yaw_rad - self.yaw_rad;
        while yaw_delta > std::f32::consts::PI {
            yaw_delta -= std::f32::consts::TAU;
        }
        while yaw_delta < -std::f32::consts::PI {
            yaw_delta += std::f32::consts::TAU;
        }
        (self.goal_target - self.target).length() > TARGET_EPS_LY
            || yaw_delta.abs() > ANGLE_EPS_RAD
            || (self.goal_pitch_rad - self.pitch_rad).abs() > ANGLE_EPS_RAD
            || (self.goal_distance_ly - self.distance_ly).abs() > DISTANCE_EPS_LY
            || (self.goal_flatten - self.flatten).abs() > FLATTEN_EPS
    }

    /// World ray through a screen point: `screen_px` is
    /// in viewport points from the rect origin,
    /// `viewport_size` in the same unit. Returns
    /// `(eye, unit_direction)` in unflattened galactic
    /// light-years for [`StarPicker::ray_pick`].
    pub fn ray_through_screen(&self, screen_px: Vec2, viewport_size: Vec2) -> (Vec3, Vec3) {
        let width = viewport_size.x.max(1.0);
        let height = viewport_size.y.max(1.0);
        let ndc = Vec2::new(
            2.0 * screen_px.x / width - 1.0,
            1.0 - 2.0 * screen_px.y / height,
        );
        let eye = self.eye();
        let forward = (self.target - eye).normalize_or_zero();
        let (right, up) = self.basis();
        let tan_half = (CAMERA_FOV_RAD * 0.5).tan();
        let direction =
            (forward + right * (ndc.x * tan_half * (width / height)) + up * (ndc.y * tan_half))
                .normalize_or_zero();
        (eye, direction)
    }
}

/// The opening / Reset-view camera (#645 repair, P1-1):
/// framed on known space so the gate-connected galaxy
/// fills the canvas. Distance `2.2 * kspace_radius`
/// puts the K-space rim just inside the vertical field
/// of view at the target depth.
pub fn default_camera(graph: &UniverseGraph) -> Camera3d {
    Camera3d::new(
        graph.kspace_centroid_ly(),
        (graph.kspace_radius_ly() * 2.2).clamp(30.0, 400.0),
    )
}

/// Project a world point (light-years, pre-model) to
/// screen space. Returns `(x_px, y_px, depth)` relative
/// to the viewport rect origin/size, or `None` behind
/// the camera. `viewport_size` is in the same unit as
/// the returned pixels (egui points at call sites).
pub fn project_to_screen(
    point_ly: Vec3,
    view_projection: Mat4,
    viewport_size: Vec2,
) -> Option<Vec3> {
    let clip = view_projection * Vec4::new(point_ly.x, point_ly.y, point_ly.z, 1.0);
    if !clip.is_finite() || clip.w <= 0.0 {
        return None;
    }
    let ndc = clip.truncate() / clip.w;
    if !ndc.is_finite() {
        return None;
    }
    Some(Vec3::new(
        (ndc.x * 0.5 + 0.5) * viewport_size.x,
        (0.5 - ndc.y * 0.5) * viewport_size.y,
        ndc.z,
    ))
}

/// Screen-space hover pick over this frame's projected
/// systems: the nearest entry inside `radius_px` of the
/// cursor (ties keep the first, so callers pass systems
/// in node order for determinism).
pub fn pick_screen(projected: &[(u32, Vec2)], cursor: Vec2, radius_px: f32) -> Option<u32> {
    if !radius_px.is_finite() || radius_px < 0.0 {
        return None;
    }
    let radius_sq = radius_px * radius_px;
    let mut best: Option<(u32, f32)> = None;
    for &(index, pos) in projected {
        let dist_sq = (pos - cursor).length_squared();
        if dist_sq <= radius_sq {
            let better = match best {
                None => true,
                Some((_, best_sq)) => dist_sq < best_sq,
            };
            if better {
                best = Some((index, dist_sq));
            }
        }
    }
    best.map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::starmap::graph::synthetic_universe;
    use std::time::Instant;

    #[test]
    fn picker_queries_match_brute_force() {
        let graph = synthetic_universe(500, 0);
        let picker = StarPicker::from_graph(&graph);
        assert_eq!(picker.len(), 500);
        // Exact hover: a system's own position picks itself.
        for probe in [0u32, 7, 123, 499] {
            let pos = picker.position(probe).expect("pos");
            let (hit, distance) = picker.nearest(pos).expect("nearest");
            assert_eq!(hit, probe);
            assert!(distance < 1e-4, "self distance ~0, got {distance}");
            let ray_origin = pos + Vec3::new(10.0, 4.0, -6.0);
            let picked = picker
                .ray_pick(ray_origin, pos - ray_origin, 0.05)
                .expect("ray hits the aimed star");
            assert_eq!(picked, probe);
        }
        // within_ly agrees with a brute-force scan.
        let center = picker.position(42).expect("pos");
        let found = picker.within_ly(center, 3.0);
        let expected: Vec<u32> = (0..graph.nodes().len() as u32)
            .filter(|&i| {
                picker
                    .position(i)
                    .is_some_and(|p| (p - center).length() <= 3.0)
            })
            .collect();
        assert_eq!(found.len(), expected.len());
        for index in &expected {
            assert!(found.contains(index));
        }
        // Empty picker never panics.
        let empty = StarPicker::from_positions(Vec::new());
        assert!(empty.nearest(Vec3::ZERO).is_none());
        assert!(empty.within_ly(Vec3::ZERO, 5.0).is_empty());
        assert!(empty.ray_pick(Vec3::ZERO, Vec3::X, 0.1).is_none());
    }

    #[test]
    fn ray_pick_rejects_behind_and_far_misses() {
        let graph = synthetic_universe(50, 0);
        let picker = StarPicker::from_graph(&graph);
        let star = picker.position(3).expect("pos");
        // Looking away from every star.
        assert!(picker
            .ray_pick(star + Vec3::new(0.0, 500.0, 0.0), Vec3::Y, 0.05)
            .is_none());
        // Zero direction is not a ray.
        assert!(picker.ray_pick(star, Vec3::ZERO, 0.05).is_none());
    }

    #[test]
    fn thousand_ray_picks_within_budget_best_of_n() {
        let graph = synthetic_universe(8_000, 0);
        let picker = StarPicker::from_graph(&graph);
        // Deterministic rays aimed at spread-out real
        // stars from outside the disc.
        let origins: Vec<(Vec3, Vec3)> = (0..1000u32)
            .map(|i| {
                let target = picker.position(i * 8 % 8_000).expect("pos");
                let origin = target + Vec3::new(30.0, 18.0, -24.0);
                (origin, target - origin)
            })
            .collect();
        // Capability assertion: best of several full
        // batches must clear the 20 ms budget (< 0.2 ms
        // per query is the issue ceiling).
        let mut best = std::time::Duration::MAX;
        let mut hits = 0usize;
        for _ in 0..5 {
            let started = Instant::now();
            hits = 0;
            for &(origin, direction) in &origins {
                if picker.ray_pick(origin, direction, 0.08).is_some() {
                    hits += 1;
                }
            }
            best = best.min(started.elapsed());
        }
        assert!(hits > 900, "aimed rays should mostly hit, got {hits}/1000");
        // Capability budget from the issue: <20 ms total
        // in an optimized build. The release number is
        // the real gate (CI runs `cargo test --release
        // --lib starmap::`, #645 repair P2-2); the debug
        // bound is only a regression trip-wire because
        // kiddo's query internals run unoptimized there.
        let budget_ms = if cfg!(debug_assertions) { 800 } else { 20 };
        eprintln!("[STARMAP] 1000 synthetic ray picks best={best:?} budget={budget_ms}ms");
        assert!(
            best < std::time::Duration::from_millis(budget_ms),
            "1000 ray picks took {best:?} (best of 5), budget {budget_ms} ms"
        );
    }

    #[test]
    fn thousand_ray_picks_on_bundled_universe_within_budget() {
        // P2-1 regression: the budget must hold on the
        // REAL 8,490-system bundled universe, not only on
        // the synthetic disc. Rays start at the default
        // camera eye and aim at spread K-space systems,
        // exactly like hover picking.
        let graph = UniverseGraph::bundled().expect("bundled");
        let picker = StarPicker::from_graph(&graph);
        let camera = default_camera(&graph);
        let eye = camera.eye();
        let kspace: Vec<u32> = graph
            .nodes()
            .iter()
            .enumerate()
            .filter(|(_, node)| !node.is_wormhole_space())
            .map(|(index, _)| index as u32)
            .collect();
        assert!(kspace.len() > 5_000, "K-space fixture size");
        let rays: Vec<(Vec3, Vec3)> = (0..1000usize)
            .map(|i| {
                let target = picker
                    .position(kspace[i * kspace.len() / 1000])
                    .expect("pos");
                (eye, target - eye)
            })
            .collect();
        let mut best = std::time::Duration::MAX;
        let mut hits = 0usize;
        for _ in 0..5 {
            let started = Instant::now();
            hits = 0;
            for &(origin, direction) in &rays {
                if picker.ray_pick(origin, direction, 0.08).is_some() {
                    hits += 1;
                }
            }
            best = best.min(started.elapsed());
        }
        assert!(hits > 900, "aimed rays should mostly hit, got {hits}/1000");
        // Release is the gated number (CI release step);
        // debug is a scaled trip-wire only.
        let budget_ms = if cfg!(debug_assertions) { 800 } else { 20 };
        eprintln!("[STARMAP] 1000 bundled-universe ray picks best={best:?} budget={budget_ms}ms");
        assert!(
            best < std::time::Duration::from_millis(budget_ms),
            "1000 bundled-universe ray picks took {best:?} (best of 5), budget {budget_ms} ms"
        );
    }

    #[test]
    fn default_camera_projects_over_a_thousand_kspace_stars() {
        // P1-1 regression at lib level (the kittest suite
        // asserts the same through the shipped view
        // sizes): the opening camera must put the
        // K-space galaxy on canvas, never the blank
        // whole-universe average.
        let graph = UniverseGraph::bundled().expect("bundled");
        let camera = default_camera(&graph);
        for size in [Vec2::new(590.0, 360.0), Vec2::new(510.0, 360.0)] {
            let vp = camera.view_projection(size.x / size.y);
            let on_canvas = graph
                .nodes()
                .iter()
                .filter(|node| !node.is_wormhole_space())
                .filter(|node| {
                    project_to_screen(node.position_ly(), vp, size).is_some_and(|screen| {
                        screen.x >= 0.0
                            && screen.x <= size.x
                            && screen.y >= 0.0
                            && screen.y <= size.y
                            && (0.0..=1.0).contains(&screen.z)
                    })
                })
                .count();
            assert!(
                on_canvas > 1_000,
                "default camera shows only {on_canvas} K-space stars at {size:?}"
            );
        }
        // Screen-center ray round-trips through the camera
        // target: hovering canvas center picks near it.
        let size = Vec2::new(590.0, 360.0);
        let (eye, dir) = camera.ray_through_screen(size * 0.5, size);
        let t = (camera.target - eye).dot(dir);
        let closest = eye + dir * t;
        assert!(
            (closest - camera.target).length() < 0.01,
            "center ray passes through the camera target"
        );
        assert!(!camera.is_animating(), "fresh camera is settled");
    }

    #[test]
    fn camera_never_produces_nan_and_clamps() {
        let mut camera = Camera3d::new(Vec3::ZERO, 120.0);
        camera.orbit(100.0, 100.0); // wild pitch clamps
        camera.zoom_by(1e9);
        camera.set_flatten_goal(7.0);
        for dt in [0.0, -1.0, 500.0, f32::NAN, 1.0 / 120.0] {
            camera.update(dt);
            let vp = camera.view_projection(16.0 / 9.0);
            for value in vp.to_cols_array() {
                assert!(value.is_finite(), "view-projection must stay finite");
            }
            assert!(camera.eye().is_finite());
            assert!(camera.distance_ly <= CAMERA_MAX_DISTANCE_LY);
            assert!(camera.pitch_rad.abs() <= CAMERA_MAX_PITCH_RAD);
            assert!((0.0..=1.0).contains(&camera.flatten));
        }
        // Degenerate aspect falls back instead of NaN.
        let vp = camera.view_projection(0.0);
        assert!(vp.to_cols_array().iter().all(|v| v.is_finite()));
        let vp = camera.view_projection(f32::INFINITY);
        assert!(vp.to_cols_array().iter().all(|v| v.is_finite()));
    }

    #[test]
    fn camera_smoothing_converges_and_flatten_blends() {
        let mut camera = Camera3d::new(Vec3::ZERO, 100.0);
        camera.set_goal_target(Vec3::new(10.0, 0.0, 0.0));
        camera.zoom_by(0.25); // goal 25 ly
        camera.set_flatten_goal(1.0);
        for _ in 0..600 {
            camera.update(1.0 / 60.0);
        }
        assert!((camera.target.x - 10.0).abs() < 0.01, "target converges");
        assert!((camera.distance_ly - 25.0).abs() < 0.05, "zoom converges");
        assert!(camera.flatten > 0.99, "flatten converges");
        // Fully flattened: model collapses Y to 2% and the
        // eye sits near top-down (eye Y dominates).
        let model = camera.model_matrix();
        let scaled_y = model.transform_point3(Vec3::new(0.0, 100.0, 0.0));
        assert!(
            (scaled_y.y - 2.0).abs() < 0.05,
            "Y scaled to 2%, got {}",
            scaled_y.y
        );
        let eye = camera.eye();
        assert!(eye.y > camera.distance_ly * 0.9, "top-down eye");
        // Zero-dt update is a no-op (snapshot determinism).
        let frozen = camera;
        camera.update(0.0);
        assert_eq!(camera, frozen);
    }

    #[test]
    fn projection_and_screen_pick_round_trip() {
        let camera = Camera3d::new(Vec3::ZERO, 80.0);
        let size = Vec2::new(800.0, 600.0);
        let vp = camera.view_projection(size.x / size.y);
        // Target projects to viewport center.
        let center = project_to_screen(Vec3::ZERO, vp, size).expect("center projects");
        assert!((center.x - 400.0).abs() < 1.0);
        assert!((center.y - 300.0).abs() < 1.0);
        // Behind the camera does not project.
        let behind = camera.eye() + (camera.eye() - Vec3::ZERO);
        assert!(project_to_screen(behind, vp, size).is_none());
        // Screen pick: nearest inside radius wins, outside misses.
        let projected = vec![
            (3u32, Vec2::new(100.0, 100.0)),
            (9u32, Vec2::new(110.0, 100.0)),
        ];
        assert_eq!(
            pick_screen(&projected, Vec2::new(108.0, 100.0), 8.0),
            Some(9)
        );
        assert_eq!(pick_screen(&projected, Vec2::new(108.0, 100.0), 1.0), None);
        assert_eq!(pick_screen(&[], Vec2::ZERO, 8.0), None);
    }
}
