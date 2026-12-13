//! Main-thread coordinator. Frames never pass through AppState, logs, or storage.

use eframe::egui_wgpu::RenderState;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    capture::{self, Captures},
    dock_strip::{DockStrip, MultiboxLayoutMode},
    panel::{Client, Desktop, Group, StripWindow},
    sck_metal::{frame_rate, Fixture, Leases, Preview},
    TccStatus,
};
use crate::app::state::AppState;
use crate::hud::macos_panel::monitors;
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
    captures: Captures,
    fixtures: HashMap<u32, Fixture>,
    frames: Leases<Preview>,
    panels: Vec<StripWindow>,
    sources: Vec<Client>,
    width: u32,
    next: Option<Instant>,
    checked: Option<Instant>,
    updates: u64,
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
        let now = Instant::now();
        if !dock.visible {
            if self.next.is_some() {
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
                self.checked = Some(now);
            }
            return;
        }
        if let Some(next) = self.next.filter(|t| *t > now) {
            ctx.request_repaint_after(next - now);
            return;
        }
        let interval = Duration::from_secs_f64(1.0 / f64::from(frame_rate(dock.fps)));
        let deadline = self
            .next
            .filter(|t| now.duration_since(*t) < interval)
            .unwrap_or(now)
            + interval;
        self.next = Some(deadline);
        if render.and_then(|gpu| self.update(state, gpu)).is_none() {
            tracing::warn!("[UI] multibox panel unavailable, stopping previews");
            *self = Self::default();
            state.multibox.visible = false;
            state.multibox.status = TccStatus::Unavailable;
            return;
        }
        ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
    }

    fn update(&mut self, state: &mut AppState, render: &RenderState) -> Option<()> {
        let mtm = MainThreadMarker::new()?;
        let now = state.now_utc();
        let dock = &mut state.multibox;
        let demo = state.demo;
        if !demo {
            let (status, windows) = self.captures.poll(dock.fps, dock.width, |name| {
                dock.pilot_settings(name).enabled
            });
            dock.status = status;
            if status == TccStatus::Granted {
                dock.update_windows(&windows, &state.characters);
            } else {
                dock.text_only(&state.characters);
            }
        }
        self.frames.authorize(dock.status, demo);
        let video = matches!(
            (demo, dock.status),
            (true, TccStatus::Demo) | (false, TccStatus::Granted)
        );
        let mut clients = Vec::new();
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
        let mut dirty = reset;
        if video {
            for client in &self.sources {
                let preview = if demo {
                    let slot = self.fixtures.entry(client.id);
                    let fixture = match slot {
                        std::collections::hash_map::Entry::Vacant(v) => v.insert(Fixture::new(
                            &render.device,
                            dock.width,
                            client.id as usize - 1,
                            preview_color,
                        )?),
                        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                    };
                    fixture.import(&render.device)?
                } else {
                    let Some(sample) = self.captures.take_frame(client.pid) else {
                        continue;
                    };
                    let frame = Arc::new(sample);
                    let owner = frame.clone();
                    Preview::import(
                        &render.device,
                        frame.surface(),
                        Some(Box::new(move || drop(owner))),
                    )?
                };
                self.frames.publish(client.id, preview);
                dirty = true;
            }
        }
        let groups = groups(dock, &self.sources, video);
        if groups.is_empty() {
            self.panels.clear();
            return Some(());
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
            presented &=
                self.panels[index].update(&desktop, dock, &self.frames, dirty || rebuild)?;
        }
        if demo && presented {
            self.updates += 1;
            if self.updates == 1 || self.updates.is_multiple_of(u64::from(dock.fps.max(1))) {
                tracing::debug!(
                    "[DEMO] multibox IOSurface submissions frames={} clients={} width={} panels={}",
                    self.updates,
                    self.sources.len(),
                    dock.width,
                    self.panels.len()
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
