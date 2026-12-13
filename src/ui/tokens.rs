//! Centralized Astrometric design tokens (#652).
//!
//! Every color, spacing step, corner radius, and type size
//! in the shell and views resolves through
//! [`DesignTokens`] (the single `TOKENS` constant). Inline
//! `Color32::from_rgb` literals are forbidden outside this
//! file; the permanent guard test
//! `no_inline_rgb_literals_outside_tokens` walks
//! `src/ui/` and `src/app/` on every `cargo test` run and
//! fails on any violation, binding every later UI card.
//!
//! Palette roles follow the Astrometric spec
//! (`visual-design-tokens-and-canvases.md`): deep obsidian
//! surfaces, brass sight accent, cyan telemetry accent,
//! strict 3-size body typography (18 / 13.5 / 12 px) with
//! tabular numerals for every numeric readout. Exact
//! shades preserve the shipped theme where the spec is
//! silent so the gate changes structure, not identity.
//! Logs nothing (render-cadence constants).

use egui::{Color32, FontId};

/// egui substitutes the active tab's ink at paint time for this text-layout sentinel.
pub const INHERIT_TEXT_COLOR: Color32 = Color32::PLACEHOLDER;

/// Strict 3-size body typography plus tabular numerals.
/// Sizes are points; `mono` backs every ISK, DPS, EHP,
/// volume, and countdown readout (monospace digits are
/// tabular by construction).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Typography {
    /// Single focal instrument readout, outside the three body sizes.
    pub focal: f32,
    /// Panel and section headings (18 px).
    pub heading: f32,
    /// Primary row and control body (13.5 px).
    pub body: f32,
    /// Compact table and axis labels (12 px floor; never
    /// smaller anywhere in the UI).
    pub small: f32,
    /// Tabular numeral size (12 px, monospace family).
    pub mono: f32,
}

impl Typography {
    pub fn heading_font(&self) -> FontId {
        FontId::proportional(self.heading)
    }

    pub fn body_font(&self) -> FontId {
        FontId::proportional(self.body)
    }

    pub fn small_font(&self) -> FontId {
        FontId::proportional(self.small)
    }

    /// Tabular numeral font: monospace family, so digit
    /// columns never jitter as values tick.
    pub fn mono_font(&self) -> FontId {
        FontId::monospace(self.mono)
    }
}

