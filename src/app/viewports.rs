//! Multi-viewport pop-out workspaces (#656): Fittings,
//! Combat AAR, Star Map, and Intel can detach from the
//! main window's `egui_tiles` tree into their own OS
//! windows via `ctx.show_viewport_deferred`, rendered by
//! the shell from the one shared `AppState` and portrait
//! cache (zero duplicate `rusqlite` connections or
//! `EsiClient` instances; the shell parks that shared
//! state into the deferred callback each frame).
//!
//! This module owns the pure, headless-testable half:
//! which views may pop out, the detach -> pop-out ->
//! close-to-redock state machine, the `[x, y, width,
//! height]` geometry records (`x`/`y` are the outer
//! window position, `width`/`height` the inner content
//! size - never the outer size, which includes the
//! title bar), monitor bounds clamping (an `x = -3200`
//! saved on an unplugged external display lands back
//! on the primary screen), and the versioned JSON
//! persistence shape. Clamping happens ONCE, when a
//! pop-out window is created; afterwards the shell
//! passes a stable builder built from that frozen
//! creation geometry so `ViewportBuilder::patch`
//! emits no size/position commands and the OS owns
//! live placement (including second monitors). Live
//! rectangles are still recorded every frame, but
//! only as the persistence source for saved JSON.
//! Geometry persists
//! through `app_settings` in live mode only; demo mode
//! neither reads nor writes it (AGENTS.md invariant 5),
//! mirroring `ui::tiles` layout persistence (#652).
//!
//! Detach flags and geometry are workspace (window
//! arrangement) state, exactly like the tiles layout:
//! they carry no character data, so character switches
//! deliberately keep pop-outs open over the newly
//! active character while every per-character payload
//! still clears beside the #641/#647 sites in
//! `state.rs`. Demo exit restores the persisted live
//! pop-out state wholesale beside the tiles layout.

use serde::{Deserialize, Serialize};

use crate::app::state::View;

/// The four workspaces that may pop out (#656), in rail
/// order. Every other view stays docked: detach calls
/// for them are refused, never silently honored.
pub const POPOUT_VIEWS: [View; 4] = [View::Fittings, View::CombatAar, View::StarMap, View::Intel];

/// Minimum pop-out inner width in points (issue #656).
pub const MIN_WIDTH: f32 = 640.0;
/// Minimum pop-out inner height in points (issue #656).
pub const MIN_HEIGHT: f32 = 480.0;
/// First-open pop-out size when nothing was saved.
pub const DEFAULT_WIDTH: f32 = 1024.0;
/// First-open pop-out size when nothing was saved.
pub const DEFAULT_HEIGHT: f32 = 720.0;
/// Top safe margin (points) kept below the macOS menu
/// bar when deriving clamp bounds from a reported
/// monitor size, so a clamped restore never lands
/// with its title bar hidden at `y = 0`.
pub const MENU_BAR_INSET: f32 = 28.0;

/// `app_settings` key for the versioned JSON document,
/// following the `tiles_layout` / `startup_view`
/// conventions in the shell.
pub const SETTINGS_KEY: &str = "viewport_popouts";

/// An unknown initial visibility must still produce the first frame. A hidden
/// root can have visible children, so eframe may still invoke its UI.
pub(crate) fn paint_root(root: &egui::ViewportInfo, in_tray: bool, hud_visible: bool) -> bool {
    !in_tray && (!hud_visible || root.visible() != Some(false))
}

const POPOUTS_VERSION: u32 = 1;

/// Whether `view` is one of the four pop-out workspaces.
pub fn is_popout_view(view: View) -> bool {
    POPOUT_VIEWS.contains(&view)
}

/// Stable deferred-viewport id for one pop-out view.
/// Distinct per view by construction (test-pinned).
pub fn viewport_id(view: View) -> egui::ViewportId {
    egui::ViewportId::from_hash_of(("vardis-popout", view.label()))
}

/// OS window title for one pop-out (resolved view label,
/// never an identifier).
pub fn window_title(view: View) -> String {
    format!("Vardis - {}", view.label())
}

