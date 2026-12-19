//! Pantry (card #642): cross-character stockpile browsing with a
//! virtualized `egui_table` (only visible rows become widgets)
//! and station readiness for an explicitly chosen fit. Every
//! rendered string is a resolved EVE name or the deterministic
//! `Unresolved Structure` bucket — never a raw numeric id. The
//! per-frame type-icon fetch cap (100) is preserved: the table
//! delegate queues icons only from its visible-row prefetch.
//!
//! Frame cost: derived rows, buckets, and available totals live
//! in `AppState::pantry_cache` (`PantryCache`), rebuilt only
//! when the snapshot fingerprint, name-cache size, or roster
//! fingerprint changes. A steady-state frame borrows the
//! snapshot (never clones it), re-filters only on query edits,
//! and hands the cached rows to the table delegate.

use std::collections::{HashMap, HashSet};

use egui_table::{
    AutoSizeMode, CellInfo, Column, HeaderCellInfo, HeaderRow, PrefetchInfo, Table, TableDelegate,
};

use super::portraits::{ensure_type_icon_requested, PortraitImageCache, TYPE_ICON_PX};
use super::tokens::{TABLE_HEADER_HEIGHT, TABLE_ROW_HEIGHT, TOKENS};
use super::widgets;
use crate::app::state::{AppState, LoadState, StepUpRequest, View};
use crate::app::station::StationAction;
use crate::config::EveConfig;
use crate::names::resolver::{is_structure_id, NameResolver};
use crate::pantry::indexer::{
    characters_fingerprint, select_new_icon_fetches, PantryCacheKey, PantryDisplayRow,
    MAX_NEW_ICON_FETCHES_PER_FRAME, UNRESOLVED_STRUCTURE,
};
use crate::pantry::readiness::{part_name, verified_station};
use crate::portraits::ImageKind;

/// Column basis widths at the 900 px reference pane width
/// (Item, Character, Location, Bay, Quantity); panes scale
/// from the basis, never below the matching floor.
const COL_BASIS_WIDTHS: [f32; 5] = [280.0, 150.0, 230.0, 140.0, 100.0];
/// Legibility floors enforced through `Column::range`: without
/// a range minimum, `egui_table`'s sizing pass collapses
/// truncated-label columns to its 4 px default minimum. The
/// five floors sum to 495 px so the table fits the Fitting &
/// Hangar split pane at 1280x800 without clipping Quantity.
const COL_MIN_WIDTHS: [f32; 5] = [155.0, 90.0, 125.0, 65.0, 60.0];
const COL_BASIS_TOTAL: f32 = 900.0;
const COMPACT_TABLE_WIDTH: f32 = 520.0;
const QUANTITY_WIDTH: f32 = 78.0;
const CELL_INSET: f32 = 6.0;

/// Pane-scaled columns with explicit range floors: the sizing
/// pass clamps measured widths into `range`, so the floor is
/// what keeps every column legible in narrow tiles.
fn pantry_columns(available_width: f32) -> Vec<Column> {
    if available_width < COMPACT_TABLE_WIDTH {
        let quantity = QUANTITY_WIDTH.min(available_width * 0.4);
        return [available_width - quantity, quantity]
            .into_iter()
            .map(|width| Column::new(width).range(width..=width).resizable(false))
            .collect();
    }
    let unit = available_width / COL_BASIS_TOTAL;
    COL_BASIS_WIDTHS
        .iter()
        .zip(COL_MIN_WIDTHS)
        .map(|(basis, floor)| {
            Column::new((basis * unit).max(floor))
                .range(floor..=(basis * 2.0 * unit).max(floor * 1.5))
        })
        .collect()
}

/// Resolve a location id for display: denied structure names
/// collapse into the deterministic unresolved bucket.
fn display_location_name(resolver: &NameResolver, location_id: i64) -> String {
    let name = resolver.location_name(location_id);
    if name == "Unknown Location" && is_structure_id(location_id) {
        UNRESOLVED_STRUCTURE.to_string()
    } else {
        name
    }
}

struct PantryDelegate<'a> {
    compact: bool,
    rows: Vec<PantryDisplayRow>,
    /// Indices into `rows` surviving the search filter, in
    /// build-sort order. The table renders only these.
    visible: Vec<usize>,
    state: &'a mut AppState,
    cache: &'a mut PortraitImageCache,
}