/// The Astrometric token set. One `const` instance
/// ([`TOKENS`]) is the single source of truth; `theme.rs`
/// re-exports its fields under the shipped constant names.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesignTokens {
    // Surfaces (deep obsidian-slate elevation steps).
    pub bg_abyss: Color32,
    pub bg_deck: Color32,
    pub bg_panel: Color32,
    pub bg_card: Color32,
    pub bg_card_elevated: Color32,
    pub bg_input: Color32,
    pub bg_faint: Color32,
    pub bg_hover: Color32,
    /// Opaque surface for the selected pilot, workspace and text selection.
    pub bg_brass_tint: Color32,
    // Strokes.
    pub stroke_hairline: Color32,
    pub stroke_strong: Color32,
    // Accents.
    pub brass_sight: Color32,
    pub cyan_telemetry: Color32,
    pub accent_fill: Color32,
    // Text.
    pub text_primary: Color32,
    /// Secondary body text; WCAG AA (>= 4.5:1) on both
    /// `bg_panel` and `bg_card_elevated` by test.
    pub text_muted: Color32,
    /// Disabled and axis-tick ink only; never body text
    /// (below AA by design, like every disabled style).
    pub text_disabled: Color32,
    // Status.
    pub positive: Color32,
    pub positive_bg: Color32,
    pub negative: Color32,
    pub negative_bg: Color32,
    pub warning: Color32,
    pub warning_bg: Color32,
    pub danger: Color32,
    // EVE damage channels.
    pub dmg_em: Color32,
    pub dmg_thermal: Color32,
    pub dmg_kinetic: Color32,
    pub dmg_explosive: Color32,
    // Security bands.
    pub sec_high: Color32,
    pub sec_low: Color32,
    pub sec_null: Color32,
    pub sec_wh: Color32,
    // Shape and rhythm.
    pub radius_control: u8,
    pub radius_card: u8,
    pub radius_window: u8,
    pub spacing_item_x: f32,
    pub spacing_item_y: f32,
    pub typography: Typography,
    // Wormhole Subway strip geometry (#646 repair): every
    // strip measurement resolves through these fields.
    pub strip_height: f32,
    pub strip_node_radius: f32,
    pub strip_mass_ring_radius: f32,
    pub strip_eol_ring_radius: f32,
    pub strip_inset_x: f32,
    pub strip_center_drop: f32,
    pub strip_name_offset_y: f32,
    pub strip_weather_offset_y: f32,
    pub strip_mass_offset_y: f32,
    pub strip_eol_offset_y: f32,
    pub strip_connector_width: f32,
    pub strip_node_stroke: f32,
    pub strip_ring_stroke: f32,
    pub strip_dash_step_deg: f32,
    pub strip_dash_arc_deg: f32,
    pub strip_min_width: f32,
    // Mining gauge/bar geometry (#648 repair): arc gauges and bars
    // resolve every measurement through these fields.
    pub gauge_size: f32,
    pub gauge_radius: f32,
    pub gauge_stroke: f32,
    pub gauge_steps: usize,
    pub bar_height: f32,
    pub bar_min_width: f32,
    // Corporation gauge-bar geometry (#649 repair): the
    // horizontal bar in `ui::corporation::gauge_bar` resolves
    // every measurement through these fields.
    pub bar_available_min: f32,
    pub bar_width_fraction: f32,
    pub bar_max_width: f32,
    pub bar_stroke: f32,
    pub bar_fill_min: f32,
    // Radial fitting wheel geometry (#640, repair): the
    // wheel and its gauges resolve every measurement
    // through these fields. Ring radii are DERIVED in
    // `radial_fit` from pixel spacing (`radial_slot_size +
    // radial_ring_gap` between adjacent ring centers), so
    // 32px slot hit rects can never overlap at the
    // wheel's required size; the hub inside the innermost
    // ring keeps at least `radial_hub_radius`. Gauge and
    // center fractions are of the actual hub radius.
    pub radial_slot_size: f32,
    pub radial_ring_gap: f32,
    pub radial_hub_radius: f32,
    pub radial_ring_band_frac: f32,
    pub radial_ring_stroke: f32,
    pub radial_gauge_radius_fracs: [f32; 3],
    pub radial_gauge_stroke: f32,
    pub radial_gauge_sweep_deg: f32,
    pub radial_center_frac: f32,
    pub radial_ring_stagger_deg: f32,
    pub radial_bar_width: f32,
    pub radial_bar_height: f32,
    // Polar envelope canvas geometry (#640).
    pub polar_height: f32,
    pub polar_axis_pad_left: f32,
    pub polar_axis_pad_bottom: f32,
    pub polar_contour_stroke: f32,
    // Sankey-DAG canvas geometry (#643): node cards, layout
    // spacing, coverage rings, and throughput ribbons in
    // `ui::canvases::sankey_dag` resolve every measurement
    // through these fields.
    pub sankey_node_width: f32,
    pub sankey_node_height: f32,
    pub sankey_rank_gap: f32,
    pub sankey_layer_gap: f32,
    pub sankey_min_height: f32,
    pub sankey_ring_size: f32,
    pub sankey_ring_stroke: f32,
    pub sankey_ring_segments: usize,
    pub sankey_ribbon_min_width: f32,
    pub sankey_ribbon_max_width: f32,
    pub sankey_ribbon_scale: f32,
    pub sankey_ribbon_segments: usize,
    pub sankey_ribbon_gamma: f32,
    pub sankey_bottleneck_stroke: f32,
    // Sankey fit/host geometry (#643 repair): canvas height cap,
    // fit-to-viewport padding and scale range, and the node card
    // stroke/min-width literals the review called out.
    pub sankey_max_height: f32,
    pub sankey_fit_pad: f32,
    pub sankey_min_scale: f32,
    pub sankey_max_scale: f32,
    /// Initial fit scale floor: readable on open even when
    /// the graph then extends past the viewport (user zoom
    /// may still go below this via `sankey_min_scale`).
    pub sankey_fit_min_scale: f32,
    /// Horizontal clearance kept beside node-body actions
    /// so snarl pins never overlap card controls.
    pub sankey_pin_clearance: f32,
    pub sankey_node_stroke: f32,
    pub sankey_node_body_width: f32,
    // Star Map canvas geometry (#645): billboard sizes,
    // hover pick radius, canvas floor, and layer alphas
    // resolve through these fields like every other
    // canvas measurement.
    pub starmap_canvas_min_height: f32,
    pub starmap_star_size_px: f32,
    pub starmap_star_size_selected_px: f32,
    pub starmap_pick_radius_px: f32,
    pub starmap_gate_alpha: f32,
    pub starmap_sphere_alpha: f32,
    pub starmap_cpu_star_radius: f32,
    // Star Map layout/interaction literals (#645 repair,
    // P3): canvas sizing, CPU-fallback strokes, ring
    // pads, camera input sensitivities, and the
    // off-canvas cull margin all resolve here.
    pub starmap_canvas_height_frac: f32,
    pub starmap_canvas_max_height: f32,
    pub starmap_canvas_min_width: f32,
    pub starmap_border_stroke: f32,
    pub starmap_gate_stroke: f32,
    pub starmap_sphere_stroke: f32,
    pub starmap_route_stroke: f32,
    pub starmap_ring_stroke: f32,
    pub starmap_hover_ring_pad: f32,
    pub starmap_selected_ring_pad: f32,
    pub starmap_orbit_sensitivity: f32,
    pub starmap_zoom_sensitivity: f32,
    pub starmap_cull_margin_px: f32,
    // Combat AAR geometry (#641): timeline plot heights,
    // damage-share bar, and scrubber thumb stroke resolve
    // through these fields like every other canvas.
    pub aar_plot_height: f32,
    pub aar_plot_height_compact: f32,
    pub aar_bar_height: f32,
    pub aar_bar_min_width: f32,
    pub aar_scrub_stroke: f32,
    // Intel threat pulse geometry (#647): CPU-fallback
    // ring stroke/pad and the GPU billboard size boost at
    // full threat resolve through these fields.
    pub starmap_threat_stroke: f32,
    pub starmap_threat_ring_pad: f32,
    pub starmap_threat_size_boost: f32,
    // Campaigns geometry (#650): Command Deck progress
    // bar width resolves through this field.
    pub campaigns_bar_width: f32,
    // Floating tactical HUD geometry, shared with the native panel.
    pub hud_width: f32,
    pub hud_min_width: f32,
    pub hud_height: f32,
    pub hud_padding_x: f32,
    pub hud_row_height: f32,
    pub hud_border_width: f32,
    pub hud_radius: u8,
    pub strip_caption: f32,
    pub strip_grip: f32,
    pub strip_action: f32,
}