/// One pop-out window rectangle, persisted as
/// `[x, y, width, height]` in screen points.
/// `x`/`y` are the OUTER window position (what
/// `with_position` consumes); `width`/`height` are
/// the INNER content size (what `with_inner_size`
/// consumes). Mixing the two frames up is the #656
/// repair bug: feeding an outer height back as an
/// inner size grows the window by one title-bar
/// height on every frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewportGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl ViewportGeometry {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn to_array(self) -> [f32; 4] {
        [self.x, self.y, self.width, self.height]
    }

    pub fn from_array(rect: [f32; 4]) -> Self {
        Self::new(rect[0], rect[1], rect[2], rect[3])
    }

    /// From a single egui rect (position and size in
    /// one frame). Live recording must prefer
    /// [`Self::from_live_rects`], which keeps the two
    /// frames separate; this stays for synthesized
    /// rects where no inner/outer distinction exists.
    pub fn from_rect(rect: egui::Rect) -> Self {
        Self::new(rect.min.x, rect.min.y, rect.width(), rect.height())
    }

    /// From the two rects egui reports for a live
    /// pop-out window: outer position from
    /// `outer_rect`, inner size from `inner_rect`.
    /// Falls back to whichever rect is present (some
    /// backends report only one; headless may report
    /// neither, which records nothing). The outer
    /// SIZE is never used when an inner rect exists,
    /// so decoration height can never feed back into
    /// `with_inner_size`.
    pub fn from_live_rects(
        outer_rect: Option<egui::Rect>,
        inner_rect: Option<egui::Rect>,
    ) -> Option<Self> {
        let position = outer_rect.or(inner_rect)?;
        let size = inner_rect.or(outer_rect)?;
        Some(Self::new(
            position.min.x,
            position.min.y,
            size.width(),
            size.height(),
        ))
    }

    /// First-open placement: each workspace cascades a
    /// little so two fresh pop-outs never stack exactly.
    pub fn default_for(view: View) -> Self {
        let step = POPOUT_VIEWS
            .iter()
            .position(|candidate| *candidate == view)
            .unwrap_or(0) as f32;
        Self::new(
            80.0 + step * 48.0,
            60.0 + step * 48.0,
            DEFAULT_WIDTH,
            DEFAULT_HEIGHT,
        )
    }

    /// Replace non-finite or non-positive parts with the
    /// first-open defaults and enforce the 640x480 floor
    /// (without any monitor knowledge yet). Monitor
    /// placement is [`bounds_clamping::clamp_geometry`].
    pub fn sanitized(self) -> Self {
        Self {
            x: if self.x.is_finite() { self.x } else { 80.0 },
            y: if self.y.is_finite() { self.y } else { 60.0 },
            width: if self.width.is_finite() && self.width > 0.0 {
                self.width.max(MIN_WIDTH)
            } else {
                DEFAULT_WIDTH
            },
            height: if self.height.is_finite() && self.height > 0.0 {
                self.height.max(MIN_HEIGHT)
            } else {
                DEFAULT_HEIGHT
            },
        }
    }
}

/// Clamp bounds derived from the root window's
/// monitor in screen points. Honest scope: egui
/// reports the ROOT viewport's `monitor_size` (the
/// monitor the main window sits on, full size,
/// assumed at the origin) - it does not report
/// per-monitor OS work areas, so this is not a true
/// "visible primary monitor" rectangle. A
/// [`MENU_BAR_INSET`] top margin keeps clamped
/// restores out from under the macOS menu bar; these
/// bounds are applied ONCE at window creation and
/// never re-imposed on a live window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl MonitorBounds {
    /// Used when the backend reports no monitor size
    /// (headless tests, embedded viewports): a plain
    /// 1920x1080 primary at the origin.
    pub const FALLBACK_PRIMARY: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
    };

    pub fn from_monitor_size(size: Option<egui::Vec2>) -> Self {
        match size {
            Some(size)
                if size.x.is_finite() && size.y.is_finite() && size.x > 0.0 && size.y > 0.0 =>
            {
                // Reserve the menu-bar strip at the top
                // so an initial clamped restore never
                // lands at y = 0 under the macOS menu
                // bar. Tiny monitors keep at least 1pt
                // of clamp height.
                Self {
                    x: 0.0,
                    y: MENU_BAR_INSET,
                    width: size.x,
                    height: (size.y - MENU_BAR_INSET).max(1.0),
                }
            }
            _ => Self::FALLBACK_PRIMARY,
        }
    }
}

/// Monitor bounds clamping for restored rectangles. A
/// saved pop-out on a since-unplugged external display
/// (`x = -3200`, far right, above the top edge) must
/// come back fully inside the visible primary screen
/// at no less than 640x480, shrinking to the monitor
/// itself when the monitor is smaller than that floor.
pub mod bounds_clamping {
    use super::{MonitorBounds, ViewportGeometry, MIN_HEIGHT, MIN_WIDTH};

