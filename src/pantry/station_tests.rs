use super::indexer::{PantryItem, StockKey, ASSETS_SCOPE};
use super::readiness::*;
use super::PantrySnapshot;
use crate::names::NameResolver;
use crate::storage::{db, repositories as repo};
use std::collections::{BTreeMap, BTreeSet};

fn item(owner: i64, id: i64, kind: i64, station: i64, quantity: i64) -> PantryItem {
    PantryItem {
        character_id: owner,
        item_id: id,
        type_id: kind,
        location_id: station,
        quantity,
        location_type: "station".into(),
        location_flag: "Hangar".into(),
        ..Default::default()
    }
}

fn nested(id: i64, parent: i64, flag: &str) -> PantryItem {
    PantryItem {
        location_type: "item".into(),
        location_flag: flag.into(),
        ..item(1, id, 34, parent, 1)
    }
}

fn names() -> NameResolver {
    let mut names = NameResolver::new();
    for (id, name) in [(10, "North"), (20, "South")] {
        names.insert_with_category(id, name.into(), "station".into());
    }
    for (id, name) in [(587, "Rifter"), (34, "Tritanium")] {
        names.insert_with_category(id, name.into(), "inventory_type".into());
    }
    names
}

fn draft() -> StationDraft {
    StationDraft {
        plan: StationPlan {
            pilot: 1,
            number: 1,
            destination: 10,
            copies: 3,
            hull: 587,
            per_copy: BTreeMap::from([(587, 1), (34, 2)]),
            ..Default::default()
        },
        owners: BTreeSet::from([1]),
        ..Default::default()
    }
}

fn stock(local: i64) -> PantrySnapshot {
    let mut rows = vec![
        item(1, 101, 587, 10, 5),
        item(1, 103, 34, 20, 2),
        item(2, 104, 34, 10, 50),
    ];
    if local > 0 {
        rows.push(item(1, 102, 34, 10, local));
    }
    let mut stock = PantrySnapshot::new(rows, vec![]);
    stock.observed.insert(1, 1_000);
    stock.observed.insert(2, 1_000);
    stock
}

fn solve(request: &StationDraft, stock: &PantrySnapshot, ledger: &[Reservation]) -> StationReport {
    request.evaluate(stock, ledger, &names(), 1_001).unwrap()
}

#[test]
fn station_readiness_pasted_and_saved_fit_share_the_same_split_station_result() {
    use crate::app::state::AppState;
    use crate::fitting::eft::{parse_eft, EftImportOutcome};
    let types = crate::names::FittingTypes::shared_bundled().unwrap();
    let EftImportOutcome::Imported(import) =
        parse_eft("[Rifter, Supply run]\nDamage Control II", &types)
    else {
        panic!("expected bundled fit");
    };
    let fit = import.to_character_fitting();
    let module = fit.items[0].type_id;
    let mut resolver = names();
    resolver.insert_with_category(module, "Damage Control II".into(), "inventory_type".into());
    let mut split = PantrySnapshot::new(
        vec![
            item(1, 101, fit.ship_type_id, 10, 1),
            item(1, 102, module, 20, 1),
        ],
        vec![],
    );
    split.observed.insert(1, 1_000);
    let mut state = AppState::new(true);
    state.active_character_id = Some(1);
    for source in [Some(&import), None] {
        state.plan_fitting(&fit, source);
        let draft = &mut state.station.draft;
        draft.plan.destination = 10;
        let report = draft.evaluate(&split, &[], &resolver, 1_001).unwrap();
        assert_eq!(report.local_copies, Some(0));
        assert_eq!(report.multibuy, "Damage Control II x1");
        let key = StockKey {
            kind: module,
            owner: 1,
            station: 20,
        };
        assert_eq!(report.moves[&key], 1);
        draft.moves.insert(key);
        let moved = draft.evaluate(&split, &[], &resolver, 1_001).unwrap();
        assert!(moved.multibuy.is_empty());
        assert_eq!(moved.local_copies, Some(0));
    }
}

