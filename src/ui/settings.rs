//! Settings and auth: startup view, demo toggle, sign-in status, and
//! the structured in-app log view. Tokens are never shown or logged here.

use crate::app::state::{AppState, AuthState, View};
use crate::multibox::dock_strip::{
    DockStrip, MultiboxLayoutMode, FRAME_RATES, PILOT_HOTKEYS, THUMBNAIL_WIDTHS,
};
use crate::multibox::TccStatus;

const SCREEN_RECORDING_SETTINGS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
const ACCESSIBILITY_SETTINGS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// Bracketed feature tags the log filter can select (design section 1).
pub const LOG_TAGS: [&str; 27] = [
    "[AUTH]",
    "[ESI]",
    "[ASSETS]",
    "[WALLET]",
    "[SKILLS]",
    "[CHAR]",
    "[MARKET]",
    "[INDUSTRY]",
    "[PI]",
    "[FITTING]",
    "[EXPLORE]",
    "[DB]",
    "[DEMO]",
    "[PORTRAIT]",
    "[UI]",
    "[STARTUP]",
    "[PLANS]",
    "[SDE]",
    "[DAEMON]",
    "[PANTRY]",
    "[MINING]",
    "[CORP]",
    "[STARMAP]",
    "[AAR]",
    "[AI]",
    "[INTEL]",
    "[CAMPAIGNS]",
];

type TableGroup = (&'static str, &'static [(&'static str, &'static str)]);
const TABLE_GROUPS: &[TableGroup] = &[
    (
        "Items",
        &[
            ("types", "Types"),
            ("groups", "Groups"),
            ("categories", "Categories"),
        ],
    ),
    (
        "Map",
        &[
            ("mapSolarSystems", "Solar systems"),
            ("mapStargates", "Stargates"),
            ("mapStars", "Stars"),
            ("mapPlanets", "Planets"),
            ("mapMoons", "Moons"),
            ("mapAsteroidBelts", "Asteroid belts"),
        ],
    ),
    (
        "Stations",
        &[
            ("npcStations", "NPC stations"),
            ("npcCorporations", "Owners"),
            ("stationOperations", "Operations"),
        ],
    ),
    (
        "Fitting",
        &[
            ("dogmaAttributes", "Dogma attributes"),
            ("dogmaEffects", "Dogma effects"),
            ("typeDogma", "Type dogma"),
        ],
    ),
    (
        "Industry",
        &[
            ("blueprints", "Blueprints"),
            ("planetSchematics", "Planet schematics"),
        ],
    ),
];

fn table_label(name: &str) -> &str {
    TABLE_GROUPS
        .iter()
        .flat_map(|(_, tables)| tables.iter())
        .find_map(|(key, label)| (*key == name).then_some(*label))
        .unwrap_or(name)
}

/// Pure log filter: substring (case-insensitive) plus optional tag.
/// Malformed lines are kept when they match; nothing panics.
pub fn filter_log_lines<'a>(lines: &'a [String], query: &str, tag: Option<&str>) -> Vec<&'a str> {
    lines
        .iter()
        .map(|line| line.as_str())
        .filter(|line| tag.map(|t| line.contains(t)).unwrap_or(true))
        .filter(|line| query.is_empty() || line.to_lowercase().contains(&query.to_lowercase()))
        .collect()
}