    /// Sanitize `geometry`, then fit it fully inside
    /// `monitor`: size clamps to
    /// `[min(640, monitor width), monitor width]` (same
    /// for height with 480), and the origin clamps so
    /// the whole window is visible.
    pub fn clamp_geometry(geometry: ViewportGeometry, monitor: MonitorBounds) -> ViewportGeometry {
        let clean = geometry.sanitized();
        let width = clean
            .width
            .clamp(MIN_WIDTH.min(monitor.width), monitor.width.max(1.0));
        let height = clean
            .height
            .clamp(MIN_HEIGHT.min(monitor.height), monitor.height.max(1.0));
        let max_x = monitor.x + (monitor.width - width).max(0.0);
        let max_y = monitor.y + (monitor.height - height).max(0.0);
        ViewportGeometry::new(
            clean.x.clamp(monitor.x, max_x),
            clean.y.clamp(monitor.y, max_y),
            width,
            height,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::app::state::View;
        use crate::app::viewports::ViewportState;

        const PRIMARY: MonitorBounds = MonitorBounds::FALLBACK_PRIMARY;

        fn assert_inside(geometry: ViewportGeometry, monitor: MonitorBounds) {
            assert!(
                geometry.width >= MIN_WIDTH.min(monitor.width),
                "width floor"
            );
            assert!(
                geometry.height >= MIN_HEIGHT.min(monitor.height),
                "height floor"
            );
            assert!(geometry.x >= monitor.x, "left edge visible");
            assert!(geometry.y >= monitor.y, "top edge visible");
            assert!(
                geometry.x + geometry.width <= monitor.x + monitor.width + 0.01,
                "right edge visible"
            );
            assert!(
                geometry.y + geometry.height <= monitor.y + monitor.height + 0.01,
                "bottom edge visible"
            );
        }

        #[test]
        fn off_screen_x_minus_3200_clamps_onto_primary() {
            // Saved on an unplugged external display to
            // the left of the primary (issue #656).
            let clamped =
                clamp_geometry(ViewportGeometry::new(-3200.0, 100.0, 900.0, 600.0), PRIMARY);
            assert_eq!(clamped.x, PRIMARY.x);
            assert_eq!(clamped.y, 100.0, "in-bounds axis untouched");
            assert_inside(clamped, PRIMARY);
        }

        #[test]
        fn far_right_and_below_pull_back_inside() {
            let clamped =
                clamp_geometry(ViewportGeometry::new(5000.0, 4000.0, 800.0, 600.0), PRIMARY);
            assert_eq!(clamped.x + clamped.width, PRIMARY.width);
            assert_eq!(clamped.y + clamped.height, PRIMARY.height);
            assert_inside(clamped, PRIMARY);
        }

        #[test]
        fn minimum_640_by_480_is_enforced() {
            let clamped = clamp_geometry(ViewportGeometry::new(10.0, 10.0, 200.0, 120.0), PRIMARY);
            assert_eq!(clamped.width, MIN_WIDTH);
            assert_eq!(clamped.height, MIN_HEIGHT);
            assert_inside(clamped, PRIMARY);
        }

        #[test]
        fn oversize_window_shrinks_to_monitor() {
            let clamped =
                clamp_geometry(ViewportGeometry::new(-50.0, -20.0, 4000.0, 3000.0), PRIMARY);
            assert_eq!(clamped.width, PRIMARY.width);
            assert_eq!(clamped.height, PRIMARY.height);
            assert_eq!(clamped.x, PRIMARY.x);
            assert_eq!(clamped.y, PRIMARY.y);
        }

        #[test]
        fn monitor_smaller_than_minimum_fills_monitor() {
            let small = MonitorBounds {
                x: 0.0,
                y: 0.0,
                width: 500.0,
                height: 400.0,
            };
            let clamped =
                clamp_geometry(ViewportGeometry::new(-3200.0, 9999.0, 900.0, 900.0), small);
            assert_eq!(clamped, ViewportGeometry::new(0.0, 0.0, 500.0, 400.0));
            assert_inside(clamped, small);
        }

        #[test]
        fn non_finite_geometry_sanitizes_before_clamping() {
            let clamped = clamp_geometry(
                ViewportGeometry::new(f32::NAN, f32::INFINITY, f32::NAN, -5.0),
                PRIMARY,
            );
            assert!(clamped.x.is_finite() && clamped.y.is_finite());
            assert_inside(clamped, PRIMARY);
        }

        #[test]
        fn in_bounds_geometry_is_unchanged() {
            let saved = ViewportGeometry::new(120.0, 90.0, 900.0, 640.0);
            assert_eq!(clamp_geometry(saved, PRIMARY), saved);
        }

        #[test]
        fn json_round_trip_only_when_not_demo() {
            // Acceptance (#656): geometry JSON round-trips
            // in live mode and is never produced in demo.
            let mut state = ViewportState::default();
            assert!(state.detach(View::StarMap));
            state.record_geometry(
                View::StarMap,
                ViewportGeometry::new(-3200.0, 40.0, 900.0, 640.0),
            );
            assert!(
                state.persisted_json_for(true).is_none(),
                "demo mode writes zero geometry JSON"
            );
            let json = state
                .persisted_json_for(false)
                .expect("live mode persists geometry JSON");
            let restored = ViewportState::from_persisted_json(&json).expect("round-trip restores");
            assert!(restored.is_detached(View::StarMap));
            assert_eq!(
                restored.geometry(View::StarMap).to_array(),
                [-3200.0, 40.0, 900.0, 640.0],
                "recorded rectangle round-trips verbatim"
            );
            // Restore path clamps it back on screen.
            let restored_rect = restored.restored_geometry(View::StarMap, PRIMARY);
            assert_eq!(restored_rect.x, PRIMARY.x);
            assert_inside(restored_rect, PRIMARY);
        }
    }
}

pub use bounds_clamping::clamp_geometry;

/// Detach flags plus saved geometry for the four
/// pop-out workspaces. Lives in `AppState` so the
/// Settings toggles, the dock panes, and the pop-out
/// windows themselves all drive one state machine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ViewportState {
    detached: Vec<View>,
    saved: Vec<(View, ViewportGeometry)>,
    /// Frozen clamped geometry captured ONCE when a
    /// pop-out window is created (first
    /// [`Self::builder_for`] after detach or after a
    /// persisted-JSON restore). Runtime-only: never
    /// persisted, cleared on redock. Builders are
    /// always built from this snapshot, so live
    /// `saved` updates can never feed back into
    /// `ViewportBuilder::patch` as size/position
    /// commands (#656 repair P1-1/P1-2).
    creation: Vec<(View, ViewportGeometry)>,
}