impl TableDelegate for PantryDelegate<'_> {
    fn prepare(&mut self, info: &PrefetchInfo) {
        // Queue icons for visible rows only, capped per frame.
        let start = (info.visible_rows.start as usize).min(self.visible.len());
        let end = (info.visible_rows.end as usize).min(self.visible.len());
        let visible_type_ids: Vec<i64> = self.visible[start..end]
            .iter()
            .map(|index| self.rows[*index].type_id)
            .collect();
        let mut already: HashSet<i64> = self
            .state
            .portrait_requests
            .iter()
            .filter(|(kind, _)| *kind == ImageKind::Type)
            .map(|(_, id)| *id)
            .collect();
        already.extend(
            self.state
                .portraits
                .keys()
                .filter(|(kind, _)| *kind == ImageKind::Type)
                .map(|(_, id)| *id),
        );
        let chosen =
            select_new_icon_fetches(&visible_type_ids, &already, MAX_NEW_ICON_FETCHES_PER_FRAME);
        if !chosen.is_empty() {
            tracing::debug!(
                "[PANTRY] queueing {} new type icons this frame",
                chosen.len()
            );
        }
        for type_id in chosen {
            ensure_type_icon_requested(self.state, type_id);
        }
    }

    fn header_cell_ui(&mut self, ui: &mut egui::Ui, cell: &HeaderCellInfo) {
        let column = cell.col_range.start;
        let label = match column {
            0 => "Item",
            1 if self.compact => "Quantity",
            1 => "Character",
            2 => "Location",
            3 => "Bay",
            _ => "Quantity",
        };
        let layout = if label == "Quantity" {
            egui::Layout::right_to_left(egui::Align::Center)
        } else {
            egui::Layout::left_to_right(egui::Align::Center)
        };
        ui.with_layout(layout, |ui| {
            ui.add_space(CELL_INSET);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(label)
                        .color(TOKENS.text_muted)
                        .font(TOKENS.typography.small_font()),
                )
                .truncate(),
            );
        });
    }

    fn cell_ui(&mut self, ui: &mut egui::Ui, cell: &CellInfo) {
        let Some(row) = self
            .visible
            .get(cell.row_nr as usize)
            .and_then(|index| self.rows.get(*index))
        else {
            return;
        };
        match if self.compact && cell.col_nr == 1 {
            4
        } else {
            cell.col_nr
        } {
            0 => {
                ui.add_space(CELL_INSET);
                if let Some(icon) =
                    self.cache
                        .texture(ui.ctx(), self.state, ImageKind::Type, row.type_id)
                {
                    ui.add(egui::Image::new((
                        icon.id(),
                        egui::Vec2::splat(TYPE_ICON_PX),
                    )));
                } else {
                    let (rect, _) = ui
                        .allocate_exact_size(egui::Vec2::splat(TYPE_ICON_PX), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, TOKENS.radius_control, TOKENS.bg_card_elevated);
                    let initial = row.type_name.chars().next().unwrap_or('?');
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        initial,
                        TOKENS.typography.mono_font(),
                        TOKENS.cyan_telemetry,
                    );
                }
                let mut label = row.type_name.clone();
                if row.is_blueprint_copy {
                    label.push_str(" (copy)");
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let item = if self.compact { &row.type_name } else { &label };
                    ui.add(egui::Label::new(item).truncate());
                    if self.compact {
                        let location = short_location(&row.location_name);
                        let detail = if row.is_blueprint_copy {
                            format!("Copy · {location}")
                        } else {
                            location.to_owned()
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(detail)
                                    .font(TOKENS.typography.small_font())
                                    .color(TOKENS.text_muted),
                            )
                            .truncate(),
                        );
                    }
                })
                .response
                .on_hover_text(format!(
                    "{label}\n{}\n{} · {}",
                    row.location_name, row.character_name, row.location_flag
                ));
            }
            column @ 1..=3 => {
                let text = match column {
                    1 => &row.character_name,
                    2 => &row.location_name,
                    _ => &row.location_flag,
                };
                ui.add_space(CELL_INSET);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .color(TOKENS.text_muted)
                            .font(TOKENS.typography.small_font()),
                    )
                    .truncate(),
                )
                .on_hover_text(text);
            }
            _ => {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(CELL_INSET);
                    let quantity = widgets::format_count(row.quantity);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&quantity)
                                .color(TOKENS.brass_sight)
                                .font(TOKENS.typography.mono_font()),
                        )
                        .truncate(),
                    )
                    .on_hover_text(quantity);
                });
            }
        }
    }

    fn default_row_height(&self) -> f32 {
        if self.compact {
            TABLE_ROW_HEIGHT.max(40.0)
        } else {
            TABLE_ROW_HEIGHT
        }
    }
}

fn short_location(name: &str) -> &str {
    name.split_once(" - ").map_or(name, |(place, _)| place)
}