pub fn show_multibox(ui: &mut egui::Ui, state: &mut AppState) {
    let now = state.now_utc();
    let dock = &mut state.multibox;
    if state.demo && dock.status != TccStatus::Demo {
        dock.seed_demo();
    }
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Flight deck");
        if ui
            .checkbox(&mut dock.visible, "Enable multibox client previews")
            .changed()
        {
            tracing::debug!(
                visible = dock.visible,
                "[UI] multibox strip visibility changed"
            );
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Preview rate");
            for fps in FRAME_RATES {
                ui.radio_value(&mut dock.fps, fps, format!("{fps} fps"));
            }
            ui.separator();
            ui.label("Thumbnail width");
            for width in THUMBNAIL_WIDTHS {
                ui.radio_value(&mut dock.width, width, format!("{width} px"));
            }
        });
        ui.checkbox(&mut dock.click_to_focus, "Click a tile to focus its client");
        ui.checkbox(
            &mut dock.cycle_hotkeys,
            "Cycle clients with Control–Option–Left or Right",
        );
        ui.checkbox(
            &mut dock.dim_when_inactive,
            "Dim previews when EVE is inactive",
        );
        if dock.shortcuts_unavailable {
            ui.colored_label(
                super::tokens::TOKENS.warning,
                "One or more requested multibox shortcuts are unavailable.",
            );
        }

        let permission = match dock.status {
            TccStatus::Granted => "Screen Recording and Accessibility are enabled",
            TccStatus::ScreenRecordingDenied => "Screen Recording required · pilot cards only",
            TccStatus::AccessibilityDenied => "Accessibility required · pilot cards only",
            TccStatus::Unavailable if !dock.visible => "Enable previews to check permissions",
            TccStatus::Unavailable => "Live client previews are unavailable",
            TccStatus::Demo => "Demo previews use synthetic tiles",
        };
        ui.label(permission);
        ui.horizontal_wrapped(|ui| {
            let settings_available = !state.demo && cfg!(target_os = "macos");
            ui.add_enabled(
                settings_available,
                egui::Hyperlink::from_label_and_url(
                    "Open Screen Recording settings",
                    SCREEN_RECORDING_SETTINGS,
                ),
            );
            ui.add_enabled(
                settings_available,
                egui::Hyperlink::from_label_and_url(
                    "Open Accessibility settings",
                    ACCESSIBILITY_SETTINGS,
                ),
            );
        });
        egui::CollapsingHeader::new("Omega multiboxing")
            .default_open(true)
            .show(ui, |ui| {
                ui.label("Simultaneous EVE Online clients require Omega on every account.");
                ui.label("Each shortcut or tile click focuses one client.");
            });
        ui.separator();
        ui.strong("Magnetic Dock Strip");
        show_pilot_controls(ui, dock);
        if state.demo {
            super::multibox_strip::show_demo(ui, dock, now);
        }
    });
}

