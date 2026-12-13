//! Explicit inventory preview shared by Market and Pantry.
use std::path::Path;

use crate::app::shopping::{read_table, save_table, Appraisal, ShoppingState};
use crate::app::state::AppState;
use crate::daemon::shopping::{
    export_multibuy, export_table, recognized_header, QuantityLocale, RowStatus, TableFormat,
    MAX_INPUT_BYTES,
};
use crate::names::{FittingTypes, NameResolver};
use crate::ui::{tokens::TOKENS, widgets};

pub fn show_shopping(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    types: &FittingTypes,
) {
    let exact = state.assets_exact();
    let unverified_books: Vec<_> = state
        .shopping
        .book_ids()
        .filter(|&type_id| !state.book_current(state.market_region_id, type_id))
        .collect();
    let shop = &mut state.shopping;
    shop.update_stock(state.pantry.as_ready());
    let mut focus = false;
    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            widgets::section_title(ui, "Shopping preview");
            if ui.button("Clear and close").clicked() {
                shop.clear_draft();
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (format, label) in [
                (TableFormat::Tsv, "TSV"),
                (TableFormat::Csv, "CSV"),
                (TableFormat::Multibuy, "Multibuy"),
            ] {
                if ui
                    .selectable_value(&mut shop.format, format, label)
                    .changed()
                {
                    shop.invalidate();
                }
            }
            if shop.format != TableFormat::Multibuy {
                let before = shop.mapping;
                for (field, label) in [
                    (&mut shop.mapping.name_column, "Item column"),
                    (&mut shop.mapping.quantity_column, "Quantity column"),
                ] {
                    let mut value = *field + 1;
                    let id = ui.label(label).id;
                    let response = ui
                        .add(egui::DragValue::new(&mut value).range(1..=128))
                        .labelled_by(id);
                    focus |= response.has_focus();
                    *field = value - 1;
                }
                ui.checkbox(&mut shop.mapping.has_header, "Header");
                let label = |v| match v {
                    QuantityLocale::Plain => "1234",
                    QuantityLocale::CommaGrouping => "1,234",
                    QuantityLocale::DotGrouping => "1.234",
                    QuantityLocale::SpaceGrouping => "1 234",
                };
                egui::ComboBox::from_label("Grouping")
                    .selected_text(label(shop.mapping.locale))
                    .show_ui(ui, |ui| {
                        for v in [
                            QuantityLocale::Plain,
                            QuantityLocale::CommaGrouping,
                            QuantityLocale::DotGrouping,
                            QuantityLocale::SpaceGrouping,
                        ] {
                            ui.selectable_value(&mut shop.mapping.locale, v, label(v));
                        }
                    })
                    .response
                    .on_hover_text("Thousands separator for whole units");
                if before != shop.mapping {
                    shop.invalidate();
                }
            }
        });
        let label = ui.label("Paste inventory or shopping rows");
        let response = egui::ScrollArea::vertical()
            .id_salt("shopping_draft")
            .max_height(88.0)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut shop.draft)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .font(TOKENS.typography.mono_font()),
                )
                .labelled_by(label.id)
            })
            .inner;
        focus |= response.has_focus();
        if response.changed() {
            shop.invalidate();
            if shop.draft.len() > MAX_INPUT_BYTES {
                shop.draft.clear();
                shop.notice = Some("Paste exceeds 512 KiB. Nothing imported.".into());
            }
        }
        ui.horizontal_wrapped(|ui| {
            let label = ui.label("Local file");
            focus |= ui
                .add(
                    egui::TextEdit::singleline(&mut shop.file_path)
                        .hint_text("Path to .tsv or .csv")
                        .desired_width(265.0),
                )
                .labelled_by(label.id)
                .has_focus();
            if ui.button("Open file").clicked() {
                shop.invalidate();
                match read_table(Path::new(&shop.file_path)) {
                    Ok((format, text)) => {
                        shop.format = format;
                        shop.mapping = recognized_header(&text, format).unwrap_or_default();
                        shop.already_shortage = shop.mapping.has_header
                            && text.lines().next().is_some_and(|line| {
                                line.starts_with("Name\tShortage quantity (units)\t")
                                    || line.starts_with("Name,Shortage quantity (units),")
                            });
                        shop.draft = text;
                    }
                    Err(message) => shop.notice = Some(message.into()),
                }
            }
            if ui.button("Preview rows").clicked() {
                shop.preview_input(resolver, types);
            }
        });
        if let Some(notice) = &shop.notice {
            ui.colored_label(TOKENS.warning, notice);
        }
    });
    if shop.preview.is_some() {
        widgets::card(ui, |ui| {
            focus |= preview_rows(ui, shop, resolver, types);
        });
        widgets::card(ui, |ui| {
            let books_current = shop.preview.as_ref().is_some_and(|p| {
                p.items
                    .iter()
                    .all(|item| !unverified_books.contains(&item.type_id))
            });
            focus |= quotes(ui, shop, resolver, types, exact && books_current);
            if !state.pantry.is_ready() {
                ui.colored_label(
                    TOKENS.warning,
                    "Pantry unavailable. Quantities assume no local stock.",
                );
            } else if state
                .pantry
                .as_ready()
                .is_some_and(|p| !p.step_up_character_ids.is_empty())
            {
                ui.colored_label(
                    TOKENS.warning,
                    "Stock excludes characters without asset access.",
                );
            }
        });
    }
    state.text_input_focused |= focus;
}

