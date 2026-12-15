//! LP cash-out (#701, absorbing #692): a loyalty store's offers ranked by
//! net ISK per LP at the pilot's redemption count, against the buy orders
//! a hub holds now. Only books that pass the market freshness checks rank;
//! everything else says why it is not ranked. The card renders from state
//! and queues explicit actions; the shell reads offers and books.

use super::activity_returns::short_isk;
use super::{cents_isk, moment, muted};
use crate::app::activity_returns::lp::{self, Depth, Origin, Quote, Verdict};
use crate::app::activity_returns::Action;
use crate::app::basket::HUBS;
use crate::app::state::AppState;
use crate::esi::models::LoyaltyOffer;
use crate::names::resolver::NameResolver;
use crate::ui::{tokens::TOKENS, widgets};

/// Matching offers listed before the search has to narrow them.
const SHOWN_OFFERS: usize = 12;

fn offer_text(resolver: &NameResolver, offer: &LoyaltyOffer) -> String {
    let mut text = format!(
        "{} × {} · {} LP",
        widgets::format_count(offer.quantity),
        resolver.name(offer.type_id),
        widgets::format_count(offer.lp_cost)
    );
    if offer.isk_cost > 0 {
        text.push_str(&format!(" · {} ISK", widgets::format_count(offer.isk_cost)));
    }
    for item in &offer.required_items {
        text.push_str(&format!(
            " · {} × {}",
            widgets::format_count(item.quantity),
            resolver.name(item.type_id)
        ));
    }
    if offer.ak_cost > 0 {
        text.push_str(" · needs analysis kredits");
    }
    text
}

/// Where the offers came from and whether they are still current now, by
/// the store copy's own expiry, not by when it was loaded.
fn origin_text(origin: Origin, expires_at: i64, now: i64) -> (String, egui::Color32) {
    match origin {
        Origin::Demo => ("Bundled demo offers".to_owned(), TOKENS.text_muted),
        Origin::Current { fetched_at } | Origin::OutOfDate { fetched_at } if now >= expires_at => (
            format!(
                "Offers read {} · expired {}, not ranked until refreshed",
                moment(fetched_at),
                moment(expires_at)
            ),
            TOKENS.warning,
        ),
        Origin::Current { fetched_at } | Origin::OutOfDate { fetched_at } => (
            format!(
                "Offers read {} · current until {}",
                moment(fetched_at),
                moment(expires_at)
            ),
            TOKENS.text_muted,
        ),
    }
}

/// What the ranking may say about LP: the balance it was checked against,
/// or that every figure is hypothetical without one.
fn balance_text(balance: Option<i64>) -> (String, egui::Color32) {
    match balance {
        Some(points) => (
            format!("Balance {} LP", widgets::format_count(points)),
            TOKENS.text_muted,
        ),
        None => (
            "No LP balance read · every figure is hypothetical".to_owned(),
            TOKENS.warning,
        ),
    }
}

/// The LP an offer needs at these redemptions, and whether the balance
/// covers it.
fn lp_need_text(need: i64, balance: Option<i64>) -> (String, egui::Color32) {
    let text = widgets::format_count(need);
    match balance {
        Some(points) if points >= need => (text, TOKENS.text_primary),
        Some(points) => (
            format!("{text} · short {}", widgets::format_count(need - points)),
            TOKENS.warning,
        ),
        None => (format!("{text} · hypothetical"), TOKENS.warning),
    }
}

pub fn show_lp_cash_out(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    if state.active_character_id.is_none() {
        return;
    }
    let balances: Vec<(i64, i64)> = state
        .wallet
        .as_ready()
        .map(|w| {
            w.loyalty
                .iter()
                .filter(|r| r.corporation_id > 0 && r.loyalty_points > 0)
                .map(|r| (r.corporation_id, r.loyalty_points))
                .collect()
        })
        .unwrap_or_default();
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "LP cash-out");
            if state.activity.lp.loading() {
                muted(ui, "Reading the market…");
            }
            let lp = &state.activity.lp;
            if let (Some(origin), Some(store)) = (lp.origin, lp.store.as_ref()) {
                let now = state.now_utc().timestamp();
                let (text, ink) = origin_text(origin, store.expires_at, now);
                ui.colored_label(ink, text);
                let expired = origin != Origin::Demo && now >= store.expires_at;
                if expired && !lp.loading() && ui.small_button("Refresh offers").clicked() {
                    state.activity.action = Some(Action::LoadStore(store.corporation_id));
                }
            }
        });
        muted(
            ui,
            "Net ISK per LP after required ISK, trade-in items and sales tax · only buy orders deep enough for every unit rank first",
        );
        if let Some(notice) = state.activity.lp.notice {
            ui.colored_label(TOKENS.warning, notice);
        }
        stores(ui, state, resolver, &balances);
        if state.activity.lp.store.is_some() {
            offers(ui, state, resolver);
            controls(ui, state);
            let balance = state.activity.lp.corporation.and_then(|corporation| {
                balances
                    .iter()
                    .find(|(c, _)| *c == corporation)
                    .map(|(_, points)| *points)
            });
            ranking(ui, state, resolver, balance);
        }
    });
}

