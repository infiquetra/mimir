use super::{widgets, Ui, TOKENS};
use crate::{
    app::duel::Chart,
    fitting::duel_sim::{Tick, HORIZON},
};
use egui_plot::{AxisHints, Line, LineStyle, Plot, Points, VLine};

fn plot(id: egui::Id, x: &'static str, y: &'static str, width: f64, height: f64) -> Plot<'static> {
    Plot::new(id)
        .height(TOKENS.aar_plot_height_compact)
        .allow_zoom(false)
        .allow_drag(false)
        .allow_scroll(false)
        .include_x(0.)
        .include_x(width)
        .include_y(0.)
        .include_y(height)
        .custom_x_axes(vec![AxisHints::new_x()
            .tick_label_font(TOKENS.typography.small_font())
            .formatter(move |mark, _| format!("{:.0} {x}", mark.value))])
        .custom_y_axes(vec![AxisHints::new_y()
            .tick_label_font(TOKENS.typography.small_font())
            .formatter(move |mark, _| format!("{:.0}{y}", mark.value))])
}

fn time(event: Option<u16>) -> String {
    event.map_or_else(|| "—".into(), |s| format!("{s} s"))
}

pub(super) fn show(ui: &mut Ui, chart: &Chart, scrub: &mut u16, distance: &mut f64) {
    let run = &chart.run;
    let id = ui.scope_id().with("tactical_projection");
    let events = [
        ("Cap dry", TOKENS.brass_sight, run.pilot_dry),
        ("Pilot break", TOKENS.negative, run.pilot_break),
        ("Stack break", TOKENS.positive, run.stack_break),
    ];
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        for (name, color, value) in events {
            ui.colored_label(color, name);
            ui.label(widgets::numeric_text(time(value)).color(color));
            ui.separator();
        }
        ui.label(format!("Initial transversal {:.0} m/s", run.transversal_ms));
        ui.colored_label(TOKENS.text_muted, "— No event before stop");
    });
    let mut hover = None;
    let latest = &run.ticks[usize::from(*scrub)];
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Pilot integrity");
        ui.add(egui::Slider::new(scrub, 0..=HORIZON).text("Tick (s)"));
        for (name, value, color) in [
            ("Shield", latest.pilot.hp[0], TOKENS.cyan_telemetry),
            ("Armor", latest.pilot.hp[1], TOKENS.brass_sight),
            ("Hull", latest.pilot.hp[2], TOKENS.negative),
        ] {
            ui.label(widgets::numeric_text(format!("{name} {value:.0} HP")).color(color));
        }
        if latest.pilot.reloading > 0 {
            ui.colored_label(
                TOKENS.warning,
                format!("{} reloading", latest.pilot.reloading),
            );
        }
    });
    let lines = |get: &dyn Fn(&Tick) -> f64| {
        run.ticks
            .iter()
            .enumerate()
            .map(|(s, t)| [s as f64, get(t)])
            .collect::<Vec<_>>()
    };
    let series = |key| {
        let x = egui::Vec2b::new(true, false);
        plot(id.with(key), "s", "%", f64::from(HORIZON), 100.)
            .link_axis(id.with("duration"), x)
            .link_cursor(id.with("position"), x)
    };
    let mut inspect = |p: &mut egui_plot::PlotUi<'_>| {
        p.vline(VLine::new("Inspect", f64::from(*scrub)).color(TOKENS.text_muted));
        if p.response().clicked() {
            hover = p.pointer_coordinate();
        }
    };
    series("layers").show(ui, |p| {
        for (i, (name, color)) in [
            ("Shield", TOKENS.cyan_telemetry),
            ("Armor", TOKENS.brass_sight),
            ("Hull", TOKENS.negative),
        ]
        .into_iter()
        .enumerate()
        {
            if chart.pilot.hp[i] > 0. {
                p.line(
                    Line::new(name, lines(&|t| 100. * t.pilot.hp[i] / chart.pilot.hp[i]))
                        .color(color),
                );
            }
        }
        inspect(p);
    });
    let hp = |t: &Tick| t.threats.iter().flat_map(|s| s.hp).sum::<f64>();
    let total = hp(&run.ticks[0]);
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Capacitor and opposition");
        ui.colored_label(
            TOKENS.brass_sight,
            format!("Pilot {:.0} GJ", latest.pilot.cap_gj),
        );
        ui.colored_label(TOKENS.positive, format!("Stack {:.0} HP", hp(latest)));
        ui.colored_label(TOKENS.text_muted, "Values held after break");
    });
    series("pressure").show(ui, |p| {
        p.line(
            Line::new(
                "Capacitor",
                lines(&|t| 100. * t.pilot.cap_gj / chart.pilot.capacitor_gj),
            )
            .color(TOKENS.brass_sight),
        );
        p.line(
            Line::new("Stack integrity", lines(&|t| 100. * hp(t) / total)).color(TOKENS.positive),
        );
        inspect(p);
    });
    if let Some(point) = hover {
        *scrub = point.x.round().clamp(0., f64::from(HORIZON)) as u16;
    }
    let far = if chart.orbit.distance_m > 30_000. {
        150.
    } else {
        30.
    };
    let controls = if chart.orbit.pilot_orbits {
        chart.stack.as_slice()
    } else {
        std::slice::from_ref(&chart.pilot)
    };
    let limits = [
        (
            "Web",
            controls.iter().map(|h| h.web_m).fold(0., f64::max) / 1000.,
        ),
        (
            "Scram",
            controls.iter().map(|h| h.scram_m).fold(0., f64::max) / 1000.,
        ),
    ];
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Range crossover");
        for (name, color, _) in events {
            ui.colored_label(color, name);
        }
        for (name, km) in limits {
            if km > 0. {
                ui.colored_label(TOKENS.cyan_telemetry, format!("{name} {km:.1} km"));
            }
        }
        if chart.bands.len() <= 30 {
            ui.colored_label(TOKENS.text_muted, "Sampling distances…");
        } else {
            ui.colored_label(TOKENS.text_muted, "Select a distance · Gaps mean no event");
        }
    });
    plot(id.with("band"), "km", " s", far, f64::from(HORIZON)).show(ui, |p| {
        for (name, km) in limits {
            if km > 0. && km <= far {
                p.vline(
                    VLine::new(name, km)
                        .style(LineStyle::dashed_dense())
                        .color(TOKENS.cyan_telemetry),
                );
            }
        }
        // Never connect two events across a band in which neither occurred.
        for (i, (name, color, _)) in events.into_iter().enumerate() {
            for section in chart
                .bands
                .split(|(_, events)| events[i].is_none())
                .filter(|s| !s.is_empty())
            {
                let data: Vec<_> = section
                    .iter()
                    .map(|(km, events)| [*km, f64::from(events[i].unwrap())])
                    .collect();
                p.points(Points::new(name, data.clone()).radius(2.).color(color));
                if data.len() > 1 {
                    p.line(Line::new(name, data).color(color));
                }
            }
        }
        p.vline(VLine::new("Range", chart.orbit.distance_m / 1000.).color(TOKENS.text_primary));
        if p.response().clicked() {
            if let Some(point) = p.pointer_coordinate() {
                *distance = point.x.clamp(0.5, far) * 1000.;
            }
        }
    });
}