fn preview_rows(
    ui: &mut egui::Ui,
    shop: &mut ShoppingState,
    resolver: &NameResolver,
    types: &FittingTypes,
) -> bool {
    let Some(preview) = shop.preview.as_mut() else {
        return false;
    };
    let mut focus = false;
    ui.horizontal(|ui| {
        widgets::section_title(ui, "Source lines");
        ui.label(format!(
            "Rows {} · Items {}",
            preview.rows.len(),
            preview.items.len()
        ));
    });
    egui::ScrollArea::vertical()
        .id_salt("shopping_source")
        .max_height(150.0)
        .auto_shrink([false, true])
        .show_rows(ui, 28.0, preview.rows.len(), |ui, range| {
            for index in range {
                let row = &preview.rows[index];
                ui.push_id(index, |ui| {
                    ui.horizontal(|ui| {
                        let line = if row.line_number == row.end_line_number {
                            format!("L{}", row.line_number)
                        } else {
                            format!("L{}–{}", row.line_number, row.end_line_number)
                        };
                        ui.add_sized([66.0, 24.0], egui::Label::new(widgets::numeric_text(line)));
                        let (status, color) = match row.status {
                            RowStatus::Accepted => ("Accepted", TOKENS.positive),
                            RowStatus::Merged => ("Merged", TOKENS.brass_sight),
                            RowStatus::Ignored(_) => ("Ignored", TOKENS.warning),
                            RowStatus::Unresolved => ("Unresolved", TOKENS.negative),
                        };
                        ui.add_sized(
                            [95.0, 24.0],
                            egui::Label::new(egui::RichText::new(status).color(color)),
                        );
                        let source = row.original.replace(['\t', '\r', '\n'], "  ");
                        ui.add_sized(
                            [ui.available_width().min(300.0), 24.0],
                            egui::Label::new(widgets::numeric_text(&source)).truncate(),
                        )
                        .on_hover_text(source);
                        if let RowStatus::Ignored(reason) = row.status {
                            ui.label(reason.to_string());
                        } else {
                            if let Some(name) = &row.corrected_name {
                                ui.label(format!("→ {name}"));
                            }
                            if ui.small_button("Correct match").clicked() {
                                shop.correction = Some((index, String::new()));
                                shop.approved = false;
                            }
                        }
                    })
                });
            }
        });
    if let Some((index, name)) = &mut shop.correction {
        let mut done = false;
        ui.horizontal(|ui| {
            let label = ui.label(format!(
                "Replace item on line {}",
                preview.rows[*index].line_number
            ));
            focus |= ui
                .text_edit_singleline(name)
                .labelled_by(label.id)
                .has_focus();
            if ui.button("Apply match").clicked() {
                shop.prices.clear();
                done = preview.correct_name(*index, name, |n| resolver.inventory_type(n, types));
                shop.approved = false;
                shop.exclude_unmatched = false;
                shop.notice = (!done).then(|| "Choose a unique catalogue name.".into());
            }
            done |= ui.button("Cancel correction").clicked();
        });
        if done {
            shop.correction = None;
        }
    }
    focus
}