impl ViewportState {
    pub fn is_detached(&self, view: View) -> bool {
        self.detached.contains(&view)
    }

    /// Currently popped-out views, in detach order.
    pub fn detached_views(&self) -> &[View] {
        &self.detached
    }

    /// Detach `view` into its own window. Returns
    /// `false` (no change) for docked-only views and
    /// for views already popped out.
    pub fn detach(&mut self, view: View) -> bool {
        if !is_popout_view(view) {
            tracing::warn!(
                "[UI] refusing pop-out for docked-only view {}",
                view.label()
            );
            return false;
        }
        if self.is_detached(view) {
            return false;
        }
        tracing::info!("[UI] pop-out detached view={}", view.label());
        // A fresh detach must re-freeze its creation
        // geometry from the then-current saved rect;
        // drop any stale snapshot from a prior pop-out.
        self.creation.retain(|(saved_view, _)| *saved_view != view);
        self.detached.push(view);
        true
    }

    /// Redock `view` into the main window tiles tree
    /// (the pop-out window close path lands here).
    /// Returns `false` when it was not detached.
    pub fn redock(&mut self, view: View) -> bool {
        let Some(index) = self.detached.iter().position(|v| *v == view) else {
            return false;
        };
        tracing::info!("[UI] pop-out redocked view={}", view.label());
        self.detached.remove(index);
        self.creation.retain(|(saved_view, _)| *saved_view != view);
        true
    }

    /// Settings-checkbox form of detach/redock; returns
    /// whether anything changed.
    pub fn set_detached(&mut self, view: View, detached: bool) -> bool {
        if detached {
            self.detach(view)
        } else {
            self.redock(view)
        }
    }

    /// Redock every pop-out; returns how many closed.
    pub fn redock_all(&mut self) -> usize {
        let count = self.detached.len();
        if count > 0 {
            tracing::info!("[UI] all pop-outs redocked count={count}");
            self.detached.clear();
            self.creation.clear();
        }
        count
    }

    /// Saved (sanitized) geometry for `view`, or its
    /// first-open default. Unclamped: use
    /// [`Self::restored_geometry`] when placing a window.
    pub fn geometry(&self, view: View) -> ViewportGeometry {
        self.saved
            .iter()
            .find(|(saved_view, _)| *saved_view == view)
            .map(|(_, geometry)| geometry.sanitized())
            .unwrap_or_else(|| ViewportGeometry::default_for(view))
    }

    /// Creation-time placement: saved rectangle
    /// clamped inside `monitor`. Used ONLY to freeze
    /// the creation geometry on first
    /// [`Self::builder_for`]; live windows are never
    /// re-clamped through this path.
    pub fn restored_geometry(&self, view: View, monitor: MonitorBounds) -> ViewportGeometry {
        clamp_geometry(self.geometry(view), monitor)
    }

    /// Frozen creation geometry for `view`, once its
    /// pop-out window has been built. `None` before
    /// the first [`Self::builder_for`] and after
    /// redock.
    pub fn creation_geometry(&self, view: View) -> Option<ViewportGeometry> {
        self.creation
            .iter()
            .find(|(created_view, _)| *created_view == view)
            .map(|(_, geometry)| *geometry)
    }

