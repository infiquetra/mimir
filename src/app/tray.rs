//! macOS menu-bar tray status (#656): a pure status-line
//! formatter (active character name, training skill
//! countdown, alert count - resolved names only, zero
//! raw numeric EVE IDs) plus the OS registration
//! handle. Registration is macOS-only (`tray-icon`
//! 0.27.0 sits strictly under
//! `[target.'cfg(target_os = "macos")'.dependencies]`,
//! so Linux builds never pull GTK or libappindicator)
//! and is gated behind an explicit opt-out check
//! (`VARDIS_DISABLE_TRAY`, plus `cfg!(test)`) so
//! `cargo test` never needs a WindowServer session.
//! That check is an env/test opt-out, NOT a
//! WindowServer probe: registration only ever starts
//! from a real eframe frame, which is itself proof a
//! window server session exists.
//!
//! Closing the dock while flying can hide it only with a working
//! tray. Show Vardis and Quit Vardis must both remain reachable.

use crate::app::state::AppState;
use crate::ui::widgets;

/// Everything the tray line shows, already resolved to
/// display text by [`TrayStatus::from_state`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayStatus {
    pub character_name: Option<String>,
    pub training_label: Option<String>,
    pub alert_count: usize,
}

impl TrayStatus {
    /// Derive the status from live state. The training
    /// countdown reads the active character's summary
    /// (resolved skill name + finish date) against
    /// `state.now_utc()`, and the alert count is the
    /// number of systems with a live intel threat.
    pub fn from_state(state: &AppState) -> Self {
        let character_name = state
            .active_character()
            .map(|character| character.name.clone());
        let training_label = state.active_character_id.and_then(|character_id| {
            let summary = state.summaries.get(&character_id)?;
            let skill = summary.training_skill_name.as_deref()?;
            Some(
                match summary
                    .training_finish_date
                    .as_deref()
                    .and_then(|finish| widgets::seconds_until(finish, state.now_utc()))
                {
                    Some(secs) if secs > 0 => {
                        format!("{skill} {}", widgets::format_countdown(secs))
                    }
                    Some(_) => format!("{skill} finished"),
                    None => skill.to_string(),
                },
            )
        });
        let alert_count = state.intel.threat_map(state.now_utc().timestamp()).len();
        let status = Self {
            character_name,
            training_label,
            alert_count,
        };
        tracing::debug!(
            "[UI] tray status derived alerts={} training={}",
            status.alert_count,
            status.training_label.is_some()
        );
        status
    }

    pub fn line(&self) -> String {
        format_tray_status(
            self.character_name.as_deref(),
            self.training_label.as_deref(),
            self.alert_count,
        )
    }
}

/// Display-safe name: an empty or all-numeric value can
/// only be a raw EVE ID that slipped through, which the
/// tray (like every surface) must never render.
fn display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == '+')
    {
        tracing::warn!("[UI] tray name was empty or numeric; showing placeholder");
        "Unknown Character".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Pure one-line tray status, e.g.
/// `Vardis - Amara Lin - Heavy Missiles 2d 4h 0m - 3 alerts`.
/// Missing segments are omitted rather than guessed.
pub fn format_tray_status(
    character_name: Option<&str>,
    training_label: Option<&str>,
    alert_count: usize,
) -> String {
    let mut parts: Vec<String> = vec!["Vardis".to_string()];
    match character_name {
        Some(name) => parts.push(display_name(name)),
        None => parts.push("no character".to_string()),
    }
    if let Some(training) = training_label {
        let training = training.trim();
        if !training.is_empty() {
            parts.push(training.to_string());
        }
    }
    parts.push(match alert_count {
        0 => "no alerts".to_string(),
        1 => "1 alert".to_string(),
        count => format!("{count} alerts"),
    });
    parts.join(" - ")
}

/// Which backend a given environment gets. Anything
/// but a windowed macOS session is the no-op backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayBackend {
    MacOs,
    NoOp,
}

/// Pure backend decision (testable on every OS).
pub fn backend_for(target_is_macos: bool, headless: bool) -> TrayBackend {
    if target_is_macos && !headless {
        TrayBackend::MacOs
    } else {
        TrayBackend::NoOp
    }
}

/// Pure headless read: an explicit operator opt-out,
/// or a test binary. Deliberately NOT keyed on the
/// `CI` environment variable - an operator shell that
/// happens to export `CI=true` must not silently lose
/// the tray (#656 repair P3). Automation that runs
/// the real binary headlessly sets
/// `VARDIS_DISABLE_TRAY=1` instead.
pub fn headless_from_env(opt_out: Option<&str>, is_test: bool) -> bool {
    is_test || opt_out.is_some_and(|v| !v.trim().is_empty())
}

