//! Headless checks for tactical audio Settings controls.

use egui::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use mimir::app::state::View;

use crate::harness;

#[test]
fn audio_spotter_settings_controls_are_visible_in_demo() {
    harness::warm_shared_catalogues();
    for size in harness::VIEWPORTS {
        let mut app = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut app, View::Settings);
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size.0, size.1));
        app.get_by_label("Native speech");
        app.get_by_label("Use local Voice Forge").click();
        app.run_steps(2);
        for (role, label) in [
            (Role::Label, "Tactical audio"),
            (Role::CheckBox, "Enable tactical audio"),
            (Role::CheckBox, "Mute tactical audio"),
            (Role::Slider, "Master volume"),
            (Role::Slider, "Earcon volume"),
            (Role::Slider, "Voice volume"),
            (Role::Slider, "Cue cooldown"),
            (Role::CheckBox, "Use local Voice Forge"),
            (Role::Label, "Demo mode is silent."),
            (Role::TextInput, "Voice Forge endpoint"),
            (Role::TextInput, "Voice Forge voice"),
            (Role::Button, "Apply Voice Forge settings"),
        ] {
            let rect = app.get_by_role_and_label(role, label).rect();
            assert!(
                rect.is_positive() && viewport.contains_rect(rect),
                "{label} is clipped at {size:?}: {rect:?}"
            );
        }
        harness::assert_structural(&app, View::Settings, size);
        // Exercise the real Settings scroll area with Voice Forge expanded.
        let previews = "Enable multibox client previews";
        app.get_by_label(previews).scroll_to_me();
        app.run_steps(3);
        let toggle = app.get_by_label(previews);
        assert!(viewport.contains_rect(toggle.rect()));
        toggle.click();
        app.run_steps(2);
        assert!(app.state().state.multibox.visible);
        assert!(app.state().state.audio.settings.voice_forge);
    }
}

#[test]
fn audio_spotter_settings_controls_change_independent_preferences() {
    let mut app = harness::shell_harness(harness::demo_app(), harness::VIEWPORTS[0]);
    harness::show_view(&mut app, View::Settings);
    assert!(!app.state().state.audio.settings.enabled);
    assert!(!app.state().state.audio.settings.voice_forge);
    app.get_by_label("Enable tactical audio").click();
    app.run_steps(2);
    assert!(app.state().state.audio.settings.enabled);

    app.get_by_label("Mute tactical audio").click();
    app.run_steps(2);
    assert!(app.state().state.audio.settings.muted);
    app.get_by_label("Mute tactical audio").click();
    app.run_steps(2);
    assert!(!app.state().state.audio.settings.muted);

    for (label, value) in [
        ("Master volume", 0.25),
        ("Earcon volume", 0.5),
        ("Voice volume", 0.75),
        ("Cue cooldown", 12.0),
    ] {
        app.get_by_role_and_label(Role::Slider, label)
            .set_value_accesskit(value);
    }
    app.run_steps(2);
    let settings = &app.state().state.audio.settings;
    assert_eq!(
        (settings.master, settings.earcon, settings.voice),
        (0.25, 0.5, 0.75)
    );
    assert_eq!(settings.cooldown_secs, 12);
}

#[test]
fn audio_spotter_voice_forge_applies_only_valid_pairs() {
    let mut app = harness::shell_harness(harness::demo_app(), harness::VIEWPORTS[1]);
    harness::show_view(&mut app, View::Settings);
    app.get_by_label("Use local Voice Forge").click();
    app.run_steps(2);
    assert!(app.state().state.audio.settings.voice_forge);
    let default_endpoint = app.state().state.audio.settings.endpoint.clone();
    let default_voice = app.state().state.audio.settings.voice_id.clone();

    let endpoint = app.get_by_role_and_label(Role::TextInput, "Voice Forge endpoint");
    endpoint.focus();
    endpoint.set_text_value_accesskit("http://example.invalid:9876/v1/audio/speech");
    app.run_steps(2);
    app.get_by_label("Use a loopback speech URL or local Unix socket.");
    assert!(app.state().state.text_input_focused);
    assert!(app
        .get_by_label("Apply Voice Forge settings")
        .accesskit_node()
        .is_disabled());
    assert_eq!(app.state().state.audio.settings.endpoint, default_endpoint);

    let valid_endpoint = "unix:///tmp/vardis-voice-forge.sock";
    app.get_by_role_and_label(Role::TextInput, "Voice Forge endpoint")
        .set_text_value_accesskit(valid_endpoint);
    let voice = app.get_by_role_and_label(Role::TextInput, "Voice Forge voice");
    voice.focus();
    voice.set_text_value_accesskit("");
    app.run_steps(2);
    app.get_by_label("Enter a valid voice identifier.");
    assert!(app
        .get_by_label("Apply Voice Forge settings")
        .accesskit_node()
        .is_disabled());
    assert_eq!(app.state().state.audio.settings.endpoint, default_endpoint);
    assert_eq!(app.state().state.audio.settings.voice_id, default_voice);

    app.get_by_role_and_label(Role::TextInput, "Voice Forge voice")
        .set_text_value_accesskit("navigator");
    app.run_steps(2);
    assert_eq!(app.state().state.audio.settings.endpoint, default_endpoint);
    let apply = app.get_by_label("Apply Voice Forge settings");
    assert!(!apply.accesskit_node().is_disabled());
    apply.click();
    app.run_steps(2);
    let settings = &app.state().state.audio.settings;
    assert_eq!(settings.endpoint, valid_endpoint);
    assert_eq!(settings.voice_id, "navigator");
}
