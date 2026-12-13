//! A Vardis-owned AppKit window. The class and the nonactivating style are
//! established together at init. No borrowed winit window, class mutation,
//! viewport id, or subsequent ViewportBuilder patch owns this panel.

use objc2::{msg_send, rc::Retained, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSBox, NSBoxType, NSColor, NSFont, NSLineBreakMode, NSPanel, NSScreen,
    NSStatusWindowLevel, NSTextField, NSTitlePosition, NSView, NSWindowCollectionBehavior,
    NSWindowLevel, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use super::model::{HudPresentation, HudState};
use crate::app::viewports::{MonitorBounds, ViewportGeometry};
use crate::ui::tokens::TOKENS;

const LEVEL: NSWindowLevel = NSStatusWindowLevel;

fn style() -> NSWindowStyleMask {
    NSWindowStyleMask::NonactivatingPanel
}

fn behavior() -> NSWindowCollectionBehavior {
    NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::FullScreenAuxiliary
        | NSWindowCollectionBehavior::Stationary
}

pub(crate) fn color(ink: egui::Color32) -> Retained<NSColor> {
    let [r, g, b, a] = ink.to_srgba_unmultiplied().map(|c| f64::from(c) / 255.0);
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a)
}

// AppKit's origin is the bottom left of the primary screen. Workspace JSON
// uses its top left. Do not use mainScreen (the current keyboard screen).
pub(crate) fn from_native(rect: NSRect, top: f64) -> ViewportGeometry {
    ViewportGeometry::new(
        rect.origin.x as f32,
        (top - rect.origin.y - rect.size.height) as f32,
        rect.size.width as f32,
        rect.size.height as f32,
    )
}

pub(crate) fn to_native(g: ViewportGeometry, top: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(g.x.into(), top - f64::from(g.y + g.height)),
        NSSize::new(g.width.into(), g.height.into()),
    )
}

pub(crate) fn monitors(mtm: MainThreadMarker) -> Option<(f64, Vec<MonitorBounds>)> {
    let screens = NSScreen::screens(mtm);
    let top = screens.firstObject()?.frame().size.height;
    let areas = screens
        .iter()
        .map(|screen| {
            let g = from_native(screen.visibleFrame(), top);
            MonitorBounds {
                x: g.x,
                y: g.y,
                width: g.width,
                height: g.height,
            }
        })
        .collect();
    Some((top, areas))
}

pub(crate) fn label(mtm: MainThreadMarker, size: f32) -> Retained<NSTextField> {
    let text = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    text.setSelectable(false);
    text.setEditable(false);
    text.setUsesSingleLineMode(true);
    text.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    text.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
        size.into(),
        0.0,
    )));
    text
}

pub(crate) struct Panel {
    window: Retained<NSPanel>,
    border: Retained<NSBox>,
    title: Retained<NSTextField>,
    detail: Retained<NSTextField>,
    last: Option<HudPresentation>,
}

/// Both flight overlays own their NSPanel. They must never acquire keyboard focus.
pub(crate) fn floating_panel(
    mtm: MainThreadMarker,
    frame: NSRect,
    title: &str,
    passthrough: bool,
) -> Option<Retained<NSPanel>> {
    // SAFETY: Same typed selector, argument ABI and init-family ownership
    // as NSPanel::initWithContentRect_styleMask_backing_defer. Use an
    // optional retained return to handle nil before accessing the panel.
    // Allocation requires the main thread. No raw pointer escapes.
    let window: Option<Retained<NSPanel>> = unsafe {
        msg_send![NSPanel::alloc(mtm), initWithContentRect: frame,
                styleMask: style(), backing: NSBackingStoreType::Buffered, defer: false]
    };
    let window = window?;
    // SAFETY: Rust owns this +1 reference until Drop. AppKit must never
    // release it a second time on close, including during app shutdown.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(title));
    window.setFloatingPanel(true);
    window.setBecomesKeyOnlyIfNeeded(true);
    window.setHidesOnDeactivate(false);
    window.setCanHide(false);
    window.setExcludedFromWindowsMenu(true);
    window.setCollectionBehavior(behavior());
    window.setLevel(LEVEL);
    window.setIgnoresMouseEvents(passthrough);
    window.setMovableByWindowBackground(true);
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    panel_matches(&window, passthrough).then_some(window)
}

pub(crate) fn panel_matches(window: &NSPanel, passthrough: bool) -> bool {
    window.styleMask().contains(style())
        && window.collectionBehavior().contains(behavior())
        && window.level() == LEVEL
        && window.ignoresMouseEvents() == passthrough
        && !window.isKeyWindow()
        && !window.isMainWindow()
}

