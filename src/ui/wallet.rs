//! Wallet: balance, analytics summary, journal, and transactions. Item,
//! party, and location cells use resolved names, never raw IDs.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::theme;
use super::tokens::TOKENS;
use super::widgets;
use crate::app::basket::HUBS;
use crate::app::state::{AppState, LoadState, View, WalletPeriod};
use crate::app::trade_reconciliation::{self as trade, FeeKind, FeeSplit, Report, Totals};
use crate::app::wealth::{self, Action, Basis, Part, Reconciliation, Snapshot};
use crate::esi::models::WalletJournalItem;
use crate::names::resolver::NameResolver;

mod activity_returns;
mod lp_cash_out;
pub use activity_returns::show_activity_returns;
pub use lp_cash_out::show_lp_cash_out;

/// Income/expense totals, per-ref-type nets, and top counterparties for a
/// journal window. Counterparty names are resolved before they reach here.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalletAnalytics {
    pub total_in: f64,
    pub total_out: f64,
    pub net: f64,
    pub counted: usize,
    pub by_ref_type: Vec<(String, f64)>,
    pub top_counterparties: Vec<(String, f64)>,
}

pub(super) fn activity_label(kind: &str) -> String {
    if !kind.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return "Unknown activity".to_owned();
    }
    match kind {
        "ihub_defense" => "iHub defense".to_owned(),
        _ => {
            let mut chars = kind.chars();
            let mut label = String::with_capacity(kind.len());
            if let Some(first) = chars.next() {
                label.extend(first.to_uppercase());
            }
            label.extend(chars.map(|ch| if ch == '_' { ' ' } else { ch }));
            label
        }
    }
}

fn within_window(date: &str, now: DateTime<Utc>, days: Option<i64>) -> bool {
    match days {
        None => true,
        Some(days) => match widgets::parse_esi_date(date) {
            Some(parsed) => {
                (now - parsed).num_days() <= days && parsed <= now + chrono::TimeDelta::days(1)
            }
            // Unparseable rows stay visible rather than silently vanishing.
            None => true,
        },
    }
}

/// Resolve the other party of a wallet journal row, preferring whichever of
/// `second_party_id` / `first_party_id` differs from the active character.
pub fn journal_counterparty_id(
    row: &WalletJournalItem,
    self_character_id: Option<i64>,
) -> Option<i64> {
    [row.second_party_id, row.first_party_id]
        .into_iter()
        .flatten()
        .find(|id| Some(*id) != self_character_id)
        .or_else(|| row.second_party_id.or(row.first_party_id))
}

/// Pure analytics over journal rows. Non-finite amounts are skipped.
pub fn compute_analytics(
    journal: &[WalletJournalItem],
    now: DateTime<Utc>,
    days: Option<i64>,
    self_character_id: Option<i64>,
    resolver: &NameResolver,
) -> WalletAnalytics {
    let mut analytics = WalletAnalytics::default();
    let mut ref_totals: BTreeMap<String, f64> = BTreeMap::new();
    let mut party_totals: BTreeMap<String, f64> = BTreeMap::new();
    for row in journal {
        if !row.amount.is_finite() || !within_window(&row.date, now, days) {
            continue;
        }
        analytics.counted += 1;
        if row.amount >= 0.0 {
            analytics.total_in += row.amount;
        } else {
            analytics.total_out += row.amount.abs();
        }
        *ref_totals.entry(row.ref_type.clone()).or_default() += row.amount;
        if let Some(id) = journal_counterparty_id(row, self_character_id) {
            *party_totals.entry(resolver.name(id)).or_default() += row.amount;
        }
    }
    analytics.net = analytics.total_in - analytics.total_out;
    let mut refs: Vec<(String, f64)> = ref_totals.into_iter().collect();
    refs.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()).then(a.0.cmp(&b.0)));
    analytics.by_ref_type = refs;
    let mut parties: Vec<(String, f64)> = party_totals.into_iter().collect();
    parties.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()).then(a.0.cmp(&b.0)));
    parties.truncate(5);
    analytics.top_counterparties = parties;
    analytics
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    ui.heading("Wallet");
    widgets::mode_notice(ui, state.demo, state.offline);
    if state.active_character().is_none() {
        widgets::no_character_panel(ui);
        return;
    }
    ledger(ui, state, resolver);
    show_wealth(ui, state, resolver);
    show_trade(ui, state, resolver);
    show_activity_returns(ui, state, resolver);
    show_lp_cash_out(ui, state, resolver);
}