/// Runtime opt-out check used before any OS tray
/// registration. This is an env/test opt-out, not a
/// WindowServer probe: test binaries (`cfg!(test)`)
/// and explicit `VARDIS_DISABLE_TRAY=1` sessions
/// never touch the OS, and every other caller only
/// reaches registration from a real eframe frame.
pub fn runtime_headless() -> bool {
    headless_from_env(
        tray_opt_out(|key| std::env::var(key).ok()).as_deref(),
        cfg!(test) || std::env::var_os("VARDIS_HEADLESS").is_some(),
    )
}

fn tray_opt_out(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    get("VARDIS_DISABLE_TRAY").or_else(|| get("ALIDADE_DISABLE_TRAY"))
}

/// The app may only ever hide behind a live tray icon.
/// With no icon (headless, non-macOS, or init failed)
/// hiding is forbidden, so a failed tray can never
/// strand a hidden app with no Dock/tray exit path.
pub fn app_may_hide_to_tray(tray_ready: bool) -> bool {
    tray_ready
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    ToggleHud,
    ToggleLayout,
    NextStrip,
    ToggleAudioMute,
    ToggleMultibox,
    Quit,
}

#[cfg(any(target_os = "macos", test))]
fn action_for(id: &str) -> Option<TrayAction> {
    match id {
        "vardis-show" => Some(TrayAction::Show),
        "vardis-hud" => Some(TrayAction::ToggleHud),
        "vardis-hud-layout" => Some(TrayAction::ToggleLayout),
        "vardis-hud-next" => Some(TrayAction::NextStrip),
        "vardis-audio-mute" => Some(TrayAction::ToggleAudioMute),
        "vardis-multibox" => Some(TrayAction::ToggleMultibox),
        "vardis-quit" => Some(TrayAction::Quit),
        _ => None,
    }
}

/// Owned by the shell. Starts unstarted: OS
/// registration happens only from the real
/// `eframe::App::ui` frame (main thread, event loop
/// running, as `tray-icon` requires on macOS), never
/// from constructors or tests.
pub struct TrayHandle {
    started: bool,
    backend: TrayBackend,
    status_line: String,
    #[cfg(target_os = "macos")]
    icon: Option<tray_icon::TrayIcon>,
    #[cfg(target_os = "macos")]
    status_item: Option<tray_icon::menu::MenuItem>,
    #[cfg(target_os = "macos")]
    mute_item: Option<tray_icon::menu::CheckMenuItem>,
}

impl Default for TrayHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayHandle {
    pub fn new() -> Self {
        Self {
            started: false,
            backend: TrayBackend::NoOp,
            status_line: format_tray_status(None, None, 0),
            #[cfg(target_os = "macos")]
            icon: None,
            #[cfg(target_os = "macos")]
            status_item: None,
            #[cfg(target_os = "macos")]
            mute_item: None,
        }
    }

    /// One-time OS registration from the first real
    /// frame. Failures degrade to the no-op backend
    /// with a warning; the app window stays visible.
    pub fn ensure_started(&mut self) {
        self.ensure_started_with(runtime_headless());
    }