/// Bring `state.pantry_cache` up to date for this frame.
/// The items fingerprint is maintained by `PantrySnapshot`
/// itself (computed per data change), so the cache key here
/// is O(1) in the row count; the character-name map is built
/// only when a rebuild will actually run.
fn ensure_pantry_cache(state: &mut AppState, resolver: &NameResolver) {
    let Some(snapshot) = state.pantry.as_ready() else {
        return;
    };
    let roster: Vec<(i64, &str)> = state
        .characters
        .iter()
        .map(|c| (c.character_id, c.name.as_str()))
        .collect();
    let key = PantryCacheKey {
        items_fingerprint: snapshot.fingerprint,
        resolver_len: resolver.len(),
        characters_fingerprint: characters_fingerprint(&roster),
    };
    if state.pantry_cache.key == Some(key)
        && state.pantry_cache.filtered_key == Some(key)
        && state.pantry_cache.filtered_query == state.pantry_search
    {
        return;
    }
    // On a pure re-filter (key already warm) the name closures
    // are never invoked, so the map stays empty by design.
    let character_names: HashMap<i64, String> = if state.pantry_cache.key == Some(key) {
        HashMap::new()
    } else {
        state
            .characters
            .iter()
            .map(|c| (c.character_id, c.name.clone()))
            .collect()
    };
    let query = state.pantry_search.clone();
    let Some(snapshot) = state.pantry.as_ready() else {
        return;
    };
    state.pantry_cache.ensure(
        key,
        &snapshot.items,
        &query,
        |type_id| resolver.name(type_id),
        |character_id| {
            character_names
                .get(&character_id)
                .cloned()
                .unwrap_or_else(|| "Unknown Character".to_string())
        },
        |location_id| display_location_name(resolver, location_id),
        |id| is_structure_id(id) && resolver.location_name(id) == "Unknown Location",
    );
}

fn plan_controls(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver, pilot: i64) {
    let editor = &mut state.station;
    let ledger = state.station_ledger.as_deref().unwrap_or_default();
    if editor.draft.plan.pilot != pilot {
        editor.new_plan(pilot, ledger);
    }
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Fit readiness");
        ui.menu_button(format!("Plan {}", editor.draft.plan.number), |ui| {
            if ui.button("New plan").clicked() {
                editor.new_plan(pilot, ledger);
                ui.close();
            }
            for saved in ledger.iter().filter(|r| r.plan.pilot == pilot) {
                let p = &saved.plan;
                let label = format!(
                    "Plan {} · {} × {}",
                    p.number,
                    part_name(resolver, p.hull),
                    p.copies
                );
                if ui
                    .button(label)
                    .on_hover_text(resolver.location_name(p.destination))
                    .clicked()
                {
                    editor.open(p.clone());
                    // Reopen the pilot's own saved moves. Additional owners
                    // always need a fresh opt-in before their stock is used.
                    editor.draft.moves.extend(
                        saved
                            .claims
                            .keys()
                            .filter(|k| k.owner == pilot && k.station != p.destination)
                            .copied(),
                    );
                    ui.close();
                }
            }
        });
    });
    ui.horizontal_wrapped(|ui| {
        let fit_label = if editor.draft.plan.hull == 0 {
            "Choose fit".to_string()
        } else if editor.fit_name.is_empty() {
            part_name(resolver, editor.draft.plan.hull)
        } else {
            super::fittings::fitting_display_name(&editor.fit_name)
        };
        egui::ComboBox::from_id_salt("assembly_fit")
            .selected_text(&fit_label)
            .width((ui.available_width() - 102.0).max(98.0))
            .truncate()
            .show_ui(ui, |ui| {
                ui.set_max_width(300.0);
                if let Some(fits) = state
                    .fittings
                    .as_ready()
                    .and_then(|d| d.fittings.as_ref().ok())
                {
                    for fit in fits {
                        let title = super::fittings::fitting_display_name(&fit.name);
                        if ui.button(title).clicked() {
                            editor.choose_fit(fit, None);
                            ui.close();
                        }
                    }
                }
                if let Some(draft) = state
                    .fittings_imported
                    .as_ref()
                    .filter(|_| state.fittings_import_owner == Some(pilot))
                {
                    if ui.button("Use fitting draft").clicked() {
                        editor.choose_fit(&draft.to_character_fitting(), Some(draft));
                        ui.close();
                    }
                } else {
                    ui.label("Paste a draft in Fittings");
                }
            })
            .response
            .on_hover_text(fit_label);
        let label = ui.label("Copies");
        let copies = ui
            .add(egui::DragValue::new(&mut editor.draft.plan.copies).range(1..=i32::MAX as i64))
            .labelled_by(label.id);
        state.text_input_focused |= copies.has_focus();
        if copies.changed() {
            editor.message = None;
            editor.draft.moves.clear();
        }
    });
    let destination = editor.draft.plan.destination;
    let place = if destination == 0 {
        "Choose station".into()
    } else {
        resolver.location_name(destination)
    };
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("assembly_station")
            .selected_text(&place)
            .width((ui.available_width() - 94.0).max(98.0))
            .truncate()
            .show_ui(ui, |ui| {
                ui.set_max_width(340.0);
                if let Some(snapshot) = state.pantry.as_ready() {
                    let mut stations = snapshot.station_stock.stations.clone();
                    stations.extend(resolver.cached_stations());
                    let mut places: Vec<_> = stations
                        .into_iter()
                        .filter(|id| verified_station(resolver, *id))
                        .map(|id| (resolver.location_name(id), id))
                        .collect();
                    places.sort();
                    if places.is_empty() {
                        ui.label("No verified stations yet");
                    }
                    for (name, id) in places {
                        if ui.selectable_label(id == destination, name).clicked() {
                            editor.draft.plan.destination = id;
                            editor.draft.moves.clear();
                            editor.draft.plan.protected.clear();
                            editor.message = None;
                            ui.close();
                        }
                    }
                }
            })
            .response
            .on_hover_text(place);
        ui.menu_button(format!("Owners · {}", editor.draft.owners.len()), |ui| {
            for c in &state.characters {
                let mut allowed = editor.draft.owners.contains(&c.character_id);
                if ui
                    .add_enabled(
                        c.character_id != pilot,
                        egui::Checkbox::new(&mut allowed, &c.name),
                    )
                    .changed()
                {
                    if allowed {
                        editor.draft.owners.insert(c.character_id);
                    } else {
                        editor.draft.owners.remove(&c.character_id);
                    }
                    editor.draft.moves.clear();
                    editor.message = None;
                }
            }
        });
    });
}