fn ledger(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    // Clone the snapshot so filter/search edits below can borrow `state`.
    let snapshot = state.wallet.clone();
    match snapshot {
        LoadState::Ready(w) => {
            let now = state.now_utc();
            if w.journal.is_empty() && w.transactions.is_empty() {
                widgets::card(ui, |ui| {
                    ui.label(widgets::numeric_text(format!(
                        "Balance: {}",
                        widgets::format_isk(w.balance)
                    )));
                    widgets::empty_panel(
                        ui,
                        "No wallet history yet. Press Ctrl+R (or Refresh) after signing in.",
                    );
                });
                if !w.loyalty.is_empty() {
                    show_loyalty_card(ui, &w.loyalty, resolver);
                }
                return;
            }

            let analytics = compute_analytics(
                &w.journal,
                now,
                state.wallet_period.days(),
                state.active_character_id,
                resolver,
            );
            ui.horizontal_wrapped(|ui| {
                widgets::metric_tile(
                    ui,
                    "Balance",
                    &widgets::format_isk(w.balance),
                    theme::ACCENT_CYAN,
                );
                widgets::metric_tile(
                    ui,
                    "Income",
                    &widgets::format_isk_signed(analytics.total_in),
                    theme::POSITIVE,
                );
                widgets::metric_tile(
                    ui,
                    "Expenses",
                    &widgets::format_isk_signed(-analytics.total_out),
                    theme::NEGATIVE,
                );
                widgets::metric_tile(
                    ui,
                    "Net",
                    &widgets::format_isk_signed(analytics.net),
                    widgets::isk_color(analytics.net),
                );
            });
            ui.add_space(4.0);

            widgets::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Period:");
                    for period in WalletPeriod::ALL {
                        if ui
                            .selectable_label(state.wallet_period == period, period.label())
                            .clicked()
                        {
                            tracing::debug!("[WALLET] period filter {}", period.label());
                            state.wallet_period = period;
                        }
                    }
                });
                let focus = widgets::search_box(
                    ui,
                    &mut state.wallet_search,
                    "Filter journal/transactions (press / to focus, arrows move)",
                    state.focus_search && state.view == View::Wallet,
                );
                state.text_input_focused |= focus;
                if focus && state.view == View::Wallet {
                    state.focus_search = false;
                }
            });

            // --- Two-column Analytics: By type + Top counterparties ---
            ui.columns(2, |cols| {
                widgets::card(&mut cols[0], |ui| {
                    widgets::section_title(
                        ui,
                        &format!("Analytics ({}) — By type", state.wallet_period.label()),
                    );
                    ui.label(format!("Journal rows counted: {}", analytics.counted));
                    if analytics.by_ref_type.is_empty() {
                        ui.label("No journal rows in this period.");
                    } else {
                        ui.label(
                            egui::RichText::new("By type (click to filter journal):")
                                .color(theme::TEXT_SECONDARY),
                        );
                        let mut ref_rows: Vec<(String, f64)> = analytics.by_ref_type.clone();
                        ref_rows.truncate(8);
                        for (ref_type, net) in ref_rows {
                            let selected =
                                state.wallet_ref_filter.as_deref() == Some(ref_type.as_str());
                            let label = activity_label(&ref_type);
                            ui.horizontal(|ui| {
                                if ui.selectable_label(selected, &label).clicked() {
                                    tracing::debug!("[WALLET] ref-type filter {}", label);
                                    state.wallet_ref_filter =
                                        if selected { None } else { Some(ref_type) };
                                }
                                ui.colored_label(
                                    widgets::isk_color(net),
                                    widgets::format_isk_signed(net),
                                );
                            });
                        }
                        if state.wallet_ref_filter.is_some()
                            && ui.button("Clear type filter").clicked()
                        {
                            state.wallet_ref_filter = None;
                        }
                    }
                });
                widgets::card(&mut cols[1], |ui| {
                    widgets::section_title(ui, "Top counterparties (resolved names)");
                    if analytics.top_counterparties.is_empty() {
                        ui.label("No counterparties in this period.");
                    } else {
                        for (name, net) in &analytics.top_counterparties {
                            ui.horizontal(|ui| {
                                ui.label(name);
                                ui.colored_label(
                                    widgets::isk_color(*net),
                                    widgets::format_isk_signed(*net),
                                );
                            });
                        }
                    }
                });
            });

            // --- Journal table ---
            let active_id = state.active_character_id;
            let query = state.wallet_search.clone();
            let ref_filter = state.wallet_ref_filter.clone();
            let mut visible: Vec<&WalletJournalItem> = w
                .journal
                .iter()
                .filter(|row| within_window(&row.date, now, state.wallet_period.days()))
                .filter(|row| {
                    ref_filter
                        .as_deref()
                        .map(|f| row.ref_type == f)
                        .unwrap_or(true)
                })
                .filter(|row| {
                    let party = journal_counterparty_id(row, active_id)
                        .map(|id| resolver.name(id))
                        .unwrap_or_default();
                    widgets::matches_search(&row.description, &query)
                        || widgets::matches_search(&row.ref_type, &query)
                        || widgets::matches_search(&activity_label(&row.ref_type), &query)
                        || widgets::matches_search(&party, &query)
                })
                .collect();
            visible.sort_by(|a, b| b.date.cmp(&a.date));

            // Arrow-key row movement (skipped while typing in search).
            if !state.text_input_focused
                && !ui.ctx().egui_wants_keyboard_input()
                && !visible.is_empty()
            {
                let (down, up) = ui.ctx().input(|i| {
                    (
                        i.key_pressed(egui::Key::ArrowDown),
                        i.key_pressed(egui::Key::ArrowUp),
                    )
                });
                if down && state.selected_journal_row + 1 < visible.len() {
                    state.selected_journal_row += 1;
                }
                if up && state.selected_journal_row > 0 {
                    state.selected_journal_row -= 1;
                }
            }
            if state.selected_journal_row >= visible.len() {
                state.selected_journal_row = visible.len().saturating_sub(1);
            }

            widgets::card(ui, |ui| {
                widgets::section_title(ui, &format!("Journal ({} rows)", visible.len()));
                ui.add_space(4.0);
                if visible.is_empty() {
                    widgets::empty_panel(ui, "No journal entries match the current filters.");
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("wallet_scroll")
                        .max_height(260.0)
                        .show(ui, |ui| {
                            egui::Grid::new("wallet_journal")
                                .striped(true)
                                .spacing([14.0, 5.0])
                                .show(ui, |ui| {
                                    for header in
                                        ["Date", "Type", "Amount", "Counterparty", "Description"]
                                    {
                                        ui.label(
                                            egui::RichText::new(header)
                                                .strong()
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    }
                                    ui.end_row();
                                    for (idx, row) in visible.iter().enumerate() {
                                        let party = journal_counterparty_id(row, active_id)
                                            .map(|id| resolver.name(id))
                                            .unwrap_or_default();
                                        let marker = if idx == state.selected_journal_row {
                                            ">"
                                        } else {
                                            ""
                                        };
                                        ui.label(format!(
                                            "{} {}",
                                            marker,
                                            widgets::format_date_short(&row.date)
                                        ));
                                        ui.label(activity_label(&row.ref_type));
                                        ui.colored_label(
                                            widgets::isk_color(row.amount),
                                            widgets::format_isk_signed(row.amount),
                                        );
                                        ui.label(&party);
                                        ui.label(&row.description);
                                        ui.end_row();
                                    }
                                });
                        });
                }
            });

            // --- Transactions table ---
            widgets::card(ui, |ui| {
                widgets::section_title(ui, "Transactions");
                ui.add_space(4.0);
                if w.transactions.is_empty() {
                    widgets::empty_panel(ui, "No market transactions yet.");
                } else {
                    let mut visible_tx: Vec<_> = w
                        .transactions
                        .iter()
                        .filter(|row| within_window(&row.date, now, state.wallet_period.days()))
                        .filter(|row| {
                            let item = resolver.name(row.type_id);
                            let location = resolver.location_name(row.location_id);
                            widgets::matches_search(&item, &query)
                                || widgets::matches_search(&location, &query)
                        })
                        .collect();
                    visible_tx.sort_by(|a, b| b.date.cmp(&a.date));
                    if visible_tx.is_empty() {
                        widgets::empty_panel(ui, "No transactions match the current filters.");
                    } else {
                        egui::Grid::new("wallet_transactions")
                            .striped(true)
                            .spacing([14.0, 5.0])
                            .show(ui, |ui| {
                                for header in
                                    ["Date", "Side", "Item", "Quantity", "Unit Price", "Location"]
                                {
                                    ui.label(
                                        egui::RichText::new(header)
                                            .strong()
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                }
                                ui.end_row();
                                for row in &visible_tx {
                                    let item = resolver.name(row.type_id);
                                    let location = resolver.location_name(row.location_id);
                                    ui.label(widgets::format_date_short(&row.date));
                                    if row.is_buy {
                                        widgets::badge(
                                            ui,
                                            "BUY",
                                            theme::NEGATIVE_BG,
                                            theme::NEGATIVE,
                                        );
                                    } else {
                                        widgets::badge(
                                            ui,
                                            "SELL",
                                            theme::POSITIVE_BG,
                                            theme::POSITIVE,
                                        );
                                    }
                                    ui.label(item);
                                    ui.label(widgets::format_count(row.quantity));
                                    ui.label(widgets::format_isk(row.unit_price));
                                    ui.label(location);
                                    ui.end_row();
                                }
                            });
                    }
                }
            });

            if !w.loyalty.is_empty() {
                show_loyalty_card(ui, &w.loyalty, resolver);
            }
        }
        LoadState::Loading => widgets::loading_panel(ui, "Loading wallet..."),
        LoadState::Empty => widgets::empty_panel(ui, "No wallet data yet."),
        LoadState::Error(e) => {
            if widgets::error_panel_with_retry(ui, &e) {
                tracing::warn!("[WALLET] retry requested after load error");
                state.retry_requested = true;
            }
        }
    }
}

