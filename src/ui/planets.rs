//! Planetary Industry: the active character's colonies list and one
//! selected colony's summary, read-only. The view sets request
//! flags only (`retry_requested`, `stepup_requested`); it never
//! fetches. Every rendered string is a resolved EVE name, a
//! whitelist word, a fetched date, or a row count — never a raw
//! numeric ID.

pub mod forecast;

use super::widgets;
use crate::app::state::{AppState, LoadState, PlanetaryData, SectionError, StepUpRequest};
use crate::config::EveConfig;
use crate::esi::models::{PlanetColony, PlanetPin};
use crate::industry_dag::make_vs_buy::{orders_fingerprint, OrderBooks};
use crate::industry_dag::{graph_from_schematics, infer_pi_tiers, DagGraph, Tier};
use crate::names::planet_schematics::{PlanetSchematic, PlanetSchematicsRef};
use crate::names::resolver::NameResolver;
use crate::pantry::indexer::aggregate_available_by_type;
use crate::ui::canvases::sankey_dag;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};

pub fn planet_type_label(planet_type: &str) -> &'static str {
    match planet_type {
        "temperate" => "Temperate",
        "barren" => "Barren",
        "gas" => "Gas",
        "ice" => "Ice",
        "lava" => "Lava",
        "oceanic" => "Oceanic",
        "plasma" => "Plasma",
        "storm" => "Storm",
        _ => "Unknown planet type",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColonyRow {
    pub planet_id: i64,
    pub system_name: String,
    pub planet_type_label: &'static str,
    pub upgrade_level: i64,
    pub num_pins: i64,
    pub last_update: String,
}

pub fn colony_rows(colonies: &[PlanetColony], resolver: &NameResolver) -> Vec<ColonyRow> {
    let mut rows: Vec<ColonyRow> = colonies
        .iter()
        .map(|colony| ColonyRow {
            planet_id: colony.planet_id,
            system_name: resolver.location_name(colony.solar_system_id),
            planet_type_label: planet_type_label(&colony.planet_type),
            upgrade_level: colony.upgrade_level.max(0),
            num_pins: colony.num_pins.max(0),
            last_update: colony.last_update.clone(),
        })
        .collect();
    rows.sort_by(|a, b| {
        a.system_name
            .to_lowercase()
            .cmp(&b.system_name.to_lowercase())
            .then_with(|| a.system_name.cmp(&b.system_name))
            .then_with(|| a.planet_type_label.cmp(b.planet_type_label))
            .then(a.planet_id.cmp(&b.planet_id))
    });
    tracing::debug!("[PI] colony rows={}", rows.len());
    rows
}

/// The name a colony is shown under: the planet's own resolved
/// name when one is cached, otherwise its system and planet type
/// as in the colonies list. Never the planet id.
pub fn colony_label(colony: &PlanetColony, resolver: &NameResolver) -> String {
    match resolver.cached(colony.planet_id) {
        Some(name) if crate::names::resolver::is_displayable_name(name) => name.to_owned(),
        _ => format!(
            "{} \u{2014} {}",
            resolver.location_name(colony.solar_system_id),
            planet_type_label(&colony.planet_type)
        ),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PinTypeCountRow {
    pub type_id: i64,
    pub type_name: String,
    pub count: usize,
}

pub fn pin_type_counts(pins: &[PlanetPin], resolver: &NameResolver) -> Vec<PinTypeCountRow> {
    let mut skipped: usize = 0;
    let mut rows: Vec<PinTypeCountRow> = Vec::new();
    for pin in pins {
        if pin.type_id <= 0 {
            skipped = skipped.saturating_add(1);
            continue;
        }
        if let Some(row) = rows.iter_mut().find(|r| r.type_id == pin.type_id) {
            row.count = row.count.saturating_add(1);
        } else {
            rows.push(PinTypeCountRow {
                type_id: pin.type_id,
                type_name: resolver.name(pin.type_id),
                count: 1,
            });
        }
    }
    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.type_name.to_lowercase().cmp(&b.type_name.to_lowercase()))
            .then_with(|| a.type_name.cmp(&b.type_name))
            .then(a.type_id.cmp(&b.type_id))
    });
    tracing::debug!(
        "[PI] pin type counts rows={} skipped={}",
        rows.len(),
        skipped
    );
    rows
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtractorProductRow {
    pub pin_id: i64,
    pub pin_type_name: String,
    pub product_name: String,
    pub qty_per_cycle: Option<i64>,
    pub cycle_time: Option<i64>,
}

pub fn extractor_product_rows(
    pins: &[PlanetPin],
    resolver: &NameResolver,
) -> Vec<ExtractorProductRow> {
    let mut rows: Vec<ExtractorProductRow> = pins
        .iter()
        .filter_map(|pin| {
            let details = pin.extractor_details.as_ref()?;
            let product_id = details.product_type_id.filter(|id| *id > 0)?;
            Some(ExtractorProductRow {
                pin_id: pin.pin_id,
                pin_type_name: resolver.name(pin.type_id),
                product_name: resolver.name(product_id),
                qty_per_cycle: details.qty_per_cycle.map(|v| v.max(0)),
                cycle_time: details.cycle_time.map(|v| v.max(0)),
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        a.product_name
            .to_lowercase()
            .cmp(&b.product_name.to_lowercase())
            .then_with(|| a.product_name.cmp(&b.product_name))
            .then_with(|| a.pin_type_name.cmp(&b.pin_type_name))
            .then(a.pin_id.cmp(&b.pin_id))
    });
    tracing::debug!("[PI] extractor product rows={}", rows.len());
    rows
}

#[derive(Debug, Clone, PartialEq)]
pub struct StorageContentRow {
    pub type_id: i64,
    pub type_name: String,
    pub amount: i64,
}

pub fn storage_content_rows(pins: &[PlanetPin], resolver: &NameResolver) -> Vec<StorageContentRow> {
    let mut skipped: usize = 0;
    let mut rows: Vec<StorageContentRow> = Vec::new();
    for pin in pins {
        for entry in &pin.contents {
            if entry.type_id <= 0 {
                skipped = skipped.saturating_add(1);
                continue;
            }
            let amount = entry.amount.max(0);
            if let Some(row) = rows.iter_mut().find(|r| r.type_id == entry.type_id) {
                row.amount = row.amount.saturating_add(amount);
            } else {
                rows.push(StorageContentRow {
                    type_id: entry.type_id,
                    type_name: resolver.name(entry.type_id),
                    amount,
                });
            }
        }
    }
    rows.retain(|row| row.amount > 0);
    rows.sort_by(|a, b| {
        b.amount
            .cmp(&a.amount)
            .then_with(|| a.type_name.to_lowercase().cmp(&b.type_name.to_lowercase()))
            .then_with(|| a.type_name.cmp(&b.type_name))
            .then(a.type_id.cmp(&b.type_id))
    });
    tracing::debug!(
        "[PI] storage content rows={} skipped={}",
        rows.len(),
        skipped
    );
    rows
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryTypeRow {
    pub type_id: i64,
    pub type_name: String,
    pub quantity: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FactoryResolution {
    Resolved {
        schematic_name: String,
        cycle_time: i64,
        output: FactoryTypeRow,
        inputs: Vec<FactoryTypeRow>,
        pin_listed: bool,
    },
    NotInExtract,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryPinRow {
    pub pin_id: i64,
    pub pin_type_name: String,
    pub resolution: FactoryResolution,
}

/// Factory-pin rows for one colony, resolved against the bundled
/// planet schematics. Membership is by `schematic_id` alone: a pin
/// with a positive installed schematic yields a row, whatever its
/// extractor details or contents. The schematic name is the bundled
/// English string, never resolved; every type name goes through the
/// resolver, like stored-item names.
pub fn factory_pin_rows(
    pins: &[PlanetPin],
    schematics: &PlanetSchematicsRef,
    resolver: &NameResolver,
) -> Vec<FactoryPinRow> {
    let mut rows: Vec<FactoryPinRow> = Vec::new();
    let mut skipped: usize = 0;
    for pin in pins {
        let Some(schematic_id) = pin.schematic_id else {
            continue;
        };
        if schematic_id <= 0 {
            skipped = skipped.saturating_add(1);
            continue;
        }
        let pin_type_name = resolver.name(pin.type_id);
        match schematics.schematic(schematic_id) {
            Some(schematic) => {
                let output = FactoryTypeRow {
                    type_id: schematic.output.type_id,
                    type_name: resolver.name(schematic.output.type_id),
                    quantity: schematic.output.quantity,
                };
                let inputs = schematic
                    .inputs
                    .iter()
                    .map(|input| FactoryTypeRow {
                        type_id: input.type_id,
                        type_name: resolver.name(input.type_id),
                        quantity: input.quantity,
                    })
                    .collect();
                rows.push(FactoryPinRow {
                    pin_id: pin.pin_id,
                    pin_type_name,
                    resolution: FactoryResolution::Resolved {
                        schematic_name: schematic.name.clone(),
                        cycle_time: schematic.cycle_time,
                        output,
                        inputs,
                        pin_listed: schematic.allows_pin_type(pin.type_id),
                    },
                });
            }
            None => rows.push(FactoryPinRow {
                pin_id: pin.pin_id,
                pin_type_name,
                resolution: FactoryResolution::NotInExtract,
            }),
        }
    }
    rows.sort_by(|a, b| {
        let a_resolved = matches!(a.resolution, FactoryResolution::Resolved { .. });
        let b_resolved = matches!(b.resolution, FactoryResolution::Resolved { .. });
        match (a_resolved, b_resolved) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => {
                let (a_name, b_name) = match (&a.resolution, &b.resolution) {
                    (
                        FactoryResolution::Resolved {
                            schematic_name: a_name,
                            ..
                        },
                        FactoryResolution::Resolved {
                            schematic_name: b_name,
                            ..
                        },
                    ) => (a_name, b_name),
                    _ => unreachable!(),
                };
                a_name
                    .to_lowercase()
                    .cmp(&b_name.to_lowercase())
                    .then_with(|| a_name.cmp(b_name))
                    .then_with(|| a.pin_type_name.cmp(&b.pin_type_name))
                    .then(a.pin_id.cmp(&b.pin_id))
            }
            (false, false) => a
                .pin_type_name
                .to_lowercase()
                .cmp(&b.pin_type_name.to_lowercase())
                .then_with(|| a.pin_type_name.cmp(&b.pin_type_name))
                .then(a.pin_id.cmp(&b.pin_id)),
        }
    });
    let resolved = rows
        .iter()
        .filter(|row| matches!(row.resolution, FactoryResolution::Resolved { .. }))
        .count();
    let unlisted_pin = rows
        .iter()
        .filter(|row| {
            matches!(
                &row.resolution,
                FactoryResolution::Resolved {
                    pin_listed: false,
                    ..
                }
            )
        })
        .count();
    tracing::debug!(
        "[PI] factory pin rows={} resolved={} not_in_extract={} unlisted_pin={} skipped={}",
        rows.len(),
        resolved,
        rows.len() - resolved,
        unlisted_pin,
        skipped
    );
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColonySummaryState {
    NoPins,
    NoExtractors,
    NoExpiryData,
    AllExpired,
    Extracting,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColonySummary {
    pub state: ColonySummaryState,
    pub status_label: &'static str,
    pub extractor_count: usize,
    pub active_extractor_count: usize,
    pub next_completion: Option<DateTime<Utc>>,
    pub next_completion_label: String,
    pub active_pins_label: String,
    pub state_note: Option<&'static str>,
}

/// One-pass colony summary over the loaded pins of one colony.
/// `reported_pins` is the colony's stored `num_pins` (rendered as
/// `Active Pins`, clamped at zero; `None` renders `N/A`), never
/// derived from `pins.len()`. `now` is an input, never sampled
/// here. An extractor pin is one whose extractor product ID is
/// present and positive; its expiry counts only when it parses
/// and lies strictly after `now`. Unparseable expiry strings are
/// ignored, never guessed or rendered.
pub fn colony_summary(
    pins: &[PlanetPin],
    reported_pins: Option<i64>,
    now: DateTime<Utc>,
) -> ColonySummary {
    let mut extractor_count: usize = 0;
    let mut active_extractor_count: usize = 0;
    let mut parsed_expiry: bool = false;
    let mut next_completion: Option<DateTime<Utc>> = None;
    let mut unparseable_expiry: usize = 0;
    for pin in pins {
        let is_extractor = pin
            .extractor_details
            .as_ref()
            .and_then(|details| details.product_type_id)
            .filter(|id| *id > 0)
            .is_some();
        if !is_extractor {
            continue;
        }
        extractor_count = extractor_count.saturating_add(1);
        let Some(expiry) = pin.expiry_time.as_deref().and_then(widgets::parse_esi_date) else {
            if pin.expiry_time.is_some() {
                unparseable_expiry = unparseable_expiry.saturating_add(1);
            }
            continue;
        };
        parsed_expiry = true;
        if expiry > now {
            active_extractor_count = active_extractor_count.saturating_add(1);
            next_completion = Some(match next_completion {
                Some(current) if current <= expiry => current,
                _ => expiry,
            });
        }
    }
    let state = if pins.is_empty() {
        ColonySummaryState::NoPins
    } else if extractor_count == 0 {
        ColonySummaryState::NoExtractors
    } else if active_extractor_count > 0 {
        ColonySummaryState::Extracting
    } else if !parsed_expiry {
        ColonySummaryState::NoExpiryData
    } else {
        ColonySummaryState::AllExpired
    };
    let status_label = if state == ColonySummaryState::Extracting {
        "Extracting"
    } else {
        "Idle"
    };
    let next_completion_label = match next_completion {
        Some(expiry) => format!(
            "in {}",
            widgets::format_countdown((expiry - now).num_seconds())
        ),
        None => "N/A".to_string(),
    };
    let active_pins_label = match reported_pins {
        Some(n) => n.max(0).to_string(),
        None => "N/A".to_string(),
    };
    let state_note = match state {
        ColonySummaryState::NoPins | ColonySummaryState::Extracting => None,
        ColonySummaryState::NoExtractors => {
            Some("No extractor pins were reported, so nothing is extracting.")
        }
        ColonySummaryState::NoExpiryData => {
            Some("No extractor reported an expiry time, so no completion can be shown.")
        }
        ColonySummaryState::AllExpired => Some("All extractor expiry times are in the past."),
    };
    tracing::debug!(
        "[PI] colony summary pins={} extractors={} active={} state={:?} unparseable_expiry={}",
        pins.len(),
        extractor_count,
        active_extractor_count,
        state,
        unparseable_expiry
    );
    ColonySummary {
        state,
        status_label,
        extractor_count,
        active_extractor_count,
        next_completion,
        next_completion_label,
        active_pins_label,
        state_note,
    }
}

/// True when any extractor pin has a parseable expiry strictly
/// after `now` — the same active test [`colony_summary`] uses,
/// without its counting or logging. The shell uses it to keep
/// the colony countdown repainting while extraction runs.
pub fn has_active_extractor(pins: &[PlanetPin], now: DateTime<Utc>) -> bool {
    pins.iter().any(|pin| {
        let is_extractor = pin
            .extractor_details
            .as_ref()
            .and_then(|details| details.product_type_id)
            .filter(|id| *id > 0)
            .is_some();
        is_extractor
            && pin
                .expiry_time
                .as_deref()
                .and_then(widgets::parse_esi_date)
                .is_some_and(|expiry| expiry > now)
    })
}

pub const PIN_TYPE_RENDER_MAX: usize = 100;
pub const EXTRACTOR_RENDER_MAX: usize = 100;
pub const STORAGE_RENDER_MAX: usize = 100;
pub const FACTORY_RENDER_MAX: usize = 100;
pub const FACTORY_SCHEMATICS_UNAVAILABLE: &str =
    "Factory schematics unavailable: Vardis's bundled planet schematic data failed to load.";
pub const FACTORY_SCHEMATIC_NOT_IN_EXTRACT: &str =
    "Installed schematic is not in Vardis's bundled planet schematics.";
pub const FACTORY_PIN_NOT_LISTED: &str =
    "This pin's type is not listed for this schematic in Vardis's bundled data.";
pub const COLONY_FLOW_HEADING: &str = "Colony Flow (Sankey)";

/// Installed factory schematics of one colony with pin counts,
/// sorted by schematic id. Pins whose schematic is missing,
/// non-positive, or absent from the bundled extract contribute
/// nothing (their factory rows already say so above the canvas).
pub fn colony_factory_counts<'a>(
    pins: &[PlanetPin],
    schematics: &'a PlanetSchematicsRef,
) -> Vec<(&'a PlanetSchematic, i64)> {
    let mut counts: BTreeMap<i64, i64> = BTreeMap::new();
    for pin in pins {
        let Some(schematic_id) = pin.schematic_id.filter(|id| *id > 0) else {
            continue;
        };
        if schematics.schematic(schematic_id).is_some() {
            *counts.entry(schematic_id).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .filter_map(|(schematic_id, count)| {
            schematics
                .schematic(schematic_id)
                .map(|schematic| (schematic, count))
        })
        .collect()
}

/// Per-frame host cache for the colony flow (#643 repair P2-3),
/// mirroring the Industry host: PI tiers, the schematic graph,
/// order books, and Pantry totals rebuild only on their own
/// input revisions (schematics-catalogue fingerprint, factory
/// set, market snapshot, Pantry fingerprint) and log only then.
#[derive(Clone, Default)]
struct ColonyFlowCache {
    tiers: sankey_dag::Memo<u64, BTreeMap<i64, Tier>>,
    graph: sankey_dag::Memo<Vec<(i64, i64)>, Option<DagGraph>>,
    books: sankey_dag::Memo<Option<(i64, i64, u64)>, OrderBooks>,
    pantry: sankey_dag::Memo<Option<u64>, Option<BTreeMap<i64, i64>>>,
}

fn take_colony_cache(ctx: &egui::Context, id: egui::Id) -> ColonyFlowCache {
    ctx.data_mut(|data| std::mem::take(data.get_temp_mut_or_default::<ColonyFlowCache>(id)))
}

fn put_colony_cache(ctx: &egui::Context, id: egui::Id, cache: ColonyFlowCache) {
    ctx.data_mut(|data| data.insert_temp(id, cache));
}

/// Catalogue identity for the PI-tiers memo (the bundled
/// extract is process-static, but the key keeps tests honest).
fn schematics_fingerprint(schematics: &PlanetSchematicsRef) -> u64 {
    fn mix(state: u64, value: u64) -> u64 {
        (state.rotate_left(5) ^ value).wrapping_mul(0x517C_C1B7_2722_0A95)
    }
    let mut key = mix(0x5049_5449_4552_0001, schematics.schematics.len() as u64);
    for schematic in &schematics.schematics {
        key = mix(key, schematic.schematic_id as u64);
        key = mix(key, schematic.output.type_id as u64);
        key = mix(key, schematic.output.quantity as u64);
        for input in &schematic.inputs {
            key = mix(key, input.type_id as u64);
            key = mix(key, input.quantity as u64);
        }
    }
    key
}

/// The colony's installed factories as a Sankey-DAG flow
/// (per-cycle amounts scaled by pin count, PI tiers inferred
/// from the bundled catalogue). Coverage rings read the loaded
/// Pantry snapshot; quotes read the loaded Market books, with
/// Market Quote Needed wherever nothing is loaded.
fn show_colony_flow(
    ui: &mut egui::Ui,
    state: &AppState,
    pins: &[PlanetPin],
    schematics: &PlanetSchematicsRef,
    resolver: &NameResolver,
) {
    widgets::section_title(ui, COLONY_FLOW_HEADING);
    let factories = colony_factory_counts(pins, schematics);
    if factories.is_empty() {
        ui.label(sankey_dag::SANKEY_EMPTY_GRAPH);
        return;
    }
    let name_for = |type_id: i64| resolver.name(type_id);
    let canvas_id = egui::Id::unique("planets_sankey_canvas");
    let cache_id = egui::Id::unique("planets_sankey_flow_cache");
    let mut canvas = sankey_dag::take_canvas_state(ui.ctx(), canvas_id);
    let mut cache = take_colony_cache(ui.ctx(), cache_id);

    let (_tiers, tiers_rebuilt) = cache.tiers.ensure(schematics_fingerprint(schematics), || {
        infer_pi_tiers(schematics)
    });
    if tiers_rebuilt {
        tracing::debug!("[PI] colony flow tiers rebuilt");
    }
    let graph_key: Vec<(i64, i64)> = factories
        .iter()
        .map(|(schematic, count)| (schematic.schematic_id, *count))
        .collect();
    if !cache.graph.is_current(&graph_key) {
        let graph = cache
            .tiers
            .get()
            .and_then(|tiers| graph_from_schematics(&factories, tiers));
        cache.graph.store(graph_key, graph);
        tracing::debug!(
            "[PI] colony flow graph rebuilt factories={}",
            factories.len()
        );
    }
    let books_key = state.market.as_ready().and_then(|bundle| {
        bundle.public_orders.as_ref().ok().map(|data| {
            (
                bundle.selection.type_id,
                bundle.selection.region_id,
                orders_fingerprint(&data.orders),
            )
        })
    });
    let (_books, books_rebuilt) = cache
        .books
        .ensure(books_key, || match state.market.as_ready() {
            Some(bundle) => match &bundle.public_orders {
                Ok(data) => OrderBooks::from_orders(&data.orders),
                Err(_) => OrderBooks::default(),
            },
            None => OrderBooks::default(),
        });
    if books_rebuilt {
        tracing::debug!("[PI] colony flow order books rebuilt");
    }
    let pantry_key = state.pantry.as_ready().map(|snapshot| snapshot.fingerprint);
    let (_pantry, pantry_rebuilt) = cache.pantry.ensure(pantry_key, || {
        state
            .pantry
            .as_ready()
            .map(|snapshot| aggregate_available_by_type(&snapshot.items))
    });
    if pantry_rebuilt {
        tracing::debug!("[PI] colony flow pantry totals rebuilt");
    }

    let Some(graph) = cache.graph.get().and_then(|graph| graph.as_ref()) else {
        put_colony_cache(ui.ctx(), cache_id, cache);
        sankey_dag::put_canvas_state(ui.ctx(), canvas_id, canvas);
        ui.label(sankey_dag::SANKEY_EMPTY_GRAPH);
        return;
    };
    let stock_loaded = pantry_key.is_some();
    let display = sankey_dag::build_node_display(
        graph,
        cache.pantry.get().and_then(|totals| totals.as_ref()),
        cache.books.get().expect("books ensured above"),
        &HashSet::new(),
        None,
        None,
        &name_for,
    );
    sankey_dag::show(
        ui,
        &mut canvas,
        graph,
        &display,
        &name_for,
        None,
        &HashSet::new(),
        "planets_sankey",
    );
    put_colony_cache(ui.ctx(), cache_id, cache);
    sankey_dag::put_canvas_state(ui.ctx(), canvas_id, canvas);
    if !stock_loaded {
        ui.label(sankey_dag::SANKEY_STOCK_NOT_LOADED);
    }
}

/// Uniform per-section failure line, copying the industry helper:
/// a scope failure points at the step-up panel above when it is
/// showing. The typed flag is branched on, never the message.
fn section_error_label(ui: &mut egui::Ui, section: &str, error: &SectionError, panel_shown: bool) {
    if error.needs_reauthorize && panel_shown {
        ui.label("Not authorized yet. Re-authorize above to load this section.");
    } else if error.needs_reauthorize {
        ui.label("Not authorized yet for this character.");
    } else {
        ui.label(format!("Could not load {section}: {}", error.message));
    }
}

fn planetary_reauthorize_panel(ui: &mut egui::Ui, state: &mut AppState) {
    ui.heading("Planetary Industry needs one more EVE permission.");
    ui.label(format!(
        "Colonies and colony detail will not load for this character \
         until this EVE SSO scope is granted: {}. Other views are unaffected.",
        EveConfig::PLANETS_SCOPES.join(" ")
    ));
    let active_id = state.active_character_id;
    if let Some(name) = state.active_character().map(|c| c.name.clone()) {
        ui.label(format!(
            "Choose Re-authorize and Vardis opens EVE SSO in your browser for {name}, \
             asking for the permissions already granted plus these. Sign in as \
             {name}: approving as a different character is rejected and nothing \
             is saved."
        ));
    }
    let enabled = !state.demo && !state.auth.is_busy() && state.active_character_id.is_some();
    if state.auth.is_busy() {
        ui.spinner();
        ui.label(state.auth.label());
    }
    if ui
        .add_enabled(enabled, egui::Button::new("Re-authorize with EVE SSO"))
        .clicked()
    {
        if let Some(active_id) = active_id {
            tracing::info!(
                "[AUTH] step-up re-authorize requested from Planets view character_id={} scopes={}",
                active_id,
                EveConfig::PLANETS_SCOPES.join(" ")
            );
            state.stepup_requested = Some(StepUpRequest::new(active_id, EveConfig::PLANETS_SCOPES));
            state.status_message =
                "EVE SSO requested: your browser should open to login.eveonline.com.".to_string();
        }
    }
}

fn show_colonies_section(
    ui: &mut egui::Ui,
    state: &mut AppState,
    colonies: &crate::app::state::SectionResult<Vec<PlanetColony>>,
    resolver: &NameResolver,
    panel_shown: bool,
) {
    ui.heading("Colonies");
    match colonies {
        Err(error) => section_error_label(ui, "colonies", error, panel_shown),
        Ok(colonies) => {
            let rows = colony_rows(colonies, resolver);
            if rows.is_empty() {
                ui.label("No colonies for this character.");
                return;
            }
            ui.label(format!("{} colonies loaded.", rows.len()));
            for row in &rows {
                let selected = Some(row.planet_id) == state.planetary_selected_planet_id;
                let text = format!("{} \u{2014} {}", row.system_name, row.planet_type_label);
                if ui.selectable_label(selected, text).clicked() {
                    state.set_planetary_selection(row.planet_id);
                }
                ui.label(format!("Upgrade level: {}", row.upgrade_level));
                ui.label(format!("Pins: {}", row.num_pins));
                if !row.last_update.is_empty() {
                    ui.label(format!(
                        "Last update: {}",
                        widgets::format_date_short(&row.last_update)
                    ));
                }
            }
        }
    }
}

fn show_detail_section(
    ui: &mut egui::Ui,
    state: &mut AppState,
    bundle: &PlanetaryData,
    resolver: &NameResolver,
    planet_schematics: Option<&PlanetSchematicsRef>,
    panel_shown: bool,
) {
    ui.heading("Selected colony");
    let Some(selected_planet) = state.planetary_selected_planet_id else {
        ui.label("Select a colony above to see its pins, extractors, and stored items.");
        return;
    };
    let matching = bundle.detail.as_ref().filter(|d| {
        d.selection.planet_id == selected_planet
            && Some(d.selection.character_id) == state.active_character_id
    });
    let Some(detail) = matching else {
        widgets::loading_panel(ui, "Loading colony detail...");
        return;
    };
    match &detail.result {
        Err(error) => section_error_label(ui, "colony detail", error, panel_shown),
        Ok(detail) => {
            let pins = &detail.pins;
            let now = state.now_utc();
            let reported_pins = match &bundle.colonies {
                Ok(colonies) => colonies
                    .iter()
                    .find(|colony| colony.planet_id == selected_planet)
                    .map(|colony| colony.num_pins),
                Err(_) => None,
            };
            let summary = colony_summary(pins, reported_pins, now);
            ui.heading("Colony summary");
            match summary.state {
                ColonySummaryState::NoPins => {
                    ui.label("No pins were reported for this colony.");
                }
                _ => {
                    ui.horizontal(|ui| {
                        ui.label("Status:");
                        if summary.status_label == "Extracting" {
                            widgets::badge(
                                ui,
                                summary.status_label,
                                super::theme::POSITIVE_BG,
                                super::theme::POSITIVE,
                            );
                        } else {
                            ui.label(summary.status_label);
                        }
                    });
                    ui.label(format!("Active Pins: {}", summary.active_pins_label));
                    ui.label(format!(
                        "Next Completion: {}",
                        summary.next_completion_label
                    ));
                    ui.label(format!("Extractors: {}", summary.extractor_count));
                    if let Some(note) = summary.state_note {
                        ui.label(note);
                    }
                }
            }
            let colony_label = match &bundle.colonies {
                Ok(colonies) => colonies
                    .iter()
                    .find(|colony| colony.planet_id == selected_planet)
                    .map(|colony| colony_label(colony, resolver)),
                Err(_) => None,
            };
            forecast::show(
                ui,
                state,
                resolver,
                colony_label.as_deref().unwrap_or("Unknown Location"),
            );
            ui.heading("Pin types");
            let pin_rows = pin_type_counts(pins, resolver);
            if pin_rows.is_empty() {
                ui.label("No pins were reported for this colony.");
            } else {
                if pin_rows.len() > PIN_TYPE_RENDER_MAX {
                    ui.label(format!(
                        "Showing {} of {} pin types.",
                        PIN_TYPE_RENDER_MAX,
                        pin_rows.len()
                    ));
                }
                for row in pin_rows.iter().take(PIN_TYPE_RENDER_MAX) {
                    ui.label(format!("{} \u{00d7} {}", row.count, row.type_name));
                }
            }
            ui.heading("Extractors");
            let extractor_rows = extractor_product_rows(pins, resolver);
            if extractor_rows.is_empty() {
                ui.label("No extractors were reported for this colony.");
            } else {
                if extractor_rows.len() > EXTRACTOR_RENDER_MAX {
                    ui.label(format!(
                        "Showing {} of {} extractors.",
                        EXTRACTOR_RENDER_MAX,
                        extractor_rows.len()
                    ));
                }
                for row in extractor_rows.iter().take(EXTRACTOR_RENDER_MAX) {
                    ui.label(format!(
                        "{} \u{2014} {}",
                        row.product_name, row.pin_type_name
                    ));
                    if let Some(qty) = row.qty_per_cycle {
                        ui.label(format!("Quantity per cycle: {qty}"));
                    }
                    if let Some(cycle) = row.cycle_time {
                        ui.label(format!("Cycle time: {cycle} seconds"));
                    }
                }
            }
            ui.heading("Factories");
            let factory_pin_count = pins
                .iter()
                .filter(|pin| matches!(pin.schematic_id, Some(id) if id > 0))
                .count();
            if factory_pin_count == 0 {
                ui.label("No factory pins were reported for this colony.");
            } else if planet_schematics.is_none() {
                ui.label(FACTORY_SCHEMATICS_UNAVAILABLE);
            } else {
                let factory_rows =
                    factory_pin_rows(pins, planet_schematics.expect("checked above"), resolver);
                if factory_rows.len() > FACTORY_RENDER_MAX {
                    ui.label(format!(
                        "Showing {} of {} factories.",
                        FACTORY_RENDER_MAX,
                        factory_rows.len()
                    ));
                }
                for row in factory_rows.iter().take(FACTORY_RENDER_MAX) {
                    match &row.resolution {
                        FactoryResolution::NotInExtract => {
                            ui.label(&row.pin_type_name);
                            ui.label(FACTORY_SCHEMATIC_NOT_IN_EXTRACT);
                        }
                        FactoryResolution::Resolved {
                            schematic_name,
                            cycle_time,
                            output,
                            inputs,
                            pin_listed,
                        } => {
                            ui.label(format!("{} \u{2014} {}", schematic_name, row.pin_type_name));
                            ui.label(format!(
                                "Output per cycle: {} \u{00d7} {}",
                                output.quantity, output.type_name
                            ));
                            for input in inputs {
                                ui.label(format!(
                                    "Input per cycle: {} \u{00d7} {}",
                                    input.quantity, input.type_name
                                ));
                            }
                            ui.label(format!("Cycle time: {cycle_time} seconds"));
                            if !pin_listed {
                                ui.label(FACTORY_PIN_NOT_LISTED);
                            }
                        }
                    }
                }
            }
            if factory_pin_count > 0 {
                if let Some(schematics) = planet_schematics {
                    show_colony_flow(ui, state, pins, schematics, resolver);
                }
            }
            ui.heading("Stored items");
            let storage_rows = storage_content_rows(pins, resolver);
            if storage_rows.is_empty() {
                ui.label("No stored items were reported for this colony.");
            } else {
                if storage_rows.len() > STORAGE_RENDER_MAX {
                    ui.label(format!(
                        "Showing {} of {} stored items.",
                        STORAGE_RENDER_MAX,
                        storage_rows.len()
                    ));
                }
                for row in storage_rows.iter().take(STORAGE_RENDER_MAX) {
                    ui.label(format!("{} \u{00d7} {}", row.amount, row.type_name));
                }
            }
        }
    }
}

pub fn show(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    planet_schematics: Option<&PlanetSchematicsRef>,
) {
    ui.heading("Planetary Industry");
    widgets::mode_notice(ui, state.demo, state.offline);
    if state.active_character().is_none() {
        widgets::no_character_panel(ui);
        return;
    }
    // Clone the snapshot so the step-up button and selectable rows
    // can borrow `state` mutably.
    let snapshot: LoadState<PlanetaryData> = state.planetary.clone();
    match snapshot {
        LoadState::Loading => widgets::loading_panel(ui, "Loading planetary data..."),
        LoadState::Empty => widgets::empty_panel(ui, "No planetary data yet."),
        LoadState::Error(e) => {
            if widgets::error_panel_with_retry(ui, &e) {
                tracing::warn!("[PI] retry requested after load error");
                state.retry_requested = true;
            }
        }
        LoadState::Ready(bundle) => {
            let panel_shown = !state.demo
                && state.active_character_id.is_some()
                && bundle.needs_planetary_stepup();
            if panel_shown {
                widgets::card(ui, |ui| {
                    tracing::debug!("[PI] showing step-up guidance (missing planetary scope)");
                    planetary_reauthorize_panel(ui, state);
                });
            }
            ui.columns(2, |cols| {
                widgets::card(&mut cols[0], |ui| {
                    show_colonies_section(ui, state, &bundle.colonies, resolver, panel_shown);
                });
                widgets::card(&mut cols[1], |ui| {
                    show_detail_section(
                        ui,
                        state,
                        &bundle,
                        resolver,
                        planet_schematics,
                        panel_shown,
                    );
                });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::{ExtractorDetails, PinContent};

    fn resolver() -> NameResolver {
        let mut r = NameResolver::new();
        r.insert(20001, "Demo Extractor".to_string());
        r.insert(20002, "Demo Factory".to_string());
        r.insert(20003, "Demo Storage".to_string());
        r.insert(34, "Tritanium".to_string());
        r.insert(35, "Pyerite".to_string());
        r.insert(36, "Mexallon".to_string());
        r.insert(37, "Isogen".to_string());
        r.insert(16679, "Ferrogel".to_string());
        r.insert(2389, "Plasmoids".to_string());
        r.insert(3645, "Water".to_string());
        r.insert(9838, "Superconductors".to_string());
        r.insert(2268, "Aqueous Liquids".to_string());
        r.insert(2480, "Temperate Advanced Industry Facility".to_string());
        r.insert(2481, "Temperate Basic Industry Facility".to_string());
        r.insert(30000142, "Jita".to_string());
        r.insert(30002187, "Amarr".to_string());
        r
    }

    fn colony(
        planet_id: i64,
        planet_type: &str,
        system: i64,
        level: i64,
        pins: i64,
    ) -> PlanetColony {
        PlanetColony {
            planet_id,
            planet_type: planet_type.to_string(),
            solar_system_id: system,
            last_update: "2026-11-14T10:00:00Z".to_string(),
            upgrade_level: level,
            num_pins: pins,
        }
    }

    fn pin(pin_id: i64, type_id: i64) -> PlanetPin {
        PlanetPin {
            pin_id,
            type_id,
            ..Default::default()
        }
    }

    fn schematic_pin(pin_id: i64, type_id: i64, schematic_id: Option<i64>) -> PlanetPin {
        PlanetPin {
            schematic_id,
            ..pin(pin_id, type_id)
        }
    }

    fn now() -> DateTime<Utc> {
        widgets::parse_esi_date("2026-11-15T12:00:00Z").expect("fixed test date parses")
    }

    fn extractor_pin(pin_id: i64, product_id: Option<i64>, expiry: Option<&str>) -> PlanetPin {
        PlanetPin {
            pin_id,
            type_id: 20001,
            expiry_time: expiry.map(str::to_string),
            extractor_details: Some(ExtractorDetails {
                product_type_id: product_id,
                qty_per_cycle: None,
                cycle_time: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn has_active_extractor_matches_summary_active_test() {
        let future = extractor_pin(700000011, Some(34), Some("2026-11-20T12:00:00Z"));
        assert!(has_active_extractor(&[future], now()));
        let past = extractor_pin(700000011, Some(34), Some("2026-11-15T12:00:00Z"));
        assert!(!has_active_extractor(&[past], now()));
        let no_product = extractor_pin(700000011, None, Some("2026-11-20T12:00:00Z"));
        assert!(!has_active_extractor(&[no_product], now()));
        let unparseable = extractor_pin(700000011, Some(34), Some("not a date"));
        assert!(!has_active_extractor(&[unparseable], now()));
        assert!(!has_active_extractor(&[], now()));
    }

    #[test]
    fn colony_summary_empty_pins() {
        let summary = colony_summary(&[], Some(4), now());
        assert_eq!(summary.state, ColonySummaryState::NoPins);
        assert_eq!(summary.status_label, "Idle");
        assert_eq!(summary.extractor_count, 0);
        assert_eq!(summary.active_extractor_count, 0);
        assert_eq!(summary.next_completion, None);
        assert_eq!(summary.next_completion_label, "N/A");
        assert_eq!(summary.active_pins_label, "4");
        assert_eq!(summary.state_note, None);
    }

    #[test]
    fn colony_summary_non_extractors_cannot_activate() {
        let mut plain = pin(700000011, 20002);
        plain.expiry_time = Some("2026-11-20T12:00:00Z".to_string());
        let no_product = extractor_pin(700000012, None, Some("2026-11-20T12:00:00Z"));
        let summary = colony_summary(&[plain, no_product], Some(2), now());
        assert_eq!(summary.state, ColonySummaryState::NoExtractors);
        assert_eq!(summary.status_label, "Idle");
        assert_eq!(summary.extractor_count, 0);
        assert_eq!(summary.active_extractor_count, 0);
        assert_eq!(summary.next_completion, None);
        assert_eq!(summary.next_completion_label, "N/A");
        assert_eq!(
            summary.state_note,
            Some("No extractor pins were reported, so nothing is extracting.")
        );
    }

    #[test]
    fn colony_summary_non_positive_products_do_not_count() {
        let zero = extractor_pin(700000011, Some(0), Some("2026-11-20T12:00:00Z"));
        let negative = extractor_pin(700000012, Some(-3), Some("2026-11-20T12:00:00Z"));
        let summary = colony_summary(&[zero, negative], Some(2), now());
        assert_eq!(summary.state, ColonySummaryState::NoExtractors);
        assert_eq!(summary.extractor_count, 0);
        assert_eq!(summary.active_extractor_count, 0);
        // Mixed set: those two plus one expired valid extractor; the
        // summary count equals the extractors section row count.
        let pins = vec![
            extractor_pin(700000011, Some(0), Some("2026-11-20T12:00:00Z")),
            extractor_pin(700000012, Some(-3), Some("2026-11-20T12:00:00Z")),
            extractor_pin(700000013, Some(34), Some("2026-11-14T12:00:00Z")),
        ];
        let summary = colony_summary(&pins, Some(3), now());
        assert_eq!(summary.extractor_count, 1);
        assert_eq!(
            summary.extractor_count,
            extractor_product_rows(&pins, &resolver()).len()
        );
        assert_eq!(summary.state, ColonySummaryState::AllExpired);
    }

    #[test]
    fn colony_summary_no_expiry_data() {
        let pins = vec![
            extractor_pin(700000011, Some(34), None),
            extractor_pin(700000012, Some(34), Some("")),
            extractor_pin(700000013, Some(34), Some("not-a-date")),
        ];
        let summary = colony_summary(&pins, Some(3), now());
        assert_eq!(summary.state, ColonySummaryState::NoExpiryData);
        assert_eq!(summary.status_label, "Idle");
        assert_eq!(summary.extractor_count, 3);
        assert_eq!(summary.active_extractor_count, 0);
        assert_eq!(summary.next_completion, None);
        assert_eq!(summary.next_completion_label, "N/A");
        assert_eq!(
            summary.state_note,
            Some("No extractor reported an expiry time, so no completion can be shown.")
        );
    }

    #[test]
    fn colony_summary_all_expired_strict_boundary() {
        let pins = vec![
            // Exactly `now`: inactive by strictness.
            extractor_pin(700000011, Some(34), Some("2026-11-15T12:00:00Z")),
            extractor_pin(700000012, Some(34), Some("2026-11-14T12:00:00Z")),
            // An unparseable sibling changes nothing.
            extractor_pin(700000013, Some(34), Some("700000001")),
        ];
        let summary = colony_summary(&pins, Some(3), now());
        assert_eq!(summary.state, ColonySummaryState::AllExpired);
        assert_eq!(summary.status_label, "Idle");
        assert_eq!(summary.extractor_count, 3);
        assert_eq!(summary.active_extractor_count, 0);
        assert_eq!(summary.next_completion, None);
        assert_eq!(summary.next_completion_label, "N/A");
        assert_eq!(
            summary.state_note,
            Some("All extractor expiry times are in the past.")
        );
    }

    #[test]
    fn colony_summary_earliest_future_wins() {
        let pins = vec![
            extractor_pin(700000011, Some(34), Some("2026-11-21T08:00:00Z")),
            extractor_pin(700000012, Some(36), Some("2026-11-17T12:00:00Z")),
            extractor_pin(700000013, Some(34), Some("2026-11-10T12:00:00Z")),
            extractor_pin(700000014, Some(34), Some("700000001")),
        ];
        let summary = colony_summary(&pins, Some(4), now());
        assert_eq!(summary.state, ColonySummaryState::Extracting);
        assert_eq!(summary.status_label, "Extracting");
        assert_eq!(summary.extractor_count, 4);
        assert_eq!(summary.active_extractor_count, 2);
        assert_eq!(
            summary.next_completion,
            widgets::parse_esi_date("2026-11-17T12:00:00Z")
        );
        assert_eq!(summary.next_completion_label, "in 2d 0h 0m");
        assert_eq!(summary.state_note, None);
        // Reversed input order yields an equal summary.
        let mut reversed = pins.clone();
        reversed.reverse();
        assert_eq!(colony_summary(&reversed, Some(4), now()), summary);
    }

    #[test]
    fn colony_summary_duration_edges() {
        // 30 seconds out.
        let pins = vec![extractor_pin(
            700000011,
            Some(34),
            Some("2026-11-15T12:00:30Z"),
        )];
        assert_eq!(
            colony_summary(&pins, Some(1), now()).next_completion_label,
            "in 30s"
        );
        // 60 seconds out.
        let pins = vec![extractor_pin(
            700000011,
            Some(34),
            Some("2026-11-15T12:01:00Z"),
        )];
        assert_eq!(
            colony_summary(&pins, Some(1), now()).next_completion_label,
            "in 1m"
        );
        // Half a second of future: `num_seconds()` truncates to 0,
        // still Extracting with `in 0m`, never a negative string.
        let half_now =
            widgets::parse_esi_date("2026-11-15T12:00:00.500Z").expect("fixed test date parses");
        let pins = vec![extractor_pin(
            700000011,
            Some(34),
            Some("2026-11-15T12:00:01Z"),
        )];
        let summary = colony_summary(&pins, Some(1), half_now);
        assert_eq!(summary.state, ColonySummaryState::Extracting);
        assert_eq!(summary.next_completion_label, "in 0m");
    }

    #[test]
    fn colony_summary_demo_colony() {
        // The design section 9 fixture, rebuilt as literals:
        // two extractors expiring 2026-11-21T08:00:00Z, one bare
        // pin, one pin with an explicit null expiry.
        let pins = vec![
            extractor_pin(700000011, Some(34), Some("2026-11-21T08:00:00Z")),
            extractor_pin(700000012, Some(36), Some("2026-11-21T08:00:00Z")),
            pin(700000013, 20002),
            pin(700000014, 20003),
        ];
        let summary = colony_summary(&pins, Some(4), now());
        assert_eq!(summary.state, ColonySummaryState::Extracting);
        assert_eq!(summary.status_label, "Extracting");
        assert_eq!(summary.extractor_count, 2);
        assert_eq!(summary.active_extractor_count, 2);
        assert_eq!(
            summary.next_completion,
            widgets::parse_esi_date("2026-11-21T08:00:00Z")
        );
        // 6 days minus 4 hours = 504,000 seconds.
        assert_eq!(summary.next_completion_label, "in 5d 20h 0m");
        assert_eq!(summary.active_pins_label, "4");
        assert_eq!(summary.state_note, None);
    }

    #[test]
    fn colony_summary_reported_count_arms() {
        let pins = vec![
            extractor_pin(700000011, Some(34), Some("2026-11-21T08:00:00Z")),
            extractor_pin(700000012, Some(36), Some("2026-11-17T12:00:00Z")),
            extractor_pin(700000013, Some(34), Some("2026-11-10T12:00:00Z")),
            extractor_pin(700000014, Some(34), Some("700000001")),
        ];
        let clamped = colony_summary(&pins, Some(-2), now());
        let missing = colony_summary(&pins, None, now());
        let reported = colony_summary(&pins, Some(40), now());
        assert_eq!(clamped.active_pins_label, "0", "negative clamps to 0");
        assert_eq!(missing.active_pins_label, "N/A");
        assert_eq!(
            reported.active_pins_label, "40",
            "reported count wins, never pins.len()"
        );
        fn pins_fields(summary: &ColonySummary) -> (ColonySummaryState, usize, usize, String) {
            (
                summary.state,
                summary.extractor_count,
                summary.active_extractor_count,
                summary.next_completion_label.clone(),
            )
        }
        assert_eq!(pins_fields(&clamped), pins_fields(&missing));
        assert_eq!(pins_fields(&missing), pins_fields(&reported));
    }

    #[test]
    fn planet_type_whitelist_covers_all_words_and_fallback() {
        assert_eq!(planet_type_label("temperate"), "Temperate");
        assert_eq!(planet_type_label("barren"), "Barren");
        assert_eq!(planet_type_label("gas"), "Gas");
        assert_eq!(planet_type_label("ice"), "Ice");
        assert_eq!(planet_type_label("lava"), "Lava");
        assert_eq!(planet_type_label("oceanic"), "Oceanic");
        assert_eq!(planet_type_label("plasma"), "Plasma");
        assert_eq!(planet_type_label("storm"), "Storm");
        for other in ["", "Temperate", "VOLCANIC", "123", "unknown"] {
            assert_eq!(planet_type_label(other), "Unknown planet type", "{other}");
            assert!(planet_type_label(other).parse::<i64>().is_err());
        }
    }

    #[test]
    fn colony_rows_sort_clamp_and_resolve() {
        let mut negative = colony(700000003, "bogus", 30000142, -2, -1);
        negative.last_update = String::new();
        let colonies = vec![
            colony(700000002, "oceanic", 30002187, 1, 2),
            colony(700000001, "temperate", 30000142, 2, 4),
            negative,
            // Same system and type: planet_id tie-breaks.
            colony(700000004, "temperate", 30000142, 0, 0),
        ];
        let rows = colony_rows(&colonies, &resolver());
        assert_eq!(rows.len(), 4);
        // Amarr sorts before Jita by name.
        assert_eq!(rows[0].system_name, "Amarr");
        assert_eq!(rows[0].planet_id, 700000002);
        assert_eq!(rows[1].system_name, "Jita");
        assert_eq!(rows[1].planet_type_label, "Temperate");
        assert_eq!(rows[1].planet_id, 700000001);
        assert_eq!(rows[2].planet_id, 700000004);
        // Unknown type sorts last within Jita by label.
        assert_eq!(rows[3].planet_type_label, "Unknown planet type");
        assert_eq!(rows[3].upgrade_level, 0, "negative level clamps to 0");
        assert_eq!(rows[3].num_pins, 0, "negative pins clamp to 0");
        assert!(colony_rows(&[], &resolver()).is_empty());
    }

    #[test]
    fn pin_type_counts_group_skip_and_sort() {
        let pins = vec![
            pin(700000011, 20001),
            pin(700000012, 20001),
            pin(700000013, 20002),
            pin(700000014, 20001),
            pin(700000015, 0),
            pin(700000016, -7),
            pin(700000017, 20003),
        ];
        let rows = pin_type_counts(&pins, &resolver());
        assert_eq!(rows.len(), 3);
        // Count descending, then name.
        assert_eq!(rows[0].type_name, "Demo Extractor");
        assert_eq!(rows[0].count, 3);
        assert_eq!(rows[1].type_name, "Demo Factory");
        assert_eq!(rows[1].count, 1);
        assert_eq!(rows[2].type_name, "Demo Storage");
        assert_eq!(rows[2].count, 1);
        assert_eq!(rows[0].type_id, 20001);
        assert!(pin_type_counts(&[], &resolver()).is_empty());
    }

    #[test]
    fn extractor_rows_exclude_missing_product_clamp_and_keep_none() {
        let mut full = pin(700000011, 20001);
        full.extractor_details = Some(ExtractorDetails {
            product_type_id: Some(34),
            qty_per_cycle: Some(120),
            cycle_time: Some(7200),
        });
        let mut null_qty = pin(700000012, 20001);
        null_qty.extractor_details = Some(ExtractorDetails {
            product_type_id: Some(36),
            qty_per_cycle: None,
            cycle_time: Some(-5),
        });
        let mut no_product = pin(700000013, 20001);
        no_product.extractor_details = Some(ExtractorDetails {
            product_type_id: None,
            qty_per_cycle: Some(9),
            cycle_time: Some(9),
        });
        let mut zero_product = pin(700000014, 20001);
        zero_product.extractor_details = Some(ExtractorDetails {
            product_type_id: Some(0),
            qty_per_cycle: Some(9),
            cycle_time: Some(9),
        });
        let mut negative_qty = pin(700000015, 20001);
        negative_qty.extractor_details = Some(ExtractorDetails {
            product_type_id: Some(16679),
            qty_per_cycle: Some(-50),
            cycle_time: None,
        });
        let plain = pin(700000016, 20002);
        let rows = extractor_product_rows(
            &[
                full,
                null_qty,
                no_product,
                zero_product,
                negative_qty,
                plain,
            ],
            &resolver(),
        );
        assert_eq!(rows.len(), 3, "only pins with a positive product");
        // Sorted by product name: Ferrogel, Mexallon, Tritanium.
        assert_eq!(rows[0].product_name, "Ferrogel");
        assert_eq!(rows[0].qty_per_cycle, Some(0), "negative qty clamps to 0");
        assert_eq!(rows[0].cycle_time, None, "None stays None");
        assert_eq!(rows[1].product_name, "Mexallon");
        assert_eq!(rows[1].qty_per_cycle, None, "None stays None");
        assert_eq!(rows[1].cycle_time, Some(0), "negative cycle clamps to 0");
        assert_eq!(rows[2].product_name, "Tritanium");
        assert_eq!(rows[2].qty_per_cycle, Some(120));
        assert_eq!(rows[2].cycle_time, Some(7200));
        assert_eq!(rows[2].pin_type_name, "Demo Extractor");
        assert!(extractor_product_rows(&[], &resolver()).is_empty());
    }

    #[test]
    fn storage_rows_clamp_saturate_drop_zero_and_skip() {
        let mut first = pin(700000011, 20001);
        first.contents = vec![
            PinContent {
                type_id: 35,
                amount: 500,
            },
            PinContent {
                type_id: 36,
                amount: 250,
            },
            PinContent {
                type_id: 0,
                amount: 100,
            },
        ];
        let mut second = pin(700000012, 20002);
        second.contents = vec![
            PinContent {
                type_id: 35,
                amount: 300,
            },
            PinContent {
                type_id: 37,
                amount: -50,
            },
            PinContent {
                type_id: -4,
                amount: 100,
            },
        ];
        let mut saturated = pin(700000013, 20002);
        saturated.contents = vec![
            PinContent {
                type_id: 16679,
                amount: i64::MAX,
            },
            PinContent {
                type_id: 16679,
                amount: i64::MAX,
            },
        ];
        let mut zero_group = pin(700000014, 20003);
        zero_group.contents = vec![PinContent {
            type_id: 34,
            amount: 0,
        }];
        let rows = storage_content_rows(&[first, second, saturated, zero_group], &resolver());
        assert_eq!(rows.len(), 3, "zero-total Tritanium group is dropped");
        assert_eq!(rows[0].type_name, "Ferrogel");
        assert_eq!(rows[0].amount, i64::MAX, "saturates, never overflows");
        // Aggregation across pins of one shared type.
        assert_eq!(rows[1].type_name, "Pyerite");
        assert_eq!(rows[1].amount, 800);
        assert_eq!(rows[2].type_name, "Mexallon");
        assert_eq!(rows[2].amount, 250);
        assert!(storage_content_rows(&[], &resolver()).is_empty());
    }

    #[test]
    fn render_caps_cover_one_hundred_rows() {
        let pins: Vec<PlanetPin> = (0..(PIN_TYPE_RENDER_MAX as i64 + 5))
            .map(|i| {
                let mut p = pin(700100000 + i, if i % 2 == 0 { 20001 } else { 20002 });
                p.contents = vec![PinContent {
                    type_id: 34,
                    amount: 1,
                }];
                p
            })
            .collect();
        let counts = pin_type_counts(&pins, &resolver());
        assert_eq!(counts.len(), 2);
        let shown = counts.len().min(PIN_TYPE_RENDER_MAX);
        assert_eq!(shown, 2);
        let storage = storage_content_rows(&pins, &resolver());
        assert_eq!(storage.len(), 1);
        assert_eq!(storage[0].amount, PIN_TYPE_RENDER_MAX as i64 + 5);
        assert_eq!(PIN_TYPE_RENDER_MAX, 100);
        assert_eq!(EXTRACTOR_RENDER_MAX, 100);
        assert_eq!(STORAGE_RENDER_MAX, 100);
    }

    #[test]
    fn empty_resolver_never_renders_raw_ids() {
        let pins = vec![pin(700000011, 20001)];
        let counts = pin_type_counts(&pins, &NameResolver::new());
        assert_eq!(counts[0].type_name, "Unknown Item");
        assert!(counts[0].type_name.parse::<i64>().is_err());
        let rows = colony_rows(
            &[colony(700000001, "temperate", 30000142, 2, 4)],
            &NameResolver::new(),
        );
        assert_eq!(rows[0].system_name, "Unknown Location");
        assert!(rows[0].system_name.parse::<i64>().is_err());
    }

    fn type_row(type_id: i64, type_name: &str, quantity: i64) -> FactoryTypeRow {
        FactoryTypeRow {
            type_id,
            type_name: type_name.to_string(),
            quantity,
        }
    }

    fn resolved_superconductors(pin_id: i64, pin_listed: bool) -> FactoryPinRow {
        FactoryPinRow {
            pin_id,
            pin_type_name: "Temperate Advanced Industry Facility".to_string(),
            resolution: FactoryResolution::Resolved {
                schematic_name: "Superconductors".to_string(),
                cycle_time: 3600,
                output: type_row(9838, "Superconductors", 5),
                inputs: vec![type_row(2389, "Plasmoids", 40), type_row(3645, "Water", 40)],
                pin_listed,
            },
        }
    }

    #[test]
    fn factory_rows_resolved_listed() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![schematic_pin(700000915, 2480, Some(65))];
        let rows = factory_pin_rows(&pins, &schematics, &resolver());
        assert_eq!(rows, vec![resolved_superconductors(700000915, true)]);
        assert_eq!(
            rows[0].pin_type_name,
            "Temperate Advanced Industry Facility"
        );
    }

    #[test]
    fn factory_rows_resolved_basic() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![schematic_pin(700000916, 2481, Some(121))];
        let rows = factory_pin_rows(&pins, &schematics, &resolver());
        assert_eq!(
            rows,
            vec![FactoryPinRow {
                pin_id: 700000916,
                pin_type_name: "Temperate Basic Industry Facility".to_string(),
                resolution: FactoryResolution::Resolved {
                    schematic_name: "Water".to_string(),
                    cycle_time: 1800,
                    output: type_row(3645, "Water", 20),
                    inputs: vec![type_row(2268, "Aqueous Liquids", 3000)],
                    pin_listed: true,
                },
            }]
        );
    }

    #[test]
    fn factory_rows_unlisted_still_resolves() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![schematic_pin(700000917, 2481, Some(65))];
        let rows = factory_pin_rows(&pins, &schematics, &resolver());
        assert_eq!(rows.len(), 1);
        let mut expected = resolved_superconductors(700000917, false);
        expected.pin_type_name = "Temperate Basic Industry Facility".to_string();
        assert_eq!(rows, vec![expected]);
    }

    #[test]
    fn factory_rows_absent_carries_no_name() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![
            schematic_pin(700000915, 20001, Some(15462)),
            schematic_pin(700000916, 20002, Some(93)),
        ];
        let rows = factory_pin_rows(&pins, &schematics, &resolver());
        assert_eq!(
            rows,
            vec![
                FactoryPinRow {
                    pin_id: 700000915,
                    pin_type_name: "Demo Extractor".to_string(),
                    resolution: FactoryResolution::NotInExtract,
                },
                FactoryPinRow {
                    pin_id: 700000916,
                    pin_type_name: "Demo Factory".to_string(),
                    resolution: FactoryResolution::NotInExtract,
                },
            ]
        );
    }

    #[test]
    fn factory_rows_no_row_arms() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![
            schematic_pin(700000915, 2480, None),
            schematic_pin(700000916, 2480, Some(0)),
            schematic_pin(700000917, 2480, Some(-2)),
        ];
        assert!(factory_pin_rows(&pins, &schematics, &resolver()).is_empty());
        assert!(factory_pin_rows(&[], &schematics, &resolver()).is_empty());
    }

    #[test]
    fn factory_pin_appears_in_both_sections() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let mut both = schematic_pin(700000915, 2480, Some(65));
        both.extractor_details = Some(ExtractorDetails {
            product_type_id: Some(34),
            qty_per_cycle: None,
            cycle_time: None,
        });
        let pins = vec![both];
        let extractors = extractor_product_rows(&pins, &resolver());
        let factories = factory_pin_rows(&pins, &schematics, &resolver());
        assert_eq!(extractors.len(), 1);
        assert_eq!(extractors[0].product_name, "Tritanium");
        assert_eq!(factories, vec![resolved_superconductors(700000915, true)]);
    }

    #[test]
    fn factory_rows_unknown_item_honesty() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![schematic_pin(700000915, 2480, Some(65))];
        let rows = factory_pin_rows(&pins, &schematics, &NameResolver::new());
        assert_eq!(rows.len(), 1);
        match &rows[0].resolution {
            FactoryResolution::Resolved {
                schematic_name,
                cycle_time,
                output,
                inputs,
                pin_listed,
            } => {
                assert_eq!(schematic_name, "Superconductors");
                assert_eq!(*cycle_time, 3600);
                assert_eq!(output.type_name, "Unknown Item");
                assert_eq!(output.quantity, 5);
                assert_eq!(output.type_id, 9838);
                assert_eq!(
                    inputs
                        .iter()
                        .map(|row| (row.type_id, row.quantity))
                        .collect::<Vec<_>>(),
                    vec![(2389, 40), (3645, 40)]
                );
                assert!(inputs.iter().all(|row| row.type_name == "Unknown Item"));
                assert!(*pin_listed);
                for rendered in [&rows[0].pin_type_name, schematic_name].into_iter() {
                    assert!(rendered.parse::<i64>().is_err());
                }
                for row in [output].into_iter().chain(inputs.iter()) {
                    assert!(row.type_name.parse::<i64>().is_err());
                }
            }
            FactoryResolution::NotInExtract => panic!("65 must resolve"),
        }
    }

    #[test]
    fn factory_rows_sort_resolved_then_absent() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![
            schematic_pin(700000918, 2481, Some(121)),
            schematic_pin(700000915, 2480, Some(65)),
            schematic_pin(700000920, 2480, Some(65)),
            schematic_pin(700000921, 20001, Some(15462)),
            schematic_pin(700000922, 20002, Some(93)),
        ];
        let rows = factory_pin_rows(&pins, &schematics, &resolver());
        assert_eq!(rows.len(), 5);
        let names: Vec<_> = rows
            .iter()
            .map(|row| match &row.resolution {
                FactoryResolution::Resolved { schematic_name, .. } => schematic_name.clone(),
                FactoryResolution::NotInExtract => row.pin_type_name.clone(),
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "Superconductors",
                "Superconductors",
                "Water",
                "Demo Extractor",
                "Demo Factory"
            ]
        );
        assert_eq!(rows[0].pin_id, 700000915);
        assert_eq!(rows[1].pin_id, 700000920);
        assert!(matches!(
            rows[3].resolution,
            FactoryResolution::NotInExtract
        ));
        assert!(matches!(
            rows[4].resolution,
            FactoryResolution::NotInExtract
        ));
        let mut reversed = pins.clone();
        reversed.reverse();
        assert_eq!(factory_pin_rows(&reversed, &schematics, &resolver()), rows);
    }

    #[test]
    fn factory_consts_verbatim() {
        assert_eq!(FACTORY_RENDER_MAX, 100);
        assert_eq!(
            FACTORY_SCHEMATICS_UNAVAILABLE,
            "Factory schematics unavailable: Vardis's bundled planet schematic data failed to load."
        );
        assert_eq!(
            FACTORY_SCHEMATIC_NOT_IN_EXTRACT,
            "Installed schematic is not in Vardis's bundled planet schematics."
        );
        assert_eq!(
            FACTORY_PIN_NOT_LISTED,
            "This pin's type is not listed for this schematic in Vardis's bundled data."
        );
    }

    #[test]
    fn demo_colony_factory_rows() {
        let bundle = crate::demo::data::load_demo_bundle().expect("bundled bundle loads");
        let demo_resolver = crate::demo::data::demo_resolver().expect("demo resolver");
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let data = bundle
            .character_data(90000001)
            .expect("aria demo data")
            .planets
            .as_ref()
            .expect("aria planets");
        let pins = &data.details[&700000001].pins;
        assert_eq!(pins.len(), 6);
        let rows = factory_pin_rows(pins, &schematics, &demo_resolver);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows[0].resolution,
            FactoryResolution::Resolved {
                schematic_name: "Superconductors".to_string(),
                cycle_time: 3600,
                output: type_row(9838, "Superconductors", 5),
                inputs: vec![type_row(2389, "Plasmoids", 40), type_row(3645, "Water", 40),],
                pin_listed: true,
            }
        );
        assert_eq!(
            rows[1].resolution,
            FactoryResolution::Resolved {
                schematic_name: "Water".to_string(),
                cycle_time: 1800,
                output: type_row(3645, "Water", 20),
                inputs: vec![type_row(2268, "Aqueous Liquids", 3000)],
                pin_listed: true,
            }
        );
        assert_eq!(
            rows[0].pin_type_name,
            "Temperate Advanced Industry Facility"
        );
        assert_eq!(rows[1].pin_type_name, "Temperate Basic Industry Facility");
        for row in &rows[..2] {
            match &row.resolution {
                FactoryResolution::Resolved { output, inputs, .. } => {
                    assert_ne!(output.type_name, "Unknown Item");
                    assert!(
                        inputs.iter().all(|input| input.type_name != "Unknown Item"),
                        "every type name resolved"
                    );
                }
                FactoryResolution::NotInExtract => panic!("first two demo rows resolve"),
            }
        }
        assert_eq!(
            rows[2],
            FactoryPinRow {
                pin_id: 700000011,
                pin_type_name: "Demo Extractor".to_string(),
                resolution: FactoryResolution::NotInExtract,
            }
        );
        assert_eq!(
            rows[3],
            FactoryPinRow {
                pin_id: 700000012,
                pin_type_name: "Demo Extractor".to_string(),
                resolution: FactoryResolution::NotInExtract,
            }
        );
    }

    #[test]
    fn colony_factory_counts_aggregate_resolved_pins_only() {
        let schematics = PlanetSchematicsRef::load_bundled().expect("bundled loads");
        let pins = vec![
            schematic_pin(1, 2480, Some(65)),
            schematic_pin(2, 2480, Some(65)),
            schematic_pin(3, 2481, Some(121)),
            schematic_pin(4, 2480, Some(15462)),
            schematic_pin(5, 2480, None),
            schematic_pin(6, 2480, Some(0)),
            schematic_pin(7, 2480, Some(-2)),
        ];
        let counts = colony_factory_counts(&pins, &schematics);
        let summary: Vec<(i64, i64)> = counts
            .iter()
            .map(|(schematic, count)| (schematic.schematic_id, *count))
            .collect();
        // Two Superconductors factories, one Water factory; the
        // not-in-extract and invalid pins contribute nothing.
        assert_eq!(summary, vec![(65, 2), (121, 1)]);
        assert_eq!(COLONY_FLOW_HEADING, "Colony Flow (Sankey)");
        assert!(colony_factory_counts(&[], &schematics).is_empty());
    }
}