fn show_pilot_controls(ui: &mut egui::Ui, dock: &mut DockStrip) {
    let mut pilots: Vec<_> = dock
        .pilots()
        .iter()
        .map(|pilot| (pilot.name.clone(), Some(pilot.character.is_some())))
        .collect();
    for name in dock.configured_pilots() {
        if !pilots
            .iter()
            .any(|(pilot, _)| pilot.to_lowercase() == name.to_lowercase())
        {
            pilots.push((name.to_owned(), None));
        }
    }
    if pilots.is_empty() {
        ui.label("No EVE pilot windows found");
    }
    for (name, linked) in pilots {
        ui.push_id(&name, |ui| {
            let mut prefs = dock.pilot_settings(&name);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(&mut prefs.enabled, format!("Enable {name} preview"))
                    .changed()
                {
                    dock.set_pilot_enabled(&name, prefs.enabled);
                }
                match linked {
                    Some(false) if dock.status != TccStatus::Demo => {
                        ui.label("Unlinked pilot");
                    }
                    None => {
                        ui.label("Client closed");
                    }
                    _ => {}
                }
                let shortcut_label = |key| match key {
                    None => "Unassigned".to_owned(),
                    Some(key) => format!("F{key}"),
                };
                let label = ui.label(format!("Shortcut for {name}"));
                let shortcut = egui::ComboBox::from_id_salt("pilot_shortcut")
                    .selected_text(shortcut_label(prefs.hotkey))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut prefs.hotkey, None, "Unassigned");
                        for key in PILOT_HOTKEYS {
                            ui.add_enabled_ui(dock.hotkey_available(&name, key), |ui| {
                                ui.selectable_value(
                                    &mut prefs.hotkey,
                                    Some(key),
                                    shortcut_label(Some(key)),
                                );
                            });
                        }
                    });
                shortcut.response.labelled_by(label.id);
                if prefs.hotkey != dock.pilot_settings(&name).hotkey {
                    dock.set_hotkey(&name, prefs.hotkey);
                }

                let detached = prefs.layout == MultiboxLayoutMode::FreeFloatingTiles;
                let action = if detached {
                    format!("Snap {name} to strip")
                } else {
                    format!("Detach {name}")
                };
                if ui.button(action).clicked() {
                    dock.set_detached(&name, !detached);
                }
            });
        });
    }
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState) {
    ui.heading("Settings");

    // --- Auth ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "EVE account (auth)");
        ui.label(format!("Sign-in: {}", state.auth.label()));
        ui.label(format!(
            "{} character(s) added{}",
            state.characters.len(),
            if state.demo { " (demo data)" } else { "" }
        ));
        ui.horizontal(|ui| {
            let enabled = !state.auth.is_busy();
            if ui
                .add_enabled(enabled, egui::Button::new("Add character (EVE SSO)"))
                .clicked()
            {
                tracing::info!("[AUTH] add-character requested from Settings view");
                state.login_requested = true;
                state.status_message =
                    "EVE SSO requested: your browser should open to login.eveonline.com."
                        .to_string();
            }
            if let Some(active_id) = state.active_character_id {
                if ui.button("Log out active character").clicked() {
                    tracing::info!("[AUTH] logout requested from Settings view");
                    state.logout_requested_id = Some(active_id);
                }
            }
        });
        if state.auth == AuthState::Error {
            ui.colored_label(
                super::theme::NEGATIVE,
                "Last sign-in attempt failed; see the log below for details.",
            );
        }
        ui.label(
            egui::RichText::new("Tokens live in the OS keyring and never appear in logs.")
                .color(super::theme::TEXT_SECONDARY),
        );
    });

    // --- Behavior ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Behavior");
        let mut demo = state.demo;
        if ui
            .add_enabled(
                !state.auth.is_busy(),
                egui::Checkbox::new(&mut demo, "Demo mode (offline sample data)"),
            )
            .changed()
        {
            tracing::info!("[UI] demo toggle changed to {}", demo);
            state.demo = demo;
            if demo {
                crate::demo::data::seed_demo_state(state);
            } else {
                state.clear_for_demo_exit();
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Startup view:");
            for view in View::ALL {
                if ui
                    .selectable_label(state.startup_view == view, view.label())
                    .clicked()
                {
                    tracing::info!("[UI] startup view set to {}", view.label());
                    state.startup_view = view;
                    state.status_message = format!(
                        "Startup view set to {} (saved with the next settings write).",
                        view.label()
                    );
                }
            }
        });
        if state.offline {
            ui.label("Status: offline (showing cached data).");
        } else if state.demo {
            ui.label("Status: demo mode (no network).");
        } else {
            ui.label("Status: online mode (live data after sign-in).");
        }
    });

    show_multibox(ui, state);

    // --- AI provider (local / keychain BYOK; shared #641 seam) ---
    // The advisor surfaces' "Configure Local / Keychain AI" CTA
    // lands here (#644). These controls edit the SAME drafts
    // the Combat AAR coaching tab uses, so there is exactly
    // one provider configuration; the key itself lives only
    // in the OS keyring and is never shown or logged.
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "AI provider (local / keychain)");
        ui.horizontal(|ui| {
            ui.label("Route:");
            ui.selectable_value(
                &mut state.combat_aar.ai_mode,
                crate::ai::AiMode::Local,
                "Local endpoint",
            );
            ui.selectable_value(
                &mut state.combat_aar.ai_mode,
                crate::ai::AiMode::Byok,
                "BYOK endpoint",
            );
        });
        ui.horizontal(|ui| {
            let label = ui.label("Base URL:");
            let response = ui.text_edit_singleline(&mut state.combat_aar.ai_base_url);
            let response = response.labelled_by(label.id);
            state.text_input_focused |= response.has_focus();
        });
        ui.horizontal(|ui| {
            let label = ui.label("Model:");
            let response = ui.text_edit_singleline(&mut state.combat_aar.ai_model);
            let response = response.labelled_by(label.id);
            state.text_input_focused |= response.has_focus();
        });
        let status = match state.combat_aar.ai_mode {
            crate::ai::AiMode::Local => "Local endpoint: no key required.".to_string(),
            crate::ai::AiMode::Byok if state.combat_aar.ai_key_present => {
                "BYOK key stored in the OS keychain.".to_string()
            }
            crate::ai::AiMode::Byok => "BYOK key missing: save one to the OS keychain.".to_string(),
        };
        ui.label(format!("Provider status: {status}"));
        if state.combat_aar.ai_mode == crate::ai::AiMode::Byok {
            ui.horizontal(|ui| {
                let label = ui.label("API key:");
                let response = ui.add(
                    egui::TextEdit::singleline(&mut state.combat_aar.ai_key_draft)
                        .password(true)
                        .hint_text("Stored only in the OS keychain"),
                );
                let response = response.labelled_by(label.id);
                state.text_input_focused |= response.has_focus();
                let can_save = !state.demo && !state.combat_aar.ai_key_draft.trim().is_empty();
                if ui
                    .add_enabled(can_save, egui::Button::new("Save key to keychain"))
                    .clicked()
                {
                    tracing::info!("[AI] keychain save requested from Settings view");
                    state.combat_aar.ai_key_save_requested = true;
                }
                if ui
                    .add_enabled(!state.demo, egui::Button::new("Remove key"))
                    .clicked()
                {
                    tracing::info!("[AI] keychain remove requested from Settings view");
                    state.combat_aar.ai_key_delete_requested = true;
                }
            });
            if state.demo {
                ui.label("Demo mode: key storage and AI requests are off; nothing is written or fetched.");
            }
        }
    });

    // --- Pop-out windows & tray (#656) ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Pop-out windows");
        ui.label(
            "Open a workspace in its own window (handy on a second monitor). \
             Closing that window, or its Redock button, returns the pane here.",
        );
        for view in crate::app::viewports::POPOUT_VIEWS {
            let mut detached = state.viewports.is_detached(view);
            if ui
                .add(egui::Checkbox::new(
                    &mut detached,
                    format!("{} in its own window", view.label()),
                ))
                .changed()
            {
                tracing::info!(
                    "[UI] pop-out toggle view={} detached={}",
                    view.label(),
                    detached
                );
                state.viewports.set_detached(view, detached);
                state.status_message = if detached {
                    format!("{} popped out into its own window.", view.label())
                } else {
                    format!("{} redocked into the main window.", view.label())
                };
            }
        }
        ui.label(format!(
            "Menu-bar tray status: {}",
            crate::app::tray::TrayStatus::from_state(state).line()
        ));
        if state.demo {
            ui.label("Pop-out placement is remembered only in live mode.");
        }
    });

    show_static_data(ui, state);

    // --- Local telemetry (daemon, card #655) ---
    show_telemetry_and_logs(ui, state);
}