fn show_loyalty_card(
    ui: &mut egui::Ui,
    loyalty: &[crate::esi::models::LoyaltyPointItem],
    resolver: &NameResolver,
) {
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Loyalty points");
        for row in loyalty {
            ui.label(format!(
                "{}: {} LP",
                resolver.name(row.corporation_id),
                widgets::format_count(row.loyalty_points)
            ));
        }
    });
}

fn isk(cents: i64) -> f64 {
    cents as f64 / 100.0
}

fn moment(at: i64) -> String {
    DateTime::<Utc>::from_timestamp(at, 0).map_or_else(
        || "Unknown time".to_owned(),
        |t| t.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

fn pilot_name(state: &AppState, id: i64) -> String {
    state
        .characters
        .iter()
        .find(|c| c.character_id == id)
        .map_or_else(|| "Unknown pilot".to_owned(), |c| c.name.clone())
}

fn hub_name(system: &str) -> &'static str {
    HUBS.iter()
        .find(|h| h.system == system)
        .map_or("Unknown hub", |h| h.name)
}

fn snapshot_label(history: &[Snapshot], id: i64) -> String {
    history
        .iter()
        .position(|s| s.id == id)
        .map_or_else(String::new, |at| {
            format!("{} · snapshot {}", moment(history[at].taken_at), at + 1)
        })
}

fn basis_label(basis: Option<Basis>) -> &'static str {
    basis.map_or("Not in this view", Basis::label)
}

fn muted(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
    );
}

/// Net-worth trace across two dated local snapshots (#690). Renders only
/// history already in state; buttons queue an explicit action for the shell.
pub fn show_wealth(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    let trace = state
        .wealth
        .pair()
        .map(|(a, b)| (a.id, b.id, wealth::reconcile(a, b)));
    let details_id = ui.make_persistent_id("wealth_trace_details");
    let mut expanded = ui.data(|d| d.get_temp::<bool>(details_id).unwrap_or(false));
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Net worth trace");
            match &trace {
                Some((_, _, r)) => {
                    let (bg, ink) = if r.degraded() {
                        (TOKENS.warning_bg, TOKENS.warning)
                    } else {
                        (TOKENS.positive_bg, TOKENS.positive)
                    };
                    widgets::badge(
                        ui,
                        &format!("Net worth {}", widgets::format_isk_signed(isk(r.total()))),
                        bg,
                        ink,
                    );
                }
                None => muted(ui, "Capture two snapshots to trace a change"),
            }
            if ui.toggle_value(&mut expanded, "Trace details").changed() {
                ui.data_mut(|d| d.insert_temp(details_id, expanded));
            }
        });
        if state.wealth.purge_pending() {
            ui.colored_label(
                TOKENS.warning,
                "Removing a pilot's stored wealth history · retrying",
            );
        }
        if !expanded {
            return;
        }
        controls(ui, state);
        if let Some(notice) = state.wealth.notice {
            muted(ui, notice);
        }
        if let Some((before, after, r)) = &trace {
            pickers(ui, state, *before, *after);
            breakdown(ui, state, resolver, r, *after);
        }
        pilots(ui, state);
    });
}

