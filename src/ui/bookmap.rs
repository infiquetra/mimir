//! Station order depth and quantity-specific executable quotes for Market and Industry.

use egui::{pos2, vec2, Align2, Color32, Painter, Rect, RichText, Sense, Stroke, StrokeKind};

use super::{tokens::TOKENS, widgets::format_isk};
use crate::esi::models::RegionalOrder;
use crate::industry_dag::make_vs_buy::{station_fill, VwapFill};

#[derive(Clone, Copy, Debug, PartialEq)]
struct DepthLevel {
    price: f64,
    units: i64,
    cumulative: i64,
}

struct BookSide {
    levels: Vec<DepthLevel>,
    fill: VwapFill,
    is_bid: bool,
}

impl BookSide {
    fn new(mut orders: Vec<&RegionalOrder>, fill: VwapFill, is_bid: bool) -> Self {
        orders.sort_unstable_by(|a, b| {
            let price = a.price.total_cmp(&b.price);
            if is_bid {
                price.reverse()
            } else {
                price
            }
        });
        let mut levels: Vec<DepthLevel> = Vec::new();
        let mut cumulative: i64 = 0;
        for order in orders {
            cumulative = cumulative.saturating_add(order.volume_remain);
            if let Some(level) = levels.last_mut().filter(|level| level.price == order.price) {
                level.units = level.units.saturating_add(order.volume_remain);
                level.cumulative = cumulative;
            } else {
                levels.push(DepthLevel {
                    price: order.price,
                    units: order.volume_remain,
                    cumulative,
                });
            }
        }
        Self {
            levels,
            fill,
            is_bid,
        }
    }

    fn color(&self) -> Color32 {
        if self.is_bid {
            TOKENS.cyan_telemetry
        } else {
            TOKENS.brass_sight
        }
    }

    fn name(&self) -> &'static str {
        if self.is_bid {
            "bid"
        } else {
            "ask"
        }
    }

    fn visible_units(&self) -> i64 {
        self.levels.last().map_or(0, |level| level.cumulative)
    }

    fn slippage(&self) -> Option<f64> {
        let best = self.levels.first()?.price;
        let average = self.fill.vwap?;
        let adverse_change = if self.is_bid {
            best - average
        } else {
            average - best
        };
        let percent = (adverse_change / best * 100.0).max(0.0);
        percent.is_finite().then_some(percent)
    }

    fn unfilled(&self) -> i64 {
        self.fill.wanted - self.fill.filled
    }
}

struct Bookmap {
    bids: BookSide,
    asks: BookSide,
}

impl Bookmap {
    fn new(orders: &[RegionalOrder], station: i64, type_id: i64, quantity: i64) -> Self {
        let (bids, asks) = orders
            .iter()
            .filter(|order| {
                station > 0
                    && type_id > 0
                    && order.location_id == station
                    && order.type_id == type_id
                    && order.volume_remain > 0
                    && order.min_volume >= 0
                    && order.price.is_finite()
                    && order.price > 0.0
            })
            .partition(|order| order.is_buy_order);
        Self {
            bids: BookSide::new(
                bids,
                station_fill(orders, station, type_id, quantity, true),
                true,
            ),
            asks: BookSide::new(
                asks,
                station_fill(orders, station, type_id, quantity, false),
                false,
            ),
        }
    }

    fn sides(&self) -> [&BookSide; 2] {
        [&self.bids, &self.asks]
    }

    fn price_bounds(&self) -> Option<(f64, f64)> {
        let mut min = f64::INFINITY;
        let mut max = 0.0_f64;
        for side in self.sides() {
            if let (Some(first), Some(last)) = (side.levels.first(), side.levels.last()) {
                min = min.min(first.price).min(last.price);
                max = max.max(first.price).max(last.price);
            }
        }
        (min <= max).then_some((min, max))
    }
}