/// Installed static data and sync controls, also rendered independently in headless tests.
pub fn show_static_data(ui: &mut egui::Ui, state: &mut AppState) {
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Static data (SDE)");
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                super::theme::ACCENT_CYAN,
                format!(
                    "Source: {}",
                    if state.sde_source.is_empty() {
                        "Embedded baseline"
                    } else {
                        &state.sde_source
                    }
                ),
            );
            ui.separator();
            ui.label(format!(
                "Release: {}",
                if state.sde_release.is_empty() {
                    if state.sde_build_number > 0 {
                        "Build only"
                    } else {
                        "Embedded"
                    }
                } else {
                    &state.sde_release
                }
            ));
            let checked = state
                .sde_checked_at
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_else(|| "Never".to_string());
            if state.sde_build_number > 0 {
                ui.label(format!("Build {}", state.sde_build_number));
            }
            ui.separator();
            ui.label(format!("Checked: {checked}"));
        });
        let color = if state.sde_status.contains("failed") || state.sde_status.contains("invalid") {
            super::theme::NEGATIVE
        } else if state.sde_sync_in_flight || state.demo {
            super::theme::TEXT_SECONDARY
        } else {
            super::theme::POSITIVE
        };
        ui.colored_label(color, format!("Status: {}", state.sde_status));
        for (group, tables) in TABLE_GROUPS {
            let synced: Vec<_> = tables
                .iter()
                .filter(|(key, _)| state.sde_synced_tables.iter().any(|t| t.as_str() == *key))
                .map(|(_, label)| *label)
                .collect();
            let embedded: Vec<_> = tables
                .iter()
                .filter(|(key, _)| !state.sde_synced_tables.iter().any(|t| t.as_str() == *key))
                .map(|(_, label)| *label)
                .collect();
            let summary = if synced.is_empty() {
                "embedded".to_string()
            } else if embedded.is_empty() {
                format!("synced ({})", synced.join(", "))
            } else {
                format!(
                    "synced ({}) · embedded ({})",
                    synced.join(", "),
                    embedded.join(", ")
                )
            };
            let color = if synced.is_empty() {
                super::theme::TEXT_SECONDARY
            } else {
                super::theme::TEXT_PRIMARY
            };
            ui.colored_label(color, format!("{group}: {summary}"));
        }
        let updated: Vec<_> = state
            .sde_updated_tables
            .iter()
            .map(|name| table_label(name))
            .collect();
        ui.label(format!(
            "Updated: {}",
            if updated.is_empty() {
                "none".to_string()
            } else {
                updated.join(", ")
            }
        ));
        ui.horizontal(|ui| {
            let label = ui.label("SDE base URL:");
            let response = ui.text_edit_singleline(&mut state.sde_base_url);
            let response = response.labelled_by(label.id);
            state.text_input_focused |= response.has_focus();
            // Persist only on focus loss / Enter / Sync now, never per keystroke.
            let enter_pressed =
                response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if response.lost_focus() || enter_pressed {
                tracing::debug!("[SDE] SDE base URL edit finished; persist requested");
                state.sde_base_url_persist_requested = true;
            }
        });
        ui.label(
            egui::RichText::new("Leave blank for the official CCP source or enter a mirror URL.")
                .color(super::theme::TEXT_SECONDARY),
        );
        let sync_enabled = !state.demo && !state.sde_sync_in_flight;
        if ui
            .add_enabled(sync_enabled, egui::Button::new("Sync now"))
            .clicked()
        {
            tracing::info!("[SDE] sync requested from Settings view");
            state.sde_base_url_persist_requested = true;
            state.sde_sync_requested = true;
            state.status_message = "SDE sync requested.".to_string();
        }
        if state.demo {
            ui.label("Demo mode: SDE sync disabled (no network).");
        } else if state.sde_sync_in_flight {
            ui.label("SDE sync in progress...");
        }
    });
}