fn controls(ui: &mut egui::Ui, state: &mut AppState) {
    let w = &mut state.wealth;
    ui.horizontal_wrapped(|ui| {
        let busy = w.quoting();
        let reason = if state.offline {
            Some("Reconnect to capture a current view")
        } else if busy {
            Some("Checking market marks")
        } else {
            None
        };
        let capture = ui
            .add_enabled(reason.is_none(), egui::Button::new("Capture snapshot"))
            .on_disabled_hover_text(reason.unwrap_or_default());
        if capture.clicked() {
            tracing::debug!("[UI] wealth snapshot requested");
            w.action = Some(Action::Capture);
        }
        if busy {
            muted(ui, "Checking market marks…");
        }
        let mut hub = w.hub;
        muted(ui, "Value at");
        let picker = egui::ComboBox::from_id_salt("wealth_hub")
            .selected_text(hub.system)
            .show_ui(ui, |ui| {
                for h in HUBS {
                    ui.selectable_value(&mut hub, h, h.system);
                }
            });
        picker.response.widget_info(|| {
            let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, !busy, "Value at hub");
            info.current_text_value = Some(hub.system.to_owned());
            info
        });
        if hub != w.hub && !busy {
            w.hub = hub;
        }
        let mut keep = w.retained;
        let picker = egui::ComboBox::from_id_salt("wealth_retention")
            .selected_text(format!("Keep {keep}"))
            .show_ui(ui, |ui| {
                for choice in wealth::RETENTION_CHOICES {
                    ui.selectable_value(&mut keep, choice, format!("Keep {choice}"));
                }
            });
        picker.response.widget_info(|| {
            let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Snapshots kept");
            info.current_text_value = Some(format!("Keep {keep}"));
            info
        });
        if keep != w.retained {
            w.action = Some(Action::Retain(keep));
        }
    });
}

/// Only valid pairs are offered: the end is never the oldest view, and the
/// start is always earlier than the end.
fn pickers(ui: &mut egui::Ui, state: &mut AppState, before: i64, after: i64) {
    let w = &mut state.wealth;
    let (mut from, mut to) = (before, after);
    ui.horizontal_wrapped(|ui| {
        for (salt, name, value) in [
            ("wealth_from", "Compare from", &mut from),
            ("wealth_to", "Compare to", &mut to),
        ] {
            let choices = if salt == "wealth_from" {
                w.start_choices(after)
            } else {
                w.end_choices()
            };
            let current = snapshot_label(&w.history, *value);
            let picker = egui::ComboBox::from_id_salt(salt)
                .selected_text(current.clone())
                .show_ui(ui, |ui| {
                    for s in choices.iter().rev() {
                        ui.selectable_value(value, s.id, snapshot_label(&w.history, s.id));
                    }
                });
            picker.response.widget_info(|| {
                let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, true, name);
                info.current_text_value = Some(current.clone());
                info
            });
        }
    });
    if (from, to) != (before, after) {
        w.before = Some(from);
        w.after = Some(to);
    }
}

fn breakdown(
    ui: &mut egui::Ui,
    state: &AppState,
    resolver: &NameResolver,
    r: &Reconciliation,
    after: i64,
) {
    ui.horizontal_wrapped(|ui| {
        widgets::metric_tile(
            ui,
            "Before",
            &widgets::format_isk(isk(r.before_total)),
            TOKENS.text_primary,
        );
        widgets::metric_tile(
            ui,
            "After",
            &widgets::format_isk(isk(r.after_total)),
            TOKENS.text_primary,
        );
        widgets::metric_tile(
            ui,
            "Change",
            &widgets::format_isk_signed(isk(r.total())),
            TOKENS.brass_sight,
        );
    });
    let (bg, ink, status) = if r.degraded() {
        (
            TOKENS.warning_bg,
            TOKENS.warning,
            format!("Coverage changed · {} sources", r.changes.len()),
        )
    } else {
        (
            TOKENS.positive_bg,
            TOKENS.positive,
            "Complete comparison".to_owned(),
        )
    };
    widgets::badge(ui, &status, bg, ink);
    waterfall(ui, r);
    let priced = r.moved_units.saturating_sub(r.moved_unquoted);
    if priced > 0 {
        muted(
            ui,
            &format!(
                "Moved between your pilots · {} units · {} at mark · net-neutral",
                widgets::format_count(priced),
                widgets::format_isk(isk(r.moved_value))
            ),
        );
    }
    if r.moved_unquoted > 0 {
        // No mark in either view: never shown as a value of zero.
        muted(
            ui,
            &format!(
                "Moved between your pilots · {} units · Not quoted · net-neutral",
                widgets::format_count(r.moved_unquoted)
            ),
        );
    }
    for change in &r.changes {
        let line = format!(
            "{} · {} · {} before · {} now",
            pilot_name(state, change.owner),
            change.bucket.label(),
            basis_label(change.before),
            basis_label(change.after)
        );
        ui.colored_label(TOKENS.warning, line);
    }
    let untracked: Vec<String> = r
        .untracked
        .iter()
        .map(|(id, bucket)| {
            format!(
                "{} {}",
                pilot_name(state, *id),
                bucket.label().to_lowercase()
            )
        })
        .collect();
    if !untracked.is_empty() {
        muted(
            ui,
            &format!("Not observed in either view · {}", untracked.join(", ")),
        );
    }
    if r.unquoted_types > 0 {
        ui.colored_label(
            TOKENS.warning,
            format!(
                "Not quoted · {} types · {} units · left out, never valued at zero",
                r.unquoted_types,
                widgets::format_count(r.unquoted_units)
            ),
        );
    }
    if r.excluded_units > 0 {
        muted(
            ui,
            &format!(
                "Blueprints left out · {}",
                widgets::format_count(r.excluded_units)
            ),
        );
    }
    if let Some(s) = state.wealth.history.iter().find(|s| s.id == after) {
        let priced = s.priced_at.map_or_else(|| "no marks".to_owned(), moment);
        muted(
            ui,
            &format!("Marks · lowest sell at {} · {}", hub_name(&s.hub), priced),
        );
    }
    movers(ui, resolver, r);
}

