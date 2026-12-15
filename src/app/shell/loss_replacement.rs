//! Loss replacement upkeep (#697). Runs once a frame while the desk is
//! open or the pilot asked for something.
//!
//! The local database is locked only on a frame that reads or writes the
//! loss record. In demo it is never touched: the desk keeps its own store
//! in memory. The one network read here is the price refresh, started
//! only by the pilot's click, to the public market for the item kinds of
//! the loss. The reimbursement request is never sent anywhere.

use super::{BackendMsg, MimirApp};
use crate::app::basket::{executable_orders, Pending};
use crate::app::loss_replacement::{self, quote_hub, quote_kinds, World};
use crate::esi::endpoints::basket::{BasketClient, MAX_TYPES};
use crate::industry_dag::make_vs_buy::basket::Snapshot;
use std::collections::BTreeMap;
use std::sync::Arc;

impl MimirApp {
    pub(super) fn drain_loss_replacement(&mut self) {
        if !self.state.loss.open && self.state.loss.actions.is_empty() {
            return;
        }
        let Some(types) = self.fitting_types.clone() else {
            self.state.loss.actions.clear();
            self.state.loss.notice = Some("Item catalogue unavailable.".to_string());
            return;
        };
        let world = World {
            names: &self.resolver,
            types: &types,
        };
        if self.state.demo || !loss_replacement::wants_store(&self.state) {
            // Deliberately ignore any live backends parked during demo.
            loss_replacement::drain(&mut self.state, &world, None);
        } else {
            let db = self.backends.as_ref().map(|backends| backends.db.clone());
            let guard = db.as_ref().and_then(|db| db.lock().ok());
            loss_replacement::drain(&mut self.state, &world, guard.as_deref());
        }
        if !self.state.demo && self.state.loss.requested && self.state.loss.pending.is_none() {
            self.start_loss_quotes();
        }
    }