fn stores(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolver: &NameResolver,
    balances: &[(i64, i64)],
) {
    if balances.is_empty() {
        muted(ui, "No loyalty points on this pilot's wallet yet");
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for &(corporation, points) in balances {
            let chosen = state.activity.lp.corporation == Some(corporation);
            let label = format!(
                "{} · {} LP",
                resolver.name(corporation),
                widgets::format_count(points)
            );
            if ui.selectable_label(chosen, label).clicked() {
                state.activity.action = Some(Action::LoadStore(corporation));
                tracing::debug!("[UI] loyalty store chosen");
            }
        }
    });
}

fn offers(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver) {
    let Some(store) = state.activity.lp.store.clone() else {
        return;
    };
    let focus = widgets::search_box(ui, &mut state.activity.lp.search, "Find an offer", false);
    state.text_input_focused |= focus;
    let needle = state.activity.lp.search.trim().to_owned();
    let matching: Vec<(&LoyaltyOffer, String)> = store
        .offers
        .iter()
        .map(|o| (o, offer_text(resolver, o)))
        .filter(|(_, text)| needle.is_empty() || widgets::matches_search(text, &needle))
        .collect();
    for (offer, text) in matching.iter().take(SHOWN_OFFERS) {
        let mut chosen = state.activity.lp.chosen.contains(&offer.offer_id);
        if ui.checkbox(&mut chosen, text.as_str()).changed() {
            let lp = &mut state.activity.lp;
            lp.notice = None;
            lp.toggle(offer);
            tracing::debug!(
                chosen = lp.chosen.len(),
                "[UI] loyalty offer choice changed"
            );
        }
    }
    if matching.len() > SHOWN_OFFERS {
        muted(
            ui,
            &format!(
                "{} more offers · search to narrow them",
                matching.len() - SHOWN_OFFERS
            ),
        );
    }
    if store.rejected > 0 {
        muted(
            ui,
            &format!(
                "{} offers left out · unreadable or out of range",
                store.rejected
            ),
        );
    }
}