impl DesignTokens {
    /// The Astrometric palette. The only place in the
    /// crate where `Color32::from_rgb` literals may exist.
    pub const fn astrometric() -> Self {
        Self {
            hud_width: 360.0,
            strip_caption: 32.0,
            strip_grip: 12.0,
            strip_action: 56.0,
            hud_min_width: 260.0,
            hud_height: 56.0,
            hud_padding_x: 12.0,
            hud_row_height: 20.0,
            hud_border_width: 1.0,
            hud_radius: 8,
            bg_abyss: Color32::from_rgb(0x07, 0x0A, 0x10),
            bg_deck: Color32::from_rgb(0x0D, 0x12, 0x1B),
            bg_panel: Color32::from_rgb(0x12, 0x19, 0x26),
            bg_card: Color32::from_rgb(0x17, 0x1F, 0x2C),
            bg_card_elevated: Color32::from_rgb(0x18, 0x22, 0x33),
            bg_input: Color32::from_rgb(0x0A, 0x0E, 0x14),
            bg_faint: Color32::from_rgb(0x15, 0x1D, 0x29),
            bg_hover: Color32::from_rgb(0x22, 0x30, 0x44),
            bg_brass_tint: Color32::from_rgb(0x23, 0x22, 0x23),
            stroke_hairline: Color32::from_rgb(0x24, 0x32, 0x4A),
            stroke_strong: Color32::from_rgb(0x33, 0x41, 0x55),
            brass_sight: Color32::from_rgb(0xE5, 0xB5, 0x67),
            cyan_telemetry: Color32::from_rgb(0x38, 0xBD, 0xF8),
            accent_fill: Color32::from_rgb(0x16, 0x4E, 0x63),
            text_primary: Color32::from_rgb(0xE6, 0xED, 0xF7),
            text_muted: Color32::from_rgb(0x8B, 0x9B, 0xB4),
            text_disabled: Color32::from_rgb(0x64, 0x74, 0x8B),
            positive: Color32::from_rgb(0x34, 0xD3, 0x99),
            positive_bg: Color32::from_rgb(0x0E, 0x2A, 0x22),
            negative: Color32::from_rgb(0xF8, 0x71, 0x71),
            negative_bg: Color32::from_rgb(0x33, 0x14, 0x18),
            warning: Color32::from_rgb(0xF5, 0x9E, 0x0B),
            warning_bg: Color32::from_rgb(0x2B, 0x21, 0x11),
            danger: Color32::from_rgb(0xEF, 0x44, 0x44),
            dmg_em: Color32::from_rgb(0x38, 0xBD, 0xF8),
            dmg_thermal: Color32::from_rgb(0xF8, 0x71, 0x71),
            dmg_kinetic: Color32::from_rgb(0x94, 0xA3, 0xB8),
            dmg_explosive: Color32::from_rgb(0xFB, 0xBF, 0x24),
            sec_high: Color32::from_rgb(0x22, 0xD3, 0xEE),
            sec_low: Color32::from_rgb(0xF5, 0x9E, 0x0B),
            sec_null: Color32::from_rgb(0xEF, 0x44, 0x44),
            sec_wh: Color32::from_rgb(0xA8, 0x55, 0xF7),
            radius_control: 6,
            radius_card: 8,
            radius_window: 8,
            spacing_item_x: 8.0,
            spacing_item_y: 6.0,
            strip_height: 132.0,
            strip_node_radius: 15.0,
            strip_mass_ring_radius: 18.0,
            strip_eol_ring_radius: 21.0,
            strip_inset_x: 56.0,
            strip_center_drop: 8.0,
            strip_name_offset_y: 30.0,
            strip_weather_offset_y: 44.0,
            strip_mass_offset_y: 58.0,
            strip_eol_offset_y: -30.0,
            strip_connector_width: 2.0,
            strip_node_stroke: 2.5,
            strip_ring_stroke: 2.0,
            strip_dash_step_deg: 36.0,
            strip_dash_arc_deg: 18.0,
            strip_min_width: 320.0,
            gauge_size: 120.0,
            gauge_radius: 48.0,
            gauge_stroke: 6.0,
            gauge_steps: 48,
            bar_height: 14.0,
            bar_min_width: 80.0,
            bar_available_min: 120.0,
            bar_width_fraction: 0.55,
            bar_max_width: 320.0,
            bar_stroke: 1.0,
            bar_fill_min: 0.5,
            radial_slot_size: 32.0,
            radial_ring_gap: 10.0,
            radial_hub_radius: 52.0,
            radial_ring_band_frac: 0.055,
            radial_ring_stroke: 1.5,
            radial_gauge_radius_fracs: [0.92, 0.76, 0.60],
            radial_gauge_stroke: 4.0,
            radial_gauge_sweep_deg: 270.0,
            radial_center_frac: 0.45,
            radial_ring_stagger_deg: 22.5,
            radial_bar_width: 120.0,
            radial_bar_height: 10.0,
            polar_height: 260.0,
            polar_axis_pad_left: 44.0,
            polar_axis_pad_bottom: 22.0,
            polar_contour_stroke: 1.0,
            sankey_node_width: 190.0,
            // Layout pitch must cover the tallest measured card
            // (header + 4 body lines + toggle button at shell
            // fonts); a smaller pitch lets cards overlap, and
            // which card wins the overlap follows snarl's
            // hash-ordered draw order — nondeterministic pixels.
            sankey_node_height: 132.0,
            sankey_rank_gap: 40.0,
            sankey_layer_gap: 26.0,
            sankey_min_height: 340.0,
            sankey_ring_size: 22.0,
            sankey_ring_stroke: 3.0,
            sankey_ring_segments: 28,
            sankey_ribbon_min_width: 1.5,
            sankey_ribbon_max_width: 14.0,
            sankey_ribbon_scale: 3.2,
            sankey_ribbon_segments: 14,
            sankey_ribbon_gamma: 0.42,
            sankey_bottleneck_stroke: 2.0,
            sankey_max_height: 560.0,
            sankey_fit_pad: 16.0,
            sankey_min_scale: 0.05,
            sankey_max_scale: 2.0,
            sankey_fit_min_scale: 0.70,
            sankey_pin_clearance: 28.0,
            sankey_node_stroke: 1.0,
            // Body width pinned below the layout card width so
            // snarl's frame/pin chrome lands the TOTAL card at
            // the layout pitch and ribbons keep their gap.
            sankey_node_body_width: 122.0,
            starmap_canvas_min_height: 360.0,
            starmap_star_size_px: 7.0,
            starmap_star_size_selected_px: 13.0,
            starmap_pick_radius_px: 10.0,
            starmap_gate_alpha: 0.28,
            starmap_sphere_alpha: 0.16,
            starmap_cpu_star_radius: 1.6,
            starmap_canvas_height_frac: 0.46,
            starmap_canvas_max_height: 540.0,
            starmap_canvas_min_width: 120.0,
            starmap_border_stroke: 1.0,
            starmap_gate_stroke: 1.0,
            starmap_sphere_stroke: 1.5,
            starmap_route_stroke: 2.0,
            starmap_ring_stroke: 1.5,
            starmap_hover_ring_pad: 2.0,
            starmap_selected_ring_pad: 2.5,
            starmap_orbit_sensitivity: 0.0055,
            starmap_zoom_sensitivity: 0.0012,
            starmap_cull_margin_px: 20.0,
            aar_plot_height: 150.0,
            aar_plot_height_compact: 110.0,
            aar_bar_height: 14.0,
            aar_bar_min_width: 120.0,
            aar_scrub_stroke: 1.5,
            starmap_threat_stroke: 1.5,
            starmap_threat_ring_pad: 3.0,
            starmap_threat_size_boost: 0.8,
            campaigns_bar_width: 160.0,
            typography: Typography {
                focal: 22.0,
                heading: 18.0,
                body: 13.5,
                small: 12.0,
                mono: 12.0,
            },
        }
    }
}