/// Show a resolved item's order depth at the selected station and quote the requested units.
pub fn show(
    ui: &mut egui::Ui,
    name: &str,
    orders: &[RegionalOrder],
    station: i64,
    type_id: i64,
    quantity: i64,
) {
    let book = Bookmap::new(orders, station, type_id, quantity);
    ui.push_id(("bookmap", station, type_id), |ui| {
        ui.label(RichText::new(format!("Bookmap · {name}")).font(TOKENS.typography.heading_font()));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Visible order depth").color(TOKENS.text_muted))
                .on_hover_text("Fill estimates respect minimum order quantities.");
            let target = book.asks.fill.wanted;
            let unit = if target == 1 { "unit" } else { "units" };
            ui.label(
                RichText::new(format!("Target {target} {unit}"))
                    .font(TOKENS.typography.mono_font())
                    .color(TOKENS.text_primary),
            );
        });
        show_chart(ui, name, &book);
        ui.columns(2, |columns| {
            show_quote(&mut columns[0], &book.bids, "Sell to bids");
            show_quote(&mut columns[1], &book.asks, "Buy from asks");
        });
    });
}

fn show_quote(ui: &mut egui::Ui, side: &BookSide, heading: &str) {
    ui.label(RichText::new(heading).strong().color(side.color()));
    if let Some(best) = side.levels.first() {
        ui.label(
            RichText::new(format!("Best {} {}", side.name(), format_isk(best.price)))
                .font(TOKENS.typography.mono_font()),
        );
    }
    let fill = side.fill;
    if fill.filled > 0 {
        let total_label = if fill.complete {
            "total"
        } else {
            "filled subtotal"
        };
        ui.label(
            RichText::new(format!("{} {total_label}", format_isk(fill.total_cost)))
                .font(TOKENS.typography.mono_font())
                .color(side.color()),
        );
        if let Some(average) = fill.vwap {
            let mut detail = format!("Average {}", format_isk(average));
            if let Some(slippage) = side.slippage() {
                detail.push_str(&format!(
                    " · {slippage:.2}% slippage vs best {}",
                    side.name()
                ));
            }
            ui.label(
                RichText::new(detail)
                    .font(TOKENS.typography.mono_font())
                    .color(TOKENS.text_muted),
            );
        }
    } else if fill.wanted > 0 {
        ui.label("No executable fill");
    }
    ui.label(
        RichText::new(format!("{} / {} units filled", fill.filled, fill.wanted))
            .font(TOKENS.typography.mono_font())
            .color(TOKENS.text_muted),
    );
    let unfilled = side.unfilled();
    if unfilled > 0 {
        let unit = if unfilled == 1 { "unit" } else { "units" };
        ui.label(
            RichText::new(format!("{unfilled} {unit} unfilled"))
                .font(TOKENS.typography.mono_font())
                .color(TOKENS.negative),
        );
    }
}