    /// Record a live window rectangle for
    /// PERSISTENCE ONLY (the shell feeds this from
    /// each pop-out's outer position + inner size via
    /// [`ViewportGeometry::from_live_rects`]). This
    /// deliberately never touches the frozen creation
    /// geometry: builders stay stable at steady state
    /// and the OS owns live placement, while the next
    /// detach/restore re-clamps from this saved rect
    /// once. Docked-only views are ignored.
    pub fn record_geometry(&mut self, view: View, geometry: ViewportGeometry) {
        if !is_popout_view(view) {
            return;
        }
        let clean = geometry.sanitized();
        if let Some(slot) = self
            .saved
            .iter_mut()
            .find(|(saved_view, _)| *saved_view == view)
        {
            slot.1 = clean;
        } else {
            self.saved.push((view, clean));
        }
    }

    /// Deferred window builder for one pop-out,
    /// STABLE across root frames. The first call after
    /// detach (or after a persisted restore) freezes
    /// the clamped creation geometry; every later call
    /// rebuilds the identical builder from that frozen
    /// rect, so eframe's `ViewportBuilder::patch`
    /// emits ZERO `InnerSize`/`OuterPosition` commands
    /// at steady state. Live drags/resizes update only
    /// the persisted `saved` rect (see
    /// [`Self::record_geometry`]) and are owned by the
    /// OS, including across second monitors.
    pub fn builder_for(&mut self, view: View, monitor: MonitorBounds) -> egui::ViewportBuilder {
        let rect = match self.creation_geometry(view) {
            Some(frozen) => frozen,
            None => {
                let frozen = self.restored_geometry(view, monitor);
                tracing::info!(
                    "[UI] pop-out creation geometry frozen view={} rect={:?}",
                    view.label(),
                    frozen.to_array()
                );
                self.creation.push((view, frozen));
                frozen
            }
        };
        tracing::debug!(
            "[UI] pop-out builder view={} rect={:?}",
            view.label(),
            rect.to_array()
        );
        egui::ViewportBuilder::default()
            .with_title(window_title(view))
            .with_position([rect.x, rect.y])
            .with_inner_size([rect.width, rect.height])
            .with_min_inner_size([MIN_WIDTH, MIN_HEIGHT])
            .with_clamp_size_to_monitor_size(true)
    }

    /// Serialize for `app_settings` storage. `None`
    /// only on a serde failure (treated as do-not-write).
    pub fn to_persisted_json(&self) -> Option<String> {
        serde_json::to_string(&PersistedViewports {
            version: POPOUTS_VERSION,
            detached: self.detached.clone(),
            geometry: self
                .saved
                .iter()
                .map(|(view, geometry)| (*view, geometry.to_array()))
                .collect(),
        })
        .ok()
    }

    /// The demo gate in one pure function: demo mode
    /// produces no JSON at all, so a demo session can
    /// never write geometry into live `vardis.db`.
    pub fn persisted_json_for(&self, demo: bool) -> Option<String> {
        if !should_persist(demo) {
            return None;
        }
        self.to_persisted_json()
    }

    /// Restore from persisted JSON. ANY error (corrupt
    /// JSON, wrong version, unknown view variant)
    /// returns `None` and the caller starts docked with
    /// first-open geometry. Docked-only views smuggled
    /// into the document are filtered out, duplicates
    /// collapse, and geometry is sanitized, so a hostile
    /// or stale document can never detach a view that
    /// has no pop-out.
    pub fn from_persisted_json(json: &str) -> Option<Self> {
        let persisted: PersistedViewports = serde_json::from_str(json).ok()?;
        if persisted.version != POPOUTS_VERSION {
            return None;
        }
        let mut state = Self::default();
        for (view, rect) in persisted.geometry {
            state.record_geometry(view, ViewportGeometry::from_array(rect));
        }
        for view in persisted.detached {
            state.detach(view);
        }
        Some(state)
    }
}

/// Pop-out persistence is live-only, like the tiles
/// layout (AGENTS.md invariant 5).
pub fn should_persist(demo: bool) -> bool {
    !demo
}

/// Deferred pop-out viewports repaint only on their
/// own events, so a background landing drained in the
/// root frame must explicitly wake each detached
/// pop-out (#656 repair P2-4). Pure mapping so the
/// shell's repaint fan-out is unit-testable: no
/// landing, no wakeups.
pub fn repaint_viewport_ids(detached: &[View], background_landed: bool) -> Vec<egui::ViewportId> {
    if !background_landed {
        return Vec::new();
    }
    detached.iter().map(|view| viewport_id(*view)).collect()
}