fn part_color(part: Part, amount: i64) -> egui::Color32 {
    match part {
        Part::Coverage | Part::Unquoted if amount != 0 => TOKENS.warning,
        Part::Transfers => TOKENS.cyan_telemetry,
        _ if amount > 0 => TOKENS.positive,
        _ if amount < 0 => TOKENS.negative,
        _ => TOKENS.text_disabled,
    }
}

/// One signed bar per component around a shared zero line, with the total
/// last. Values are always written beside the bars.
fn waterfall(ui: &mut egui::Ui, r: &Reconciliation) {
    let scale = Part::ALL
        .iter()
        .map(|p| r.part(*p))
        .chain([r.total()])
        .map(i64::saturating_abs)
        .max()
        .unwrap_or(0)
        .max(1) as f32;
    let rows = Part::ALL
        .iter()
        .map(|p| (p.label(), r.part(*p), part_color(*p, r.part(*p))))
        .chain([("Total change", r.total(), TOKENS.brass_sight)]);
    // A grid cell reports little free width, so size bars from the panel.
    let width = (ui.available_width() - 300.0).clamp(96.0, 320.0);
    egui::Grid::new("wealth_waterfall")
        .num_columns(3)
        .spacing([TOKENS.spacing_item_x, 4.0])
        .show(ui, |ui| {
            for (label, amount, color) in rows {
                ui.label(
                    egui::RichText::new(label)
                        .font(TOKENS.typography.body_font())
                        .color(TOKENS.text_primary),
                );
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(width, TOKENS.typography.body),
                    egui::Sense::hover(),
                );
                let painter = ui.painter_at(rect);
                let mid = rect.center().x;
                painter.line_segment(
                    [egui::pos2(mid, rect.top()), egui::pos2(mid, rect.bottom())],
                    egui::Stroke::new(1.0, TOKENS.stroke_strong),
                );
                let reach = (amount.saturating_abs() as f32 / scale) * (rect.width() * 0.5 - 2.0);
                if amount != 0 {
                    let x = if amount > 0 { mid + reach } else { mid - reach };
                    let bar = egui::Rect::from_x_y_ranges(
                        mid.min(x)..=mid.max(x),
                        rect.top() + 3.0..=rect.bottom() - 3.0,
                    );
                    painter.rect_filled(bar, 2.0, color);
                }
                ui.label(
                    widgets::numeric_text(widgets::format_isk_signed(isk(amount))).color(
                        if amount == 0 {
                            TOKENS.text_muted
                        } else {
                            color
                        },
                    ),
                );
                ui.end_row();
            }
        });
}

fn movers(ui: &mut egui::Ui, resolver: &NameResolver, r: &Reconciliation) {
    if r.types.is_empty() {
        return;
    }
    ui.add_space(4.0);
    egui::Grid::new("wealth_movers")
        .striped(true)
        .num_columns(5)
        .spacing([TOKENS.spacing_item_x * 2.0, 4.0])
        .show(ui, |ui| {
            for header in ["Item", "Units", "Quantity", "Price", "Coverage and quotes"] {
                ui.label(
                    egui::RichText::new(header)
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            }
            ui.end_row();
            for t in r.types.iter().take(8) {
                ui.label(resolver.name(t.type_id));
                ui.label(widgets::numeric_text(format!(
                    "{} → {}",
                    widgets::format_count(t.before_units),
                    widgets::format_count(t.after_units)
                )));
                if t.before_price.is_none() && t.after_price.is_none() {
                    // A type never quoted has no value here, not zero.
                    for _ in 0..3 {
                        ui.label(
                            egui::RichText::new("Not quoted")
                                .font(TOKENS.typography.small_font())
                                .color(TOKENS.warning),
                        );
                    }
                    ui.end_row();
                    continue;
                }
                let other = t.coverage.saturating_add(t.unquoted);
                for (amount, neutral) in [(t.quantity, false), (t.price, false), (other, true)] {
                    // Coverage and quote changes are never gains or losses.
                    let ink = match amount {
                        0 => TOKENS.text_muted,
                        _ if neutral => TOKENS.warning,
                        _ => widgets::isk_color(isk(amount)),
                    };
                    ui.label(
                        widgets::numeric_text(widgets::format_isk_signed(isk(amount))).color(ink),
                    );
                }
                ui.end_row();
            }
        });
}

/// Choose which linked pilots new snapshots include, and let the pilot purge
/// one pilot's contributions or the whole history. Purges need two clicks.
fn pilots(ui: &mut egui::Ui, state: &mut AppState) {
    ui.add_space(4.0);
    let w = &mut state.wealth;
    for pilot in &state.characters {
        let id = pilot.character_id;
        ui.horizontal_wrapped(|ui| {
            let mut include = !w.excluded.contains(&id);
            if ui
                .checkbox(&mut include, format!("Include {}", pilot.name))
                .changed()
            {
                w.set_included(id, include);
            }
            let stored = w
                .history
                .iter()
                .any(|s| s.owners.iter().any(|o| o.character_id == id));
            if !stored {
                return;
            }
            if w.confirm == Some(Action::Forget(id)) {
                if ui
                    .button(format!("Confirm forget for {}", pilot.name))
                    .clicked()
                {
                    w.action = Some(Action::Forget(id));
                }
            } else if ui
                .button(format!("Forget wealth history for {}", pilot.name))
                .clicked()
            {
                w.confirm = Some(Action::Forget(id));
            }
        });
    }
    if w.history.is_empty() {
        return;
    }
    if w.confirm == Some(Action::Clear) {
        if ui.button("Confirm clear wealth history").clicked() {
            w.action = Some(Action::Clear);
        }
    } else if ui.button("Clear wealth history").clicked() {
        w.confirm = Some(Action::Clear);
    }
}

/// Exact hundredths of ISK as text, grouped, with an optional `+` sign.
/// Integer arithmetic only, so a figure never drifts from its cents.
pub(crate) fn cents_isk(cents: i64, signed: bool) -> String {
    let sign = match cents {
        c if c < 0 => "-",
        c if c > 0 && signed => "+",
        _ => "",
    };
    let abs = cents.unsigned_abs();
    let digits = (abs / 100).to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}{grouped}.{:02} ISK", abs % 100)
}