fn readiness_panel(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) -> bool {
    let Some(pilot) = state.active_character().map(|c| c.character_id) else {
        return false;
    };
    let now = state.now_utc().timestamp();
    let mut review = None;
    let mut haul = None;
    let mut expanded = false;
    widgets::card(ui, |ui| {
        plan_controls(ui, state, resolver, pilot);
        let verified = state.station_sources_current();
        let Some(ledger) = state.station_ledger.as_deref() else {
            ui.colored_label(TOKENS.warning, "Reservations unavailable");
            return;
        };
        let editor = &mut state.station;
        let request = &mut editor.draft;
        let saved = ledger.iter().any(|r| r.plan.key() == request.plan.key());
        let Some(snapshot) = state.pantry.as_ready() else {
            return;
        };
        if !verified && request.plan.hull != 0 {
            ui.label("Recheck selected pilots before counting ready fits or buying parts.");
            if saved && ui.button("Release").clicked() {
                editor.action = Some(StationAction::Release);
            }
            return;
        }
        let Some(report) = request.evaluate(snapshot, ledger, resolver, now) else {
            if request.plan.destination != 0 && request.plan.hull != 0 {
                ui.colored_label(TOKENS.warning, "Check the fit, station and quantity");
            }
            if saved && ui.button("Release").clicked() {
                editor.action = Some(StationAction::Release);
            }
            return;
        };
        ui.horizontal_wrapped(|ui| {
            if let Some(count) = report.local_copies {
                let ready = count == request.plan.copies;
                let (bg, fg) = if ready {
                    (TOKENS.positive_bg, TOKENS.positive)
                } else {
                    (TOKENS.warning_bg, TOKENS.warning)
                };
                widgets::badge(
                    ui,
                    &format!("{count} of {} ready here", request.plan.copies),
                    bg,
                    fg,
                );
            }
            if report.conflict {
                widgets::badge(ui, "Stock conflict", TOKENS.negative_bg, TOKENS.negative);
            }
            if report.stale {
                widgets::badge(ui, "Stale stock", TOKENS.warning_bg, TOKENS.warning);
            }
            if report.partial {
                widgets::badge(ui, "Partial coverage", TOKENS.warning_bg, TOKENS.warning);
            }
            if ui
                .button(if editor.browsing {
                    "Show plan"
                } else {
                    "Browse stock"
                })
                .clicked()
            {
                editor.browsing = !editor.browsing;
            }
        });
        if editor.browsing {
            return;
        }
        expanded = true;
        if report.competing_conflict {
            ui.colored_label(
                TOKENS.negative,
                "Other plans exceed stock. Check those reservations or reduce the minimum.",
            );
        } else if report.conflict {
            ui.colored_label(
                TOKENS.negative,
                "Reserved parts exceed stock. Reconcile or release the plan.",
            );
        } else if let Some(message) = editor.message {
            ui.colored_label(TOKENS.cyan_telemetry, message);
        }
        if request.incomplete {
            ui.colored_label(
                TOKENS.warning,
                "Incomplete fit. Check skipped lines and charge quantities in Fittings.",
            );
        } else if report.partial || report.stale {
            ui.colored_label(
                TOKENS.warning,
                "Check owners, station access and asset refresh.",
            );
        }
        ui.horizontal_wrapped(|ui| {
            let age = report.oldest_seconds / 60;
            ui.label(
                egui::RichText::new(format!("Oldest stock · {age} min"))
                    .small()
                    .color(TOKENS.text_muted),
            );
            ui.menu_button("Keep back", |ui| {
                ui.label("Your minimum at this station");
                for &kind in request.plan.per_copy.keys() {
                    ui.horizontal(|ui| {
                        let label = ui.label(part_name(resolver, kind));
                        let mut value = request.plan.protected.get(&kind).copied().unwrap_or(0);
                        let response = ui
                            .add(egui::DragValue::new(&mut value).range(0..=i32::MAX as i64))
                            .labelled_by(label.id);
                        state.text_input_focused |= response.has_focus();
                        if response.changed() {
                            request.plan.protected.insert(kind, value);
                            request.moves.clear();
                            editor.message = None;
                        }
                    });
                }
            });
        });
        // Leave space for the fixed action rows without hiding a short move
        // sheet behind an empty export row on a narrow Pantry pane.
        let footer = if report.multibuy.is_empty() {
            52.0
        } else {
            92.0
        };
        egui::ScrollArea::vertical()
            .id_salt("assembly_parts")
            .max_height((ui.available_height() - footer).max(96.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                for (&kind, line) in &report.lines {
                    ui.separator();
                    ui.horizontal(|ui| {
                        let name = part_name(resolver, kind);
                        ui.add(egui::Label::new(egui::RichText::new(&name).strong()).truncate())
                            .on_hover_text(name);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let color = if line.missing > 0 {
                                TOKENS.warning
                            } else {
                                TOKENS.positive
                            };
                            ui.label(
                                widgets::numeric_text(format!("{} missing", line.missing))
                                    .color(color),
                            );
                        });
                    });
                    let fraction = line.free.min(line.required) as f32 / line.required as f32;
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .desired_height(4.0)
                            .fill(TOKENS.positive),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "Need {} · Local {} · Free {}",
                            line.required, line.local, line.free
                        ))
                        .small(),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "Other plans {} · Protected {} · Movable {}",
                            line.reserved, line.protected, line.movable
                        ))
                        .small()
                        .color(TOKENS.text_muted),
                    );
                    if let Some(held) = ledger.iter().find(|r| r.plan.key() == request.plan.key()) {
                        let count = held
                            .claims
                            .iter()
                            .filter(|(key, _)| {
                                key.kind == kind && request.owners.contains(&key.owner)
                            })
                            .fold(0i64, |sum, (_, quantity)| sum.saturating_add(*quantity));
                        if count > 0 {
                            ui.label(
                                egui::RichText::new(format!("Reserved for this plan · {count}"))
                                    .small()
                                    .color(TOKENS.cyan_telemetry),
                            );
                        }
                    }
                }
                if !report.moves.is_empty() {
                    widgets::section_title(ui, "Move sheet");
                }
                for (&key, &quantity) in &report.moves {
                    let Some(owner) = state
                        .characters
                        .iter()
                        .find(|c| c.character_id == key.owner)
                    else {
                        continue;
                    };
                    let mut selected = request.moves.contains(&key);
                    if ui
                        .checkbox(
                            &mut selected,
                            format!("Move {quantity} {}", part_name(resolver, key.kind)),
                        )
                        .changed()
                    {
                        if selected {
                            request.moves.insert(key);
                        } else {
                            request.moves.remove(&key);
                        }
                        editor.message = None;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{} · {}",
                            owner.name,
                            resolver.location_name(key.station)
                        ))
                        .small()
                        .color(TOKENS.text_muted),
                    );
                }
                // Shown only once a move is ticked (#695): the haul
                // plan works out trips for exactly those moves.
                let ticked: Vec<crate::app::hauling::GoodsRow> = report
                    .moves
                    .iter()
                    .filter(|(key, _)| request.moves.contains(key))
                    .map(|(key, &units)| crate::app::hauling::GoodsRow {
                        kind: key.kind,
                        units,
                        station: key.station,
                        // Which units of a pool get moved is not known,
                        // so the assembled ones are taken to be among
                        // them: the larger size is the safe one.
                        assembled: crate::pantry::readiness::assembled_units(snapshot, *key)
                            .clamp(0, units.max(0)),
                    })
                    .collect();
                if !ticked.is_empty()
                    && ui
                        .button("Plan haul")
                        .on_hover_text(
                            "Work out trips and time for the ticked moves. No changes in EVE.",
                        )
                        .clicked()
                {
                    haul = Some((request.plan.destination, ticked));
                }
            });
        if report.unresolved > 0 {
            ui.colored_label(
                TOKENS.warning,
                format!("{} unresolved lines excluded", report.unresolved),
            );
        }
        ui.horizontal_wrapped(|ui| {
            let reconcile = report.conflict && saved;
            let label = if reconcile { "Reconcile" } else if saved { "Update reservation" } else { "Reserve parts" };
            if ui.add_enabled(report.reservable(reconcile), egui::Button::new(label)).on_hover_text(
                "Replace this plan’s local promises with available parts and selected moves. No changes in EVE.").clicked() {
                editor.action = Some(if reconcile { StationAction::Reconcile } else { StationAction::Reserve });
            }
            if saved && ui.button("Release").clicked() {
                editor.action = Some(StationAction::Release);
            }
        });
        if !report.multibuy.is_empty() {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Copy Multibuy block")
                    .on_hover_text(&report.multibuy)
                    .clicked()
                {
                    ui.ctx().copy_text(report.multibuy.clone());
                    tracing::debug!("[PANTRY] copied selected station shortage");
                }
                ui.menu_button("Missing", |ui| {
                    ui.label(widgets::numeric_text(&report.multibuy));
                    if ui
                        .add_enabled(
                            state.shopping.draft.is_empty(),
                            egui::Button::new("Review shortage in Market"),
                        )
                        .clicked()
                    {
                        review = Some(report.multibuy.clone());
                    }
                });
            });
        }
    });
    if let Some((destination, moves)) = haul {
        state.hauling.open_moves(destination, moves);
        state.switch_view(View::StarMap);
    }
    if let Some(block) = review {
        state.shopping.clear_draft();
        state.shopping.format = crate::daemon::shopping::TableFormat::Multibuy;
        state.shopping.draft = block;
        state.shopping.already_shortage = true;
        state.shopping.open = true;
        state.switch_view(View::Market);
        tracing::debug!("[PANTRY] opened station shortage for review");
    }
    expanded
}