#[test]
fn station_readiness_hand_count_moves_and_competition() {
    let mut request = draft();
    let split = solve(&request, &stock(0), &[]);
    let stock = stock(4);
    let before = solve(&request, &stock, &[]);
    assert_eq!(before.local_copies, Some(2));
    assert_eq!(before.multibuy, "Tritanium x2");
    let remote = StockKey {
        owner: 1,
        station: 20,
        kind: 34,
    };
    assert_eq!(before.moves[&remote], 2);
    request.moves.insert(remote);
    assert!(solve(&request, &stock, &[]).multibuy.is_empty());
    let mut other = draft();
    other.plan.number = 2;
    other.plan.copies = 1;
    other.plan.per_copy.insert(34, 1);
    let ledger = vec![solve(&other, &stock, &[]).reservation];
    let after = solve(&request, &stock, &ledger);
    let part = &after.lines[&34];
    assert_eq!(after.local_copies, Some(1));
    assert_eq!(
        (
            part.local,
            part.reserved,
            part.free,
            part.movable,
            part.moving,
            part.missing
        ),
        (4, 1, 3, 2, 2, 1)
    );
    assert_eq!(after.multibuy, "Tritanium x1");
    assert_eq!(after.reservation.claims[&remote], 2);
    request.moves.clear();
    assert_eq!(solve(&request, &stock, &ledger).multibuy, "Tritanium x3");
    assert_eq!(split.local_copies, Some(0));
    assert_eq!(split.moves[&remote], 2);
}

#[test]
fn station_readiness_approvals_and_demo_are_isolated_on_switch_and_removal() {
    use crate::app::state::{AppState, LoadState};
    use crate::app::station::StationAction;
    let conn = db::open_in_memory().unwrap();
    let mut state = AppState::new(true);
    state.characters = [1, 2]
        .into_iter()
        .map(|character_id| repo::CharacterRow {
            character_id,
            name: "Pilot".into(),
            ..Default::default()
        })
        .collect();
    state.set_active_character(1);
    let mut inventory = stock(2);
    inventory
        .observed
        .values_mut()
        .for_each(|stamp| *stamp = state.now_utc().timestamp());
    state.pantry = LoadState::Ready(inventory.clone());
    state.station_ledger = Some(vec![]);
    state.station.draft = draft();
    state.station.draft.owners.insert(2);
    state.apply_station_action(StationAction::Reserve, &names(), Some(&conn));
    assert!(repo::station_reservations(&conn).unwrap().is_empty());
    assert!(state.station_ledger.as_ref().unwrap()[0]
        .claims
        .keys()
        .any(|k| k.owner == 2));
    state.station.action = Some(StationAction::Release);
    state.set_active_character(2);
    assert!(state.station.draft.owners.is_empty() && state.station.action.is_none());
    state.set_active_character(1);
    let ledger = state.station_ledger.as_ref().unwrap();
    let report = draft()
        .evaluate(&inventory, ledger, &names(), state.now_utc().timestamp())
        .unwrap();
    assert!(report.partial);
    assert_eq!(report.lines[&34].free, 2);
    state.remove_character(2);
    let LoadState::Ready(remaining) = &mut state.pantry else {
        panic!()
    };
    remaining.apply_refresh(1, inventory);
    assert!(!remaining.observed.contains_key(&2));
    assert!(remaining.items.iter().all(|i| i.character_id == 1));
    assert!(state.station_ledger.as_ref().unwrap()[0]
        .claims
        .keys()
        .all(|k| k.owner == 1));
    state.clear_for_demo_exit();
    assert!(state.station_ledger.is_none());
}