fn day(at: i64) -> String {
    DateTime::<Utc>::from_timestamp(at, 0).map_or_else(
        || "Unknown date".to_owned(),
        |t| t.format("%Y-%m-%d").to_string(),
    )
}

fn units_text(units: i64) -> String {
    let unit = if units == 1 { "unit" } else { "units" };
    format!("{} {unit}", widgets::format_count(units))
}

/// Realized trading profit (#691). Matched sales, unmatched sales, fees not
/// tied to a sale and open lots at cost stay apart. Renders only the
/// ledger already in state; buttons queue an explicit action for the shell.
pub fn show_trade(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    let report = state.trade.report();
    let selected = state.trade_pilots();
    let totals = report.totals(&selected);
    let details_id = ui.make_persistent_id("trade_details");
    let mut expanded = ui.data(|d| d.get_temp::<bool>(details_id).unwrap_or(false));
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Trading profit");
            let realized = totals.realized();
            let (bg, ink) = if realized < 0 {
                (TOKENS.negative_bg, TOKENS.negative)
            } else {
                (TOKENS.positive_bg, TOKENS.positive)
            };
            widgets::badge(
                ui,
                &format!("Realized {}", cents_isk(realized, true)),
                bg,
                ink,
            );
            if ui.toggle_value(&mut expanded, "Trading details").changed() {
                ui.data_mut(|d| d.insert_temp(details_id, expanded));
                tracing::debug!(expanded, "[UI] trading details toggled");
            }
        });
        muted(
            ui,
            &format!("{} · {}", trade::LOT_POLICY, trade::ROUNDING_POLICY),
        );
        if totals.unmatched_sales > 0 {
            ui.colored_label(
                TOKENS.warning,
                format!(
                    "Unmatched sales · {} · {} received · no purchase lot, not counted as profit",
                    units_text(totals.unmatched_units),
                    cents_isk(totals.unmatched_cash, false)
                ),
            );
        }
        if !expanded {
            return;
        }
        if let Some(notice) = state.trade.notice {
            muted(ui, notice);
        }
        if report.sales.is_empty() && report.open.is_empty() {
            muted(
                ui,
                "No stored trades yet · refresh a pilot's wallet to read them",
            );
        }
        trade_totals(ui, &totals);
        fee_buckets(ui, &totals);
        gaps(ui, state, &report, &selected);
        unmatched(ui, state, resolver, &report, &selected);
        open_lots(ui, state, resolver, &report, &selected);
        moves(ui, state, resolver, &report, &selected);
        if report.corporation > 0 {
            muted(
                ui,
                &format!(
                    "Corporation-wallet trades left out · {}",
                    report.corporation
                ),
            );
        }
        if let Some(since) = report.since {
            muted(ui, &format!("Stored trades since {}", day(since)));
        }
        trade_pilots(ui, state, &report);
    });
}

fn fee_line(ui: &mut egui::Ui, title: &str, fees: FeeSplit, lines: Option<usize>, why: &str) {
    let count = lines.map_or(String::new(), |n| {
        format!(" · {n} journal {}", if n == 1 { "line" } else { "lines" })
    });
    ui.label(
        egui::RichText::new(format!(
            "{title} · {} {} · {} {}{count}",
            FeeKind::SalesTax.label(),
            cents_isk(fees.tax, false),
            FeeKind::Broker.label(),
            cents_isk(fees.broker, false),
        ))
        .font(TOKENS.typography.small_font())
        .color(TOKENS.text_muted),
    )
    .on_hover_text(why);
}

/// Every fee line kept out of realized profit, each in its own bucket so
/// none disappears: fees named on unmatched units, lines naming no sale,
/// lines naming a sale this device has not stored, and corporation lines.
fn fee_buckets(ui: &mut egui::Ui, t: &Totals) {
    if t.unmatched_fees.total() != 0 {
        fee_line(
            ui,
            "Fees on unmatched sales",
            t.unmatched_fees,
            None,
            "Named on sold units with no purchase lot behind them. Kept out of realized profit, like their cash.",
        );
    }
    let buckets = [
        (
            "Fees with no sale named",
            t.unnamed,
            "The journal names no transaction for these lines, such as listing and relist fees, so no sale is charged them.",
        ),
        (
            "Fees naming a trade not stored here",
            t.missing,
            "The journal names a transaction this device has not stored, so no sale is charged them.",
        ),
        (
            "Fees on corporation-wallet trades",
            t.excluded,
            "Corporation-wallet trades are left out, and so are the fees the journal names on them.",
        ),
    ];
    for (title, bucket, why) in buckets {
        if bucket.lines > 0 {
            fee_line(ui, title, bucket.fees, Some(bucket.lines), why);
        }
    }
}