/// AI Pantry Advisor surface (#644) in the Pantry rail.
/// Explicit-click only: rendering this panel
/// makes zero network calls — the Generate button sets a
/// request flag the shell drains (live: `generate_advice`
/// through the #641 provider settings; demo: the deterministic
/// offline report). Missing settings or a confirmed missing
/// key route the pilot to Settings while the other cards stay visible.
/// Clicking a validated recommendation highlights its
/// bottleneck nodes on the Sankey canvas. All rendered text
/// is resolved names and solver figures — zero raw ids.
pub(crate) fn advisor_panel(ui: &mut egui::Ui, state: &mut AppState) {
    let mut frame = widgets::card_frame().fill(TOKENS.bg_deck);
    frame.stroke.color = TOKENS.bg_deck;
    // Put the section gap outside the advisor so the action stays grouped
    // with its heading and the stockpile starts on the next rail row.
    frame.outer_margin.bottom = TOKENS.spacing_item_y as i8;
    frame.inner_margin.bottom -= frame.outer_margin.bottom;
    frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            widgets::section_title(ui, "AI Pantry Advisor");
            if state.demo {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    widgets::badge(ui, "Offline", TOKENS.bg_card_elevated, TOKENS.text_muted);
                });
            }
        });
        let configured = state.demo
            || crate::pantry::ai_advisor::advisor_configured(
                state.combat_aar.ai_mode,
                &state.combat_aar.ai_base_url,
                &state.combat_aar.ai_model,
                crate::ai::KeyStatus::from_flags(
                    state.combat_aar.ai_key_checked,
                    state.combat_aar.ai_key_present,
                ),
            );
        if !configured {
            if ui
                .button("Configure Local / Keychain AI")
                .on_hover_text(
                    "Open Settings to choose a local endpoint or save a keychain API key.",
                )
                .clicked()
            {
                tracing::info!("[AI] advisor configure CTA clicked; routing to Settings");
                state.pantry_advisor.configure_requested = true;
            }
            return;
        }
        let can_generate = !state.pantry_advisor.in_flight;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    can_generate,
                    egui::Button::new(egui::RichText::new("Generate advice").color(TOKENS.cyan_telemetry))
                        .frame(false),
                )
                .on_hover_text(
                    if state.demo { "Generate a recommendation from the offline solver snapshot." } else { "Send item names and counts from the solver snapshot to your configured endpoint." },
                )
                .clicked()
            {
                tracing::info!("[AI] advisor generation requested by explicit action");
                state.pantry_advisor.generate_requested = true;
                state.pantry_advisor.error = None;
            }
            if state.pantry_advisor.report.is_some()
                && ui
                    .add_enabled(can_generate, egui::Button::new("Regenerate"))
                    .on_hover_text(
                        "Ask the configured model again, bypassing the cached snapshot report. Nothing is sent until you press this.",
                    )
                    .clicked()
            {
                tracing::info!("[AI] advisor regeneration requested by explicit action");
                state.pantry_advisor.regenerate_requested = true;
                state.pantry_advisor.error = None;
            }
        });
        if state.pantry_advisor.in_flight {
            ui.label("Generating advisor recommendations...");
        }
        if let Some(error) = &state.pantry_advisor.error {
            let error = error.clone();
            widgets::error_panel(ui, &error);
        }
        if let Some(report) = state.pantry_advisor.report.clone() {
            if !report.summary.is_empty() {
                ui.label(
                    egui::RichText::new(&report.summary)
                        .color(TOKENS.text_primary)
                        .font(TOKENS.typography.body_font()),
                );
            }
            if state.pantry_advisor.from_cache {
                ui.label(
                    egui::RichText::new("Loaded from the cached snapshot report.")
                        .color(TOKENS.text_muted)
                        .font(TOKENS.typography.small_font()),
                );
            }
            // Staleness (#644 repair): the displayed
            // report was built from other inputs than the
            // ones live now (product, quantity, stock, or
            // market books moved) — say so instead of
            // presenting it as current advice.
            let stale = state.pantry_advisor.input_fingerprint.as_deref()
                != Some(state.advisor_inputs().fingerprint().as_str());
            if stale {
                widgets::badge(
                    ui,
                    "Inputs changed — advice may be stale; generate again",
                    TOKENS.warning_bg,
                    TOKENS.warning,
                );
            }
            for action in &report.actions {
                ui.horizontal_wrapped(|ui| {
                    let label = format!(
                        "{} {} x {}",
                        action.kind.label(),
                        widgets::format_count(action.quantity),
                        action.item_name
                    );
                    if ui
                        .button(label)
                        .on_hover_text("Highlight this bottleneck on the production flow canvas.")
                        .clicked()
                    {
                        tracing::info!(
                            "[AI] advisor recommendation clicked item={} bottlenecks={}",
                            action.item_name,
                            action.bottleneck_type_ids.len()
                        );
                        state.pantry_advisor.highlighted_type_ids =
                            action.bottleneck_type_ids.iter().copied().collect();
                        // From the Pantry view there is no
                        // canvas to see: jump to Industry so
                        // the highlight is immediately visible.
                        if state.view != View::Industry {
                            state.pantry_advisor.show_industry_requested = true;
                        }
                    }
                    if let Some(isk) = action.isk_value {
                        ui.label(
                            egui::RichText::new(widgets::format_isk(isk as f64))
                                .color(TOKENS.brass_sight)
                                .font(TOKENS.typography.mono_font()),
                        );
                    }
                });
                if !action.rationale.is_empty() {
                    ui.label(
                        egui::RichText::new(&action.rationale)
                            .color(TOKENS.text_muted)
                            .font(TOKENS.typography.small_font()),
                    );
                }
            }
            if !state.pantry_advisor.highlighted_type_ids.is_empty()
                && ui.button("Clear bottleneck highlight").clicked()
            {
                tracing::debug!("[AI] advisor bottleneck highlight cleared");
                state.pantry_advisor.highlighted_type_ids.clear();
            }
        }
    });
}

