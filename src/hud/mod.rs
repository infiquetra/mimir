//! In-flight display.

#[cfg(target_os = "macos")]
pub(crate) mod macos_panel;
pub mod model;

use crate::app::viewports::MonitorBounds;
use model::{HudPresentation, HudState};

pub(crate) const SETTINGS_KEY: &str = "hud_pill";
pub(crate) struct NoOpPanelBackend;

pub(crate) enum HudBackend {
    NoOp(NoOpPanelBackend),
    #[cfg(target_os = "macos")]
    MacOs(Option<macos_panel::Panel>),
}

impl HudBackend {
    /// Called in the native event loop. No window exists until opt-in.
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "macos")]
        if !crate::app::tray::runtime_headless() && objc2::MainThreadMarker::new().is_some() {
            return Self::MacOs(None);
        }
        Self::NoOp(NoOpPanelBackend)
    }

    pub(crate) fn monitors(&self) -> Option<Vec<MonitorBounds>> {
        #[cfg(target_os = "macos")]
        if matches!(self, Self::MacOs(_)) {
            return macos_panel::monitors(objc2::MainThreadMarker::new()?).map(|(_, areas)| areas);
        }
        None
    }

    pub(crate) fn hide(&mut self) {
        #[cfg(target_os = "macos")]
        if let Self::MacOs(panel) = self {
            *panel = None;
        }
    }

    pub(crate) fn update(&mut self, hud: &mut HudState, data: HudPresentation) {
        #[cfg(target_os = "macos")]
        if let Self::MacOs(panel) = self {
            if macos_panel::update(panel, hud, data).is_some() {
                return;
            }
            tracing::warn!(
                "[UI] nonactivating HUD panel unavailable or changed, disabling overlay"
            );
            *self = Self::NoOp(NoOpPanelBackend);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = data;
        hud.visible = false;
        hud.layout_mode = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_pill_headless_never_opens_appkit() {
        assert!(crate::app::tray::runtime_headless());
        assert!(matches!(HudBackend::new(), HudBackend::NoOp(_)));
    }
}