/// Gaps in the selected pilots' stored transaction history, and the units
/// set aside because rows between may be missing.
fn gaps(
    ui: &mut egui::Ui,
    state: &AppState,
    report: &Report,
    selected: &std::collections::BTreeSet<i64>,
) {
    for (g, aside) in report
        .gaps
        .iter()
        .filter(|(g, _)| selected.contains(&g.owner))
    {
        ui.colored_label(
            TOKENS.warning,
            format!(
                "History gap · {} · {} to {} · {} bought before it set aside",
                pilot_name(state, g.owner),
                day(g.after_at),
                day(g.before_at),
                units_text(*aside)
            ),
        )
        .on_hover_text(
            "A refresh stopped before it reached the trades already stored, so trades in \
             between may be missing. Purchases before the gap do not back later sales until \
             a refresh reaches back across it.",
        );
    }
}

/// Whether a long list is shown in full, remembered per list.
fn show_all(ui: &mut egui::Ui, key: &str, total: usize, shown: usize, noun: &str) -> bool {
    let id = ui.make_persistent_id(key);
    let mut all = ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
    if total > shown {
        let text = if all {
            format!("Show fewer {noun}")
        } else {
            format!("Show all {} {noun}", widgets::format_count(total as i64))
        };
        if ui.button(text).clicked() {
            all = !all;
            ui.data_mut(|d| d.insert_temp(id, all));
            tracing::debug!(all, "[UI] trading list length changed");
        }
    }
    all
}

fn trade_totals(ui: &mut egui::Ui, t: &Totals) {
    let rows = [
        (
            "Cash received · matched sales",
            t.received,
            TOKENS.text_primary,
        ),
        (
            "Cost recovered · FIFO lots",
            -t.recovered,
            TOKENS.text_primary,
        ),
        (
            "Sales tax on matched sales",
            -t.fees.tax,
            TOKENS.text_primary,
        ),
        (
            "Broker and relist fees on matched sales",
            -t.fees.broker,
            TOKENS.text_primary,
        ),
        ("Realized profit kept", t.realized(), TOKENS.brass_sight),
    ];
    egui::Grid::new("trade_totals")
        .num_columns(2)
        .spacing([TOKENS.spacing_item_x * 2.0, 4.0])
        .show(ui, |ui| {
            for (label, cents, ink) in rows {
                ui.label(
                    egui::RichText::new(label)
                        .font(TOKENS.typography.body_font())
                        .color(TOKENS.text_primary),
                );
                ui.label(widgets::numeric_text(cents_isk(cents, true)).color(ink));
                ui.end_row();
            }
        });
}

fn unmatched(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    report: &Report,
    selected: &std::collections::BTreeSet<i64>,
) {
    let sales: Vec<&trade::Sale> = report
        .sales
        .iter()
        .filter(|s| s.unmatched() > 0 && selected.contains(&s.owner))
        .collect();
    let limit = if show_all(ui, "trade_unmatched_all", sales.len(), 8, "unmatched sales") {
        sales.len()
    } else {
        8
    };
    for s in sales.iter().rev().take(limit) {
        let item = resolver.name(s.type_id);
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                TOKENS.warning,
                format!(
                    "{item} · {} · {} unmatched · {} · {}{}",
                    pilot_name(state, s.owner),
                    units_text(s.unmatched()),
                    cents_isk(s.unmatched_cash, false),
                    day(s.at),
                    if s.after_gap { " · after a history gap" } else { "" }
                ),
            );
            for &(from, held) in s.cover.iter().filter(|(p, _)| selected.contains(p)) {
                let units = s.unmatched().min(held);
                let from_name = pilot_name(state, from);
                let button = ui
                    .button(format!("Cover {units} {item} from {from_name}"))
                    .on_hover_text(format!(
                        "Record that {from_name} moved these units to {}. Lots move at their purchase cost.",
                        pilot_name(state, s.owner)
                    ));
                if button.clicked() {
                    tracing::debug!("[UI] move between pilots requested");
                    state.trade.action = Some(trade::Action::Cover {
                        from,
                        to: s.owner,
                        sale: s.id,
                        units,
                    });
                }
            }
        });
    }
    if sales.len() > limit {
        muted(ui, &format!("{} more unmatched sales", sales.len() - limit));
    }
}

fn open_lots(
    ui: &mut egui::Ui,
    state: &AppState,
    resolver: &NameResolver,
    report: &Report,
    selected: &std::collections::BTreeSet<i64>,
) {
    let mut held: BTreeMap<(i64, i64), (i64, i64)> = BTreeMap::new();
    for lot in report.open.iter().filter(|l| selected.contains(&l.owner)) {
        let entry = held.entry((lot.owner, lot.type_id)).or_default();
        entry.0 += lot.units;
        entry.1 += lot.cost;
    }
    if held.is_empty() {
        return;
    }
    let mut rows: Vec<_> = held.into_iter().collect();
    rows.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new("Open lots at cost")
            .font(TOKENS.typography.body_font())
            .color(TOKENS.text_primary),
    );
    let limit = if show_all(ui, "trade_open_all", rows.len(), 10, "holdings") {
        rows.len()
    } else {
        10
    };
    egui::Grid::new("trade_open_lots")
        .striped(true)
        .num_columns(5)
        .spacing([TOKENS.spacing_item_x * 2.0, 4.0])
        .show(ui, |ui| {
            for header in ["Item", "Pilot", "Units", "Cost basis", "Per unit"] {
                ui.label(
                    egui::RichText::new(header)
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            }
            ui.end_row();
            for ((owner, kind), (units, cost)) in rows.iter().take(limit) {
                ui.label(resolver.name(*kind));
                ui.label(pilot_name(state, *owner));
                ui.label(widgets::numeric_text(widgets::format_count(*units)));
                ui.label(widgets::numeric_text(cents_isk(*cost, false)));
                ui.label(widgets::numeric_text(cents_isk(
                    crate::trade_calculator::cents_share(*cost, 1, *units),
                    false,
                )));
                ui.end_row();
            }
        });
}