    /// [`Self::ensure_started`] with the headless fact
    /// injected, so tests on any OS can pin the
    /// fallback without touching WindowServer or env.
    pub fn ensure_started_with(&mut self, headless: bool) {
        if self.started {
            return;
        }
        self.started = true;
        self.backend = backend_for(cfg!(target_os = "macos"), headless);
        match self.backend {
            TrayBackend::NoOp => {
                tracing::info!("[UI] tray backend no-op (headless or non-macOS)");
            }
            TrayBackend::MacOs => {
                #[cfg(target_os = "macos")]
                self.start_macos_tray();
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn start_macos_tray(&mut self) {
        use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
        use tray_icon::{Icon, TrayIconBuilder};

        // 32x32 brass sight swatch from the design
        // tokens (the single color source).
        let rgba = crate::ui::tokens::TOKENS
            .brass_sight
            .to_srgba_unmultiplied();
        let mut pixels: Vec<u8> = Vec::with_capacity(32 * 32 * 4);
        for _ in 0..(32 * 32) {
            pixels.extend_from_slice(&rgba);
        }
        let icon = match Icon::from_rgba(pixels, 32, 32) {
            Ok(icon) => icon,
            Err(error) => {
                tracing::warn!("[UI] tray icon build failed ({error}); staying visible");
                self.backend = TrayBackend::NoOp;
                return;
            }
        };
        let status_item = MenuItem::new(self.status_line.clone(), false, None);
        let show = MenuItem::with_id("vardis-show", "Show Vardis", true, None);
        let toggle = MenuItem::with_id("vardis-hud", "Toggle HUD Pill", true, None);
        let layout = MenuItem::with_id("vardis-hud-layout", "Toggle HUD Layout Mode", true, None);
        let strip = MenuItem::with_id("vardis-hud-next", "Next HUD strip", true, None);
        let mute = tray_icon::menu::CheckMenuItem::with_id(
            "vardis-audio-mute",
            "Mute Tactical Audio",
            true,
            false,
            None,
        );
        let multibox = MenuItem::with_id("vardis-multibox", "Toggle Multibox Strip", true, None);
        let quit_item = MenuItem::with_id("vardis-quit", "Quit Vardis", true, None);
        let separator = PredefinedMenuItem::separator();
        let menu = match Menu::with_items(&[
            &status_item,
            &separator,
            &show,
            &toggle,
            &layout,
            &strip,
            &mute,
            &multibox,
            &quit_item,
        ]) {
            Ok(menu) => menu,
            Err(error) => {
                tracing::warn!("[UI] tray menu build failed ({error}); staying visible");
                self.backend = TrayBackend::NoOp;
                return;
            }
        };
        match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .with_tooltip(self.status_line.clone())
            .build()
        {
            Ok(tray_icon) => {
                tracing::info!("[UI] macOS menu-bar tray registered");
                self.icon = Some(tray_icon);
                self.status_item = Some(status_item);
                self.mute_item = Some(mute);
            }
            Err(error) => {
                tracing::warn!("[UI] tray registration failed ({error}); app stays in Dock");
                self.backend = TrayBackend::NoOp;
            }
        }
    }

    /// Re-derive and publish the status line. Cheap and
    /// total on every backend; only a live macOS icon
    /// touches the OS. Returns the current line.
    pub fn update(&mut self, state: &AppState) -> &str {
        #[cfg(target_os = "macos")]
        if let Some(item) = &self.mute_item {
            if item.is_checked() != state.audio.settings.muted {
                item.set_checked(state.audio.settings.muted);
            }
        }
        let mut line = TrayStatus::from_state(state).line();
        let count = state.deadlines.inbox_count();
        if count > 0 {
            line.push_str(&format!(" · {count} reminders"));
        }
        if line != self.status_line {
            tracing::debug!("[UI] tray status line updated");
            self.status_line = line;
            #[cfg(target_os = "macos")]
            if let Some(icon) = &self.icon {
                let _ = icon.set_tooltip(Some(self.status_line.as_str()));
                if let Some(item) = &self.status_item {
                    item.set_text(self.status_line.as_str());
                }
                let alerts = TrayStatus::from_state(state).alert_count;
                if alerts > 0 {
                    icon.set_title(Some(format!("{alerts}!")));
                } else {
                    icon.set_title(None::<&str>);
                }
            }
        }
        &self.status_line
    }

    pub fn status_line(&self) -> &str {
        &self.status_line
    }

    pub fn backend(&self) -> TrayBackend {
        self.backend
    }

    /// Whether a real OS tray icon exists right now.
    pub fn is_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.icon.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Never hide behind an unavailable tray.
    pub fn may_hide(&self) -> bool {
        app_may_hide_to_tray(self.is_active())
    }

    /// Preserve selection order. A quit-only consumer would discard toggles.
    pub fn poll_actions(&mut self) -> Vec<TrayAction> {
        #[cfg(target_os = "macos")]
        if self.is_active() {
            return tray_icon::menu::MenuEvent::receiver()
                .try_iter()
                .filter_map(|event| action_for(event.id().as_ref()))
                .collect();
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::{AppState, CharacterSummary};
    use crate::storage::repositories::CharacterRow;

    fn character(name: &str) -> CharacterRow {
        CharacterRow {
            character_id: 900000001,
            name: name.to_string(),
            corporation_id: 980000001,
            alliance_id: None,
            is_active: true,
        }
    }

    #[test]
    fn audio_spotter_tray_mute_is_a_distinct_action() {
        assert_eq!(
            action_for("vardis-audio-mute"),
            Some(TrayAction::ToggleAudioMute)
        );
    }

    #[test]
    fn hud_pill_tray_actions_are_distinct_and_unknown_items_are_ignored() {
        assert_eq!(action_for("vardis-hud"), Some(TrayAction::ToggleHud));
        assert_eq!(
            action_for("vardis-hud-layout"),
            Some(TrayAction::ToggleLayout)
        );
        assert_eq!(action_for("vardis-hud-next"), Some(TrayAction::NextStrip));
        assert_eq!(
            action_for("vardis-multibox"),
            Some(TrayAction::ToggleMultibox)
        );
        assert_eq!(action_for("vardis-quit"), Some(TrayAction::Quit));
        assert_eq!(action_for("other"), None);
    }

    #[test]
    fn formats_character_training_and_alerts() {
        assert_eq!(
            format_tray_status(Some("Amara Lin"), Some("Heavy Missiles 2d 4h 0m"), 3),
            "Vardis - Amara Lin - Heavy Missiles 2d 4h 0m - 3 alerts"
        );
        assert_eq!(
            format_tray_status(Some("Amara Lin"), None, 1),
            "Vardis - Amara Lin - 1 alert"
        );
        assert_eq!(
            format_tray_status(None, None, 0),
            "Vardis - no character - no alerts"
        );
    }

    #[test]
    fn raw_numeric_names_never_render() {
        for raw in ["900000001", "-42", "  ", ""] {
            let line = format_tray_status(Some(raw), None, 0);
            assert!(line.contains("Unknown Character"), "guarded: {line}");
            assert!(!line.contains("900000001"));
        }
    }

    #[test]
    fn status_from_state_uses_summary_countdown_clock() {
        let mut state = AppState::new(true);
        state.characters.push(character("Amara Lin"));
        state.active_character_id = Some(900000001);
        state.summaries.insert(
            900000001,
            CharacterSummary {
                training_skill_name: Some("Heavy Missiles".to_string()),
                // Demo anchor is 2026-11-28 12:00 UTC, so
                // this finish is exactly 1d 2h 0m out.
                training_finish_date: Some("2026-11-29T14:00:00Z".to_string()),
                ..CharacterSummary::default()
            },
        );
        let status = TrayStatus::from_state(&state);
        assert_eq!(status.character_name.as_deref(), Some("Amara Lin"));
        assert_eq!(
            status.training_label.as_deref(),
            Some("Heavy Missiles 1d 2h 0m")
        );
        assert_eq!(status.alert_count, 0);
        assert_eq!(
            status.line(),
            "Vardis - Amara Lin - Heavy Missiles 1d 2h 0m - no alerts"
        );
    }

    #[test]
    fn empty_state_formats_cleanly() {
        let status = TrayStatus::from_state(&AppState::new(false));
        assert_eq!(status.line(), "Vardis - no character - no alerts");
    }

    #[test]
    fn backend_is_macos_only_and_never_headless() {
        assert_eq!(backend_for(true, false), TrayBackend::MacOs);
        assert_eq!(backend_for(true, true), TrayBackend::NoOp);
        assert_eq!(backend_for(false, false), TrayBackend::NoOp);
        assert_eq!(backend_for(false, true), TrayBackend::NoOp);
    }

    #[test]
    fn vardis_disable_tray_takes_precedence_over_legacy_opt_out() {
        for name in ["VARDIS_DISABLE_TRAY", "ALIDADE_DISABLE_TRAY"] {
            let opt_out = tray_opt_out(|key| (key == name).then(|| "1".into()));
            assert!(headless_from_env(opt_out.as_deref(), false));
        }
        let both = tray_opt_out(|key| Some(key.to_owned()));
        assert_eq!(both.as_deref(), Some("VARDIS_DISABLE_TRAY"));
    }

    #[test]
    fn headless_env_reads_only_opt_out_and_test() {
        // Explicit opt-out or a test binary disables;
        // nothing else does. In particular there is no
        // CI-env arm: a stray CI=true in an operator
        // shell keeps the tray.
        assert!(headless_from_env(Some("1"), false));
        assert!(headless_from_env(None, true));
        assert!(!headless_from_env(None, false));
        assert!(!headless_from_env(Some(""), false));
        assert!(!headless_from_env(Some("  "), false));
        // The runtime wrapper is headless under cargo
        // test by construction (cfg!(test)).
        assert!(runtime_headless());
    }

    #[test]
    fn headless_handle_is_noop_and_never_hides() {
        let mut handle = TrayHandle::new();
        handle.ensure_started_with(true);
        assert_eq!(handle.backend(), TrayBackend::NoOp);
        assert!(!handle.is_active(), "no OS tray in headless tests");
        assert!(!handle.may_hide(), "no live tray, never hide");
        assert!(!app_may_hide_to_tray(false));
        assert!(app_may_hide_to_tray(true));
        assert!(handle.poll_actions().is_empty());
        // Status still derives and updates headlessly.
        let mut state = AppState::new(true);
        state.characters.push(character("Amara Lin"));
        state.active_character_id = Some(900000001);
        let line = handle.update(&state).to_string();
        assert_eq!(line, "Vardis - Amara Lin - no alerts");
        assert_eq!(handle.status_line(), line);
    }

    #[test]
    fn ensure_started_is_one_shot() {
        let mut handle = TrayHandle::new();
        handle.ensure_started_with(true);
        handle.ensure_started_with(false);
        assert_eq!(
            handle.backend(),
            TrayBackend::NoOp,
            "first decision sticks; a later frame never retries blindly"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_backend_is_always_noop() {
        // Compile-time twin of the Cargo gating proof:
        // this target has no tray-icon dependency at
        // all (see the DECISIONS.md cargo-tree record).
        let mut handle = TrayHandle::new();
        handle.ensure_started_with(false);
        assert_eq!(handle.backend(), TrayBackend::NoOp);
        assert!(!handle.is_active());
    }
}