fn quotes(
    ui: &mut egui::Ui,
    shop: &mut ShoppingState,
    resolver: &NameResolver,
    types: &FittingTypes,
    verified: bool,
) -> bool {
    let mut focus = false;
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Station shortage");
        if ui
            .checkbox(&mut shop.already_shortage, "Stock already deducted")
            .changed()
        {
            shop.invalidate_quotes();
        }
        let mut station = shop.station;
        let selection = station
            .map(|id| resolver.location_name(id))
            .unwrap_or_else(|| "Choose station".into());
        egui::ComboBox::from_label("Market station")
            .selected_text(selection)
            .truncate()
            .width(175.0)
            .show_ui(ui, |ui| {
                let mut locations = shop.stations.clone();
                locations.extend(shop.stock_locations());
                let mut names: Vec<_> = locations
                    .into_iter()
                    .filter_map(|id| resolver.cached(id).map(|name| (name, id)))
                    .collect();
                names.sort_unstable();
                for (name, id) in names {
                    ui.selectable_value(&mut station, Some(id), name);
                }
            });
        if station != shop.station {
            shop.station = station;
            shop.invalidate_quotes();
        }
        let label = ui.label("Scoop at (ISK/m³)");
        focus |= ui
            .add(egui::DragValue::new(&mut shop.scoop_threshold).range(0.0..=1e15))
            .labelled_by(label.id)
            .has_focus();
        widgets::provenance_popover(ui, "Station shortage",
            "Buy from asks or sell into bids before tax. Only loaded orders at this station count. \
             Times show when orders were loaded. Density uses filled volume.");
    });
    let Some(preview) = shop.preview.as_ref() else {
        return focus;
    };
    if preview.items.is_empty() {
        ui.label("Resolve an item to preview a shortage.");
        return focus;
    }
    if shop.station.is_none() {
        ui.colored_label(TOKENS.warning, "Choose a station to apply stock and loaded orders. With no station the full quantity is used.");
    }
    if shop.prices.is_empty() {
        shop.prices = preview
            .items
            .iter()
            .map(|item| shop.appraise(item, types, !shop.already_shortage))
            .collect();
    }
    let prices = &shop.prices;
    let mut volume = Some(0.0);
    let (mut buy, mut sell, mut units) = (0.0, 0.0, 0_i128);
    for p in prices.iter().filter(|p| p.export.shortage_quantity > 0) {
        units += i128::from(p.export.shortage_quantity);
        volume = volume.zip(p.export.volume_m3).map(|(sum, v)| sum + v);
        buy += p.buy.total_cost;
        sell += p.sell.total_cost;
    }
    let money = |value: f64| {
        if value.is_finite() && value > 0.0 {
            widgets::format_isk(value)
        } else {
            "—".into()
        }
    };
    ui.horizontal_wrapped(|ui| {
        let volume = volume
            .filter(|n| n.is_finite())
            .map_or_else(|| "Volume unknown".into(), |v| format!("{v:.2} m³"));
        ui.label(widgets::numeric_text(format!("{units} units · {volume}")));
        ui.colored_label(
            TOKENS.brass_sight,
            format!(
                "Buy subtotal {}  ·  Sell subtotal {}",
                money(buy),
                money(sell)
            ),
        );
    });
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt("shopping_prices")
        .max_height(182.0)
        .auto_shrink([false, true])
        .show_rows(ui, 52.0, prices.len(), |ui, range| {
            for index in range {
                quote_row(ui, &prices[index], shop.scoop_threshold);
            }
        });
    let incomplete = preview.rows.iter().any(|row| match row.status {
        RowStatus::Ignored(reason) => !reason.is_blank_or_recognized_header(),
        RowStatus::Unresolved => true,
        _ => false,
    });
    if incomplete
        && ui
            .checkbox(
                &mut shop.exclude_unmatched,
                "Exclude ignored and unresolved rows",
            )
            .changed()
    {
        shop.approved = false;
    }
    let count = prices
        .iter()
        .filter(|p| p.export.shortage_quantity > 0)
        .count();
    if !verified {
        shop.approved = false;
        ui.colored_label(
            TOKENS.warning,
            "Known subtotal · Recheck stock and market coverage before approval.",
        );
    }
    let can_approve = verified
        && (!incomplete || shop.exclude_unmatched)
        && count > 0
        && shop.correction.is_none();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(can_approve, egui::Button::new("Approve shortage"))
            .clicked()
        {
            shop.approved = true;
            tracing::debug!("[MARKET] approved shopping shortage items={}", count);
        }
        if shop.approved && can_approve {
            let rows: Vec<_> = prices
                .iter()
                .filter(|p| p.export.shortage_quantity > 0)
                .map(|p| p.export.clone())
                .collect();
            let multibuy = export_multibuy(&rows);
            if ui
                .add_enabled(
                    !multibuy.text.is_empty(),
                    egui::Button::new("Copy Multibuy"),
                )
                .clicked()
            {
                ui.ctx().copy_text(multibuy.text);
            }
            if multibuy.excluded_rows > 0 {
                ui.colored_label(
                    TOKENS.warning,
                    format!(
                        "{} unsafe names excluded from Multibuy",
                        multibuy.excluded_rows
                    ),
                );
            }
            for (format, label) in [
                (TableFormat::Tsv, "Copy TSV"),
                (TableFormat::Csv, "Copy CSV"),
            ] {
                if ui.button(label).clicked() {
                    ui.ctx().copy_text(export_table(&rows, format));
                }
            }
            if ui.button("Save new file").clicked() {
                shop.notice = Some(
                    match save_table(Path::new(&shop.file_path), &rows) {
                        Ok(()) => "Shortage saved.",
                        Err(message) => message,
                    }
                    .into(),
                );
            }
        }
    });
    focus
}

