//! AppKit view hierarchy for one snapped strip or one detached client.
//! Only the small panel controls receive clicks. No input is forwarded.

use chrono::{DateTime, Utc};
use eframe::egui_wgpu::RenderState;
use objc2::{
    define_class, msg_send, rc::Retained, sel, DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{NSBox, NSBoxType, NSButton, NSFont, NSPanel, NSTitlePosition, NSView};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize, NSString};
use std::cell::Cell;

use super::{
    dock_strip::{clamp_geometry, DockStrip},
    sck_metal::{Canvas, Leases, Preview},
    TccStatus,
};
use crate::app::viewports::{MonitorBounds, ViewportGeometry};
use crate::hud::macos_panel::{
    color, floating_panel, from_native, label, panel_matches, to_native,
};
use crate::ui::{multibox_strip::alert_color, tokens::TOKENS};

define_class!(
    // SAFETY: NSObject has no subclass requirements. The main-thread
    // target only records an action until the next Vardis logic tick.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "VardisTileAction"]
    #[ivars = Cell<bool>]
    struct Action;

    impl Action {
        // SAFETY: standard void action with one NSButton sender.
        #[unsafe(method(choose:))]
        fn choose(&self,_sender:&NSButton) {self.ivars().set(true);}
    }
);

impl Action {
    fn bind(mtm: MainThreadMarker, button: &NSButton) -> Retained<Self> {
        let target = Self::alloc(mtm).set_ivars(Cell::new(false));
        // SAFETY: NSObject's init returns this initialized class. The
        // button's weak target is kept alive by Card and the selector
        // matches the method above. No Rust borrow crosses a callback.
        unsafe {
            let target: Retained<Self> = msg_send![super(target), init];
            button.setTarget(Some(&target));
            button.setAction(Some(sel!(choose:)));
            target
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Client {
    pub name: String,
    pub pid: u32,
    pub id: u32,
    pub badge: &'static str,
}

struct Card {
    border: Retained<NSBox>,
    last: Option<(egui::Color32, bool)>,
    focus: Retained<Action>,
    detach: Retained<Action>,
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> NSRect {
    NSRect::new(
        NSPoint::new(x.into(), y.into()),
        NSSize::new(w.into(), h.into()),
    )
}

impl Card {
    fn create(content: &NSView, client: &Client, frame: NSRect, detached: bool) -> Self {
        let mtm = content.mtm();
        let width = frame.size.width as f32;
        let x = frame.origin.x as f32;
        let border = NSBox::initWithFrame(NSBox::alloc(mtm), frame);
        border.setBoxType(NSBoxType::Custom);
        border.setTitlePosition(NSTitlePosition::NoTitle);
        border.setFillColor(&color(egui::Color32::TRANSPARENT));
        content.addSubview(&border);
        let title = label(mtm, TOKENS.typography.body);
        let pad = TOKENS.hud_padding_x * 0.5;
        title.setFrame(rect(
            x + pad,
            2.,
            width - TOKENS.strip_action - pad,
            TOKENS.strip_caption - 4.,
        ));
        title.setStringValue(&NSString::from_str(&format!(
            "{}{}",
            client.name, client.badge
        )));
        title.setTextColor(Some(&color(TOKENS.text_primary)));
        content.addSubview(&title);
        let focus = NSButton::initWithFrame(NSButton::alloc(mtm), frame);
        focus.setTransparent(true);
        focus.setTitle(&NSString::from_str(&client.name));
        content.addSubview(&focus);
        let detach = NSButton::initWithFrame(
            NSButton::alloc(mtm),
            rect(
                x + width - TOKENS.strip_action,
                2.,
                TOKENS.strip_action - 2.,
                TOKENS.strip_caption - 4.,
            ),
        );
        detach.setBordered(false);
        detach.setTitle(&NSString::from_str(if detached {
            "Snap"
        } else {
            "Detach"
        }));
        detach.setContentTintColor(Some(&color(TOKENS.brass_sight)));
        detach.setFont(Some(&NSFont::systemFontOfSize(
            TOKENS.typography.small.into(),
        )));
        content.addSubview(&detach);
        Self {
            border,
            last: None,
            focus: Action::bind(mtm, &focus),
            detach: Action::bind(mtm, &detach),
        }
    }
}

#[derive(PartialEq, Eq, Debug)]
pub(super) struct Group {
    pub clients: Vec<Client>,
    pub detached: bool,
    pub width: u32,
    pub video: bool,
}

pub(super) struct StripWindow {
    group: Group,
    window: Retained<NSPanel>,
    cards: Vec<Card>,
    canvas: Option<Canvas>,
    ids: Vec<u32>,
    placement: Option<ViewportGeometry>,
}

impl Drop for StripWindow {
    fn drop(&mut self) {
        self.canvas = None;
        self.window.orderOut(None);
        self.window.close();
    }
}

fn monitor(areas: &[MonitorBounds], geometry: Option<ViewportGeometry>) -> Option<MonitorBounds> {
    areas
        .iter()
        .find(|m| {
            geometry.is_some_and(|g| {
                let (x, y) = (g.x + g.width * 0.5, g.y + g.height * 0.5);
                x >= m.x && y >= m.y && x < m.x + m.width && y < m.y + m.height
            })
        })
        .or_else(|| areas.first())
        .copied()
}

pub(super) struct Desktop<'a> {
    pub mtm: MainThreadMarker,
    pub render: &'a RenderState,
    pub top: f64,
    pub areas: &'a [MonitorBounds],
    pub active: Option<u32>,
    pub dim: bool,
    pub now: DateTime<Utc>,
}

impl StripWindow {
    pub fn sync_controls(&self, dock: &mut DockStrip) {
        let demo = dock.status == TccStatus::Demo;
        if let Some(g) = self.placement {
            if self.group.detached {
                dock.record_pilot_geometry(&self.group.clients[0].name, g, demo);
            } else {
                dock.record_dock_geometry(g, demo);
            }
        }
        for (card, c) in self.cards.iter().zip(&self.group.clients) {
            if card.detach.ivars().replace(false) {
                dock.set_detached(&c.name, !self.group.detached);
            }
        }
    }
    pub fn matches(&self, group: &Group) -> bool {
        &self.group == group
    }

    pub fn create(
        desktop: &Desktop<'_>,
        dock: &DockStrip,
        group: Group,
        offset: usize,
    ) -> Option<Self> {
        let mtm = desktop.mtm;
        let first = group.clients.first()?;
        let saved = if group.detached {
            dock.pilot_settings(&first.name).geometry
        } else {
            dock.dock_geometry
        };
        let monitor = monitor(desktop.areas, saved)?;
        let cell = group
            .width
            .min(monitor.width as u32 / group.clients.len() as u32);
        let width = cell * group.clients.len() as u32;
        let image_h = if group.video { cell * 9 / 16 } else { 0 };
        let height = image_h as f32 + TOKENS.strip_caption + TOKENS.strip_grip;
        if cell <= TOKENS.strip_action as u32 + 12 || height > monitor.height {
            return None;
        }
        let mut geom = saved.unwrap_or_else(|| {
            ViewportGeometry::new(
                monitor.x + (monitor.width - width as f32) / 2. + offset as f32 * 24.,
                monitor.y + monitor.height - height - 16. - offset as f32 * 48.,
                width as f32,
                height,
            )
        });
        geom.width = width as f32;
        geom.height = height;
        let frame = to_native(clamp_geometry(geom, monitor), desktop.top);
        let window = floating_panel(mtm, frame, "Vardis Magnetic Dock Strip", false)?;
        window.setBackgroundColor(Some(&color(TOKENS.bg_panel)));
        let content = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::default(), frame.size),
        );
        window.setContentView(Some(&content));
        let canvas = if group.video {
            let preview = NSView::initWithFrame(
                NSView::alloc(mtm),
                rect(0., TOKENS.strip_caption, width as f32, image_h as f32),
            );
            content.addSubview(&preview);
            Some(Canvas::new(desktop.render, &preview, width, image_h)?)
        } else {
            None
        };
        let cards = group
            .clients
            .iter()
            .enumerate()
            .map(|(i, c)| {
                Card::create(
                    &content,
                    c,
                    rect(
                        (cell * i as u32) as f32,
                        0.,
                        cell as f32,
                        height - TOKENS.strip_grip,
                    ),
                    group.detached,
                )
            })
            .collect();
        let ids = group.clients.iter().map(|c| c.id).collect();
        window.orderFrontRegardless();
        let result = Self {
            window,
            group,
            cards,
            canvas,
            ids,
            placement: None,
        };
        if !panel_matches(&result.window, false) || !result.window.isVisible() {
            return None;
        }
        tracing::debug!(
            tiles = result.ids.len(),
            width,
            height,
            video = result.canvas.is_some(),
            "[UI] nonactivating multibox strip opened"
        );
        Some(result)
    }

    pub fn update(
        &mut self,
        desktop: &Desktop<'_>,
        dock: &mut DockStrip,
        frames: &Leases<Preview>,
        dirty: bool,
    ) -> Option<bool> {
        if !panel_matches(&self.window, false) {
            return None;
        }
        let live = from_native(self.window.frame(), desktop.top);
        let area = monitor(desktop.areas, Some(live))?;
        let g = clamp_geometry(live, area);
        // Rebuild on a narrower display so the layout fits without
        // cutting off a portion of a client.
        if g.width != live.width || g.height != live.height {
            return None;
        }
        if g != live {
            self.window
                .setFrame_display(to_native(g, desktop.top), true);
        }
        let demo = dock.status == TccStatus::Demo;
        self.placement = Some(g);
        let alpha = if desktop.dim { 0.65 } else { 1.0 };
        if self.window.alphaValue() != alpha {
            self.window.setAlphaValue(alpha);
        }
        for (card, c) in self.cards.iter_mut().zip(&self.group.clients) {
            let alert = dock.alert_for(&c.name, desktop.now);
            let ink = alert.map(alert_color).unwrap_or_else(|| {
                if desktop.active == Some(c.pid) {
                    TOKENS.cyan_telemetry
                } else {
                    TOKENS.stroke_strong
                }
            });
            let pulse = alert.is_some() && desktop.now.timestamp_subsec_millis() < 500;
            if card.last != Some((ink, pulse)) {
                card.border.setBorderColor(&color(ink));
                card.border.setBorderWidth(if pulse { 4. } else { 2. });
                card.last = Some((ink, pulse));
            }
            if card.focus.ivars().replace(false) && dock.click_to_focus && !demo {
                super::activate(dock, c.pid);
            }
        }
        if dirty {
            if let Some(canvas) = &self.canvas {
                return canvas.draw(desktop.render, &self.ids, frames);
            }
        }
        Some(false)
    }
}
