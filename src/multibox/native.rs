//! Main-thread coordinator. Frames never pass through AppState, logs, or storage.

use eframe::egui_wgpu::RenderState;
use objc2::{rc::Retained, MainThreadMarker};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_foundation::NSTimer;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    capture::{self, Captures},
    dock_strip::{DockStrip, MultiboxLayoutMode},
    panel::{Client, Desktop, Group, StripWindow},
    sck_metal::{frame_rate, Fixture, Importer, Leases, Preview},
    TccStatus, WindowInfo,
};
use crate::app::state::AppState;
use crate::hud::macos_panel::monitors;
use crate::storage::repositories::CharacterRow;
use crate::ui::multibox_strip::preview_color;

pub(super) fn active_pid() -> Option<u32> {
    u32::try_from(
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()?
            .processIdentifier(),
    )
    .ok()
}

pub(super) fn running(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .and_then(NSRunningApplication::runningApplicationWithProcessIdentifier)
        .is_some_and(|app| !app.isTerminated())
}

#[derive(Default)]
pub(crate) struct Deck {
    timer: Option<Retained<NSTimer>>,
    session: Option<Rc<RefCell<Session>>>,
    checked: Option<Instant>,
}

impl Drop for Deck {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.invalidate();
        }
    }
}

/// eframe limits invisible windows to a 100 ms repaint interval. Pace
/// client previews on the AppKit run loop instead. The callback owns no
/// app reference. Only the shell mutates preferences or persists geometry.
struct Session {
    dock: DockStrip,
    linked: Vec<CharacterRow>,
    demo: bool,
    render: RenderState,
    engine: Engine,
    failed: bool,
}

impl Session {
    fn render(&mut self) {
        if self
            .engine
            .update(&mut self.dock, self.demo, &self.linked, &self.render)
            .is_none()
        {
            tracing::warn!("[UI] multibox panel unavailable, stopping previews");
            self.engine = Engine::default();
            self.failed = true;
        }
    }
}

impl Deck {
    pub(crate) fn tick(
        &mut self,
        state: &mut AppState,
        render: Option<&RenderState>,
        ctx: &egui::Context,
    ) {
        if crate::app::tray::runtime_headless() || MainThreadMarker::new().is_none() {
            return;
        }
        let demo = state.demo;
        let dock = &mut state.multibox;
        if !dock.visible {
            if self.session.is_some() {
                *self = Self::default();
                tracing::debug!("[UI] multibox streams and panels closed");
            }
            if !demo
                && state.view == crate::app::state::View::Settings
                && self
                    .checked
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                dock.status = capture::preflight();
                self.checked = Some(Instant::now());
            }
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let fps = frame_rate(dock.fps);
        if let Some(active) = &self.session {
            let Ok(mut session) = active.try_borrow_mut() else {
                return;
            };
            if session.failed {
                dock.visible = false;
                dock.status = TccStatus::Unavailable;
                return;
            }
            if session.demo == demo {
                dock.receive_clients(&session.dock);
                for panel in &session.engine.panels {
                    panel.sync_controls(dock);
                }
                if fps == session.dock.fps {
                    if session.dock != *dock {
                        session.dock.clone_from(dock);
                        session.engine.relayout = true;
                    }
                    if session.linked != state.characters {
                        session.linked.clone_from(&state.characters);
                        session.engine.relayout = true;
                    }
                    return;
                }
            }
        }
        *self = Self::default();
        let Some(render) = render else {
            dock.visible = false;
            return;
        };
        let active = Rc::new(RefCell::new(Session {
            dock: dock.clone(),
            linked: state.characters.clone(),
            demo,
            render: render.clone(),
            engine: Engine::default(),
            failed: false,
        }));
        let weak = Rc::downgrade(&active);
        let tick = block2::RcBlock::new(move |_timer: std::ptr::NonNull<NSTimer>| {
            let Some(active) = weak.upgrade() else {
                return;
            };
            let Ok(mut session) = active.try_borrow_mut() else {
                return;
            };
            if !session.failed {
                session.render();
            }
        });
        // SAFETY: scheduled on the checked AppKit thread, invoked on
        // that same run loop. NSTimer copies the block. A weak reference
        // and invalidation in Drop prevent a cycle or dangling callback.
        self.timer = Some(unsafe {
            NSTimer::scheduledTimerWithTimeInterval_repeats_block(1. / f64::from(fps), true, &tick)
        });
        active.borrow_mut().render();
        self.session = Some(active);
    }
}

#[derive(Default)]
struct Engine {
    captures: Captures,
    importer: Option<Importer>,
    fixtures: HashMap<u32, Fixture>,
    frames: Leases<Preview>,
    panels: Vec<StripWindow>,
    sources: Vec<Client>,
    windows: Vec<WindowInfo>,
    relayout: bool,
    width: u32,
    updates: u64,
    first_present: Option<Instant>,
}