fn show_telemetry_and_logs(ui: &mut egui::Ui, state: &mut AppState) {
    // --- Local telemetry (daemon, card #655) ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Local telemetry");
        let mut logs_enabled = state.daemon_logs_enabled;
        if ui
            .add_enabled(
                !state.demo,
                egui::Checkbox::new(&mut logs_enabled, "Watch EVE logs (Gamelogs / Chatlogs)"),
            )
            .changed()
        {
            tracing::info!(
                "[DAEMON] logs watch toggle changed enabled={}",
                logs_enabled
            );
            state.daemon_logs_enabled = logs_enabled;
            state.daemon_logs_enabled_persist_requested = true;
        }
        if state.demo {
            ui.label("Demo mode: log watcher and clipboard monitoring are off.");
        }
        ui.horizontal(|ui| {
            let label = ui.label("EVE logs directory:");
            let response = ui.add_enabled(
                !state.demo,
                egui::TextEdit::singleline(&mut state.eve_logs_dir),
            );
            let response = response.labelled_by(label.id);
            state.text_input_focused |= response.has_focus();
            let enter_pressed =
                response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if response.lost_focus() || enter_pressed {
                tracing::debug!("[DAEMON] EVE logs directory edit finished; persist requested");
                state.eve_logs_dir_persist_requested = true;
            }
        });
        ui.label(format!("Status: {}", state.daemon_status));
        ui.label(format!(
            "Log events this session: {} ({} recent kept)",
            state.daemon_event_count,
            state.recent_log_events.len()
        ));
        let mut opt_in = state.clipboard_opt_in;
        if ui
            .add_enabled(
                !state.demo,
                egui::Checkbox::new(
                    &mut opt_in,
                    "Clipboard recognition (opt-in, off by default)",
                ),
            )
            .changed()
        {
            tracing::info!("[DAEMON] clipboard opt-in changed enabled={}", opt_in);
            state.clipboard_opt_in = opt_in;
            if !opt_in {
                state.clipboard_suggestion = None;
            }
        }
        if cfg!(target_os = "macos") && !state.demo {
            use crate::app::triage::ClipboardShortcut;
            ui.horizontal_wrapped(|ui| {
                ui.label("Check clipboard once");
                for (key, label) in [
                    (ClipboardShortcut::Off, "Off"),
                    (ClipboardShortcut::Control, "Control + Option + C"),
                    (ClipboardShortcut::Command, "Command + Option + C"),
                ] {
                    ui.selectable_value(&mut state.clipboard_shortcut, key, label);
                }
            });
            if state.shortcut_unavailable {
                ui.label("Shortcut unavailable. Select another key combination.");
            }
            ui.label("The shortcut works with monitoring off. It syncs validated probe scans to the current system’s notebook.");
        }
        ui.colored_label(super::theme::TEXT_SECONDARY,
            "Monitoring is session-only. It keeps recognized summaries in memory and skips Local pilot lists. Watch EVE logs is saved.");
    });

    // --- In-flight display ---
    #[cfg(target_os = "macos")]
    super::widgets::card(ui, |ui| {
        use crate::hud::model::{HudPreset, HUD_MIN_OPACITY};
        super::widgets::section_title(ui, "Tactical heads-up display");
        let hud = &mut state.hud;
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(hud.visible, "Show HUD pill").clicked() {
                hud.toggle_visible();
            }
            if ui
                .selectable_label(hud.layout_mode, "HUD layout mode")
                .clicked()
            {
                hud.toggle_layout_mode();
            }
            if hud.layout_mode {
                ui.colored_label(
                    super::tokens::TOKENS.brass_sight,
                    "Drag to position. Turn off to pin.",
                );
            }
        });
        ui.horizontal_wrapped(|ui| {
            for preset in HudPreset::ALL {
                ui.selectable_value(&mut hud.preset, preset, preset.label());
            }
        });
        ui.add(egui::Slider::new(&mut hud.opacity, HUD_MIN_OPACITY..=1.0).text("Opacity"));
        if let Some(width) = hud.layout_width() {
            let tokens = super::tokens::TOKENS;
            ui.add(
                egui::Slider::new(width, tokens.hud_min_width..=tokens.hud_width * 2.0)
                    .integer()
                    .text("Pill width"),
            );
        }
        if !state.demo {
            ui.checkbox(
                &mut hud.enable_layout_shortcut,
                "Control + Option + H toggles layout mode this session",
            );
            if hud.layout_shortcut_unavailable {
                ui.label("Shortcut unavailable. Use the menu bar to toggle layout mode.");
            }
        }
    });

    // --- Keyboard help ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Keyboard");
        ui.monospace("1-9, 0, E views | Ctrl/Cmd+R refresh | / focus search | PgUp/PgDn character | Up/Down table rows");
    });

    // --- Structured log / status view ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "Logs");
        ui.label("Structured tracing output (tokens are never logged).");
        ui.horizontal(|ui| {
            let label = ui.label("Filter:");
            let response = ui.text_edit_singleline(&mut state.log_filter);
            let response = response.labelled_by(label.id);
            if state.focus_search && state.view == View::Settings {
                response.request_focus();
                state.focus_search = false;
            }
            state.text_input_focused |= response.has_focus();
            if ui.button("Clear").clicked() {
                state.log_filter.clear();
                state.log_tag_filter = None;
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(state.log_tag_filter.is_none(), "All tags")
                .clicked()
            {
                state.log_tag_filter = None;
            }
            for tag in LOG_TAGS {
                let selected = state.log_tag_filter.as_deref() == Some(tag);
                if ui.selectable_label(selected, tag).clicked() {
                    tracing::debug!("[UI] log tag filter {}", tag);
                    state.log_tag_filter = if selected {
                        None
                    } else {
                        Some(tag.to_string())
                    };
                }
            }
        });
        let filtered = filter_log_lines(
            &state.log_lines,
            &state.log_filter,
            state.log_tag_filter.as_deref(),
        );
        ui.label(format!(
            "{} of {} log lines",
            filtered.len(),
            state.log_lines.len()
        ));
        egui::ScrollArea::vertical()
            .id_salt("settings_log_scroll")
            .max_height(300.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if filtered.is_empty() {
                    ui.label("No log lines match the current filters.");
                }
                for line in &filtered {
                    ui.monospace(*line);
                }
            });
        if !state.status_message.is_empty() {
            ui.label(format!("Status: {}", state.status_message));
        }
    });

    // --- About ---
    super::widgets::card(ui, |ui| {
        super::widgets::section_title(ui, "About");
        ui.label("Vardis — EVE Online companion (Rust/egui).");
        ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
        ui.label(
            "Data: EVE ESI (esi.evetech.net) after EVE SSO sign-in; demo mode is fully offline.",
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_filter_by_text_and_tag() {
        let lines = vec![
            "INFO [WALLET] balance loaded".to_string(),
            "WARN [AUTH] refresh needed".to_string(),
            "plain line without tag".to_string(),
        ];
        assert_eq!(filter_log_lines(&lines, "", None).len(), 3);
        assert_eq!(filter_log_lines(&lines, "wallet", None).len(), 1);
        assert_eq!(filter_log_lines(&lines, "", Some("[AUTH]")).len(), 1);
        assert_eq!(filter_log_lines(&lines, "zzz", None).len(), 0);
        assert_eq!(filter_log_lines(&[], "", None).len(), 0);
        assert!(LOG_TAGS.contains(&"[WALLET]"));
        assert!(LOG_TAGS.contains(&"[ASSETS]"));
        assert!(LOG_TAGS.contains(&"[MARKET]"));
        assert!(LOG_TAGS.contains(&"[INDUSTRY]"));
        assert!(LOG_TAGS.contains(&"[PI]"));
        assert!(LOG_TAGS.contains(&"[FITTING]"));
        assert!(LOG_TAGS.contains(&"[EXPLORE]"));
        assert!(LOG_TAGS.contains(&"[PORTRAIT]"));
        assert!(LOG_TAGS.contains(&"[PLANS]"));
        assert!(LOG_TAGS.contains(&"[SDE]"));
        assert!(LOG_TAGS.contains(&"[DAEMON]"));
        assert!(LOG_TAGS.contains(&"[PANTRY]"));
        assert!(LOG_TAGS.contains(&"[MINING]"));
        assert!(LOG_TAGS.contains(&"[CORP]"));
        assert!(LOG_TAGS.contains(&"[STARMAP]"));
        assert!(LOG_TAGS.contains(&"[AAR]"));
        assert!(LOG_TAGS.contains(&"[AI]"));
        assert!(LOG_TAGS.contains(&"[INTEL]"));
        assert!(LOG_TAGS.contains(&"[CAMPAIGNS]"));
        assert_eq!(LOG_TAGS.len(), 27);
    }
}