fn moves(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    report: &Report,
    selected: &std::collections::BTreeSet<i64>,
) {
    for m in report
        .moves
        .iter()
        .filter(|m| selected.contains(&m.transfer.from) || selected.contains(&m.transfer.to))
    {
        let t = &m.transfer;
        let (from, to, item) = (
            pilot_name(state, t.from),
            pilot_name(state, t.to),
            resolver.name(t.type_id),
        );
        ui.horizontal_wrapped(|ui| {
            let ink = if m.covered < t.units {
                TOKENS.warning
            } else {
                TOKENS.cyan_telemetry
            };
            ui.colored_label(
                ink,
                format!(
                    "Moved {from} → {to} · {item} · {} of {} at cost",
                    widgets::format_count(m.covered),
                    units_text(t.units)
                ),
            );
            if ui
                .button(format!("Remove move of {item} from {from} to {to}"))
                .clicked()
            {
                tracing::debug!("[UI] move removal requested");
                state.trade.action = Some(trade::Action::Undo(t.id));
            }
        });
    }
}

fn trade_pilots(ui: &mut egui::Ui, state: &mut AppState, report: &Report) {
    ui.add_space(4.0);
    for pilot in &state.characters {
        let id = pilot.character_id;
        let own = report.totals(&std::collections::BTreeSet::from([id]));
        ui.horizontal_wrapped(|ui| {
            let mut include = !state.trade.excluded.contains(&id);
            if ui
                .checkbox(&mut include, format!("Include {} in trading", pilot.name))
                .changed()
            {
                state.trade.set_included(id, include);
            }
            muted(
                ui,
                &format!(
                    "Realized {} · open {}",
                    cents_isk(own.realized(), true),
                    units_text(own.open_units)
                ),
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_label_humanizes_wallet_and_campaign_types() {
        assert_eq!(activity_label("bounty_prizes"), "Bounty prizes");
        assert_eq!(activity_label("market_transaction"), "Market transaction");
        assert_eq!(activity_label("ihub_defense"), "iHub defense");
        assert_eq!(activity_label("90000001"), "Unknown activity");
        assert_eq!(activity_label("#90000001"), "Unknown activity");
    }

    fn row(amount: f64, ref_type: &str, date: &str, second: Option<i64>) -> WalletJournalItem {
        WalletJournalItem {
            amount,
            ref_type: ref_type.to_string(),
            date: date.to_string(),
            second_party_id: second,
            ..Default::default()
        }
    }

    fn now() -> DateTime<Utc> {
        widgets::parse_esi_date("2026-11-15T12:00:00Z").expect("fixed date")
    }

    #[test]
    fn analytics_totals_refs_and_counterparties() {
        let mut resolver = NameResolver::new();
        resolver.insert(1000125, "CONCORD".to_string());
        resolver.insert(90000003, "Demo Trader".to_string());
        let journal = vec![
            row(
                2_500_000.0,
                "bounty_prizes",
                "2026-11-14T10:00:00Z",
                Some(1000125),
            ),
            row(
                -150_000.0,
                "market_transaction",
                "2026-11-13T09:00:00Z",
                Some(90000003),
            ),
            row(
                -50_000.0,
                "market_transaction",
                "2026-01-01T09:00:00Z",
                Some(90000003),
            ),
            row(f64::NAN, "bounty_prizes", "2026-11-14T10:00:00Z", None),
        ];
        let all = compute_analytics(&journal, now(), None, Some(90000001), &resolver);
        assert_eq!(all.counted, 3);
        assert_eq!(all.total_in, 2_500_000.0);
        assert_eq!(all.total_out, 200_000.0);
        assert_eq!(all.net, 2_300_000.0);
        assert_eq!(all.top_counterparties[0].0, "CONCORD");
        assert!(all
            .top_counterparties
            .iter()
            .all(|(n, _)| n.parse::<i64>().is_err()));

        let recent = compute_analytics(&journal, now(), Some(30), Some(90000001), &resolver);
        assert_eq!(
            recent.counted, 2,
            "January row falls outside the 30-day window"
        );
        assert_eq!(recent.total_out, 150_000.0);
    }

    #[test]
    fn analytics_empty_and_unresolved_never_show_raw_ids() {
        let resolver = NameResolver::new(); // empty cache -> Unknown Item
        let empty = compute_analytics(&[], now(), None, None, &resolver);
        assert_eq!(empty, WalletAnalytics::default());
        let journal = vec![row(1.0, "x", "not-a-date", Some(424242))];
        let result = compute_analytics(&journal, now(), Some(7), None, &resolver);
        assert_eq!(result.counted, 1, "unparseable date stays visible");
        assert_eq!(result.top_counterparties[0].0, "Unknown Item");
    }

    #[test]
    fn journal_counterparty_id_handles_incoming_and_outgoing_rows() {
        let incoming = WalletJournalItem {
            first_party_id: Some(1000125),
            second_party_id: Some(90000001),
            ..Default::default()
        };
        assert_eq!(
            journal_counterparty_id(&incoming, Some(90000001)),
            Some(1000125)
        );

        let outgoing = WalletJournalItem {
            first_party_id: Some(90000001),
            second_party_id: Some(90000003),
            ..Default::default()
        };
        assert_eq!(
            journal_counterparty_id(&outgoing, Some(90000001)),
            Some(90000003)
        );
        assert_eq!(journal_counterparty_id(&incoming, None), Some(90000001));
    }
}