fn show_chart(ui: &mut egui::Ui, name: &str, book: &Bookmap) {
    let width = ui.available_width().max(0.0);
    let height = TOKENS.typography.body * 13.0;
    let (outer, response) =
        ui.allocate_exact_size(vec2(width, height), Sense::focusable_noninteractive());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Image, true, format!("{name} order depth chart"))
    });
    if !ui.is_rect_visible(outer) {
        return;
    }
    let painter = ui.painter().with_clip_rect(outer);
    let focused = response.has_focus();
    let border = if focused {
        TOKENS.cyan_telemetry
    } else {
        TOKENS.stroke_hairline
    };
    painter.rect(
        outer,
        TOKENS.radius_control,
        TOKENS.bg_abyss,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let inset = vec2(
        TOKENS.spacing_item_x,
        TOKENS.typography.mono + TOKENS.spacing_item_y * 2.0,
    );
    let plot = outer.shrink2(inset);
    if !plot.is_positive() {
        return;
    }
    let Some((min_price, max_price)) = book.price_bounds() else {
        painter.text(
            plot.center(),
            Align2::CENTER_CENTER,
            "No orders at this station",
            TOKENS.typography.body_font(),
            TOKENS.text_muted,
        );
        return;
    };

    let target = book.asks.fill.wanted;
    let scale_units = book
        .bids
        .visible_units()
        .max(book.asks.visible_units())
        .max(target);
    let x_for = |price: f64| {
        let fraction = if min_price == max_price {
            0.5
        } else {
            ((price - min_price) / (max_price - min_price)) as f32
        };
        // A little room at either end keeps the first and last walls visible.
        plot.left() + plot.width() * (0.04 + 0.92 * fraction)
    };
    let y_for = |quantity: i64| {
        plot.bottom() - plot.height() * (quantity as f64 / scale_units as f64) as f32
    };
    let grid = Stroke::new(1.0, TOKENS.stroke_hairline);
    for quarter in 0..=4 {
        let fraction = quarter as f32 / 4.0;
        painter.hline(
            plot.x_range(),
            plot.bottom() - plot.height() * fraction,
            grid,
        );
        painter.vline(plot.left() + plot.width() * fraction, plot.y_range(), grid);
    }
    for side in book.sides() {
        paint_side(&painter, plot, side, x_for, y_for);
    }
    if target > 0 {
        let y = y_for(target);
        // Dashed target line leaves both colored step edges legible.
        let segments = (plot.width() / (TOKENS.spacing_item_x * 2.0)).ceil() as usize;
        for i in 0..segments {
            let start = plot.left() + i as f32 * TOKENS.spacing_item_x * 2.0;
            let end = (start + TOKENS.spacing_item_x).min(plot.right());
            painter.hline(start..=end, y, Stroke::new(1.0, TOKENS.text_muted));
        }
    }

    painter.text(
        pos2(plot.left(), plot.top() - TOKENS.spacing_item_y),
        Align2::LEFT_BOTTOM,
        format!("{scale_units} cumulative units"),
        TOKENS.typography.mono_font(),
        TOKENS.text_muted,
    );
    paint_price_axis(&painter, plot, min_price, max_price);

    if response.gained_focus() {
        tracing::debug!("[INDUSTRY] Bookmap chart focused");
    }
    if let Some((side, level)) = inspect_level(ui, &response, plot, book, x_for) {
        let point = pos2(x_for(level.price), y_for(level.cumulative));
        painter.vline(point.x, plot.y_range(), Stroke::new(1.0, side.color()));
        painter.circle_filled(point, 3.0, side.color());
        let heading = if side.is_bid { "Bid" } else { "Ask" };
        ui.label(
            RichText::new(format!(
                "{heading} {} · {} at price · {} cumulative",
                format_isk(level.price),
                level.units,
                level.cumulative
            ))
            .font(TOKENS.typography.mono_font())
            .color(side.color()),
        );
        if focused {
            ui.label(
                RichText::new("Use left and right arrow keys to inspect price levels")
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
        }
    }
}

fn paint_side(
    painter: &Painter,
    plot: Rect,
    side: &BookSide,
    x_for: impl Fn(f64) -> f32,
    y_for: impl Fn(i64) -> f32,
) {
    let color = side.color();
    let mut previous_y = plot.bottom();
    let mut levels = side.levels.iter().peekable();
    while let Some(level) = levels.next() {
        let x = x_for(level.price);
        let y = y_for(level.cumulative);
        let next_x = levels.peek().map_or_else(
            || {
                if side.is_bid {
                    plot.left()
                } else {
                    plot.right()
                }
            },
            |next| x_for(next.price),
        );
        let relative_lot = level.units as f32 / side.visible_units() as f32;
        let intensity = 0.10 + 0.34 * relative_lot.sqrt();
        painter.rect_filled(
            Rect::from_two_pos(pos2(x, y), pos2(next_x, plot.bottom())),
            0.0,
            color.gamma_multiply(intensity),
        );
        painter.line_segment(
            [pos2(x, previous_y), pos2(x, y)],
            Stroke::new(1.0 + 2.0 * relative_lot.sqrt(), color),
        );
        painter.hline(x.min(next_x)..=x.max(next_x), y, Stroke::new(1.5, color));
        previous_y = y;
    }
    if let Some(cliff) = side
        .levels
        .last()
        .filter(|_| side.visible_units() < side.fill.wanted)
    {
        let x = x_for(cliff.price);
        let y = y_for(cliff.cumulative);
        painter.line_segment(
            [pos2(x, y), pos2(x, y_for(side.fill.wanted))],
            Stroke::new(1.0, TOKENS.negative),
        );
        painter.circle_filled(pos2(x, y), 3.0, TOKENS.negative);
    }
}

fn paint_price_axis(painter: &Painter, plot: Rect, min: f64, max: f64) {
    let y = plot.bottom() + TOKENS.spacing_item_y;
    let font = TOKENS.typography.mono_font();
    let color = TOKENS.text_muted;
    if min == max {
        painter.text(
            pos2(plot.center().x, y),
            Align2::CENTER_TOP,
            format_isk(min),
            font,
            color,
        );
        return;
    }
    let low = painter.layout_no_wrap(format_isk(min), font.clone(), color);
    let high = painter.layout_no_wrap(format_isk(max), font, color);
    if low.size().x + high.size().x + TOKENS.spacing_item_x <= plot.width() {
        painter.galley(pos2(plot.left(), y), low, color);
        painter.galley(pos2(plot.right() - high.size().x, y), high, color);
    }
}

fn inspect_level<'a>(
    ui: &egui::Ui,
    response: &egui::Response,
    plot: Rect,
    book: &'a Bookmap,
    x_for: impl Fn(f64) -> f32,
) -> Option<(&'a BookSide, &'a DepthLevel)> {
    let pointer = response.hover_pos().filter(|point| plot.contains(*point));
    if !response.has_focus() && pointer.is_none() {
        return None;
    }
    let mut levels: Vec<_> = book
        .sides()
        .into_iter()
        .flat_map(|side| side.levels.iter().map(move |level| (side, level)))
        .collect();
    levels.sort_by(|(_, a), (_, b)| a.price.total_cmp(&b.price));
    if response.has_focus() {
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                },
            )
        });
        let left =
            ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft));
        let right =
            ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight));
        let index = ui.data_mut(|data| {
            let previous = data.get_temp::<usize>(response.id).unwrap_or_default();
            let index = (previous.saturating_sub(usize::from(left)) + usize::from(right))
                .min(levels.len().saturating_sub(1));
            data.insert_temp(response.id, index);
            index
        });
        levels.get(index).copied()
    } else {
        let pointer = pointer?;
        levels.into_iter().min_by(|(_, a), (_, b)| {
            (x_for(a.price) - pointer.x)
                .abs()
                .total_cmp(&(x_for(b.price) - pointer.x).abs())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(price: f64, volume_remain: i64) -> RegionalOrder {
        RegionalOrder {
            type_id: 34,
            location_id: 10,
            price,
            volume_remain,
            ..Default::default()
        }
    }

    #[test]
    fn plan_quote_basket_bookmap_prices_five_and_marks_the_sixth_unfilled() {
        let orders = [order(15.0, 3), order(10.0, 2)];
        let complete = Bookmap::new(&orders, 10, 34, 5);
        assert_eq!(complete.asks.fill.total_cost, 65.0);
        assert_eq!(complete.asks.fill.vwap, Some(13.0));
        assert_eq!(complete.asks.slippage(), Some(30.0));
        assert!(complete.asks.fill.complete);
        assert_eq!(complete.asks.unfilled(), 0);

        let partial = Bookmap::new(&orders, 10, 34, 6);
        assert!(!partial.asks.fill.complete);
        assert_eq!(partial.asks.fill.total_cost, 65.0);
        assert_eq!(partial.asks.unfilled(), 1);
        assert_eq!(partial.asks.visible_units(), 5);
        assert_eq!(partial.bids.unfilled(), 6);
    }

    #[test]
    fn plan_quote_basket_bookmap_aggregates_walls_and_honors_minimum_lots() {
        let orders = [
            RegionalOrder {
                is_buy_order: true,
                min_volume: 10,
                ..order(9.0, 10)
            },
            RegionalOrder {
                is_buy_order: true,
                ..order(8.0, 4)
            },
            RegionalOrder {
                is_buy_order: true,
                ..order(8.0, 1)
            },
            RegionalOrder {
                is_buy_order: true,
                location_id: 20,
                ..order(50.0, 100)
            },
            RegionalOrder {
                is_buy_order: true,
                type_id: 35,
                ..order(60.0, 100)
            },
            RegionalOrder {
                is_buy_order: true,
                ..order(f64::NAN, 100)
            },
        ];
        let book = Bookmap::new(&orders, 10, 34, 6);
        assert_eq!(
            book.bids.levels,
            [
                DepthLevel {
                    price: 9.0,
                    units: 10,
                    cumulative: 10
                },
                DepthLevel {
                    price: 8.0,
                    units: 5,
                    cumulative: 15
                },
            ]
        );
        assert_eq!(book.bids.fill.total_cost, 40.0);
        assert_eq!(book.bids.unfilled(), 1);
        assert_eq!(book.price_bounds(), Some((8.0, 9.0)));
    }
}