#[test]
fn station_readiness_protection_and_claims_never_double_spend() {
    // Exercise copy counts on either side of every small stock boundary.
    for local in 0..=8 {
        for floor in 0..=5 {
            let inventory = stock(local);
            let mut prior = draft();
            prior.plan.protected.insert(34, floor);
            prior.plan.copies = 1;
            let a = solve(&prior, &inventory, &[]).reservation;
            let mut next = draft();
            next.plan.number = 2;
            let b = solve(&next, &inventory, std::slice::from_ref(&a));
            let part = &b.lines[&34];
            assert_eq!(part.free, (local - floor - 2).max(0));
            assert_eq!(part.reserved + part.protected + part.free, local);
            assert_eq!(part.missing, (6 - part.free).max(0));
            let held: i64 = [a, b.reservation]
                .iter()
                .flat_map(|r| r.claims.iter())
                .filter(|(k, _)| k.kind == 34)
                .map(|(_, count)| *count)
                .sum();
            assert!(held <= (local - floor).max(0));
        }
    }
}

#[test]
fn station_readiness_quarantines_bad_ancestry_and_fitted_gear() {
    let mut rows = vec![
        item(1, 101, 587, 10, 4),
        item(1, 102, 900, 10, 1),
        nested(103, 102, "Unlocked"),
        nested(104, 103, "Hangar"),
        nested(105, 101, "HiSlot0"),
        nested(106, 102, "Locked"),
        nested(107, 106, "Hangar"),
        nested(108, 101, "Cargo"),
        nested(109, 108, "Unlocked"),
    ];
    let mut request = draft();
    let check = |rows: &[PantryItem], d: &StationDraft| {
        let mut snapshot = PantrySnapshot::new(rows.to_vec(), vec![]);
        snapshot.observed.insert(1, 1_000);
        solve(d, &snapshot, &[])
    };
    assert_eq!(check(&rows, &request).lines[&34].local, 2);
    rows.extend([
        nested(110, 111, "Hangar"),
        nested(111, 110, "Hangar"),
        nested(112, 113, "Hangar"),
        item(2, 113, 900, 10, 1),
        item(1, 114, 34, 30, 100),
        nested(115, 116, "Hangar"),
    ]);
    request.plan.protected.insert(34, 1);
    let report = check(&rows, &request);
    assert!(report.partial);
    assert_eq!(
        (report.lines[&34].free, report.lines[&34].protected),
        (1, 1)
    );
    assert_eq!(report.local_copies, None);
    assert!(report.moves.is_empty());
}

#[test]
fn station_readiness_a_competing_claim_cannot_be_reconciled_away() {
    let held = solve(&draft(), &stock(4), &[]).reservation;
    let mut request = draft();
    request.plan.number = 2;
    let report = solve(&request, &stock(0), &[held]);
    assert_eq!(report.lines[&34].reserved, 4);
    assert!(report.conflict && report.competing_conflict);
    assert!(!report.reservable(true));
    assert!(report.multibuy.is_empty());
}

#[test]
fn station_readiness_requires_verified_inputs_coverage_and_names() {
    let mut request = draft();
    let mut inventory = stock(4);
    let mut unresolved = draft();
    unresolved.plan.destination = 30;
    assert!(unresolved
        .evaluate(&inventory, &[], &names(), 1001)
        .is_none());
    let mut empty = names();
    empty.insert_with_category(30, "West".into(), "station".into());
    assert!(empty.cached_stations().any(|id| id == 30));
    let remote = unresolved.evaluate(&inventory, &[], &empty, 1001).unwrap();
    assert_eq!(remote.local_copies, Some(0));
    assert_eq!(remote.multibuy, "Rifter x3\nTritanium x6");
    for (d, n, hull) in [
        (0, 1, 587),
        (10, 0, 587),
        (10, -1, 587),
        (10, 1, 0),
        (10, i64::MAX, 587),
    ] {
        let mut invalid = draft();
        invalid.plan.destination = d;
        invalid.plan.copies = n;
        invalid.plan.hull = hull;
        assert!(invalid.evaluate(&inventory, &[], &names(), 1001).is_none());
    }
    request.plan.protected.insert(34, 1);
    assert_eq!(solve(&request, &inventory, &[]).local_copies, Some(1));
    request.owners.insert(2);
    assert_eq!(solve(&request, &inventory, &[]).local_copies, Some(3));
    let stale = request
        .evaluate(&inventory, &[], &names(), 100_000)
        .unwrap();
    assert!(stale.stale && stale.multibuy.is_empty() && stale.local_copies.is_none());
    inventory.exclude_for_step_up(2);
    let partial = solve(&request, &inventory, &[]);
    assert!(partial.partial && partial.local_copies.is_none());
    assert_eq!(partial.lines[&34].free, 3);
    request.owners.remove(&2);
    request.plan.per_copy.insert(777, 1);
    let unresolved = solve(&request, &inventory, &[]);
    assert_eq!(unresolved.unresolved, 1);
    assert_eq!(unresolved.multibuy, "Tritanium x3");
}