/// Versioned persistence document: detached set plus
/// one `[x, y, width, height]` per saved view.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedViewports {
    version: u32,
    detached: Vec<View>,
    geometry: Vec<(View, [f32; 4])>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popout_views_are_exactly_the_four_workspaces() {
        assert_eq!(
            POPOUT_VIEWS,
            [View::Fittings, View::CombatAar, View::StarMap, View::Intel]
        );
        for view in POPOUT_VIEWS {
            assert!(is_popout_view(view), "{} pops out", view.label());
        }
        for view in View::ALL {
            if !POPOUT_VIEWS.contains(&view) {
                assert!(!is_popout_view(view), "{} stays docked", view.label());
            }
        }
    }

    #[test]
    fn detach_popout_redock_transitions_for_all_four_workspaces() {
        for view in POPOUT_VIEWS {
            let mut state = ViewportState::default();
            assert!(!state.is_detached(view), "{} starts docked", view.label());
            assert!(state.detach(view), "{} detaches", view.label());
            assert!(state.is_detached(view));
            assert_eq!(state.detached_views(), &[view]);
            assert!(!state.detach(view), "second detach is a no-op");
            // Siblings stay docked throughout.
            for other in POPOUT_VIEWS {
                if other != view {
                    assert!(!state.is_detached(other));
                }
            }
            assert!(state.redock(view), "{} redocks", view.label());
            assert!(!state.is_detached(view));
            assert!(!state.redock(view), "redock while docked is a no-op");
            assert!(state.detached_views().is_empty());
        }
    }

    #[test]
    fn all_four_can_be_out_at_once_and_redock_all() {
        let mut state = ViewportState::default();
        for view in POPOUT_VIEWS {
            assert!(state.set_detached(view, true));
        }
        assert_eq!(state.detached_views(), POPOUT_VIEWS.as_slice());
        assert_eq!(state.redock_all(), 4);
        assert!(state.detached_views().is_empty());
        assert_eq!(state.redock_all(), 0);
    }

    #[test]
    fn docked_only_views_refuse_detach() {
        let mut state = ViewportState::default();
        for view in [View::Dashboard, View::Wallet, View::Settings] {
            assert!(!state.detach(view));
            assert!(!state.set_detached(view, true));
            assert!(!state.is_detached(view));
        }
        // Geometry for docked-only views is ignored too.
        state.record_geometry(
            View::Dashboard,
            ViewportGeometry::new(1.0, 2.0, 900.0, 900.0),
        );
        assert_eq!(
            state.geometry(View::Dashboard),
            ViewportGeometry::default_for(View::Dashboard).sanitized(),
            "no saved rect ever sticks to a docked-only view"
        );
    }

    #[test]
    fn geometry_defaults_record_and_overwrite() {
        let mut state = ViewportState::default();
        let first = state.geometry(View::Fittings);
        assert_eq!(first.width, DEFAULT_WIDTH);
        assert_eq!(first.height, DEFAULT_HEIGHT);
        state.record_geometry(
            View::Fittings,
            ViewportGeometry::new(30.0, 40.0, 800.0, 600.0),
        );
        assert_eq!(
            state.geometry(View::Fittings).to_array(),
            [30.0, 40.0, 800.0, 600.0]
        );
        state.record_geometry(
            View::Fittings,
            ViewportGeometry::new(50.0, 60.0, 810.0, 610.0),
        );
        assert_eq!(
            state.geometry(View::Fittings).to_array(),
            [50.0, 60.0, 810.0, 610.0]
        );
        // A sub-minimum recorded size is floored on read.
        state.record_geometry(View::Intel, ViewportGeometry::new(0.0, 0.0, 10.0, 10.0));
        assert_eq!(state.geometry(View::Intel).width, MIN_WIDTH);
        assert_eq!(state.geometry(View::Intel).height, MIN_HEIGHT);
    }

    #[test]
    fn json_round_trip_preserves_detached_and_geometry() {
        let mut state = ViewportState::default();
        state.detach(View::Fittings);
        state.detach(View::Intel);
        state.record_geometry(
            View::Fittings,
            ViewportGeometry::new(11.0, 22.0, 900.0, 700.0),
        );
        state.record_geometry(
            View::CombatAar,
            ViewportGeometry::new(33.0, 44.0, 850.0, 650.0),
        );
        let json = state.to_persisted_json().expect("serialize");
        let restored = ViewportState::from_persisted_json(&json).expect("restore");
        assert_eq!(restored, state);
    }

    #[test]
    fn corrupted_or_foreign_json_falls_back() {
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"version":99,"detached":[],"geometry":[]}"#,
            r#"{"version":1,"detached":["Nope"],"geometry":[]}"#,
        ] {
            assert!(
                ViewportState::from_persisted_json(bad).is_none(),
                "must reject: {bad}"
            );
        }
    }

    #[test]
    fn restore_filters_docked_only_and_duplicate_detached() {
        let json = r#"{"version":1,"detached":["Dashboard","Intel","Intel"],"geometry":[]}"#;
        let restored = ViewportState::from_persisted_json(json).expect("restore");
        assert_eq!(restored.detached_views(), &[View::Intel]);
    }

    #[test]
    fn demo_never_persists_and_live_always_may() {
        assert!(!should_persist(true));
        assert!(should_persist(false));
        let state = ViewportState::default();
        assert!(state.persisted_json_for(true).is_none());
        assert!(state.persisted_json_for(false).is_some());
    }

    #[test]
    fn viewport_ids_are_unique_and_stable_per_view() {
        let mut ids: Vec<egui::ViewportId> = Vec::new();
        for view in POPOUT_VIEWS {
            let id = viewport_id(view);
            assert_eq!(id, viewport_id(view), "stable across frames");
            assert_ne!(id, egui::ViewportId::ROOT);
            assert!(!ids.contains(&id), "unique per workspace");
            ids.push(id);
        }
    }

    fn assert_no_size_or_position(commands: &[egui::ViewportCommand]) {
        for command in commands {
            assert!(
                !matches!(
                    command,
                    egui::ViewportCommand::InnerSize(_) | egui::ViewportCommand::OuterPosition(_)
                ),
                "stable builder must emit no size/position command, got {command:?}"
            );
        }
    }

    #[test]
    fn live_rects_take_outer_position_and_inner_size_only() {
        // 28pt title bar: outer size is inner + 28 tall.
        let outer = egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(900.0, 678.0));
        let inner = egui::Rect::from_min_size(egui::pos2(100.0, 128.0), egui::vec2(900.0, 650.0));
        let recorded = ViewportGeometry::from_live_rects(Some(outer), Some(inner))
            .expect("both rects present");
        assert_eq!(recorded.to_array(), [100.0, 100.0, 900.0, 650.0]);
        // Single-rect fallbacks keep recording working;
        // neither rect records nothing.
        assert_eq!(
            ViewportGeometry::from_live_rects(Some(outer), None)
                .expect("outer only")
                .to_array(),
            [100.0, 100.0, 900.0, 678.0]
        );
        assert_eq!(
            ViewportGeometry::from_live_rects(None, Some(inner))
                .expect("inner only")
                .to_array(),
            [100.0, 128.0, 900.0, 650.0]
        );
        assert!(ViewportGeometry::from_live_rects(None, None).is_none());
    }

    #[test]
    fn monitor_size_bounds_reserve_menu_bar_inset() {
        let bounds = MonitorBounds::from_monitor_size(Some(egui::vec2(1920.0, 1080.0)));
        assert_eq!(bounds.y, MENU_BAR_INSET);
        assert_eq!(bounds.height, 1080.0 - MENU_BAR_INSET);
        let clamped = clamp_geometry(ViewportGeometry::new(10.0, 0.0, 900.0, 600.0), bounds);
        assert_eq!(clamped.y, MENU_BAR_INSET, "never under the menu bar");
        assert_eq!(
            MonitorBounds::from_monitor_size(None),
            MonitorBounds::FALLBACK_PRIMARY
        );
    }

    #[test]
    fn stable_builder_patch_emits_nothing_with_28pt_title_bar() {
        // P1-1 regression: record -> builder -> patch
        // over many frames. Recording the outer height
        // as the inner size grew the window +28/frame;
        // the frozen creation builder must stay silent.
        const PRIMARY: MonitorBounds = MonitorBounds::FALLBACK_PRIMARY;
        let mut state = ViewportState::default();
        state.record_geometry(
            View::Fittings,
            ViewportGeometry::new(100.0, 100.0, 900.0, 650.0),
        );
        assert!(state.detach(View::Fittings));
        let mut current = state.builder_for(View::Fittings, PRIMARY);
        let frozen = state
            .creation_geometry(View::Fittings)
            .expect("first builder freezes creation geometry");
        assert_eq!(frozen.to_array(), [100.0, 100.0, 900.0, 650.0]);
        for _ in 0..12 {
            let outer =
                egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(900.0, 678.0));
            let inner =
                egui::Rect::from_min_size(egui::pos2(100.0, 128.0), egui::vec2(900.0, 650.0));
            let live =
                ViewportGeometry::from_live_rects(Some(outer), Some(inner)).expect("live rects");
            state.record_geometry(View::Fittings, live);
            let next = state.builder_for(View::Fittings, PRIMARY);
            let (commands, recreate) = current.patch(next);
            assert_no_size_or_position(&commands);
            assert!(commands.is_empty(), "steady state is fully silent");
            assert!(!recreate);
        }
        assert_eq!(state.creation_geometry(View::Fittings), Some(frozen));
        assert_eq!(
            state.geometry(View::Fittings).height,
            650.0,
            "persisted size stays the inner size, never outer + title bar"
        );
    }

    #[test]
    fn stable_builder_never_snaps_back_from_second_monitor() {
        // P1-2 regression: dragging to a monitor on the
        // right (x=2300) or left (x=-1500) updates only
        // the persisted rect; patch emits no move back.
        const PRIMARY: MonitorBounds = MonitorBounds::FALLBACK_PRIMARY;
        let mut state = ViewportState::default();
        state.record_geometry(
            View::StarMap,
            ViewportGeometry::new(100.0, 100.0, 900.0, 650.0),
        );
        assert!(state.detach(View::StarMap));
        let mut current = state.builder_for(View::StarMap, PRIMARY);
        for drag_x in [2300.0, -1500.0] {
            let outer =
                egui::Rect::from_min_size(egui::pos2(drag_x, 100.0), egui::vec2(900.0, 678.0));
            let inner =
                egui::Rect::from_min_size(egui::pos2(drag_x, 128.0), egui::vec2(900.0, 650.0));
            let live =
                ViewportGeometry::from_live_rects(Some(outer), Some(inner)).expect("live rects");
            state.record_geometry(View::StarMap, live);
            assert_eq!(
                state.geometry(View::StarMap).x,
                drag_x,
                "persistence source follows the OS-owned window"
            );
            let next = state.builder_for(View::StarMap, PRIMARY);
            assert_eq!(next.position, Some(egui::pos2(100.0, 100.0)));
            let (commands, recreate) = current.patch(next);
            assert_no_size_or_position(&commands);
            assert!(commands.is_empty(), "no snap-back at x={drag_x}");
            assert!(!recreate);
        }
    }

    #[test]
    fn clamp_applies_once_at_creation_and_refreezes_after_redock() {
        const PRIMARY: MonitorBounds = MonitorBounds::FALLBACK_PRIMARY;
        let mut state = ViewportState::default();
        state.record_geometry(
            View::Intel,
            ViewportGeometry::new(-3200.0, 100.0, 900.0, 650.0),
        );
        assert!(state.detach(View::Intel));
        let first = state.builder_for(View::Intel, PRIMARY);
        assert_eq!(
            first.position,
            Some(egui::pos2(PRIMARY.x, 100.0)),
            "saved off-screen rect clamps once at creation"
        );
        state.record_geometry(
            View::Intel,
            ViewportGeometry::new(2300.0, 100.0, 900.0, 650.0),
        );
        assert_eq!(
            state.builder_for(View::Intel, PRIMARY).position,
            first.position,
            "live saved updates never move the stable builder"
        );
        assert!(state.redock(View::Intel));
        assert_eq!(state.creation_geometry(View::Intel), None);
        assert!(state.detach(View::Intel));
        let refrozen = state.builder_for(View::Intel, PRIMARY);
        assert_eq!(
            refrozen.position,
            Some(egui::pos2(PRIMARY.width - 900.0, 100.0)),
            "next detach re-clamps the then-saved rect once"
        );
    }

    #[test]
    fn hud_pill_suppresses_only_a_hidden_dock_while_overlay_is_visible() {
        let mut root = egui::ViewportInfo::default();
        assert!(paint_root(&root, false, true));
        root.minimized = Some(true);
        assert!(!paint_root(&root, false, true));
        assert!(paint_root(&root, false, false));
        root.minimized = Some(false);
        root.occluded = Some(true);
        assert!(!paint_root(&root, false, true));
        root.occluded = Some(false);
        assert!(!paint_root(&root, true, true));
        assert!(paint_root(&root, false, true));
    }

    #[test]
    fn repaint_ids_only_on_background_landing() {
        let detached = [View::Fittings, View::Intel];
        assert!(repaint_viewport_ids(&detached, false).is_empty());
        assert_eq!(
            repaint_viewport_ids(&detached, true),
            vec![viewport_id(View::Fittings), viewport_id(View::Intel)]
        );
        assert!(repaint_viewport_ids(&[], true).is_empty());
    }

    #[test]
    fn settings_key_and_titles_carry_no_raw_ids() {
        assert_eq!(SETTINGS_KEY, "viewport_popouts");
        for view in POPOUT_VIEWS {
            assert_eq!(window_title(view), format!("Vardis - {}", view.label()));
            assert_eq!(
                viewport_id(view),
                egui::ViewportId::from_hash_of(("vardis-popout", view.label()))
            );
        }
    }
}