impl Engine {
    fn update(
        &mut self,
        dock: &mut DockStrip,
        demo: bool,
        linked: &[CharacterRow],
        render: &RenderState,
    ) -> Option<()> {
        let mtm = MainThreadMarker::new()?;
        let now = chrono::Utc::now();
        let mut relayout = std::mem::take(&mut self.relayout) || self.width != dock.width;
        if !demo {
            let status = self.captures.poll(dock.fps, dock.width, |name| {
                dock.pilot_settings(name).enabled
            });
            // Permissions and liveness are still checked every frame. Only
            // re-sort the pilot list when a window or its preferences change.
            relayout |= status != dock.status || !self.captures.windows().eq(&self.windows);
            if relayout {
                dock.status = status;
                self.windows.clear();
                self.windows.extend(self.captures.windows().cloned());
                if status == TccStatus::Granted {
                    dock.update_windows(&self.windows, linked);
                } else {
                    dock.text_only(linked);
                }
            }
        }
        self.frames.authorize(dock.status, demo);
        let video = matches!(
            (demo, dock.status),
            (true, TccStatus::Demo) | (false, TccStatus::Granted)
        );
        if relayout {
            let mut clients = Vec::with_capacity(dock.pilots().len());
            for (i, pilot) in dock.pilots().iter().enumerate() {
                if !dock.pilot_settings(&pilot.name).enabled {
                    continue;
                }
                let badge = if demo {
                    " · Demo"
                } else if !video {
                    " · Text only"
                } else if pilot.character.is_none() {
                    " · Unlinked"
                } else {
                    ""
                };
                clients.push(Client {
                    name: pilot.name.clone(),
                    id: if demo { i as u32 + 1 } else { pilot.window_id },
                    pid: pilot.pid,
                    badge,
                });
            }
            let reset = self.width != dock.width || self.sources != clients;
            if reset {
                // A PID or window number can be reused. Include the name and
                // both identities before reusing a lease after discovery.
                self.frames.retain(|id| {
                    self.width == dock.width
                        && clients
                            .iter()
                            .any(|c| c.id == id && self.sources.contains(c))
                });
                self.fixtures.clear();
                self.width = dock.width;
                self.sources = clients;
            }
        }
        if self.sources.is_empty() {
            self.panels.clear();
            return Some(());
        }
        let mut dirty = relayout;
        if video {
            let importer = self.importer.get_or_insert_with(Importer::new);
            for client in &self.sources {
                let preview = if demo {
                    let slot = self.fixtures.entry(client.id);
                    let fixture = match slot {
                        std::collections::hash_map::Entry::Vacant(v) => v.insert(Fixture::new(
                            importer,
                            &render.device,
                            dock.width,
                            client.id as usize - 1,
                            preview_color,
                        )?),
                        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                    };
                    fixture.import(importer, &render.device)?
                } else {
                    let Some(sample) = self.captures.take_frame(client.pid) else {
                        continue;
                    };
                    let frame = Arc::new(sample);
                    let owner = frame.clone();
                    Preview::import(
                        importer,
                        &render.device,
                        frame.surface(),
                        Some(Box::new(move || drop(owner))),
                    )?
                };
                self.frames.publish(client.id, preview);
                dirty = true;
            }
        }
        let (top, areas) = monitors(mtm)?;
        let active = if demo { None } else { active_pid() };
        let dim =
            !demo && dock.dim_when_inactive && !self.sources.iter().any(|c| Some(c.pid) == active);
        let desktop = Desktop {
            mtm,
            render,
            top,
            areas: &areas,
            active,
            dim,
            now,
        };
        let mut presented = true;
        if relayout {
            let groups = groups(dock, &self.sources, video);
            self.panels.truncate(groups.len());
            for (index, group) in groups.into_iter().enumerate() {
                let rebuild = !self.panels.get(index).is_some_and(|p| p.matches(&group));
                if rebuild {
                    let new = StripWindow::create(&desktop, dock, group, index)?;
                    if index == self.panels.len() {
                        self.panels.push(new);
                    } else {
                        self.panels[index] = new;
                    }
                }
            }
        }
        for panel in &mut self.panels {
            presented &= panel.update(&desktop, dock, &self.frames, dirty)?;
        }
        if demo && presented {
            self.updates += 1;
            let started = self.first_present.get_or_insert_with(Instant::now);
            if self.updates == 1 || self.updates.is_multiple_of(u64::from(dock.fps.max(1))) {
                tracing::debug!(
                    "[DEMO] multibox IOSurface submissions frames={} clients={} width={} panels={} elapsed_us={}",
                    self.updates,
                    self.sources.len(),
                    dock.width,
                    self.panels.len(),
                    started.elapsed().as_micros()
                );
            }
        }
        Some(())
    }
}

fn groups(dock: &DockStrip, clients: &[Client], video: bool) -> Vec<Group> {
    let (detached, snapped): (Vec<_>, Vec<_>) = clients.iter().cloned().partition(|c| {
        dock.pilot_settings(&c.name).layout == MultiboxLayoutMode::FreeFloatingTiles
    });
    let mut groups = Vec::new();
    let width = dock.width;
    if !snapped.is_empty() {
        groups.push(Group {
            clients: snapped,
            detached: false,
            width,
            video,
        });
    }
    groups.extend(detached.into_iter().map(|c| Group {
        clients: vec![c],
        detached: true,
        width,
        video,
    }));
    groups
}