fn step_up_badges(ui: &mut egui::Ui, state: &mut AppState, step_up_character_ids: &[i64]) {
    for character_id in step_up_character_ids {
        let Some(name) = state
            .characters
            .iter()
            .find(|c| c.character_id == *character_id)
            .map(|c| c.name.clone())
        else {
            continue;
        };
        widgets::card(ui, |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{name} has not granted the assets scope, so their holdings are not in Pantry totals yet."
                ))
                .color(TOKENS.warning)
                .font(TOKENS.typography.body_font()),
            );
            let enabled = !state.demo && !state.auth.is_busy();
            if ui
                .add_enabled(enabled, egui::Button::new("Re-authorize with EVE SSO"))
                .clicked()
            {
                tracing::info!("[PANTRY] step-up re-authorize requested");
                state.stepup_requested =
                    Some(StepUpRequest::new(*character_id, EveConfig::ASSETS_SCOPES));
                state.status_message =
                    "EVE SSO requested: your browser should open to login.eveonline.com."
                        .to_string();
            }
        });
    }
}

pub fn show(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    cache: &mut PortraitImageCache,
) {
    ui.heading("Pantry");
    widgets::mode_notice(ui, state.demo, state.offline);
    super::coverage::show(ui, state, true);
    let exact = state.assets_exact();
    if !exact && !state.characters.is_empty() {
        ui.colored_label(
            crate::ui::tokens::TOKENS.warning,
            "Known stock subtotal · Check each pilot before planning purchases.",
        );
    }
    cache.prune(state);
    if state.pantry.is_ready() && readiness_panel(ui, state, resolver) {
        return;
    }
    ui.add_enabled_ui(exact || state.characters.is_empty(), |ui| {
        advisor_panel(ui, state)
    });
    if state.characters.is_empty() {
        widgets::no_character_panel(ui);
        return;
    }
    // Borrow the snapshot — never clone it per frame. Only the
    // small badge list and emptiness fact are copied out before
    // the mutable renders below.
    let ready_facts = match &state.pantry {
        LoadState::Ready(snapshot) => Some((
            snapshot.step_up_character_ids.clone(),
            snapshot.items.is_empty(),
        )),
        _ => None,
    };
    let Some((step_up_ids, items_empty)) = ready_facts else {
        match &state.pantry {
            LoadState::Loading => widgets::loading_panel(ui, "Loading stockpile..."),
            LoadState::Empty => widgets::empty_panel(ui, "No stockpile data yet."),
            LoadState::Error(message) => {
                let message = message.clone();
                if widgets::error_panel_with_retry(ui, &message) {
                    tracing::warn!("[PANTRY] retry requested after load error");
                    state.retry_requested = true;
                }
            }
            LoadState::Ready(_) => unreachable!("Ready handled above"),
        }
        return;
    };
    step_up_badges(ui, state, &step_up_ids);
    if items_empty {
        widgets::empty_panel(
            ui,
            "No stockpile yet. Press Ctrl+R (or Refresh) after signing in.",
        );
        return;
    }
    egui::Frame::new()
        .fill(TOKENS.bg_deck)
        .corner_radius(TOKENS.radius_card)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            stockpile_table(ui, state, resolver, cache);
        });
}