fn controls(ui: &mut egui::Ui, state: &mut AppState) {
    ui.horizontal_wrapped(|ui| {
        let caption = ui.label(
            egui::RichText::new("Redemptions")
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
        let response = ui
            .add(
                egui::TextEdit::singleline(&mut state.activity.lp.redemptions)
                    .desired_width(TOKENS.typography.body * 4.0),
            )
            .labelled_by(caption.id);
        state.text_input_focused |= response.has_focus();
        let hub = state.activity.lp.hub;
        egui::ComboBox::from_id_salt("lp_hub")
            .selected_text(hub.name)
            .show_ui(ui, |ui| {
                for choice in HUBS {
                    if ui.selectable_label(choice == hub, choice.name).clicked() {
                        state.activity.lp.select_hub(choice);
                        tracing::debug!("[UI] LP hub changed");
                    }
                }
            })
            .response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Market hub"));
        let ready = !state.activity.lp.chosen.is_empty() && !state.activity.lp.loading();
        if ui
            .add_enabled(ready, egui::Button::new("Quote depth"))
            .on_hover_text("Read the hub's buy and sell orders for the chosen offers")
            .clicked()
        {
            state.activity.action = Some(Action::Quote);
        }
    });
}

fn depth_text(q: &Quote) -> (String, egui::Color32) {
    match q.depth {
        Depth::Liquid => (
            format!("Bids take all {}", widgets::format_count(q.units)),
            TOKENS.positive,
        ),
        Depth::Thin { sold, wanted } => (
            format!(
                "Thin · bids take {} of {}",
                widgets::format_count(sold),
                widgets::format_count(wanted)
            ),
            TOKENS.warning,
        ),
    }
}

fn trade_in_text(q: &Quote) -> String {
    if q.trade_ins.is_empty() {
        return "None".to_owned();
    }
    let held: i64 = q.trade_ins.iter().map(|t| t.held).sum();
    let mut text = short_isk(-q.inputs, true);
    if held > 0 {
        text.push_str(&format!(" · {} held", widgets::format_count(held)));
    }
    text
}

fn ranking(ui: &mut egui::Ui, state: &mut AppState, resolver: &NameResolver, balance: Option<i64>) {
    let lp = &state.activity.lp;
    let Some(snapshot) = lp.snapshot.clone() else {
        if !lp.chosen.is_empty() && !lp.loading() {
            muted(ui, "Choose redemptions and a hub, then quote depth");
        }
        return;
    };
    let offers = lp.chosen_offers();
    if offers.is_empty() {
        return;
    }
    let now = state.now_utc().timestamp();
    let (fees, basis) = state.lp_fees();
    let lp = &state.activity.lp;
    let held = lp.held_for(state.active_character_id);
    let rows = lp::rank(&lp::Inputs {
        offers: &offers,
        snapshot: Some(&snapshot),
        destination: lp.hub.destination,
        held: held.ok(),
        fees,
        redemptions: lp.redemptions().unwrap_or(0),
        now,
        offers_expire_at: lp.store.as_ref().map_or(now, |s| s.expires_at),
    });
    let read = snapshot.books.values().map(|b| b.observed_at).min();
    let until = snapshot.books.values().map(|b| b.expires_at).min();
    if let (Some(read), Some(until)) = (read, until) {
        let (text, ink) = if until <= now {
            (
                format!(
                    "{} orders read {} · expired, quote again",
                    lp.hub.name,
                    moment(read)
                ),
                TOKENS.warning,
            )
        } else {
            (
                format!(
                    "{} orders read {} · current until {}",
                    lp.hub.name,
                    moment(read),
                    moment(until)
                ),
                TOKENS.text_muted,
            )
        };
        ui.colored_label(ink, text);
    }
    let (text, ink) = balance_text(balance);
    ui.colored_label(ink, text);
    if basis == lp::FeeBasis::WorstCase {
        ui.colored_label(TOKENS.warning, basis.label());
    } else {
        muted(ui, basis.label());
    }
    match held {
        Err(why) if !lp.trade_in_kinds().is_empty() => {
            ui.colored_label(
                TOKENS.warning,
                format!("{why} · every trade-in is priced at what buying it costs"),
            );
        }
        Err(_) => {}
        Ok(_) => muted(
            ui,
            "Free hangar units only, after reservations · held trade-ins cost what the hub's bids pay now",
        ),
    }
    egui::Grid::new("lp_cash_out_depth")
        .striped(true)
        .num_columns(9)
        .spacing([TOKENS.typography.body, 4.0])
        .show(ui, |ui| {
            for title in [
                "Rank",
                "Offer",
                "LP needed",
                "ISK per LP",
                "Net ISK",
                "Sale after tax",
                "Required ISK",
                "Trade-ins",
                "Depth",
            ] {
                ui.label(
                    egui::RichText::new(title)
                        .font(TOKENS.typography.small_font())
                        .color(TOKENS.text_muted),
                );
            }
            ui.end_row();
            let mut rank = 0;
            for row in &rows {
                match &row.verdict {
                    Verdict::Ranked(q) => {
                        rank += 1;
                        ui.label(widgets::numeric_text(rank.to_string()));
                        ui.label(format!(
                            "{} × {}",
                            widgets::format_count(q.units),
                            resolver.name(row.offer.type_id)
                        ));
                        let (need, ink) = lp_need_text(q.lp, balance);
                        ui.label(widgets::numeric_text(need).color(ink));
                        ui.label(
                            widgets::numeric_text(
                                q.per_lp()
                                    .map_or_else(|| "None".to_owned(), |c| cents_isk(c, true)),
                            )
                            .color(TOKENS.brass_sight),
                        );
                        ui.label(widgets::numeric_text(short_isk(q.net, true)));
                        ui.label(widgets::numeric_text(short_isk(
                            q.gross.saturating_sub(q.tax),
                            false,
                        )))
                        .on_hover_text(format!(
                            "Bids pay {} · sales tax {}",
                            cents_isk(q.gross, false),
                            cents_isk(q.tax, false)
                        ));
                        ui.label(widgets::numeric_text(short_isk(-q.isk, true)));
                        ui.label(widgets::numeric_text(trade_in_text(q)));
                        let (text, ink) = depth_text(q);
                        ui.colored_label(ink, text);
                    }
                    Verdict::NotRanked(why) => {
                        ui.label("Not ranked");
                        ui.label(format!(
                            "{} × {}",
                            widgets::format_count(row.offer.quantity),
                            resolver.name(row.offer.type_id)
                        ));
                        ui.label("");
                        ui.colored_label(TOKENS.warning, *why);
                        for _ in 0..5 {
                            ui.label("");
                        }
                    }
                }
                ui.end_row();
            }
        });
}