    fn start_loss_quotes(&mut self) {
        self.state.loss.requested = false;
        let (Some(sheet), Some(record)) = (
            self.state.loss.sheet.clone(),
            self.state.loss.bound.as_ref(),
        ) else {
            return;
        };
        let hub = quote_hub(&record.plan);
        let kinds = quote_kinds(&sheet);
        if kinds.is_empty() {
            self.state.loss.notice = Some("Nothing in this loss can be priced.".to_string());
            return;
        }
        if self.state.offline {
            self.state.loss.notice = Some("Offline. Prices cannot be read.".to_string());
            return;
        }
        if self.basket_client.is_none() {
            self.basket_client = BasketClient::new();
        }
        let (Some(client), Some(runtime)) = (self.basket_client.clone(), self.runtime.as_ref())
        else {
            self.state.loss.notice = Some("Market service unavailable.".to_string());
            return;
        };
        let ticket = Arc::new(());
        let request = ticket.clone();
        let tx = self.tx.clone();
        let graph = self.state.gate_graph();
        tracing::debug!("[AAR] loss price refresh started kinds={}", kinds.len());
        let task = runtime.spawn(async move {
            let destination = hub.destination;
            let mut books = BTreeMap::new();
            for chunk in kinds.chunks(MAX_TYPES) {
                let mut part = client.fetch(destination.region, chunk).await;
                for book in part.values_mut() {
                    book.orders = executable_orders(&book.orders, hub, graph.as_deref());
                }
                books.extend(part);
            }
            tx.send(BackendMsg::LossQuotes {
                ticket: request,
                snapshot: Snapshot { destination, books },
            });
        });
        self.state.loss.pending = Some(Pending { ticket, task });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::loss_replacement::{Action, Bound, Held, Row, Sheet, Target};
    use crate::app::state::LoadState;
    use crate::combat_aar::loss_replacement::{Field, Price, Recovery, Unpriced, REMOVED};
    use crate::pantry::indexer::PantryItem;
    use crate::pantry::PantrySnapshot;
    use crate::storage::coverage::{Record, Source, Status};
    use crate::storage::loss_replacement as store;
    use std::sync::Mutex;

    const JITA: i64 = 60003760;
    const AMARR: i64 = 60011866;
    /// 200mm AutoCannon II: four on the lost ship, two of them dropped.
    const GUN: i64 = 2889;
    const GUNS: &str = "200mm AutoCannon II";

    fn desk() -> MimirApp {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        crate::ui::combat_aar::rebuild_encounters(&mut app.state);
        app.state.loss.open = true;
        app
    }

    fn act(app: &mut MimirApp, action: Action) {
        app.state.loss.actions.push(action);
        app.drain_loss_replacement();
    }

    fn pilot(app: &MimirApp) -> i64 {
        app.state.active_character_id.unwrap()
    }

    /// Add hangar stacks for the active pilot: (kind, station, units).
    fn stock(app: &mut MimirApp, stacks: &[(i64, i64, i64)]) {
        let owner = pilot(app);
        let LoadState::Ready(old) = &app.state.pantry else {
            panic!("demo stock is loaded");
        };
        let mut items = old.items.clone();
        for (n, &(kind, station, quantity)) in stacks.iter().enumerate() {
            items.push(PantryItem {
                character_id: owner,
                item_id: 720_000_000 + items.len() as i64 + n as i64,
                type_id: kind,
                location_id: station,
                location_flag: "Hangar".into(),
                location_type: "station".into(),
                quantity,
                ..Default::default()
            });
        }
        let mut fresh = PantrySnapshot::new(items, Vec::new());
        fresh.observed = old.observed.clone();
        fresh.revisions = old.revisions.clone();
        app.state.pantry = LoadState::Ready(fresh);
    }

    fn bind_example(app: &mut MimirApp) {
        act(app, Action::Example);
        act(app, Action::Check);
        let checked = app.state.loss.checked.as_ref().expect("example parses");
        assert!(checked.binding.unambiguous(), "{:?}", checked.binding);
        act(app, Action::Bind);
        assert!(app.state.loss.bound.is_some());
    }

    fn edit(app: &mut MimirApp, change: impl FnOnce(&mut Bound)) {
        change(app.state.loss.bound.as_mut().expect("bound"));
        act(app, Action::SavePlan);
    }

    fn sheet(app: &mut MimirApp) -> Arc<Sheet> {
        app.drain_loss_replacement();
        app.state.loss.sheet.clone().expect("sheet")
    }

    fn row<'a>(sheet: &'a Sheet, name: &str) -> &'a Row {
        sheet.rows.iter().find(|row| row.name == name).expect(name)
    }

    fn recovered(app: &mut MimirApp, name: &str, recovery: Recovery) {
        edit(app, |record| {
            record.recovered.insert(name.to_string(), recovery);
        });
    }

    fn reports(app: &MimirApp) -> Vec<(i64, Vec<u8>, String)> {
        let db = app.state.loss.demo_db.as_ref().expect("demo store");
        let mut query = db
            .prepare(
                "SELECT report_id, CAST(evidence_at_generation AS BLOB), report_json
                 FROM aar_reports ORDER BY report_id",
            )
            .unwrap();
        let rows = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn loss_replacement_card_example_through_the_desk_nets_to_two() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 2)]);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        // Nothing confirmed recovered: two free spares, two to buy. The
        // two dropped guns are not assumed back.
        let plain = sheet(&mut app);
        assert_eq!(plain.stock_note, None);
        let guns = row(&plain, GUNS);
        assert_eq!((guns.destroyed, guns.dropped, guns.required), (2, 2, 4));
        assert!(guns.spares_counted);
        assert_eq!((guns.netting.spares, guns.netting.net_to_buy), (2, 2));
        // One recovered gun is already inside those two spares.
        recovered(
            &mut app,
            GUNS,
            Recovery {
                in_stock: 1,
                ..Default::default()
            },
        );
        let netted = sheet(&mut app);
        let guns = row(&netted, GUNS);
        assert_eq!(guns.netting.in_stock, 1);
        assert_eq!(guns.netting.net_to_buy, 2, "never subtracted twice");
        assert!(netted.multibuy.contains("200mm AutoCannon II x2"));
        // The demo hangar holds one Rifter there: the hull is covered.
        assert_eq!(row(&netted, "Rifter").netting.net_to_buy, 0);
        assert!(!netted.multibuy.contains("Rifter"));
    }

    #[test]
    fn loss_replacement_units_kept_elsewhere_count_until_the_hangar_is_read_again() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 1)]);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        let owner = pilot(&app);
        let seen = app.state.now_utc().timestamp() - 600;
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.observed.insert(owner, seen);
        }
        recovered(
            &mut app,
            GUNS,
            Recovery {
                apart: 1,
                apart_seen: Some(seen),
                ..Default::default()
            },
        );
        // One spare in the hangar and one kept elsewhere: two to buy.
        assert_eq!(row(&sheet(&mut app), GUNS).netting.net_to_buy, 2);
        // The hangar is read again and now shows two. The unit kept
        // elsewhere may be the second one, so it stops counting.
        stock(&mut app, &[(GUN, JITA, 1)]);
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.observed.insert(owner, seen + 60);
        }
        let reread = sheet(&mut app);
        let guns = row(&reread, GUNS);
        assert_eq!(guns.netting.spares, 2);
        assert!(guns.netting.apart_lapsed);
        assert_eq!(guns.netting.net_to_buy, 2, "three would be an under-buy");
    }

    #[test]
    fn loss_replacement_stale_or_revoked_hangar_coverage_counts_no_spares() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 2)]);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        let owner = pilot(&app);
        let now = app.state.now_utc().timestamp();
        let counted = sheet(&mut app);
        assert_eq!(row(&counted, GUNS).netting.net_to_buy, 2);

        let uncounted = |app: &mut MimirApp, why: &str| {
            let sheet = sheet(app);
            assert!(
                sheet.stock_note.is_some_and(|note| note.contains(why)),
                "{:?} for {why}",
                sheet.stock_note
            );
            for row in &sheet.rows {
                assert!(!row.spares_counted, "{}", row.name);
                assert_eq!(row.netting.spares, 0);
                assert_eq!(row.netting.net_to_buy, row.required, "{}", row.name);
            }
        };
        let record = |status: Status, expires: i64| Record {
            owner,
            source: Source::Assets,
            status,
            requested_at: now - 60,
            completed_at: now - 60,
            observed_at: Some(now - 60),
            expires_at: Some(expires),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        };
        // A complete, unexpired read vouches for the hangar.
        let key = (owner, Source::Assets);
        app.state
            .coverage
            .records
            .insert(key, record(Status::Complete, now + 120));
        assert_eq!(sheet(&mut app).stock_note, None);
        // Expired coverage.
        app.state
            .coverage
            .records
            .insert(key, record(Status::Complete, now - 1));
        uncounted(&mut app, "stale or revoked");
        // Revoked coverage.
        app.state
            .coverage
            .records
            .insert(key, record(Status::Revoked, now + 120));
        uncounted(&mut app, "stale or revoked");
        app.state.coverage.records.clear();

        // A hangar reading over a day old.
        let fresh = app.state.pantry.as_ready().unwrap().observed[&owner];
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.observed.insert(owner, now - 86_400);
        }
        uncounted(&mut app, "over a day old");
        // No reading at all.
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.observed.remove(&owner);
        }
        uncounted(&mut app, "not been read");
        // Assets permission withdrawn.
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.observed.insert(owner, fresh);
            stock.step_up_character_ids.push(owner);
        }
        uncounted(&mut app, "not shared their assets");
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.step_up_character_ids.clear();
        }
        // Reservations unknown.
        let ledger = app.state.station_ledger.take();
        uncounted(&mut app, "Reservations are not loaded");
        app.state.station_ledger = ledger;
        // No station chosen.
        edit(&mut app, |record| record.plan.staging = 0);
        uncounted(&mut app, "Choose where you will reship");
        edit(&mut app, |record| record.plan.staging = JITA);
        assert_eq!(sheet(&mut app).stock_note, None);

        // One part whose count is uncertain: that part alone.
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.station_stock.uncertain.insert((owner, GUN));
        }
        let partly = sheet(&mut app);
        assert_eq!(partly.stock_note, None);
        let guns = row(&partly, GUNS);
        assert!(!guns.spares_counted);
        assert_eq!(guns.netting.net_to_buy, 4);
        assert!(row(&partly, "Rifter").spares_counted);
    }

    #[test]
    fn loss_replacement_mismatched_kill_report_needs_explicit_confirmation() {
        for (from, to, part) in [
            ("Victim: Aria Voss", "Victim: Somebody Else", "pilot"),
            ("Destroyed: Rifter", "Destroyed: Punisher", "hull"),
            ("2026.11.28 10:01:36", "2026.11.28 14:30:00", "time"),
        ] {
            let mut app = desk();
            act(&mut app, Action::Example);
            assert!(
                app.state.loss.paste.contains(from),
                "{}",
                app.state.loss.paste
            );
            app.state.loss.paste = app.state.loss.paste.replace(from, to);
            act(&mut app, Action::Check);
            let binding = app.state.loss.checked.as_ref().unwrap().binding;
            assert!(!binding.unambiguous(), "{part}");
            // Asking to bind without the confirmation binds nothing.
            act(&mut app, Action::Bind);
            assert!(app.state.loss.bound.is_none(), "{part}");
            assert!(app
                .state
                .loss
                .demo_db
                .as_ref()
                .is_some_and(|db| { store::count(db, pilot(&app)).unwrap() == 0 }));
            assert!(app
                .state
                .loss
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("Confirm")));
            // The pilot's explicit yes binds it.
            app.state.loss.confirm = true;
            act(&mut app, Action::Bind);
            assert!(app.state.loss.bound.is_some(), "{part}");
            assert!(!app.state.loss.confirm);
        }
        // A fight with no fit attached cannot vouch for the hull.
        let mut app = desk();
        app.state.combat_aar.baseline_fit = None;
        act(&mut app, Action::Example);
        act(&mut app, Action::Check);
        assert!(!app
            .state
            .loss
            .checked
            .as_ref()
            .unwrap()
            .binding
            .unambiguous());
        act(&mut app, Action::Bind);
        assert!(app.state.loss.bound.is_none());
    }

    #[test]
    fn loss_replacement_confirmation_does_not_carry_to_an_edited_paste() {
        let mut app = desk();
        act(&mut app, Action::Example);
        app.state.loss.paste = app
            .state
            .loss
            .paste
            .replace("Victim: Aria Voss", "Victim: Somebody Else");
        act(&mut app, Action::Check);
        app.state.loss.confirm = true;
        // Checking again, as an edit forces, withdraws the confirmation.
        act(&mut app, Action::Check);
        assert!(!app.state.loss.confirm);
        act(&mut app, Action::Bind);
        assert!(app.state.loss.bound.is_none());
    }

    #[test]
    fn loss_replacement_abyssal_and_unquoted_items_are_flagged_and_never_priced_at_zero() {
        let mut app = desk();
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = AMARR);
        // Before any price is read, nothing has a price and nothing is
        // shown as costing nothing.
        let bare = sheet(&mut app);
        assert_eq!(bare.loss_value.priced, 0.0);
        assert!(!bare.loss_value.complete() && !bare.outlay.complete());
        for row in &bare.rows {
            assert!(matches!(row.lost_price, Price::None(_)), "{}", row.name);
        }
        act(&mut app, Action::Reprice);
        let priced = sheet(&mut app);
        let no_free_lunch = |price: Price| match price {
            Price::Full(cost) | Price::Part { cost, .. } => assert!(cost > 0.0),
            Price::None(_) => {}
        };
        for row in &priced.rows {
            no_free_lunch(row.lost_price);
            no_free_lunch(row.buy_price);
        }
        // The abyssal module: flagged, apart, out of the Multibuy list
        // and out of both totals.
        let web = row(&priced, "Abyssal Stasis Webifier");
        assert_eq!(web.block, Some(Unpriced::Abyssal));
        assert_eq!(web.buy_price, Price::None(Unpriced::Abyssal));
        assert_eq!(web.netting.net_to_buy, 1);
        assert!(!web.spares_counted);
        assert!(priced
            .unpriced
            .iter()
            .any(|(name, units, why)| name == "Abyssal Stasis Webifier"
                && *units == 1
                && *why == Unpriced::Abyssal));
        assert!(!priced.multibuy.contains("Abyssal"));
        assert!(priced.left_out >= 1);
        assert!(!priced.outlay.complete() && !priced.loss_value.complete());
        // The drones: two needed, one on sale. Priced for one, short one.
        let drones = row(&priced, "Warrior II");
        assert_eq!(
            drones.buy_price,
            Price::Part {
                units: 1,
                cost: 402_000.0
            }
        );
        assert!(priced
            .unpriced
            .iter()
            .any(|(name, units, why)| name == "Warrior II"
                && *units == 1
                && *why == Unpriced::Short));
        // Fully quoted lines add up exactly: four guns at the demo ask.
        assert_eq!(row(&priced, GUNS).buy_price, Price::Full(4.0 * 1_180_000.0));
        let expected: f64 = priced
            .rows
            .iter()
            .map(|row| match row.buy_price {
                Price::Full(cost) | Price::Part { cost, .. } if row.netting.net_to_buy > 0 => cost,
                _ => 0.0,
            })
            .sum();
        assert_eq!(priced.outlay.priced, expected);
        // The request says the same: a floor, with the gaps named.
        edit(&mut app, |record| {
            record.draft.checked = [Field::LossValue, Field::Outlay].into();
        });
        let text = sheet(&mut app).request.text.clone();
        assert!(text.contains("Loss value: at least"), "{text}");
        assert!(text.contains("Not priced: "), "{text}");
        assert!(text.contains("Abyssal Stasis Webifier x1"), "{text}");
    }

    #[test]
    fn loss_replacement_unrecognised_item_names_are_flagged_and_left_out() {
        let mut app = desk();
        act(&mut app, Action::Example);
        app.state.loss.paste = app.state.loss.paste.replace(
            "Damage Control II\n",
            "Damage Control II\nNot A Real Module, Qty: 3\n",
        );
        act(&mut app, Action::Check);
        act(&mut app, Action::Bind);
        act(&mut app, Action::Reprice);
        let sheet = sheet(&mut app);
        let odd = row(&sheet, "Not A Real Module");
        assert_eq!(odd.kind, None);
        assert_eq!(odd.block, Some(Unpriced::Unrecognised));
        assert_eq!(odd.netting.net_to_buy, 3);
        assert_eq!(odd.buy_price, Price::None(Unpriced::Unrecognised));
        assert!(!sheet.multibuy.contains("Not A Real Module"));
    }

    #[test]
    fn loss_replacement_double_import_and_repricing_duplicate_nothing() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 2)]);
        bind_example(&mut app);
        let frozen = reports(&app);
        assert_eq!(frozen.len(), 1);
        edit(&mut app, |record| {
            record.plan.staging = JITA;
            record.draft.checked = [Field::Hull, Field::Note].into();
            record.draft.note = "Lost on the gate".into();
        });
        act(&mut app, Action::SaveDraft);
        act(&mut app, Action::Hold);
        assert_eq!(sheet(&mut app).held, Held::Current);
        let draft = app.state.loss.bound.as_ref().unwrap().draft.clone();
        let ledger = app.state.station_ledger.clone().unwrap();
        assert_eq!(ledger.len(), 1);

        // Import the same kill report again, reprice twice, hold again,
        // close and reopen.
        for _ in 0..2 {
            act(&mut app, Action::Example);
            act(&mut app, Action::Check);
            act(&mut app, Action::Bind);
            act(&mut app, Action::Reprice);
            act(&mut app, Action::Reprice);
            act(&mut app, Action::Hold);
            app.state.loss.open = false;
            app.state.loss.fight = None;
            app.state.loss.bound = None;
            app.state.loss.open = true;
            app.drain_loss_replacement();
        }
        // The stored report is byte for byte what it was.
        assert_eq!(reports(&app), frozen);
        // One loss, one draft, one reservation.
        let db = app.state.loss.demo_db.as_ref().unwrap();
        assert_eq!(store::count(db, pilot(&app)).unwrap(), 1);
        let record = app.state.loss.bound.as_ref().unwrap();
        assert_eq!(record.draft, draft);
        assert_eq!(record.plan.staging, JITA);
        assert_eq!(app.state.station_ledger.clone().unwrap(), ledger);
        assert_eq!(sheet(&mut app).held, Held::Current);
    }

    #[test]
    fn loss_replacement_holding_spares_never_changes_what_must_be_bought() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 3), (GUN, AMARR, 5)]);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        let before = sheet(&mut app);
        assert_eq!(before.held, Held::No);
        assert_eq!(row(&before, GUNS).netting.net_to_buy, 1);
        act(&mut app, Action::Hold);
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("Spares held in Stockpile")
        );
        let after = sheet(&mut app);
        assert_eq!(after.held, Held::Current);
        let (was, is) = (row(&before, GUNS), row(&after, GUNS));
        assert_eq!(was.netting, is.netting);
        assert_eq!(before.multibuy, after.multibuy);
        // The hold is one Stockpile plan claiming the three local guns
        // and the local hull, and nothing from the other station.
        let ledger = app.state.station_ledger.clone().unwrap();
        assert_eq!(ledger.len(), 1);
        let owner = pilot(&app);
        let claims: Vec<_> = ledger[0]
            .claims
            .iter()
            .map(|(key, units)| (key.kind, key.station, *units))
            .collect();
        assert_eq!(claims, [(587, JITA, 1), (GUN, JITA, 3)]);
        assert_eq!(ledger[0].plan.pilot, owner);
        // Another plan sees those units as taken.
        assert_eq!(
            crate::pantry::readiness::free_spares(
                app.state.pantry.as_ready().unwrap(),
                &ledger,
                crate::pantry::indexer::StockKey {
                    kind: GUN,
                    owner,
                    station: JITA
                },
                None,
            ),
            Some(0)
        );
        // Moving the reship makes the hold out of date. Holding again
        // replaces it with one plan at the new station.
        edit(&mut app, |record| record.plan.staging = AMARR);
        assert_eq!(sheet(&mut app).held, Held::Outdated);
        act(&mut app, Action::Hold);
        let moved = app.state.station_ledger.clone().unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].plan.destination, AMARR);
        assert_eq!(moved[0].plan.number, ledger[0].plan.number);
        // A loss with spares held cannot be removed until they are freed.
        act(&mut app, Action::Forget);
        assert!(app.state.loss.bound.is_some());
        act(&mut app, Action::Release);
        assert!(app.state.station_ledger.clone().unwrap().is_empty());
        assert_eq!(sheet(&mut app).held, Held::No);
        act(&mut app, Action::Forget);
        assert!(app.state.loss.bound.is_none());
    }

    #[test]
    fn loss_replacement_a_plan_released_elsewhere_is_never_taken_over() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 3)]);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        act(&mut app, Action::Hold);
        let mine = app.state.station_ledger.clone().unwrap()[0].plan.clone();
        // Stockpile releases it and another plan takes the same number.
        let mut other = mine.clone();
        other.per_copy.insert(GUN, 1);
        app.state.station_ledger = Some(vec![crate::pantry::readiness::Reservation {
            plan: other.clone(),
            claims: Default::default(),
        }]);
        assert_eq!(sheet(&mut app).held, Held::No);
        act(&mut app, Action::Hold);
        let ledger = app.state.station_ledger.clone().unwrap();
        assert_eq!(ledger.len(), 2, "the other plan is still there");
        assert!(ledger.iter().any(|entry| entry.plan == other));
        assert!(ledger
            .iter()
            .any(|entry| entry.plan.number == mine.number + 1));
    }

    #[test]
    fn loss_replacement_reships_into_a_saved_variant() {
        use crate::esi::models::{CharacterFitting, FittingItem};
        let mut app = desk();
        let fit = CharacterFitting {
            name: "Kiting Rifter".into(),
            ship_type_id: 587,
            items: vec![
                FittingItem {
                    flag: "HiSlot0".into(),
                    quantity: 1,
                    type_id: GUN,
                },
                FittingItem {
                    flag: "LoSlot0".into(),
                    quantity: 1,
                    type_id: 519,
                },
                FittingItem {
                    flag: "Cargo".into(),
                    quantity: 3,
                    type_id: 2048,
                },
            ],
            ..Default::default()
        };
        app.state.variants.start(&fit, None, None, "embedded");
        app.state.variants.action = Some(crate::app::variants::Action::Save);
        app.drain_variants();
        bind_example(&mut app);
        app.drain_loss_replacement();
        act(&mut app, Action::Variants);
        let (id, _) = app.state.loss.variants.clone().unwrap()[0].clone();
        edit(&mut app, |record| record.plan.target = Target::Variant(id));
        let sheet = sheet(&mut app);
        // The variant decides what is needed. The loss still shows.
        let guns = row(&sheet, GUNS);
        assert_eq!((guns.required, guns.destroyed, guns.dropped), (1, 2, 2));
        assert_eq!(row(&sheet, "Gyrostabilizer II").required, 1);
        assert_eq!(row(&sheet, "Damage Control II").required, 3);
        assert_eq!(row(&sheet, "1MN Afterburner II").required, 0);
        assert!(row(&sheet, "Rifter").hull);
        assert!(sheet.multibuy.contains("Gyrostabilizer II x1"));
        assert!(!sheet.multibuy.contains("1MN Afterburner II"));
        // The frozen evidence did not move when the target changed.
        assert_eq!(reports(&app).len(), 1);
        // A variant that is gone falls back to the exact lost fit.
        app.state.variants.action = Some(crate::app::variants::Action::Delete(id));
        app.drain_variants();
        app.state.loss.variant = None;
        act(&mut app, Action::SavePlan);
        assert_eq!(
            app.state.loss.bound.as_ref().unwrap().plan.target,
            Target::Lost
        );
    }

    #[test]
    fn loss_replacement_request_holds_only_ticked_fields_and_consent_is_for_one_text() {
        let mut app = desk();
        bind_example(&mut app);
        // Nothing ticked: nothing to read, nothing to consent to.
        let empty = sheet(&mut app);
        assert_eq!(empty.request.text, "");
        app.state.loss.consent = Some(empty.request_key);
        assert!(!app.state.loss.consented(&empty));
        edit(&mut app, |record| {
            record.draft.checked = [Field::Hull].into();
            record.draft.note = "Private canary note".into();
            record.draft.insurance = "Private canary cover".into();
        });
        let hull_only = sheet(&mut app);
        assert_eq!(
            hull_only.request.text,
            "Ship replacement request\nShip lost: Rifter"
        );
        app.state.loss.consent = Some(hull_only.request_key);
        assert!(app.state.loss.consented(&hull_only));
        // Ticking one more field makes a different text: the consent
        // given to the old one does not cover it.
        edit(&mut app, |record| {
            record.draft.checked.insert(Field::Pilot);
        });
        let wider = sheet(&mut app);
        assert_ne!(wider.request_key, hull_only.request_key);
        assert!(!app.state.loss.consented(&wider));
        assert!(!wider.request.text.contains("canary"));
    }

    #[test]
    fn loss_replacement_request_and_logs_carry_no_private_canary() {
        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Capture;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }
        let captured = Arc::new(Mutex::new(Vec::new()));
        // With a single subscriber alive, `tracing` decides whether a
        // log line is on from the thread that reaches it first. Another
        // test thread, which has no subscriber, would switch lines off
        // for this one. A second live subscriber makes it ask them all.
        let _keeps_lines_on = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(std::io::sink)
                .finish(),
        );
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(Capture(captured.clone()))
            .finish();
        let (text, removed, roster) = tracing::subscriber::with_default(subscriber, || {
            let mut app = desk();
            stock(&mut app, &[(GUN, JITA, 2)]);
            act(&mut app, Action::Example);
            // The involved parties and the corporation line are pasted
            // too. None of it may be kept, shown in the request or logged.
            app.state.loss.paste = app
                .state
                .loss
                .paste
                .replace("Example Attacker", "Canary Attacker")
                .replace("Example Corporation", "Canary Corporation");
            act(&mut app, Action::Check);
            act(&mut app, Action::Bind);
            edit(&mut app, |record| {
                record.plan.staging = JITA;
                record.draft.checked = Field::ALL.into_iter().collect();
                record.draft.insurance = "see https://canary.invalid/kill/987654321/".into();
                record.draft.note = "alt Marcus Hale scooped; id 90000001 at 60003760\n\
                    [ 2026.11.28 10:00:02 ] (combat) 300 from Canary Gamelog Line\n\
                    [ 2026.11.28 10:00:05 ] Canary Chat > canary chatlog line\n\
                    /Users/canary/Documents/EVE/logs/Gamelogs/20261128.txt\n\
                    eyJhbGciOiJSUzI1NiJ9.canarytokenpayload0123456789.sig"
                    .into();
            });
            act(&mut app, Action::SaveDraft);
            act(&mut app, Action::Reprice);
            act(&mut app, Action::Hold);
            let sheet = sheet(&mut app);
            let roster: Vec<String> = app
                .state
                .characters
                .iter()
                .map(|pilot| pilot.name.clone())
                .collect();
            (sheet.request.text.clone(), sheet.request.removed, roster)
        });
        let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let mine: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("loss_replacement"))
            .collect();
        for step in [
            "kill report read",
            "loss bound to the selected fight",
            "saved reimbursement draft",
            "loss price refresh requested",
            "spares held",
        ] {
            assert!(
                mine.iter().any(|line| line.contains(step)),
                "{step}:\n{logs}"
            );
        }
        // The request names the pilot who lost the ship and nobody else.
        assert!(text.contains("Pilot: Aria Voss"), "{text}");
        assert!(roster.len() > 1);
        for name in roster.iter().filter(|name| *name != "Aria Voss") {
            assert!(!text.contains(name.as_str()), "{name} in the request");
        }
        for canary in [
            "Canary",
            "canary",
            "://",
            "90000001",
            "60003760",
            "987654321",
            "/Users",
            "Gamelogs",
            "(combat)",
            "eyJ",
        ] {
            assert!(!text.contains(canary), "{canary} in the request:\n{text}");
        }
        assert!(text.contains(REMOVED) && removed >= 7, "{removed}\n{text}");
        // Nothing pasted or typed reaches any log line of the app.
        for canary in ["Canary", "canary", "987654321", "/Users", "eyJ", "://"] {
            assert!(!logs.contains(canary), "{canary} in the logs:\n{logs}");
        }
        // The loss replacement lines name no pilot, item, place or id.
        for canary in [
            "Aria",
            "Voss",
            "Marcus",
            "AutoCannon",
            "Rifter",
            "Tama",
            "Jita",
            "90000001",
            "60003760",
        ] {
            for line in &mine {
                assert!(!line.contains(canary), "{canary} in the logs: {line}");
            }
        }
    }

    #[test]
    fn loss_replacement_demo_keeps_everything_in_memory_and_fences_pilots() {
        let mut app = desk();
        bind_example(&mut app);
        assert!(app.backends.is_none(), "demo has no live database");
        assert!(app.basket_client.is_none(), "demo starts no market client");
        let db = app.state.loss.demo_db.as_ref().unwrap();
        assert!(db.path().is_none_or(str::is_empty), "in memory only");
        let owner = pilot(&app);
        let other = app
            .state
            .characters
            .iter()
            .find(|c| c.character_id != owner)
            .unwrap()
            .character_id;
        // Another pilot sees none of it.
        app.state.loss.paste = "left behind".into();
        app.state.set_active_character(other);
        let desk = &app.state.loss;
        assert!(!desk.open && desk.bound.is_none() && desk.sheet.is_none());
        assert!(desk.paste.is_empty() && desk.fight.is_none() && desk.consent.is_none());
        app.state.loss.open = true;
        crate::ui::combat_aar::rebuild_encounters(&mut app.state);
        app.drain_loss_replacement();
        assert!(app.state.loss.bound.is_none());
        // The first pilot finds their record again.
        app.state.set_active_character(owner);
        app.state.loss.open = true;
        crate::ui::combat_aar::rebuild_encounters(&mut app.state);
        app.drain_loss_replacement();
        assert!(app.state.loss.bound.is_some());
        // A pilot removed from the roster takes their records along.
        app.state.remove_character(owner);
        let db = app.state.loss.demo_db.as_ref().unwrap();
        assert_eq!(store::count(db, owner).unwrap(), 0);
        assert!(app.state.loss.bound.is_none());
        // Leaving demo drops the store itself.
        app.state.reset_for_mode_switch();
        assert!(app.state.loss.demo_db.is_none() && !app.state.loss.open);
    }

    #[test]
    fn loss_replacement_demo_never_uses_a_live_database_it_is_handed() {
        let mut app = desk();
        let live = crate::storage::db::open_in_memory().unwrap();
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        for action in [Action::Example, Action::Check, Action::Bind] {
            app.state.loss.actions.push(action);
            loss_replacement::drain(&mut app.state, &world, Some(&live));
        }
        assert!(app.state.loss.bound.is_some());
        let rows: i64 = live
            .query_row("SELECT COUNT(*) FROM aar_reports", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "nothing reached the database that was passed in");
    }

    #[test]
    fn loss_replacement_live_hold_is_one_reservation_and_none_if_the_loss_cannot_be_saved() {
        use crate::storage::repositories::station_reservations;
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 2)]);
        let owner = pilot(&app);
        // The same roster and stock, treated as live: the stock is
        // written to a database and read back, as a refresh would, with
        // the assets permission and a complete coverage record.
        use crate::storage::repositories as repo;
        app.state.demo = false;
        let now = app.state.now_utc().timestamp();
        let live = crate::storage::db::open_in_memory().unwrap();
        live.execute("INSERT INTO characters(character_id) VALUES (?1)", [owner])
            .unwrap();
        repo::set_token_meta(
            &live,
            &repo::TokenMetaRow {
                character_id: owner,
                scopes: crate::pantry::indexer::ASSETS_SCOPE.into(),
                expires_at: 0,
            },
        )
        .unwrap();
        let rows: Vec<_> = app
            .state
            .pantry
            .as_ready()
            .unwrap()
            .items
            .iter()
            .filter(|item| item.character_id == owner)
            .map(PantryItem::to_row)
            .collect();
        repo::replace_character_assets(&live, owner, &rows).unwrap();
        app.state.pantry = LoadState::Ready(
            crate::pantry::read_snapshot(&live, &[(owner, "Aria Voss".into())]).unwrap(),
        );
        app.state.coverage.records.insert(
            (owner, Source::Assets),
            Record {
                owner,
                source: Source::Assets,
                status: Status::Complete,
                requested_at: now - 60,
                completed_at: now - 60,
                observed_at: Some(now - 60),
                expires_at: Some(now + 3_600),
                retry_at: None,
                etag: None,
                pages: 1,
                expected: Some(1),
                count: 1,
            },
        );
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        let run = |state: &mut crate::app::state::AppState, action: Action| {
            state.loss.actions.push(action);
            loss_replacement::drain(state, &world, Some(&live));
        };
        app.state.loss.paste = "2026.11.28 10:01:36\nVictim: Aria Voss\nDestroyed: Rifter\n\
            Destroyed items:\n200mm AutoCannon II\n200mm AutoCannon II\n"
            .into();
        run(&mut app.state, Action::Check);
        run(&mut app.state, Action::Bind);
        app.state.loss.bound.as_mut().unwrap().plan.staging = JITA;
        run(&mut app.state, Action::SavePlan);
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().stock_note, None);

        // The loss row is gone, so the hold cannot be written down. No
        // reservation is made that the loss would not know about.
        let report = app.state.loss.bound.as_ref().unwrap().report_id;
        let kept: (String, String) = live
            .query_row(
                "SELECT loss_json, plan_json FROM aar_loss_replacements WHERE report_id = ?1",
                [report],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        live.execute("DELETE FROM aar_loss_replacements", [])
            .unwrap();
        run(&mut app.state, Action::Hold);
        assert!(station_reservations(&live).unwrap().is_empty());
        assert_eq!(app.state.loss.bound.as_ref().unwrap().plan.held, None);
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().held, Held::No);

        // With the row back, holding any number of times is one plan.
        live.execute(
            "INSERT INTO aar_loss_replacements(report_id, character_id, loss_json, plan_json)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![report, owner, kept.0, kept.1],
        )
        .unwrap();
        for _ in 0..3 {
            run(&mut app.state, Action::Hold);
            run(&mut app.state, Action::Reprice);
            app.state.loss.requested = false;
        }
        let ledger = station_reservations(&live).unwrap();
        assert_eq!(ledger.len(), 1, "{ledger:?}");
        assert_eq!(app.state.station_ledger.as_ref(), Some(&ledger));
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().held, Held::Current);
        // The stored plan names that reservation, so a restart finds it.
        let stored = store::load(&live, owner, app.state.loss.fight.as_deref().unwrap())
            .unwrap()
            .unwrap();
        let plan: crate::app::loss_replacement::Plan =
            serde_json::from_str(&stored.plan_json).unwrap();
        assert_eq!(plan.held.as_ref(), Some(&ledger[0].plan));
        run(&mut app.state, Action::Release);
        assert!(station_reservations(&live).unwrap().is_empty());
    }

    #[test]
    fn loss_replacement_live_store_is_opened_only_when_something_changes() {
        let mut app = desk();
        let owner = pilot(&app);
        // The same roster, treated as live for the storage path.
        app.state.demo = false;
        let live = crate::storage::db::open_in_memory().unwrap();
        live.execute("INSERT INTO characters(character_id) VALUES (?1)", [owner])
            .unwrap();
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        // With no database to hand, a request waits and says so.
        app.state.loss.actions.push(Action::Check);
        loss_replacement::drain(&mut app.state, &world, None);
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("Storage busy. Try again.")
        );
        assert_eq!(app.state.loss.actions, [Action::Check]);
        app.state.loss.actions.clear();
        app.state.loss.paste = "2026.11.28 10:01:36\nVictim: Aria Voss\nDestroyed: Rifter\n\
            Destroyed items:\nDamage Control II\n"
            .into();
        for action in [Action::Check, Action::Bind] {
            app.state.loss.actions.push(action);
            loss_replacement::drain(&mut app.state, &world, Some(&live));
        }
        assert!(app.state.loss.bound.is_some());
        assert_eq!(store::count(&live, owner).unwrap(), 1);
        assert!(
            app.state.loss.demo_db.is_none(),
            "live opens no memory store"
        );
        // A frame that only redraws needs no database at all.
        assert!(!loss_replacement::wants_store(&app.state));
        app.state.loss.notice = None;
        loss_replacement::drain(&mut app.state, &world, None);
        assert_eq!(app.state.loss.notice, None);
        assert!(app.state.loss.sheet.is_some());
        // Live prices are asked of the shell, never invented.
        app.state.loss.actions.push(Action::Reprice);
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert!(app.state.loss.requested && app.state.loss.quotes.is_none());
    }
}