fn stockpile_table(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    cache: &mut PortraitImageCache,
) {
    widgets::section_title(ui, "Stockpile");
    let focus = widgets::search_box(
        ui,
        &mut state.pantry_search,
        "Find item, pilot or location",
        state.focus_search && state.view == View::Pantry,
    );
    state.text_input_focused |= focus;
    if focus && state.view == View::Pantry {
        state.focus_search = false;
    }
    // Pick up a query edit from this frame's search box (a pure
    // re-filter on a warm cache; a no-op when nothing changed).
    ensure_pantry_cache(state, resolver);
    // Bucket summary: cached root places with resolved names only.
    ui.horizontal_wrapped(|ui| {
        for bucket in state.pantry_cache.buckets.iter().take(8) {
            let caption = format!(
                "{} · {}",
                short_location(&bucket.display_name),
                widgets::format_count(bucket.total_quantity)
            );
            // Wrap whole location chips, allowing an unusually long name to
            // truncate within its chip.
            let text = egui::WidgetText::from(
                egui::RichText::new(caption)
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_primary),
            );
            let galley = text.into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                (ui.max_rect().width() - ui.spacing().button_padding.x * 2.0).max(1.0),
                egui::TextStyle::Small,
            );
            ui.add(
                egui::Button::new(galley)
                    .fill(TOKENS.bg_panel)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(TOKENS.radius_control)
                    .sense(egui::Sense::hover()),
            )
            .on_hover_text(format!(
                "{}\n{} · {} items",
                bucket.display_name,
                bucket.kind.label(),
                widgets::format_count(bucket.total_quantity)
            ));
        }
    });
    let visible_len = state.pantry_cache.filtered.len();
    if visible_len == 0 {
        widgets::empty_panel(ui, "No stockpile rows match the search.");
        return;
    }
    ui.label(
        egui::RichText::new(format!(
            "{} stacks · {} pilots",
            widgets::format_count(visible_len as i64),
            state.characters.len()
        ))
        .color(TOKENS.text_muted)
        .font(TOKENS.typography.small_font()),
    );
    // Move the cached rows into the delegate (pointer moves, not
    // clones) so it can also hold `&mut state`; restore after.
    let rows = std::mem::take(&mut state.pantry_cache.rows);
    let visible = std::mem::take(&mut state.pantry_cache.filtered);
    let (rows, visible) = {
        let compact = ui.available_width() < COMPACT_TABLE_WIDTH;
        let mut delegate = PantryDelegate {
            compact,
            rows,
            visible,
            state,
            cache,
        };
        Table::new()
            .id_salt(("pantry_table", compact))
            .num_rows(visible_len as u64)
            .columns(pantry_columns(ui.available_width()))
            // Fit columns to the pane on resize (range floors
            // still bind), so narrow tiles shrink instead of
            // clipping the Quantity column off-screen.
            .auto_size_mode(AutoSizeMode::OnParentResize)
            .headers(vec![HeaderRow::new(TABLE_HEADER_HEIGHT)])
            .show(ui, &mut delegate);
        (delegate.rows, delegate.visible)
    };
    state.pantry_cache.rows = rows;
    state.pantry_cache.filtered = visible;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_key_status_offers_advice_until_a_key_is_known_missing() {
        use egui_kittest::kittest::{NodeT, Queryable};

        let generate = "Generate advice";
        let configure = "Configure Local / Keychain AI";
        for (checked, present, action, hidden) in [
            (false, false, generate, configure),
            (true, true, generate, configure),
            (true, false, configure, generate),
        ] {
            let mut state = AppState::new(false);
            state.combat_aar.ai_mode = crate::ai::AiMode::Byok;
            state.combat_aar.ai_model = "test".into();
            state.combat_aar.ai_key_checked = checked;
            state.combat_aar.ai_key_present = present;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1280.0, 800.0))
                .build_ui_state(advisor_panel, state);
            assert!(harness.query_by_label(hidden).is_none());
            let button = harness.get_by_label(action);
            assert!(!button.accesskit_node().is_disabled());
            button.click();
            harness.run_steps(2);
            assert_eq!(
                harness.state().pantry_advisor.generate_requested,
                action == generate
            );
            assert_eq!(
                harness.state().pantry_advisor.configure_requested,
                action == configure
            );
        }
    }

    #[test]
    fn display_location_name_hides_denied_structure_ids() {
        let mut resolver = NameResolver::new();
        resolver.insert(60003760, "Jita Station".to_string());
        assert_eq!(display_location_name(&resolver, 60003760), "Jita Station");
        // Unresolved structure-range id -> deterministic bucket,
        // never the raw number.
        let denied = display_location_name(&resolver, 1_060_000_000_001);
        assert_eq!(denied, UNRESOLVED_STRUCTURE);
        assert!(!denied.chars().any(|c| c.is_ascii_digit()));
    }

    #[test]
    fn every_pantry_column_carries_a_legibility_floor() {
        // The collapsed-golden regression: without range minima
        // the egui_table sizing pass shrinks truncated labels to
        // 4 px. Every column must floor at its COL_MIN_WIDTHS
        // value at both golden pane widths.
        for width in [540.0, 900.0] {
            let columns = pantry_columns(width);
            assert_eq!(columns.len(), 5);
            for (column, floor) in columns.iter().zip(COL_MIN_WIDTHS) {
                assert_eq!(column.range.min, floor, "floor at pane width {width}");
                assert!(column.current >= floor);
                assert!(column.range.max > floor);
            }
        }
    }
}
