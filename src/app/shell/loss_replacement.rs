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
        // The variant library's own upkeep runs after this one. A save
        // or delete it is about to carry out means the desk's copy of
        // the library is out of date.
        loss_replacement::watch_library(&mut self.state);
        if loss_replacement::idle(&self.state) {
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
    use crate::combat_aar::loss_replacement::{
        Field, Price, Recovery, Seen, Unpriced, Unsafe, REMOVED, UNKNOWN_ITEM,
    };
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
        app.state.loss.open_for_selected();
        // One frame, so the desk has seen the selected fight.
        app.drain_loss_replacement();
        app
    }

    fn act(app: &mut MimirApp, action: Action) {
        app.state.ask_loss(action);
        app.drain_loss_replacement();
    }

    /// The same roster treated as live, with a fresh desk that still
    /// knows which fight the comparison fit was attached under.
    fn go_live(app: &mut MimirApp) {
        let fit = app.state.loss.baseline_fight.clone();
        assert!(fit.is_some(), "the demo fit belongs to the demo fight");
        app.state.demo = false;
        app.state.loss = Default::default();
        app.state.loss.open = true;
        app.state.loss.baseline_fight = fit;
    }

    /// A hangar reading: revision and time.
    fn seen(revision: i64, observed: i64) -> Option<Seen> {
        Some(Seen {
            revision: Some(revision),
            observed,
        })
    }

    /// Give the active pilot's hangar reading a revision and a time.
    fn read_hangar(app: &mut MimirApp, revision: i64, observed: i64) {
        let owner = pilot(app);
        if let LoadState::Ready(stock) = &mut app.state.pantry {
            stock.revisions.insert(owner, revision);
            stock.observed.insert(owner, observed);
        }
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
        let at = app.state.now_utc().timestamp() - 600;
        read_hangar(&mut app, 7, at);
        recovered(
            &mut app,
            GUNS,
            Recovery {
                apart: 1,
                apart_seen: seen(7, at),
                ..Default::default()
            },
        );
        // One spare in the hangar and one kept elsewhere: two to buy.
        assert_eq!(row(&sheet(&mut app), GUNS).netting.net_to_buy, 2);
        // The hangar is read again and now shows two. The unit kept
        // elsewhere may be the second one, so it stops counting.
        stock(&mut app, &[(GUN, JITA, 1)]);
        read_hangar(&mut app, 8, at + 60);
        let reread = sheet(&mut app);
        let guns = row(&reread, GUNS);
        assert_eq!(guns.netting.spares, 2);
        assert!(guns.netting.apart_lapsed);
        assert_eq!(guns.netting.net_to_buy, 2, "three would be an under-buy");
    }

    /// #697 review: a hangar read twice within one second has the same
    /// time and a new revision. The confirmation belongs to the old one.
    #[test]
    fn loss_replacement_same_second_hangar_revision_voids_units_kept_elsewhere() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 1)]);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        let at = app.state.now_utc().timestamp() - 600;
        read_hangar(&mut app, 7, at);
        let confirmed = sheet(&mut app).seen;
        assert_eq!(confirmed, seen(7, at));
        recovered(
            &mut app,
            GUNS,
            Recovery {
                apart: 1,
                apart_seen: confirmed,
                ..Default::default()
            },
        );
        let before = sheet(&mut app);
        assert!(!row(&before, GUNS).netting.apart_lapsed);
        assert_eq!(row(&before, GUNS).netting.net_to_buy, 2);
        // The recovered gun is moved into the hangar and the hangar is
        // read again in the same second: two spares, four needed.
        stock(&mut app, &[(GUN, JITA, 1)]);
        read_hangar(&mut app, 8, at);
        let after = sheet(&mut app);
        let guns = row(&after, GUNS);
        assert_eq!((guns.required, guns.netting.spares), (4, 2));
        assert!(guns.netting.apart_lapsed, "the old confirmation is void");
        assert_eq!(guns.netting.net_to_buy, 2, "one would be an under-buy");
        assert!(after.multibuy.contains("200mm AutoCannon II x2"));
        assert_ne!(after.basis, before.basis, "the sheet is a new one");
        // A confirmation stored with a time and no revision is void too.
        recovered(
            &mut app,
            GUNS,
            Recovery {
                apart: 1,
                apart_seen: Some(Seen {
                    revision: None,
                    observed: at,
                }),
                ..Default::default()
            },
        );
        assert_eq!(row(&sheet(&mut app), GUNS).netting.net_to_buy, 2);
        // Counted again against the reading in use, it counts.
        recovered(
            &mut app,
            GUNS,
            Recovery {
                apart: 1,
                apart_seen: seen(8, at),
                ..Default::default()
            },
        );
        assert_eq!(row(&sheet(&mut app), GUNS).netting.net_to_buy, 1);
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
        // The request says the same: a floor and how many items it
        // leaves out. It never says which.
        edit(&mut app, |record| {
            record.draft.checked = [Field::LossValue, Field::Outlay].into();
        });
        act(&mut app, Action::SaveDraft);
        let text = sheet(&mut app).request.text.clone();
        assert!(text.contains("Loss value: at least"), "{text}");
        assert!(text.contains("not priced"), "{text}");
        assert!(
            !text.contains("Abyssal") && !text.contains("Warrior"),
            "{text}"
        );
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
        let (id, _) = app.state.loss.variants.clone().unwrap()[0].clone();
        edit(&mut app, |record| {
            record.plan.target = Target::Variant(id);
            record.plan.staging = JITA;
        });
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
        // No timestamps: their digits would now and then spell one of
        // the numbers looked for below.
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer(Capture(captured.clone()))
            .finish();
        let (text, refused, roster) = tracing::subscriber::with_default(subscriber, || {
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
                .replace("Example Corporation", "Canary Corporation")
                // Labels that read as identifiers (#697 review).
                .replace(
                    "Damage Control II\n",
                    "Damage Control II\n#4770\nItem 4770, Qty: 2\n",
                );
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
            (sheet.request.text.clone(), sheet.refused.clone(), roster)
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
        // Both typed lines hold something private. Neither is in the
        // request, not even in part.
        let fields: Vec<Field> = refused.iter().map(|refused| refused.0).collect();
        assert_eq!(fields, [Field::Insurance, Field::Note]);
        assert!(
            !text.contains("Insurance") && !text.contains("Note"),
            "{text}"
        );
        assert!(!text.contains(REMOVED), "{text}");
        // Nothing pasted or typed reaches any log line of the app.
        for canary in ["Canary", "canary", "987654321", "/Users", "eyJ", "://"] {
            assert!(!logs.contains(canary), "{canary} in the logs:\n{logs}");
        }
        // The identifier-shaped labels are in the request as a safe
        // label, and in no log line of the app.
        assert!(text.contains("- Unknown Item x3 (destroyed)"), "{text}");
        assert!(!text.contains("4770"), "{text}");
        assert!(
            !logs.contains("4770"),
            "an identifier-shaped label was logged"
        );
        // The loss replacement lines name no pilot, item, place or id.
        for canary in [
            "Unknown Item",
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
            app.state.ask_loss(action);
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
        let live = live_store(&mut app);
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        let run = |state: &mut crate::app::state::AppState, action: Action| {
            state.ask_loss(action);
            loss_replacement::drain(state, &world, Some(&live));
        };
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        app.state.loss.paste = "2026.11.28 10:01:36\nVictim: Aria Voss\nDestroyed: Rifter\n\
            Destroyed items:\n200mm AutoCannon II\n200mm AutoCannon II\n"
            .into();
        run(&mut app.state, Action::Check);
        run(&mut app.state, Action::Bind);
        app.state.loss.bound.as_mut().unwrap().plan.staging = JITA;
        run(&mut app.state, Action::SavePlan);
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().stock_note, None);

        // The loss row is gone, so nothing can say the loss owns the
        // hold. The reservation is undone with it: one transaction.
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
        assert_eq!(app.state.loss.bound.as_ref().unwrap().hold, None);
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().held, Held::No);
        let links: i64 = live
            .query_row("SELECT COUNT(*) FROM aar_loss_holds", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);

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
        // Storage says which plan this loss owns, so a restart finds it.
        let stored = store::load(&live, owner, app.state.loss.fight.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(stored.held, Some(ledger[0].plan.number));
        run(&mut app.state, Action::Release);
        assert!(station_reservations(&live).unwrap().is_empty());
        assert_eq!(app.state.loss.bound.as_ref().unwrap().hold, None);
    }

    #[test]
    fn loss_replacement_live_store_is_opened_only_when_something_changes() {
        let mut app = desk();
        let owner = pilot(&app);
        // The same roster, treated as live for the storage path.
        go_live(&mut app);
        let live = crate::storage::db::open_in_memory().unwrap();
        live.execute("INSERT INTO characters(character_id) VALUES (?1)", [owner])
            .unwrap();
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        // With no database to hand, a request waits and says so.
        loss_replacement::drain(&mut app.state, &world, None);
        app.state.ask_loss(Action::Check);
        loss_replacement::drain(&mut app.state, &world, None);
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("Storage busy. Try again.")
        );
        let waiting: Vec<Action> = app.state.loss.actions.iter().map(|q| q.action).collect();
        assert_eq!(waiting, [Action::Check]);
        app.state.loss.actions.clear();
        app.state.loss.paste = "2026.11.28 10:01:36\nVictim: Aria Voss\nDestroyed: Rifter\n\
            Destroyed items:\nDamage Control II\n"
            .into();
        for action in [Action::Check, Action::Bind] {
            app.state.ask_loss(action);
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
        // With no loss on the desk, a fight that moved in the log has to
        // be looked up, and the shell is told before the frame runs.
        app.state.loss.open_for_selected();
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert!(app.state.loss.bound.is_some(), "found again by its fight");
        app.state.ask_loss(Action::Forget);
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert!(!loss_replacement::wants_store(&app.state));
        evict(&mut app.state);
        assert!(loss_replacement::wants_store(&app.state));
        app.state.loss.notice = None;
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert_eq!(app.state.loss.notice, None);
        assert!(!loss_replacement::wants_store(&app.state));
        app.state.loss.paste = PASTE.into();
        for action in [Action::Check, Action::Bind] {
            app.state.ask_loss(action);
            loss_replacement::drain(&mut app.state, &world, Some(&live));
        }
        if app.state.loss.bound.is_none() {
            // The fit was attached under the fight's earlier key.
            app.state.loss.confirm = true;
            app.state.ask_loss(Action::Bind);
            loss_replacement::drain(&mut app.state, &world, Some(&live));
        }
        assert!(app.state.loss.bound.is_some());
        // Live prices are asked of the shell, never invented.
        app.state.ask_loss(Action::Reprice);
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert!(app.state.loss.requested && app.state.loss.quotes.is_none());
    }

    // -----------------------------------------------------------------
    // #697 review repair
    // -----------------------------------------------------------------

    const PASTE: &str = "2026.11.28 10:01:36\nVictim: Aria Voss\nDestroyed: Rifter\n\
        Destroyed items:\n200mm AutoCannon II\n200mm AutoCannon II\n";

    /// Every value of every column of every table, one per line.
    fn dump(db: &rusqlite::Connection) -> String {
        use rusqlite::types::ValueRef;
        let tables: Vec<String> = db
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(tables.iter().any(|table| table == "aar_loss_replacements"));
        let mut out = String::new();
        for table in tables {
            let mut query = db.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = query.column_count();
            let mut rows = query.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for column in 0..columns {
                    match row.get_ref(column).unwrap() {
                        ValueRef::Text(text) | ValueRef::Blob(text) => {
                            out.push_str(&String::from_utf8_lossy(text));
                        }
                        ValueRef::Integer(number) => out.push_str(&number.to_string()),
                        ValueRef::Real(number) => out.push_str(&number.to_string()),
                        ValueRef::Null => {}
                    }
                    out.push('\n');
                }
            }
        }
        out
    }

    /// The same roster and stock, treated as live: the stock is written
    /// to a database and read back, as a refresh would, with the assets
    /// permission and a complete coverage record.
    fn live_store(app: &mut MimirApp) -> rusqlite::Connection {
        use crate::storage::repositories as repo;
        let owner = pilot(app);
        go_live(app);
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
        app.state.station_ledger = Some(repo::station_reservations(&live).unwrap());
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
        live
    }

    /// The oldest event leaves the log, as it does when the hundredth
    /// newer one arrives. The selected fight has another key afterwards.
    fn shift_ring(app: &mut MimirApp) {
        evict(&mut app.state);
        app.drain_loss_replacement();
        assert!(app.state.loss.fight.is_some());
    }

    /// Drop the oldest log events until the selected fight has lost one
    /// of its own, and with it its key.
    fn evict(state: &mut crate::app::state::AppState) {
        let key = |state: &crate::app::state::AppState| {
            let report = &state.combat_aar;
            report
                .encounters
                .get(report.selected_encounter)
                .map(|encounter| encounter.stable_key())
        };
        let before = key(state);
        assert!(before.is_some());
        while key(state) == before {
            state.recent_log_events.remove(0);
            crate::ui::combat_aar::rebuild_encounters(state);
        }
        assert!(key(state).is_some(), "the fight is still in the log");
    }

    fn count(db: &rusqlite::Connection, table: &str) -> i64 {
        db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    /// Finding 1: an amount is a total and a count. Ticking it shares no
    /// item, ship or place.
    #[test]
    fn loss_replacement_amounts_alone_name_no_item_ship_or_place() {
        use crate::esi::models::{CharacterFitting, FittingItem};
        let mut app = desk();
        let fit = CharacterFitting {
            name: "Kiting Rifter".into(),
            ship_type_id: 587,
            items: vec![FittingItem {
                flag: "LoSlot0".into(),
                quantity: 1,
                type_id: 519,
            }],
            ..Default::default()
        };
        app.state.variants.start(&fit, None, None, "embedded");
        app.state.variants.action = Some(crate::app::variants::Action::Save);
        app.drain_variants();
        bind_example(&mut app);
        app.drain_loss_replacement();
        let (variant, _) = app.state.loss.variants.clone().unwrap()[0].clone();
        edit(&mut app, |record| {
            record.plan.staging = AMARR;
            record.draft.checked = [Field::LossValue, Field::Outlay].into();
        });
        act(&mut app, Action::SaveDraft);
        let amounts_only = |app: &mut MimirApp, stage: &str| {
            let sheet = sheet(app);
            let text = sheet.request.text.clone();
            assert_eq!(text.lines().count(), 3, "{stage}: {text}");
            assert!(text.contains("Loss value: ") && text.contains("Replacement cost now: "));
            // No row of the sheet, no unpriced item, no ship, pilot,
            // station, system or trade hub.
            let mut names: Vec<String> = sheet.rows.iter().map(|row| row.name.clone()).collect();
            names.extend(sheet.unpriced.iter().map(|gap| gap.0.clone()));
            names.extend(
                [
                    "Rifter",
                    "Aria",
                    "Tama",
                    "Amarr",
                    "Jita",
                    "Abyssal",
                    "Warrior",
                    "AutoCannon",
                    "Gyrostabilizer",
                    "Kiting",
                    sheet.hub.system,
                    sheet.staging_name.as_str(),
                ]
                .map(String::from),
            );
            for name in &names {
                assert!(!text.contains(name.as_str()), "{stage}: {name} in\n{text}");
            }
            assert_eq!(sheet.request.removed, 0, "{stage}");
            text
        };
        // Before any price is read.
        let unquoted = amounts_only(&mut app, "before quotes");
        assert!(unquoted.contains("Loss value: not priced"), "{unquoted}");
        // Priced in part: one drone short, the abyssal module unpriced.
        act(&mut app, Action::Reprice);
        let partial = amounts_only(&mut app, "partial depth");
        assert!(
            partial.contains("Loss value: at least ") && partial.contains(" items not priced"),
            "{partial}"
        );
        assert!(!sheet(&mut app).unpriced.is_empty());
        // Reshipping into another fit.
        edit(&mut app, |record| {
            record.plan.target = Target::Variant(variant)
        });
        assert!(sheet(&mut app).target_note.is_some());
        act(&mut app, Action::Reprice);
        amounts_only(&mut app, "variant");
        // Each detail is its own tick.
        edit(&mut app, |record| {
            record.draft.checked = [Field::LossValue, Field::Hull].into();
        });
        act(&mut app, Action::SaveDraft);
        let text = sheet(&mut app).request.text.clone();
        assert!(
            text.contains("Ship lost: Rifter") && !text.contains("AutoCannon"),
            "{text}"
        );
    }

    /// Finding 3: nothing private reaches any column of the store, ticked
    /// or not, and a reopened loss shows none of it.
    #[test]
    fn loss_replacement_unsafe_text_reaches_no_column_of_the_store() {
        const CANARIES: [&str; 9] = [
            "Canary",
            "canary",
            "://",
            "eyJ",
            "/Users",
            "Gamelogs",
            "987654321",
            "(combat)",
            "hunter2",
        ];
        let unsafe_note = "[ 2026.11.28 10:00:02 ] (combat) 300 from Canary Gamelog Line\n\
            /Users/canary/Documents/EVE/logs/Gamelogs/20261128.txt\n\
            token \"eyJhbGciOiJSUzI1NiJ9.canarytokenpayload0123456789.sig\" password hunter2";
        for ticked in [true, false] {
            let mut app = desk();
            act(&mut app, Action::Example);
            app.state.loss.paste = app
                .state
                .loss
                .paste
                .replace("Example Attacker", "Canary Attacker")
                .replace("Example Corporation", "Canary Corporation");
            act(&mut app, Action::Check);
            act(&mut app, Action::Bind);
            assert!(app.state.loss.bound.is_some());
            edit(&mut app, |record| {
                record.plan.staging = JITA;
                record.draft.checked = if ticked {
                    Field::ALL.into_iter().collect()
                } else {
                    [Field::Hull].into()
                };
                record.draft.insurance = "see https://canary.invalid/kill/987654321/".into();
                record.draft.note = unsafe_note.into();
                // A recovery kept under a name that is no item name.
                record.recovered.insert(
                    "Canary https://canary.invalid/x".into(),
                    Recovery {
                        in_stock: 1,
                        ..Default::default()
                    },
                );
                record.recovered.insert(
                    GUNS.into(),
                    Recovery {
                        in_stock: 1,
                        ..Default::default()
                    },
                );
            });
            act(&mut app, Action::SaveDraft);
            act(&mut app, Action::Reprice);
            // The pilot is told, next to the editors, and sees no text.
            let shown = sheet(&mut app);
            let fields: Vec<Field> = shown.refused.iter().map(|refused| refused.0).collect();
            assert_eq!(fields, [Field::Insurance, Field::Note], "ticked={ticked}");
            assert_eq!(shown.refused[0].1, Unsafe::Link);
            for canary in CANARIES {
                assert!(
                    !shown.request.text.contains(canary),
                    "{canary} in the request"
                );
            }
            // The editors still hold what was typed, in memory only.
            let record = app.state.loss.bound.clone().unwrap();
            assert_eq!(record.draft.note, unsafe_note);
            // Every column of every table.
            let stored = dump(app.state.loss.demo_db.as_ref().unwrap());
            assert!(stored.contains(GUNS), "the store was read:\n{stored}");
            for canary in CANARIES {
                assert!(!stored.contains(canary), "{canary} in the store:\n{stored}");
            }
            // Reopened from the store, the unsafe lines are gone and the
            // rest is as it was.
            app.state.loss.open_for_selected();
            app.drain_loss_replacement();
            let reopened = app.state.loss.bound.clone().expect("found again");
            assert_eq!(reopened.report_id, record.report_id);
            assert_eq!(reopened.draft.checked, record.draft.checked);
            assert_eq!(
                (
                    reopened.draft.insurance.as_str(),
                    reopened.draft.note.as_str()
                ),
                ("", "")
            );
            assert_eq!(reopened.recovered.keys().collect::<Vec<_>>(), [GUNS]);
            assert_eq!(reopened.plan, record.plan);
            // A safe line is kept.
            edit(&mut app, |record| {
                record.draft.note = "Lost holding the gate".into()
            });
            act(&mut app, Action::SaveDraft);
            assert!(
                dump(app.state.loss.demo_db.as_ref().unwrap()).contains("Lost holding the gate")
            );
        }
        // The same path with the live database: nothing private in any
        // column, and the draft row was in fact written.
        let mut app = desk();
        let owner = pilot(&app);
        let live = live_store(&mut app);
        {
            let types = app.fitting_types.clone().unwrap();
            let world = World {
                names: &app.resolver,
                types: &types,
            };
            loss_replacement::drain(&mut app.state, &world, Some(&live));
            app.state.loss.paste = PASTE.into();
            for action in [Action::Check, Action::Bind] {
                app.state.ask_loss(action);
                loss_replacement::drain(&mut app.state, &world, Some(&live));
            }
            let record = app
                .state
                .loss
                .bound
                .as_mut()
                .expect("bound in the live store");
            record.draft.checked = Field::ALL.into_iter().collect();
            record.draft.insurance = "Platinum cover".into();
            record.draft.note = unsafe_note.into();
            record.recovered.insert(
                "Canary /Users/canary/Gamelogs".into(),
                Recovery {
                    in_stock: 1,
                    ..Default::default()
                },
            );
            for action in [Action::SavePlan, Action::SaveDraft] {
                app.state.ask_loss(action);
                loss_replacement::drain(&mut app.state, &world, Some(&live));
            }
        }
        let stored = dump(&live);
        assert!(stored.contains("Platinum cover"), "the draft was written");
        for canary in CANARIES {
            assert!(
                !stored.contains(canary),
                "{canary} in the live store:\n{stored}"
            );
        }
        let kept = store::list(&live, owner).unwrap();
        assert_eq!(kept.len(), 1);

        // A kill report that holds something private is never bound,
        // however it reached the desk.
        let mut app = desk();
        act(&mut app, Action::Example);
        act(&mut app, Action::Check);
        for forge in 0..3 {
            let mut checked = app.state.loss.checked.clone().unwrap();
            match forge {
                0 => checked.report.lines[0].name = "see https://canary.invalid/x".into(),
                1 => checked.report.system = Some("/Users/canary/Gamelogs".into()),
                _ => checked.report.lines[0].name = "#987654321".into(),
            }
            app.state.loss.checked = Some(checked);
            app.state.loss.confirm = true;
            let db = app.state.loss.demo_db.as_ref().unwrap();
            let before = db.total_changes();
            act(&mut app, Action::Bind);
            assert!(app.state.loss.bound.is_none(), "forge {forge}");
            let db = app.state.loss.demo_db.as_ref().unwrap();
            assert_eq!(db.total_changes(), before, "nothing was written");
            assert_eq!(count(db, "aar_reports"), 0);
        }
    }

    /// Finding 5: a label that reads as an identifier is never shown, and
    /// a variant part that is not known to be an item gets no name.
    #[test]
    fn loss_replacement_identifier_shaped_labels_show_as_unknown_item() {
        use crate::esi::models::{CharacterFitting, FittingItem};
        let mut app = desk();
        // A cached name that is not an item: a pilot, by the same kind
        // of number an item has.
        const NOT_AN_ITEM: i64 = 2_112_000_001;
        app.resolver
            .insert_with_category(NOT_AN_ITEM, "Canary Pilot".into(), "character".into());
        let fit = CharacterFitting {
            name: "Odd fit".into(),
            ship_type_id: 587,
            items: vec![
                FittingItem {
                    flag: "HiSlot0".into(),
                    quantity: 1,
                    type_id: GUN,
                },
                FittingItem {
                    flag: "Cargo".into(),
                    quantity: 2,
                    type_id: NOT_AN_ITEM,
                },
            ],
            ..Default::default()
        };
        app.state.variants.start(&fit, None, None, "embedded");
        app.state.variants.action = Some(crate::app::variants::Action::Save);
        app.drain_variants();
        act(&mut app, Action::Example);
        app.state.loss.paste = app.state.loss.paste.replace(
            "Damage Control II\n",
            "Damage Control II\n#2889\nItem 2889, Qty: 2\ntypeID 438\n1000 Aurum Token\n",
        );
        act(&mut app, Action::Check);
        let checked = app.state.loss.checked.clone().expect("it parses");
        assert!(checked.binding.unambiguous());
        act(&mut app, Action::Bind);
        edit(&mut app, |record| {
            record.plan.staging = JITA;
            record.draft.checked = Field::ALL.into_iter().collect();
        });
        act(&mut app, Action::SaveDraft);
        act(&mut app, Action::Reprice);
        let no_identifier = |sheet: &Sheet, stage: &str| {
            let mut shown: Vec<String> = sheet.rows.iter().map(|row| row.name.clone()).collect();
            shown.extend(sheet.unpriced.iter().map(|gap| gap.0.clone()));
            shown.push(sheet.request.text.clone());
            shown.push(sheet.multibuy.clone());
            for text in &shown {
                for canary in ["2889", "#", "typeID", "438", "Canary", "2112000001"] {
                    assert!(!text.contains(canary), "{stage}: {canary} in {text}");
                }
            }
        };
        let lost = sheet(&mut app);
        no_identifier(&lost, "lost fit");
        // Four units under one safe label, flagged and left out.
        let unknown = row(&lost, UNKNOWN_ITEM);
        assert_eq!((unknown.destroyed, unknown.kind), (4, None));
        assert_eq!(unknown.block, Some(Unpriced::Unrecognised));
        assert!(lost.request.text.contains("- Unknown Item x4 (destroyed)"));
        assert!(!lost.multibuy.contains(UNKNOWN_ITEM));
        // A real item whose name carries a number keeps its name.
        assert!(row(&lost, "1000 Aurum Token").kind.is_some());
        // The variant: its part that is not an item has no name, no
        // price, no stock and no Multibuy line.
        let (variant, _) = app.state.loss.variants.clone().unwrap()[0].clone();
        edit(&mut app, |record| {
            record.plan.target = Target::Variant(variant)
        });
        act(&mut app, Action::Reprice);
        let reship = sheet(&mut app);
        no_identifier(&reship, "variant");
        let part = row(&reship, UNKNOWN_ITEM);
        assert_eq!((part.required, part.kind), (2, None));
        assert_eq!(part.block, Some(Unpriced::Unrecognised));
        assert!(!part.spares_counted);
        assert_eq!(part.buy_price, Price::None(Unpriced::Unrecognised));
        assert!(reship.left_out >= 1);
        assert_eq!(reship.multibuy, "200mm AutoCannon II x1");
        assert!(!dump(app.state.loss.demo_db.as_ref().unwrap()).contains("2889\n#"));
    }

    /// Finding 6: evidence that contradicts itself is refused, a fit
    /// attached under another fight vouches for nothing, and nothing is
    /// written before the pilot confirms.
    #[test]
    fn loss_replacement_ambiguous_evidence_writes_nothing_before_confirmation() {
        let mut app = desk();
        act(&mut app, Action::Example);
        let example = app.state.loss.paste.clone();
        let writes = |app: &MimirApp| app.state.loss.demo_db.as_ref().unwrap().total_changes();
        let before = writes(&app);
        // Contradictory headers and two kill reports in one paste.
        for paste in [
            example.replace("Security: 0.3", "Victim: Marcus Hale"),
            example.replace("Security: 0.3", "Destroyed: Punisher"),
            example.replace("Security: 0.3", "2026.11.28 10:09:00"),
            format!("{example}\n{example}"),
        ] {
            app.state.loss.paste = paste;
            act(&mut app, Action::Check);
            assert!(app.state.loss.checked.is_none());
            assert!(app
                .state
                .loss
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("more than one kill report")));
            app.state.loss.confirm = true;
            act(&mut app, Action::Bind);
            assert!(app.state.loss.bound.is_none());
        }
        assert_eq!(writes(&app), before);
        // The comparison fit was attached while another fight was
        // selected. It says nothing about the ship flown in this one.
        app.state.loss.confirm = false;
        app.state.loss.baseline_fight = Some("another fight".into());
        app.state.loss.paste = example.clone();
        act(&mut app, Action::Check);
        let binding = app.state.loss.checked.as_ref().unwrap().binding;
        assert_eq!(
            binding.hull,
            crate::combat_aar::loss_replacement::Check::Unknown
        );
        assert!(!binding.unambiguous());
        act(&mut app, Action::Bind);
        assert!(app.state.loss.bound.is_none());
        assert_eq!(writes(&app), before, "not one write before confirmation");
        assert_eq!(
            count(app.state.loss.demo_db.as_ref().unwrap(), "aar_reports"),
            0
        );
        // A check that passed is judged again when the fit moves away.
        let own = app.state.loss.fight.clone();
        app.state.loss.baseline_fight = own;
        act(&mut app, Action::Check);
        assert!(app
            .state
            .loss
            .checked
            .as_ref()
            .unwrap()
            .binding
            .unambiguous());
        app.state.loss.baseline_fight = None;
        act(&mut app, Action::Bind);
        assert!(app.state.loss.bound.is_none());
        assert!(!app
            .state
            .loss
            .checked
            .as_ref()
            .unwrap()
            .binding
            .unambiguous());
        assert_eq!(writes(&app), before);
        // A yes given for one fight is not a yes for the next one.
        app.state.loss.confirm = true;
        shift_ring(&mut app);
        assert!(!app.state.loss.confirm && app.state.loss.checked.is_none());
        act(&mut app, Action::Bind);
        assert!(app.state.loss.bound.is_none());
        assert_eq!(writes(&app), before);
        // The pilot's explicit yes, for this fight, binds it.
        act(&mut app, Action::Example);
        act(&mut app, Action::Check);
        app.state.loss.confirm = true;
        act(&mut app, Action::Bind);
        assert!(app.state.loss.bound.is_some());
        assert_eq!(
            count(app.state.loss.demo_db.as_ref().unwrap(), "aar_reports"),
            1
        );
    }

    /// Finding 7: a stored loss is reached from storage after the fight
    /// left the log and after a restart, with the same evidence, one
    /// draft and one hold.
    #[test]
    fn loss_replacement_stored_loss_is_reopened_without_its_fight() {
        use crate::storage::repositories::station_reservations;
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 2)]);
        let owner = pilot(&app);
        let live = live_store(&mut app);
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        let run = |state: &mut crate::app::state::AppState, action: Action| {
            state.ask_loss(action);
            loss_replacement::drain(state, &world, Some(&live));
        };
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        app.state.loss.paste = PASTE.into();
        run(&mut app.state, Action::Check);
        run(&mut app.state, Action::Bind);
        {
            let record = app.state.loss.bound.as_mut().unwrap();
            record.plan.staging = JITA;
            record.draft.checked = [Field::Hull, Field::Note].into();
            record.draft.note = "Lost holding the gate".into();
        }
        run(&mut app.state, Action::SavePlan);
        run(&mut app.state, Action::SaveDraft);
        run(&mut app.state, Action::Hold);
        let kept = app.state.loss.bound.clone().unwrap();
        assert!(kept.hold.is_some());
        let ledger = station_reservations(&live).unwrap();
        assert_eq!(ledger.len(), 1);
        let evidence = |db: &rusqlite::Connection| -> Vec<(i64, Vec<u8>)> {
            db.prepare("SELECT report_id, CAST(evidence_at_generation AS BLOB) FROM aar_reports")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let frozen = evidence(&live);
        assert_eq!(frozen.len(), 1);
        let request = app.state.loss.sheet.as_ref().unwrap().request.text.clone();
        let reopened = |state: &crate::app::state::AppState, stage: &str| {
            assert_eq!(state.loss.bound.as_ref(), Some(&kept), "{stage}");
            let sheet = state.loss.sheet.as_ref().unwrap();
            assert_eq!(sheet.report_id, kept.report_id);
            assert_eq!(sheet.held, Held::Current, "{stage}");
            assert_eq!(sheet.request.text, request, "{stage}");
            assert_eq!(evidence(&live), frozen, "{stage}");
            assert_eq!(station_reservations(&live).unwrap(), ledger, "{stage}");
            assert_eq!(count(&live, "aar_loss_replacements"), 1, "{stage}");
            assert_eq!(count(&live, "aar_loss_holds"), 1, "{stage}");
            assert_eq!(count(&live, "station_plans"), 1, "{stage}");
        };

        // The log moves on and the fight gets another key. The desk
        // keeps the loss it holds.
        evict(&mut app.state);
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert_ne!(app.state.loss.fight.as_deref(), Some(kept.fight.as_str()));
        reopened(&app.state, "ring shifted");
        // Opened afresh for the shifted fight, there is no kill report
        // for it, and the stored loss is on the list.
        app.state.loss.open_for_selected();
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert!(app.state.loss.bound.is_none());
        let listed = app.state.loss.saved.clone().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].report_id, kept.report_id);
        assert_eq!(listed[0].label, "Rifter · 2026.11.28 10:01:36");
        run(&mut app.state, Action::Open(kept.report_id));
        reopened(&app.state, "opened from the list");

        // A restart: a new desk, an empty log, the same database.
        app.state.loss = Default::default();
        app.state.recent_log_events.clear();
        crate::ui::combat_aar::rebuild_encounters(&mut app.state);
        assert!(app.state.combat_aar.encounters.is_empty());
        app.state.loss.open_for_selected();
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        assert!(app.state.loss.bound.is_none() && app.state.loss.fight.is_none());
        assert_eq!(app.state.loss.saved.clone().unwrap(), listed);
        // With no fight there is nothing to bind to.
        app.state.ask_loss(Action::Check);
        assert!(app.state.loss.actions.is_empty());
        run(&mut app.state, Action::Open(kept.report_id));
        reopened(&app.state, "after a restart");
        // Repriced and held again: the same loss, draft and hold.
        run(&mut app.state, Action::Reprice);
        assert!(app.state.loss.requested);
        app.state.loss.requested = false;
        run(&mut app.state, Action::Hold);
        run(&mut app.state, Action::SaveDraft);
        run(&mut app.state, Action::SavePlan);
        reopened(&app.state, "repriced and held again");
        // Another pilot's list is empty, and the report cannot be opened
        // for them.
        assert!(store::list(&live, owner + 1).unwrap().is_empty());
        assert!(store::open(&live, owner + 1, kept.report_id)
            .unwrap()
            .is_none());
        // A loss that is gone says so.
        run(&mut app.state, Action::Open(kept.report_id + 40));
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("That loss is no longer on record.")
        );
        reopened(&app.state, "a missing loss changes nothing");
    }

    /// Finding 8: a request acts on the loss or fight it was made for,
    /// or on nothing.
    #[test]
    fn loss_replacement_requests_for_another_loss_or_fight_do_nothing() {
        use crate::app::loss_replacement::{Queued, Subject};
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 8)]);
        let owner = pilot(&app);
        bind_example(&mut app);
        edit(&mut app, |record| record.plan.staging = JITA);
        act(&mut app, Action::Hold);
        let first = app.state.loss.bound.clone().unwrap();
        // The log shifts. A second fight is bound and held.
        shift_ring(&mut app);
        app.state.loss.open_for_selected();
        app.drain_loss_replacement();
        assert!(app.state.loss.bound.is_none());
        act(&mut app, Action::Example);
        act(&mut app, Action::Check);
        app.state.loss.confirm = true;
        act(&mut app, Action::Bind);
        edit(&mut app, |record| record.plan.staging = JITA);
        act(&mut app, Action::Hold);
        let second = app.state.loss.bound.clone().unwrap();
        assert_ne!(second.report_id, first.report_id);
        assert_ne!(second.hold, first.hold);
        let ledger = app.state.station_ledger.clone().unwrap();
        assert_eq!(ledger.len(), 2);
        let untouched = |app: &MimirApp, stage: &str| {
            let db = app.state.loss.demo_db.as_ref().unwrap();
            assert_eq!(store::count(db, owner).unwrap(), 2, "{stage}");
            assert_eq!(count(db, "aar_loss_holds"), 2, "{stage}");
            assert_eq!(app.state.station_ledger.as_ref(), Some(&ledger), "{stage}");
            assert_eq!(app.state.loss.bound.as_ref(), Some(&second), "{stage}");
            assert!(!app.state.loss.requested, "{stage}");
            assert_eq!(
                app.state.loss.notice.as_deref(),
                Some("The fight or loss on screen changed. Nothing was done."),
                "{stage}"
            );
        };
        // Requests made while the first loss was on screen arrive now.
        for action in [
            Action::Forget,
            Action::Release,
            Action::Hold,
            Action::Reprice,
            Action::SavePlan,
            Action::SaveDraft,
        ] {
            app.state.loss.actions.push(Queued {
                action,
                pilot: owner,
                subject: Subject::Loss(first.report_id),
            });
            app.drain_loss_replacement();
            untouched(&app, &format!("{action:?} for the first loss"));
        }
        // A request another pilot made.
        app.state.loss.actions.push(Queued {
            action: Action::Forget,
            pilot: owner + 1,
            subject: Subject::Loss(second.report_id),
        });
        app.drain_loss_replacement();
        untouched(&app, "another pilot's request");
        // A request tied to a fight that is no longer the selected one.
        for action in [Action::Example, Action::Check, Action::Bind] {
            app.state.loss.actions.push(Queued {
                action,
                pilot: owner,
                subject: Subject::Fight(first.fight.clone()),
            });
            app.drain_loss_replacement();
            untouched(&app, &format!("{action:?} for the first fight"));
        }
        // One stale request in a batch does not stop the current ones,
        // and does not ride along with them.
        app.state.loss.actions.push(Queued {
            action: Action::Release,
            pilot: owner,
            subject: Subject::Loss(first.report_id),
        });
        app.state.ask_loss(Action::Reprice);
        app.drain_loss_replacement();
        assert!(app.state.loss.quotes.is_some(), "the current request ran");
        assert_eq!(app.state.station_ledger.as_ref(), Some(&ledger));
        // Bind asked under one fight, and the log shifts before it runs.
        app.state.loss.open_for_selected();
        shift_ring(&mut app);
        assert!(app.state.loss.bound.is_none());
        act(&mut app, Action::Example);
        act(&mut app, Action::Check);
        app.state.loss.confirm = true;
        app.state.ask_loss(Action::Bind);
        shift_ring(&mut app);
        assert!(app.state.loss.bound.is_none(), "nothing was bound");
        assert!(app.state.loss.actions.is_empty());
        let db = app.state.loss.demo_db.as_ref().unwrap();
        assert_eq!(store::count(db, owner).unwrap(), 2);
        // The first loss is opened from the list and acts on itself.
        act(&mut app, Action::Open(first.report_id));
        assert_eq!(app.state.loss.bound.as_ref(), Some(&first));
        assert_eq!(
            app.state.loss.sheet.as_ref().unwrap().report_id,
            first.report_id
        );
        act(&mut app, Action::Release);
        let left = app.state.station_ledger.clone().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(Some(left[0].plan.number), second.hold);
    }

    /// Finding 10: a loss releases the hold storage says it owns and no
    /// other, whatever number or recipe that hold has.
    #[test]
    fn loss_replacement_a_loss_never_releases_a_hold_it_does_not_own() {
        use crate::storage::repositories::{release_station_plan, station_reservations};
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 2)]);
        let owner = pilot(&app);
        let live = live_store(&mut app);
        let now = app.state.now_utc().timestamp();
        let types = app.fitting_types.clone().unwrap();
        let world = World {
            names: &app.resolver,
            types: &types,
        };
        let run = |state: &mut crate::app::state::AppState, action: Action| {
            state.ask_loss(action);
            loss_replacement::drain(state, &world, Some(&live));
        };
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        app.state.loss.paste = PASTE.into();
        run(&mut app.state, Action::Check);
        run(&mut app.state, Action::Bind);
        app.state.loss.bound.as_mut().unwrap().plan.staging = JITA;
        run(&mut app.state, Action::SavePlan);
        run(&mut app.state, Action::Hold);
        let a = app.state.loss.bound.as_ref().unwrap().report_id;
        let held_by_a = station_reservations(&live).unwrap();
        assert_eq!(held_by_a.len(), 1);
        let number = held_by_a[0].plan.number;
        assert_eq!(store::held(&live, owner, a).unwrap(), Some(number));
        // Loss B: the same ship and plan, bound to another fight.
        let stored = store::open(&live, owner, a).unwrap().unwrap();
        let b = store::bind(&live, owner, "another fight", "{}", &stored.loss_json, now)
            .unwrap()
            .report_id;
        store::save_plan(&live, owner, b, &stored.plan_json, "{}", now).unwrap();
        // Stockpile releases A's plan. B then holds, and gets the same
        // plan number and the same recipe.
        release_station_plan(&live, owner, number, &held_by_a).unwrap();
        assert_eq!(
            store::held(&live, owner, a).unwrap(),
            None,
            "the link went too"
        );
        app.state.station_ledger = Some(station_reservations(&live).unwrap());
        run(&mut app.state, Action::Open(b));
        run(&mut app.state, Action::Hold);
        let held_by_b = station_reservations(&live).unwrap();
        assert_eq!(held_by_b.len(), 1);
        assert_eq!(
            held_by_b[0].plan, held_by_a[0].plan,
            "same number, same recipe"
        );
        assert_eq!(store::held(&live, owner, b).unwrap(), Some(number));
        let b_intact = |stage: &str| {
            assert_eq!(station_reservations(&live).unwrap(), held_by_b, "{stage}");
            assert_eq!(
                store::held(&live, owner, b).unwrap(),
                Some(number),
                "{stage}"
            );
            assert_eq!(store::held(&live, owner, a).unwrap(), None, "{stage}");
        };
        // A sees no hold of its own and can release none.
        run(&mut app.state, Action::Open(a));
        assert_eq!(app.state.loss.bound.as_ref().unwrap().hold, None);
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().held, Held::No);
        run(&mut app.state, Action::Release);
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("Nothing is held for this loss.")
        );
        b_intact("A released nothing");
        // Even told that it owns that number, A releases nothing:
        // storage is asked, not the desk.
        app.state.loss.bound.as_mut().unwrap().hold = Some(number);
        run(&mut app.state, Action::Release);
        b_intact("a forged claim");
        // A holds again and fails, because the reservations it knows are
        // out of date. Nothing of the attempt stays behind.
        app.state.station_ledger = Some(Vec::new());
        run(&mut app.state, Action::Hold);
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("Stock or reservations changed. Review the plan again.")
        );
        b_intact("A failed to hold");
        assert_eq!(count(&live, "station_plans"), 1);
        // A cannot be removed along with B's hold either.
        run(&mut app.state, Action::Forget);
        assert!(app.state.loss.bound.is_none());
        assert_eq!(store::count(&live, owner).unwrap(), 1);
        assert_eq!(station_reservations(&live).unwrap(), held_by_b);
        assert_eq!(store::held(&live, owner, b).unwrap(), Some(number));
        // After a restart B still owns it, and releases it.
        app.state.loss = Default::default();
        app.state.loss.open = true;
        app.state.station_ledger = Some(station_reservations(&live).unwrap());
        loss_replacement::drain(&mut app.state, &world, Some(&live));
        run(&mut app.state, Action::Open(b));
        assert_eq!(app.state.loss.bound.as_ref().unwrap().hold, Some(number));
        assert_eq!(app.state.loss.sheet.as_ref().unwrap().held, Held::Current);
        run(&mut app.state, Action::Release);
        assert!(station_reservations(&live).unwrap().is_empty());
        assert_eq!(count(&live, "aar_loss_holds"), 0);
    }

    /// Finding 11: a roll belongs to one slot. The ordinary module beside
    /// it, and the one that was lost, price and net as usual.
    #[test]
    fn loss_replacement_one_rolled_slot_leaves_ordinary_modules_priced() {
        use crate::esi::models::{CharacterFitting, FittingItem};
        use crate::fitting::variants::Roll;
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 3)]);
        let gun = |flag: &str| FittingItem {
            flag: flag.into(),
            quantity: 1,
            type_id: GUN,
        };
        let fit = CharacterFitting {
            name: "Rolled Rifter".into(),
            ship_type_id: 587,
            items: vec![gun("HiSlot0"), gun("HiSlot1"), gun("HiSlot2")],
            ..Default::default()
        };
        app.state.variants.start(&fit, None, None, "embedded");
        let editor = app.state.variants.editor.as_mut().unwrap();
        editor.variant.slots.get_mut("HiSlot1").unwrap().roll = Some(Roll {
            attributes: Default::default(),
            public_item: false,
        });
        app.state.variants.action = Some(crate::app::variants::Action::Save);
        app.drain_variants();
        bind_example(&mut app);
        app.drain_loss_replacement();
        let (variant, _) = app.state.loss.variants.clone().unwrap()[0].clone();
        edit(&mut app, |record| {
            record.plan.target = Target::Variant(variant);
            record.plan.staging = AMARR;
        });
        act(&mut app, Action::Reprice);
        let priced = sheet(&mut app);
        // Two ordinary guns to buy, at the demo ask. The four that were
        // lost are priced as well.
        let plain = row(&priced, GUNS);
        assert_eq!((plain.required, plain.destroyed, plain.dropped), (2, 2, 2));
        assert_eq!(plain.block, None);
        assert_eq!(plain.netting.net_to_buy, 2);
        assert_eq!(plain.buy_price, Price::Full(2.0 * 1_180_000.0));
        assert_eq!(plain.lost_price, Price::Full(4.0 * 1_180_000.0));
        assert!(
            priced.multibuy.contains("200mm AutoCannon II x2"),
            "{}",
            priced.multibuy
        );
        // The one rolled gun is its own line, with no price and no
        // stand-in from the hangar or the market.
        let rolled = row(&priced, "200mm AutoCannon II (abyssal roll)");
        assert_eq!(
            (rolled.required, rolled.destroyed, rolled.dropped),
            (1, 0, 0)
        );
        assert_eq!(rolled.block, Some(Unpriced::Abyssal));
        assert_eq!(rolled.buy_price, Price::None(Unpriced::Abyssal));
        assert!(!rolled.spares_counted);
        assert_eq!(rolled.netting.net_to_buy, 1);
        let unpriced: Vec<&str> = priced.unpriced.iter().map(|gap| gap.0.as_str()).collect();
        assert!(unpriced.contains(&"200mm AutoCannon II (abyssal roll)"));
        assert!(!unpriced.contains(&GUNS), "{unpriced:?}");
        assert_eq!(priced.multibuy.matches("AutoCannon").count(), 1);
        // Where the pilot has three spare guns, the ordinary slots are
        // covered and held. The rolled one is still to find.
        edit(&mut app, |record| record.plan.staging = JITA);
        let covered = sheet(&mut app);
        let plain = row(&covered, GUNS);
        assert!(plain.spares_counted);
        assert_eq!((plain.netting.spares, plain.netting.net_to_buy), (3, 0));
        assert_eq!(
            row(&covered, "200mm AutoCannon II (abyssal roll)")
                .netting
                .net_to_buy,
            1
        );
        act(&mut app, Action::Hold);
        let ledger = app.state.station_ledger.clone().unwrap();
        assert_eq!(
            ledger[0].plan.per_copy.get(&GUN),
            Some(&2),
            "ordinary guns only"
        );
    }

    /// Finding 12: leaving cargo out changes what is bought, never what
    /// was lost.
    #[test]
    fn loss_replacement_leaving_cargo_out_keeps_the_loss_value() {
        use crate::esi::models::{CharacterFitting, FittingItem};
        const AMMO: &str = "Republic Fleet EMP S";
        let mut app = desk();
        let fit = CharacterFitting {
            name: "Kiting Rifter".into(),
            ship_type_id: 587,
            items: vec![
                FittingItem {
                    flag: "LoSlot0".into(),
                    quantity: 1,
                    type_id: 2048,
                },
                FittingItem {
                    flag: "Cargo".into(),
                    quantity: 3,
                    type_id: 2048,
                },
                FittingItem {
                    flag: "Cargo".into(),
                    quantity: 100,
                    type_id: 21898,
                },
            ],
            ..Default::default()
        };
        app.state.variants.start(&fit, None, None, "embedded");
        app.state.variants.action = Some(crate::app::variants::Action::Save);
        app.drain_variants();
        bind_example(&mut app);
        app.drain_loss_replacement();
        let (variant, _) = app.state.loss.variants.clone().unwrap()[0].clone();
        edit(&mut app, |record| record.plan.staging = AMARR);
        act(&mut app, Action::Reprice);
        for target in [Target::Lost, Target::Variant(variant)] {
            edit(&mut app, |record| {
                record.plan.target = target;
                record.plan.skip_cargo = false;
            });
            act(&mut app, Action::Reprice);
            let with = sheet(&mut app);
            edit(&mut app, |record| record.plan.skip_cargo = true);
            let without = sheet(&mut app);
            // What was lost, and what it was worth, did not move.
            assert_eq!(without.loss_value, with.loss_value, "{target:?}");
            assert!(with.loss_value.priced > 0.0);
            for (a, b) in with.rows.iter().zip(&without.rows) {
                assert_eq!(
                    (&a.name, a.destroyed, a.dropped, a.lost_price),
                    (&b.name, b.destroyed, b.dropped, b.lost_price),
                    "{target:?}"
                );
            }
            assert_eq!(with.rows.len(), without.rows.len());
            let ammo = (row(&with, AMMO), row(&without, AMMO));
            assert_eq!((ammo.0.destroyed, ammo.1.destroyed), (480, 480));
            // What is bought no longer includes the cargo.
            assert_eq!(ammo.1.required, 0, "{target:?}");
            assert!(!without.multibuy.contains(AMMO), "{target:?}");
            assert!(without.outlay.priced < with.outlay.priced, "{target:?}");
            match target {
                Target::Lost => {
                    assert_eq!(ammo.0.required, 480);
                    assert_eq!(row(&with, "Nanite Repair Paste").required, 12);
                    assert_eq!(row(&without, "Nanite Repair Paste").required, 0);
                    assert_eq!(row(&without, GUNS).required, 4, "fitted modules stay");
                }
                Target::Variant(_) => {
                    // One fitted and three in the variant's cargo.
                    assert_eq!(ammo.0.required, 100);
                    assert_eq!(row(&with, "Damage Control II").required, 4);
                    assert_eq!(row(&without, "Damage Control II").required, 1);
                }
            }
        }
    }

    /// Finding 13: the desk follows the variant library through an edit
    /// and a delete, with nothing cleared by hand.
    #[test]
    fn loss_replacement_follows_the_variant_library_through_edits_and_deletes() {
        use crate::app::variants::Action as Library;
        use crate::esi::models::{CharacterFitting, FittingItem};
        let mut app = desk();
        let fit = CharacterFitting {
            name: "Kiting Rifter".into(),
            ship_type_id: 587,
            items: vec![FittingItem {
                flag: "LoSlot0".into(),
                quantity: 1,
                type_id: 519,
            }],
            ..Default::default()
        };
        // One frame of the shell, in its own order.
        let frame = |app: &mut MimirApp| {
            app.drain_loss_replacement();
            app.drain_variants();
        };
        bind_example(&mut app);
        frame(&mut app);
        assert_eq!(app.state.loss.variants.as_deref(), Some(&[][..]));
        // A variant saved while the desk is open shows up.
        app.state.variants.start(&fit, None, None, "embedded");
        app.state.variants.action = Some(Library::Save);
        frame(&mut app);
        frame(&mut app);
        let listed = app.state.loss.variants.clone().unwrap();
        assert_eq!(listed.len(), 1, "the new variant is listed");
        let id = listed[0].0;
        edit(&mut app, |record| {
            record.plan.target = Target::Variant(id);
            record.plan.staging = AMARR;
        });
        let before = sheet(&mut app);
        assert_eq!(row(&before, "Gyrostabilizer II").required, 1);
        assert!(before
            .rows
            .iter()
            .all(|row| row.name != "Damage Control II" || row.required == 0));
        // The variant is edited in the library: its low slot becomes a
        // Damage Control II, and it is renamed.
        app.state.variants.action = Some(Library::Open(id));
        frame(&mut app);
        let editor = app.state.variants.editor.as_mut().expect("opened");
        editor.variant.slots.get_mut("LoSlot0").unwrap().type_id = 2048;
        editor.variant.name = "Tanked Rifter".into();
        app.state.variants.action = Some(Library::Save);
        frame(&mut app);
        frame(&mut app);
        let after = sheet(&mut app);
        assert_eq!(
            row(&after, "Damage Control II").required,
            1,
            "the edit is seen"
        );
        assert!(after.rows.iter().all(|row| row.name != "Gyrostabilizer II"));
        assert_eq!(after.target_note.as_deref(), Some("Tanked Rifter"));
        assert_eq!(
            app.state.loss.variants.clone().unwrap(),
            [(id, "Tanked Rifter".to_string())]
        );
        // Closed and opened again, it is read again.
        app.state.loss.open = false;
        app.state.loss.variants = Some(vec![(id, "Out of date".into())]);
        app.state.loss.open_for_selected();
        frame(&mut app);
        assert_eq!(
            app.state.loss.variants.clone().unwrap(),
            [(id, "Tanked Rifter".to_string())]
        );
        // The variant is deleted. The desk falls back to the exact lost
        // fit, says so, and stores that.
        app.state.variants.action = Some(Library::Delete(id));
        frame(&mut app);
        frame(&mut app);
        let record = app.state.loss.bound.clone().unwrap();
        assert_eq!(record.plan.target, Target::Lost);
        assert!(app.state.loss.variant.is_none());
        assert_eq!(app.state.loss.variants.as_deref(), Some(&[][..]));
        assert_eq!(
            app.state.loss.notice.as_deref(),
            Some("That variant is no longer saved. The exact lost fit is used.")
        );
        let gone = sheet(&mut app);
        assert_eq!(gone.target_note, None);
        assert_eq!(row(&gone, GUNS).required, 4);
        app.state.loss.open_for_selected();
        frame(&mut app);
        assert_eq!(
            app.state.loss.bound.as_ref().unwrap().plan.target,
            Target::Lost
        );
    }

    /// Finding 14: a buy list is for one station and for the plan as it
    /// stands.
    #[test]
    fn loss_replacement_buy_list_needs_a_station_and_follows_it() {
        let mut app = desk();
        stock(&mut app, &[(GUN, JITA, 3)]);
        bind_example(&mut app);
        // No station chosen: nothing to copy, though things must be bought.
        let unplaced = sheet(&mut app);
        assert!(unplaced.net_units > 0);
        assert_eq!(
            (unplaced.multibuy.as_str(), unplaced.multibuy_lines),
            ("", 0)
        );
        assert_eq!(unplaced.staging_name, "Not chosen");
        // Three spare guns in Jita: one to buy there.
        edit(&mut app, |record| record.plan.staging = JITA);
        let jita = sheet(&mut app);
        assert!(
            jita.multibuy.contains("200mm AutoCannon II x1"),
            "{}",
            jita.multibuy
        );
        // None in Amarr: all four, and the hull that Jita had.
        edit(&mut app, |record| record.plan.staging = AMARR);
        let amarr = sheet(&mut app);
        assert!(
            amarr.multibuy.contains("200mm AutoCannon II x4"),
            "{}",
            amarr.multibuy
        );
        assert!(amarr.multibuy.contains("Rifter x1") && !jita.multibuy.contains("Rifter"));
        // A sheet from before a plan edit is not the current one.
        let record = app.state.loss.bound.clone().unwrap();
        let seen = loss_replacement::reading(&app.state, pilot(&app));
        assert_eq!(amarr.basis, loss_replacement::basis(&record, seen));
        assert_ne!(jita.basis, amarr.basis);
        assert_ne!(unplaced.basis, jita.basis);
        let mut edited = record.clone();
        edited.recovered.insert(
            GUNS.into(),
            Recovery {
                in_stock: 1,
                ..Default::default()
            },
        );
        assert_ne!(amarr.basis, loss_replacement::basis(&edited, seen));
    }
}