fn quote_row(ui: &mut egui::Ui, price: &Appraisal, threshold: f64) {
    let e = &price.export;
    let subtotal = |v: Option<f64>| v.map(widgets::format_isk).unwrap_or_else(|| "—".into());
    let volume = e
        .volume_m3
        .map(|v| format!("{v:.2} m³"))
        .unwrap_or_else(|| "Volume unknown".into());
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(egui::RichText::new(&e.name).strong()).truncate())
            .on_hover_text(&e.name);
        ui.label(widgets::numeric_text(format!(
            "{} in stock · {} short · {volume}",
            price.available, e.shortage_quantity
        )));
        let color = if price.status() == "Complete quote" {
            TOKENS.positive
        } else {
            TOKENS.warning
        };
        ui.colored_label(color, price.status());
        if let Some(time) = &e.source_timestamp {
            ui.label(widgets::numeric_text(time));
        }
    });
    ui.horizontal(|ui| {
        ui.label(widgets::numeric_text(format!(
            "Buy {} · {} unfilled    Sell {} · {} unfilled",
            subtotal(e.buy_subtotal_isk),
            price.buy.wanted - price.buy.filled,
            subtotal(e.sell_subtotal_isk),
            price.sell.wanted - price.sell.filled
        )));
        if let Some(density) = price.density {
            let action = if density >= threshold {
                "Scoop"
            } else {
                "Leave"
            };
            ui.colored_label(
                TOKENS.brass_sight,
                format!("{action} · {density:.2} ISK/m³"),
            );
        }
    });
}