#[test]
fn station_readiness_stock_drop_reconcile_and_release_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("storage.db");
    let conn = db::open_db(&path).unwrap();
    for id in [1, 2] {
        repo::upsert_character(
            &conn,
            &repo::CharacterRow {
                character_id: id,
                name: "Pilot".into(),
                ..Default::default()
            },
        )
        .unwrap();
        repo::set_token_meta(
            &conn,
            &repo::TokenMetaRow {
                character_id: id,
                scopes: ASSETS_SCOPE.into(),
                expires_at: 0,
            },
        )
        .unwrap();
    }
    let write = |conn: &rusqlite::Connection, owner, local| {
        let rows = stock(local)
            .items
            .iter()
            .filter(|i| i.character_id == owner)
            .map(PantryItem::to_row)
            .collect::<Vec<_>>();
        repo::replace_character_assets(conn, owner, &rows).unwrap();
    };
    write(&conn, 1, 4);
    write(&conn, 2, 4);
    let mut request = draft();
    let load = |conn: &rusqlite::Connection| {
        super::read_snapshot(conn, &[(1, "One".into()), (2, "Two".into())]).unwrap()
    };
    let save = |conn: &rusqlite::Connection, request: &StationDraft, expected: &[Reservation]| {
        repo::reserve_station_plan(conn, request, &load(conn), expected, &names(), false)
    };
    let first = save(&conn, &request, &[]).unwrap();
    assert!(save(&conn, &request, &[]).is_err(), "stale ledger rejected");
    assert_eq!(save(&conn, &request, &first).unwrap(), first);
    conn.execute_batch(
        "CREATE TEMP TRIGGER interrupt_reservation BEFORE INSERT ON station_claims
         WHEN NEW.type_id = 587 BEGIN SELECT RAISE(ABORT, 'synthetic interruption'); END;",
    )
    .unwrap();
    let mut smaller = request.clone();
    smaller.plan.copies = 1;
    assert!(save(&conn, &smaller, &first).is_err());
    assert_eq!(repo::station_reservations(&conn).unwrap(), first);
    drop(conn);
    let conn = db::open_db(&path).unwrap();
    assert_eq!(repo::station_reservations(&conn).unwrap(), first);
    let old = load(&conn);
    write(&conn, 1, 2);
    assert!(repo::reserve_station_plan(&conn, &request, &old, &first, &names(), false).is_err());
    let conflict = solve(&request, &stock(2), &first);
    assert!(conflict.conflict && conflict.local_copies.is_none() && conflict.multibuy.is_empty());
    assert!(save(&conn, &request, &first).is_err());
    request.plan.copies = 1;
    let reduced =
        repo::reserve_station_plan(&conn, &request, &load(&conn), &first, &names(), true).unwrap();
    assert_eq!(reduced.len(), 1);
    assert_eq!(solve(&request, &stock(2), &reduced).local_copies, Some(1));
    request.owners.insert(2);
    request.plan.copies = 3;
    let shared = save(&conn, &request, &reduced).unwrap();
    assert!(shared[0].claims.keys().any(|k| k.owner == 2));
    repo::delete_character(&conn, 2).unwrap();
    let kept = repo::station_reservations(&conn).unwrap();
    assert!(!kept[0].claims.keys().any(|k| k.owner == 2));
    assert!(repo::release_station_plan(&conn, 2, 1, &kept).is_err());
    assert!(repo::release_station_plan(&conn, 1, 1, &kept)
        .unwrap()
        .is_empty());
    assert!(repo::station_reservations(&conn).unwrap().is_empty());
}