/// The single token instance every surface consumes.
pub const TOKENS: DesignTokens = DesignTokens::astrometric();

/// Shared `egui_table` metrics (Pantry and Assets virtualized
/// tables): one header height and one fixed row height so every
/// stock table keeps the same instrument rhythm. Lives beside
/// [`TOKENS`] because table geometry is a cross-view decision,
/// unlike per-view column widths.
pub const TABLE_HEADER_HEIGHT: f32 = 28.0;
pub const TABLE_ROW_HEIGHT: f32 = 28.0;

/// WCAG relative luminance of an opaque color.
pub fn relative_luminance(color: Color32) -> f64 {
    fn linear(channel: u8) -> f64 {
        let value = f64::from(channel) / 255.0;
        if value <= 0.03928 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
}

/// WCAG contrast ratio between two opaque colors,
/// `(lighter + 0.05) / (darker + 0.05)`.
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn hud_pill_contrast_survives_dark_text_backdrop_and_bright_panel_backdrop() {
        let alpha = crate::hud::model::HUD_MIN_OPACITY;
        let composite = |color: Color32, behind: f32| {
            let [r, g, b, _] = color
                .to_array()
                .map(|v| (f32::from(v) * alpha + behind * (1.0 - alpha)).round() as u8);
            Color32::from_rgb(r, g, b)
        };
        let background = composite(TOKENS.bg_panel, 255.0);
        for ink in [
            TOKENS.text_muted,
            TOKENS.text_primary,
            TOKENS.cyan_telemetry,
            TOKENS.warning,
            TOKENS.brass_sight,
        ] {
            let ratio = contrast_ratio(composite(ink, 0.0), background);
            assert!(ratio >= 4.5, "HUD contrast {ratio:.2} below 4.5");
        }
    }

    #[test]
    fn wcag_aa_contrast_for_body_text_on_surfaces() {
        // Acceptance: >= 4.5:1 for primary and muted
        // (informational secondary) text against panel,
        // card, and elevated surfaces — card is where most
        // text actually sits. Hand-computed references:
        // primary on panel 14.94, muted on elevated 5.66
        // (the tightest pair).
        for (label, ratio) in [
            (
                "primary/panel",
                contrast_ratio(TOKENS.text_primary, TOKENS.bg_panel),
            ),
            (
                "primary/card",
                contrast_ratio(TOKENS.text_primary, TOKENS.bg_card),
            ),
            (
                "primary/elevated",
                contrast_ratio(TOKENS.text_primary, TOKENS.bg_card_elevated),
            ),
            (
                "muted/panel",
                contrast_ratio(TOKENS.text_muted, TOKENS.bg_panel),
            ),
            (
                "muted/card",
                contrast_ratio(TOKENS.text_muted, TOKENS.bg_card),
            ),
            (
                "muted/elevated",
                contrast_ratio(TOKENS.text_muted, TOKENS.bg_card_elevated),
            ),
            (
                "muted/selection",
                contrast_ratio(TOKENS.text_muted, TOKENS.bg_brass_tint),
            ),
            (
                "brass/selection",
                contrast_ratio(TOKENS.brass_sight, TOKENS.bg_brass_tint),
            ),
        ] {
            assert!(
                ratio >= 4.5,
                "{label} contrast {ratio:.2} below WCAG AA 4.5"
            );
        }
        // Primary text clears the >= 7:1 high-contrast bar.
        assert!(contrast_ratio(TOKENS.text_primary, TOKENS.bg_panel) >= 7.0);
    }

    #[test]
    fn typography_is_strict_three_size_body_with_tabular_mono() {
        let typo = TOKENS.typography;
        assert_eq!(typo.heading, 18.0);
        assert_eq!(typo.body, 13.5);
        assert_eq!(typo.small, 12.0);
        assert_eq!(typo.mono, 12.0);
        assert_eq!(typo.mono_font().family, egui::FontFamily::Monospace);
        assert_eq!(typo.body_font().family, egui::FontFamily::Proportional);
    }

    fn rust_files(root: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// Permanent guard (#652): no color literal or named
    /// egui color constant may exist outside this file
    /// (repair-extended: `from_gray`/`from_black_alpha`/
    /// `from_white_alpha`/`from_hex` and named constants
    /// like `LIGHT_RED` included; only `TRANSPARENT` is
    /// allowed as it carries no palette decision).
    /// Needles are assembled from parts so this test never
    /// trips itself; this file is excluded by path anyway.
    #[test]
    fn no_inline_rgb_literals_outside_tokens() {
        let needles: Vec<String> = [
            ["Color32::from", "_rgb"].concat(),
            ["Color32::from", "_gray"].concat(),
            ["Color32::from", "_black_alpha"].concat(),
            ["Color32::from", "_white_alpha"].concat(),
            ["Color32::from", "_hex"].concat(),
        ]
        .into_iter()
        .collect();
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let tokens_path = manifest.join("src/ui/tokens.rs");
        let mut files = Vec::new();
        rust_files(&manifest.join("src/ui"), &mut files);
        rust_files(&manifest.join("src/app"), &mut files);
        assert!(!files.is_empty(), "guard must scan real files");
        let mut violations: Vec<String> = Vec::new();
        for file in files {
            if file == tokens_path {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            if needles.iter().any(|needle| text.contains(needle.as_str())) {
                violations.push(file.display().to_string());
                continue;
            }
            // Named Color32 constants (LIGHT_RED et al.):
            // any `Color32::UPPERCASE` other than
            // TRANSPARENT bypasses the tokens.
            for (at, _) in text.match_indices("Color32::") {
                let rest = &text[at + "Color32::".len()..];
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_uppercase() || *c == '_')
                    .collect();
                if ident.len() >= 3 && ident != "TRANSPARENT" {
                    violations.push(format!("{} (Color32::{ident})", file.display()));
                    break;
                }
            }
        }
        assert!(
            violations.is_empty(),
            "inline color literals/constants outside src/ui/tokens.rs: {violations:?}"
        );
    }

    /// Typography guard: no literal `.size(<number>)`
    /// outside tokens/theme (sizes resolve through
    /// `TOKENS.typography`).
    #[test]
    fn no_literal_text_sizes_outside_tokens_and_theme() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let allowed = [
            manifest.join("src/ui/tokens.rs"),
            manifest.join("src/ui/theme.rs"),
        ];
        let mut files = Vec::new();
        rust_files(&manifest.join("src/ui"), &mut files);
        rust_files(&manifest.join("src/app"), &mut files);
        let mut violations: Vec<String> = Vec::new();
        for file in files {
            if allowed.contains(&file) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for (at, _) in text.match_indices(".size(") {
                let rest = &text[at + ".size(".len()..];
                if rest.starts_with(|c: char| c.is_ascii_digit()) {
                    violations.push(file.display().to_string());
                    break;
                }
            }
        }
        assert!(
            violations.is_empty(),
            "literal text sizes outside tokens/theme: {violations:?}"
        );
    }
}