impl Panel {
    pub(super) fn create(mtm: MainThreadMarker, frame: NSRect) -> Option<Self> {
        let window = floating_panel(mtm, frame, "Vardis HUD", true)?;
        let rect = NSRect::new(NSPoint::default(), frame.size);
        let content = NSView::initWithFrame(NSView::alloc(mtm), rect);
        let border = NSBox::initWithFrame(NSBox::alloc(mtm), rect);
        border.setBoxType(NSBoxType::Custom);
        border.setTitlePosition(NSTitlePosition::NoTitle);
        border.setFillColor(&color(TOKENS.bg_panel));
        border.setCornerRadius(TOKENS.hud_radius.into());
        content.addSubview(&border);
        let title = label(mtm, TOKENS.typography.body);
        let detail = label(mtm, TOKENS.typography.mono);
        detail.setTextColor(Some(&color(TOKENS.text_muted)));
        content.addSubview(&title);
        content.addSubview(&detail);
        window.setContentView(Some(&content));
        Some(Self {
            window,
            border,
            title,
            detail,
            last: None,
        })
    }

    fn matches(&self, passthrough: bool) -> bool {
        panel_matches(&self.window, passthrough)
    }

    fn place_labels(&self, size: NSSize) {
        self.border.setFrame(NSRect::new(NSPoint::default(), size));
        let pad = f64::from(TOKENS.hud_padding_x);
        let row = f64::from(TOKENS.hud_row_height);
        let bounds = NSSize::new((size.width - 2.0 * pad).max(1.0), row);
        self.title
            .setFrame(NSRect::new(NSPoint::new(pad, size.height / 2.0), bounds));
        self.detail.setFrame(NSRect::new(
            NSPoint::new(pad, size.height / 2.0 - row),
            bounds,
        ));
    }

    fn sync(&mut self, data: HudPresentation, hud: &HudState, frame: NSRect) -> Option<()> {
        let first = self.last.is_none();
        let previous = self.last.as_ref().is_none_or(|old| !old.layout_mode);
        // Check the *previous* contract before applying requested changes.
        // Losing a flag between frames disables the overlay, never repairs
        // a potentially activating window in place.
        if !self.matches(previous) {
            return None;
        }
        if first || self.window.frame() != frame {
            self.window.setFrame_display(frame, true);
            self.place_labels(frame.size);
        }
        let opacity = f64::from(hud.effective_opacity());
        if self.window.alphaValue() != opacity {
            self.window.setAlphaValue(opacity);
        }
        let passthrough = hud.ignores_mouse_events();
        if self.last.as_ref() != Some(&data) {
            self.window.setIgnoresMouseEvents(passthrough);
            let border = crate::ui::hud_pill::border(&data);
            self.border.setBorderColor(&color(border.color));
            self.border.setBorderWidth(border.width.into());
            self.title.setTextColor(Some(&color(data.accent)));
            self.title.setStringValue(&NSString::from_str(&data.title));
            self.detail
                .setStringValue(&NSString::from_str(&data.detail));
            self.last = Some(data);
        }
        if !self.matches(passthrough) {
            return None;
        }
        if first {
            self.window.orderFrontRegardless();
        }
        if !self.matches(passthrough) || !self.window.isVisible() {
            return None;
        }
        if first || previous != passthrough {
            tracing::debug!(
                "[UI] HUD panel style={} behavior={} level={} passthrough={} key={} on_space={}",
                self.window.styleMask().bits(),
                self.window.collectionBehavior().bits(),
                self.window.level(),
                self.window.ignoresMouseEvents(),
                self.window.isKeyWindow(),
                self.window.isOnActiveSpace()
            );
        }
        Some(())
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.window.close();
    }
}

pub(super) fn update(
    panel: &mut Option<Panel>,
    hud: &mut HudState,
    data: HudPresentation,
) -> Option<()> {
    let mtm = MainThreadMarker::new()?;
    let (top, areas) = monitors(mtm)?;
    let live = panel.as_ref().map(|p| from_native(p.window.frame(), top));
    let point = live
        .map(|g| (g.x + g.width / 2.0, g.y + g.height / 2.0))
        .or_else(|| hud.saved_position());
    let monitor = areas
        .iter()
        .find(|m| {
            point.is_some_and(|(x, y)| {
                x >= m.x && x < m.x + m.width && y >= m.y && y < m.y + m.height
            })
        })
        .or_else(|| areas.first())?;
    let mut geometry = hud.geometry(*monitor);
    if let Some(live) = live {
        geometry.x = live.x;
        geometry.y = live.y;
    }
    hud.set_geometry(geometry, *monitor);
    let frame = to_native(hud.geometry(*monitor), top);
    if panel.is_none() {
        *panel = Some(Panel::create(mtm, frame)?);
    }
    panel.as_mut()?.sync(data, hud, frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_pill_native_coordinates_round_trip_on_a_secondary_display() {
        let g = ViewportGeometry::new(-1220.0, -140.0, 360.0, 56.0);
        assert_eq!(from_native(to_native(g, 900.0), 900.0), g);
    }

    #[test]
    fn hud_pill_style_is_nonactivating_across_fullscreen_spaces() {
        assert!(style().contains(NSWindowStyleMask::NonactivatingPanel));
        assert!(behavior().contains(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
        ));
        assert_eq!(LEVEL, NSStatusWindowLevel);
    }
}
