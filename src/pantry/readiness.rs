//! Station assembly (#682) evaluates an explicit quantity and destination
//! against verified stock and promises. The older aggregate calculator
//! (#642) remains available for discovery.
//!
//! Aggregate definitions (test-pinned):
//! - `buildable_copies = min_i floor(have_i / need_i)` over
//!   requirements with `need_i > 0`. Zero-need requirements are
//!   ignored entirely; with no positive-need requirement the
//!   answer is 0 copies.
//! - `completion_ratio = sum_i min(have_i, need_i) / sum_i need_i`
//!   over positive-need requirements: progress toward one copy,
//!   in `[0.0, 1.0]` (0.0 when nothing is required).
//! - Missing items are what one *next* copy still needs:
//!   `need_i * (copies + 1) - have_i`, kept when positive.

use std::collections::{BTreeMap, HashMap};

/// The resolver's unresolved fallback label. A Multibuy line
/// carrying it can never match anything in the EVE client, so
/// unresolved shortfalls are counted, never pasted.
pub const UNKNOWN_ITEM_NAME: &str = "Unknown Item";

/// One fit line: how many of a type a single copy consumes.
#[derive(Debug, Clone, PartialEq)]
pub struct FitRequirement {
    pub type_id: i64,
    pub type_name: String,
    pub quantity_per_copy: i64,
}

/// One shortfall line for the next copy.
#[derive(Debug, Clone, PartialEq)]
pub struct MissingItem {
    pub type_id: i64,
    pub type_name: String,
    pub quantity: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FitReadiness {
    pub buildable_copies: i64,
    pub completion_ratio: f64,
    pub missing_for_next_copy: Vec<MissingItem>,
    pub multibuy_block: String,
    /// Shortfall lines kept out of `multibuy_block` because
    /// their type name never resolved (`Unknown Item xN` would
    /// paste as garbage in the EVE client). The UI surfaces
    /// this count so the omission is never silent.
    pub unresolved_missing_count: usize,
}

/// Whether a shortfall line may enter the Multibuy block: the
/// name must be a real resolved type name.
fn is_multibuy_line(missing: &MissingItem) -> bool {
    missing.quantity > 0
        && crate::daemon::shopping::safe_multibuy_name(&missing.type_name)
        && missing.type_name != UNKNOWN_ITEM_NAME
}

/// EVE Multibuy clipboard block: one `Name xQuantity` line per
/// missing item, sorted by name for deterministic pastes. Empty
/// when nothing is missing. Unresolved lines are always skipped
/// (see [`UNKNOWN_ITEM_NAME`]).
pub fn build_multibuy_block(missing: &[MissingItem]) -> String {
    let mut sorted: Vec<&MissingItem> = missing.iter().filter(|m| is_multibuy_line(m)).collect();
    sorted.sort_by(|a, b| {
        a.type_name
            .cmp(&b.type_name)
            .then(a.type_id.cmp(&b.type_id))
    });
    sorted
        .iter()
        .map(|m| format!("{} x{}", m.type_name, m.quantity))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Merge requirement lines sharing a type id (needs sum; the
/// first line's name wins) so callers may pass ungrouped fit
/// items without double-spending the same stock per line.
/// Deterministic: output sorts by type id.
fn merge_requirements(requirements: &[FitRequirement]) -> Vec<FitRequirement> {
    let mut merged: BTreeMap<i64, FitRequirement> = BTreeMap::new();
    for req in requirements.iter().filter(|r| r.quantity_per_copy > 0) {
        match merged.get_mut(&req.type_id) {
            Some(existing) => {
                existing.quantity_per_copy = existing
                    .quantity_per_copy
                    .saturating_add(req.quantity_per_copy);
            }
            None => {
                merged.insert(req.type_id, req.clone());
            }
        }
    }
    merged.into_values().collect()
}

pub fn compute_readiness(
    requirements: &[FitRequirement],
    available_by_type: &HashMap<i64, i64>,
) -> FitReadiness {
    let positive = merge_requirements(requirements);
    if positive.is_empty() {
        tracing::debug!("[PANTRY] readiness computed with no positive-need requirements");
        return FitReadiness {
            buildable_copies: 0,
            completion_ratio: 0.0,
            missing_for_next_copy: Vec::new(),
            multibuy_block: String::new(),
            unresolved_missing_count: 0,
        };
    }
    let mut copies: i64 = i64::MAX;
    let mut have_capped: i64 = 0;
    let mut need_total: i64 = 0;
    for req in &positive {
        let have = available_by_type
            .get(&req.type_id)
            .copied()
            .unwrap_or(0)
            .max(0);
        copies = copies.min(have / req.quantity_per_copy);
        have_capped = have_capped.saturating_add(have.min(req.quantity_per_copy));
        need_total = need_total.saturating_add(req.quantity_per_copy);
    }
    let completion_ratio = if need_total > 0 {
        (have_capped as f64 / need_total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let missing_for_next_copy: Vec<MissingItem> = positive
        .iter()
        .filter_map(|req| {
            let have = available_by_type
                .get(&req.type_id)
                .copied()
                .unwrap_or(0)
                .max(0);
            let shortfall = req
                .quantity_per_copy
                .saturating_mul(copies.saturating_add(1))
                .saturating_sub(have);
            (shortfall > 0).then(|| MissingItem {
                type_id: req.type_id,
                type_name: req.type_name.clone(),
                quantity: shortfall,
            })
        })
        .collect();
    let unresolved_missing_count = missing_for_next_copy
        .iter()
        .filter(|m| !is_multibuy_line(m))
        .count();
    let multibuy_block = build_multibuy_block(&missing_for_next_copy);
    tracing::debug!(
        "[PANTRY] readiness copies={} ratio={:.3} missing_lines={} unresolved_skipped={}",
        copies,
        completion_ratio,
        missing_for_next_copy.len(),
        unresolved_missing_count
    );
    FitReadiness {
        buildable_copies: copies,
        completion_ratio,
        missing_for_next_copy,
        multibuy_block,
        unresolved_missing_count,
    }
}

use super::indexer::StockKey;
use super::PantrySnapshot;
use crate::names::NameResolver;
use std::collections::BTreeSet;

/// Persist quantities and the hull, never imported text or pilot names.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StationPlan {
    pub pilot: i64,
    pub number: i64,
    pub destination: i64,
    pub copies: i64,
    pub hull: i64,
    pub per_copy: BTreeMap<i64, i64>,
    /// Minimum kept by the planning pilot at the destination. Floors from
    /// multiple plans overlap (max), unlike promised units (sum).
    pub protected: BTreeMap<i64, i64>,
}

impl StationPlan {
    pub fn key(&self) -> (i64, i64) {
        (self.pilot, self.number)
    }

    pub fn valid(&self) -> bool {
        self.pilot > 0
            && self.number > 0
            && self.destination > 0
            && self.copies > 0
            && self.per_copy.contains_key(&self.hull)
            && self.per_copy.iter().all(|(&kind, &count)| {
                kind > 0 && count > 0 && count.checked_mul(self.copies).is_some()
            })
            && self
                .protected
                .iter()
                .all(|(kind, &count)| self.per_copy.contains_key(kind) && count >= 0)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub plan: StationPlan,
    pub claims: BTreeMap<StockKey, i64>,
}

/// Approvals and move choices belong only to the open editor.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StationDraft {
    pub plan: StationPlan,
    pub owners: BTreeSet<i64>,
    pub moves: BTreeSet<StockKey>,
    pub incomplete: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StationLine {
    pub required: i64,
    pub local: i64,
    pub reserved: i64,
    pub protected: i64,
    pub free: i64,
    pub movable: i64,
    pub moving: i64,
    pub missing: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StationReport {
    pub local_copies: Option<i64>,
    pub lines: BTreeMap<i64, StationLine>,
    pub moves: BTreeMap<StockKey, i64>,
    pub multibuy: String,
    pub unresolved: usize,
    pub reservation: Reservation,
    pub stale: bool,
    pub partial: bool,
    pub conflict: bool,
    /// Editing this plan cannot repair more stock promised by other plans
    /// than exists. One of those plans must first relinquish its units.
    pub competing_conflict: bool,
    pub oldest_seconds: i64,
}

impl StationReport {
    pub fn reservable(&self, reconcile: bool) -> bool {
        !self.stale && !self.partial && !self.competing_conflict && (!self.conflict || reconcile)
    }
}

/// How many units of one stock pool sit assembled in the hangar (#695).
///
/// The asset list marks an assembled item as a singleton: a hull that has
/// been boarded, or any item that was unpacked. The stock index counts
/// such an item as one more unit of its pool, which is right for a fit
/// and wrong for a haul, where an assembled hull takes many times its
/// packaged volume. This walks the same hangar and unlocked-container
/// chain the index does and counts only the singletons.
pub fn assembled_units(snapshot: &PantrySnapshot, key: StockKey) -> i64 {
    let by_id: HashMap<i64, &super::indexer::PantryItem> = snapshot
        .items
        .iter()
        .map(|item| (item.item_id, item))
        .collect();
    let mut count = 0_i64;
    for item in &snapshot.items {
        if !item.is_singleton
            || item.type_id != key.kind
            || item.character_id != key.owner
            || item.quantity <= 0
            || item.is_blueprint
            || item.is_blueprint_copy
        {
            continue;
        }
        let mut current = item;
        for _ in 0..=64 {
            if !matches!(current.location_flag.as_str(), "Hangar" | "Unlocked") {
                break;
            }
            if current.location_type == "station" || current.location_id == key.station {
                if current.location_id == key.station && current.location_flag == "Hangar" {
                    count = count.saturating_add(item.quantity);
                }
                break;
            }
            match by_id.get(&current.location_id) {
                Some(parent) if parent.character_id == key.owner => current = parent,
                _ => break,
            }
        }
    }
    count
}

/// Free units of one part in one pilot's hangar at one station (#697).
///
/// This is the station planner's own count for a local pool: what the
/// hangar holds, less the floor any plan protects there, less what plans
/// have reserved. `own` names a plan whose reservations are not
/// subtracted. A loss that already holds its spares passes its own plan,
/// so it reads the same number before and after holding them and never
/// counts those units as taken from itself.
///
/// `None` when the count for this part is uncertain or does not fit, and
/// then no spare may be counted.
pub fn free_spares(
    snapshot: &PantrySnapshot,
    ledger: &[Reservation],
    key: StockKey,
    own: Option<(i64, i64)>,
) -> Option<i64> {
    let stock = &snapshot.station_stock;
    if stock.uncertain.contains(&(key.owner, key.kind)) {
        return None;
    }
    let have = stock.units.get(&key).copied().unwrap_or_default().max(0);
    let mut reserved = 0_i64;
    let mut floor = 0_i64;
    for held in ledger {
        if Some(held.plan.key()) != own {
            reserved = reserved.checked_add(held.claims.get(&key).copied().unwrap_or_default())?;
        }
        if held.plan.pilot == key.owner && held.plan.destination == key.station {
            floor = floor.max(
                held.plan
                    .protected
                    .get(&key.kind)
                    .copied()
                    .unwrap_or_default(),
            );
        }
    }
    let protected = floor.clamp(0, have);
    Some((have - protected).saturating_sub(reserved.max(0)).max(0))
}

pub fn verified_station(names: &NameResolver, id: i64) -> bool {
    id > 0
        && names.cached(id).is_some()
        && (names.category(id) == Some("station")
            || (names.category(id).is_none() && (60_000_000..70_000_000).contains(&id)))
}

pub fn part_name(names: &NameResolver, id: i64) -> String {
    match names.category(id) {
        None | Some("inventory_type") => names.name(id),
        _ => UNKNOWN_ITEM_NAME.to_string(),
    }
}

/// A Multibuy block for a known shortfall, plus the number of lines left
/// out because their name never resolved (#696). Used where no station
/// report exists, for example when a pilot holds nothing at a staging
/// station.
pub fn shortfall_block(names: &NameResolver, missing: &BTreeMap<i64, i64>) -> (String, usize) {
    let lines: Vec<MissingItem> = missing
        .iter()
        .filter(|(_, &quantity)| quantity > 0)
        .map(|(&type_id, &quantity)| MissingItem {
            type_id,
            type_name: part_name(names, type_id),
            quantity,
        })
        .collect();
    let unlisted = lines.iter().filter(|line| !is_multibuy_line(line)).count();
    (build_multibuy_block(&lines), unlisted)
}

impl StationReport {
    /// Units still missing at the destination, over every line.
    pub fn missing_units(&self) -> i64 {
        self.lines
            .values()
            .fold(0_i64, |sum, line| sum.saturating_add(line.missing))
    }

    pub fn missing_lines(&self) -> usize {
        self.lines.values().filter(|line| line.missing > 0).count()
    }
}

#[derive(Default)]
struct Promises {
    others: i64,
    own: i64,
    floor: i64,
}

impl StationDraft {
    /// Replaying an open plan excludes its own old claims. Reconciliation
    /// checks the old promises against real stock *before* offering new ones.
    pub fn evaluate(
        &self,
        snapshot: &PantrySnapshot,
        ledger: &[Reservation],
        names: &NameResolver,
        now: i64,
    ) -> Option<StationReport> {
        let plan = &self.plan;
        if !plan.valid()
            || !self.owners.contains(&plan.pilot)
            || !verified_station(names, plan.destination)
        {
            return None;
        }
        let mut result = StationReport {
            partial: self.incomplete,
            reservation: Reservation {
                plan: plan.clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut approved = BTreeSet::new();
        for &owner in &self.owners {
            let Some(&observed) = snapshot.observed.get(&owner) else {
                result.partial = true;
                continue;
            };
            if owner <= 0 || snapshot.step_up_character_ids.contains(&owner) {
                result.partial = true;
                continue;
            }
            let age = now.saturating_sub(observed);
            result.oldest_seconds = result.oldest_seconds.max(age);
            result.stale |= !(0..86_400).contains(&age);
            approved.insert(owner);
        }
        let mut promised = BTreeMap::<StockKey, Promises>::new();
        for reservation in ledger {
            let own = reservation.plan.key() == plan.key();
            for (&key, &count) in &reservation.claims {
                if !approved.contains(&key.owner) {
                    result.partial |= own;
                    continue;
                }
                if !own && !plan.per_copy.contains_key(&key.kind) {
                    continue;
                }
                let entry = promised.entry(key).or_default();
                if own {
                    entry.own = count;
                } else {
                    entry.others = entry.others.checked_add(count)?;
                }
            }
            if !own {
                apply_floor(&mut promised, &reservation.plan);
            }
        }
        apply_floor(&mut promised, plan);
        let stock = &snapshot.station_stock;
        for (key, promises) in &promised {
            if promises.own > 0 || promises.others > 0 {
                let have = stock.units.get(key).copied().unwrap_or_default();
                let available = (have - promises.floor).max(0);
                result.conflict |= available < promises.own.checked_add(promises.others)?;
                result.competing_conflict |= available < promises.others;
            }
        }
        let mut complete = plan.copies;
        let mut purchases = Vec::new();
        for (&kind, &need) in &plan.per_copy {
            result.partial |= approved
                .iter()
                .any(|owner| stock.uncertain.contains(&(*owner, kind)));
            let mut line = StationLine {
                required: need.checked_mul(plan.copies)?,
                ..Default::default()
            };
            for &owner in &approved {
                if let Some(held) = promised.get(&StockKey {
                    kind,
                    owner,
                    station: plan.destination,
                }) {
                    line.reserved = line.reserved.checked_add(held.others)?;
                }
            }
            let mut remaining = line.required;
            let start = StockKey {
                kind,
                owner: 0,
                station: 0,
            };
            let end = StockKey {
                kind,
                owner: i64::MAX,
                station: i64::MAX,
            };
            // Always exhaust local stock before considering any move,
            // independent of owner ordering or the order boxes were ticked.
            for local in [true, false] {
                for (&key, &have) in stock.units.range(start..=end) {
                    if (key.station == plan.destination) != local || !approved.contains(&key.owner)
                    {
                        continue;
                    }
                    if !verified_station(names, key.station) {
                        result.partial = true;
                        continue;
                    }
                    let held = promised.get(&key);
                    let reserved = held.map_or(0, |p| p.others);
                    let protected = held.map_or(0, |p| p.floor).min(have);
                    let free = (have - protected).saturating_sub(reserved).max(0);
                    if local {
                        line.local = line.local.checked_add(have)?;
                        line.protected = line.protected.checked_add(protected)?;
                        line.free = line.free.checked_add(free)?;
                    } else {
                        line.movable = line.movable.checked_add(free)?;
                    }
                    let take = remaining.min(free);
                    if take == 0 {
                        continue;
                    }
                    if !local {
                        result.moves.insert(key, take);
                        if !self.moves.contains(&key) {
                            continue;
                        }
                        line.moving += take;
                    }
                    remaining -= take;
                    result.reservation.claims.insert(key, take);
                }
            }
            complete = complete.min(line.free / need);
            line.missing = remaining;
            if remaining > 0 {
                let missing = MissingItem {
                    type_id: kind,
                    type_name: part_name(names, kind),
                    quantity: remaining,
                };
                if is_multibuy_line(&missing) {
                    purchases.push(missing);
                } else {
                    result.unresolved += 1;
                }
            }
            result.lines.insert(kind, line);
        }
        if result.reservable(false) {
            result.local_copies = Some(complete);
            result.multibuy = build_multibuy_block(&purchases);
        }
        Some(result)
    }
}

fn apply_floor(promises: &mut BTreeMap<StockKey, Promises>, plan: &StationPlan) {
    for (&kind, &count) in &plan.protected {
        let entry = promises
            .entry(StockKey {
                owner: plan.pilot,
                station: plan.destination,
                kind,
            })
            .or_default();
        entry.floor = entry.floor.max(count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(type_id: i64, name: &str, need: i64) -> FitRequirement {
        FitRequirement {
            type_id,
            type_name: name.to_string(),
            quantity_per_copy: need,
        }
    }

    fn avail(pairs: &[(i64, i64)]) -> HashMap<i64, i64> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn exact_copies_use_floor_of_the_bottleneck() {
        // Hull x1 have 3, module x4 have 9 -> floor(9/4)=2 wins.
        let readiness = compute_readiness(
            &[req(587, "Rifter", 1), req(100, "Gyrostabilizer", 4)],
            &avail(&[(587, 3), (100, 9)]),
        );
        assert_eq!(readiness.buildable_copies, 2);
        // Next copy needs 3 gyros (12 - 9); hull already covers it.
        assert_eq!(
            readiness.missing_for_next_copy,
            vec![MissingItem {
                type_id: 100,
                type_name: "Gyrostabilizer".to_string(),
                quantity: 3
            }]
        );
        assert_eq!(readiness.multibuy_block, "Gyrostabilizer x3");
    }

    #[test]
    fn missing_type_and_zero_have_yield_zero_copies() {
        let readiness = compute_readiness(
            &[req(587, "Rifter", 1), req(200, "Nanofiber", 2)],
            &avail(&[(587, 5)]),
        );
        assert_eq!(readiness.buildable_copies, 0);
        assert_eq!(readiness.missing_for_next_copy.len(), 1);
        assert_eq!(readiness.missing_for_next_copy[0].quantity, 2);
        // One of three needed units present toward the first copy.
        assert!((readiness.completion_ratio - (1.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn zero_need_requirements_are_ignored_not_bottlenecks() {
        let readiness = compute_readiness(
            &[req(1, "Freebie", 0), req(587, "Rifter", 2)],
            &avail(&[(587, 5)]),
        );
        assert_eq!(readiness.buildable_copies, 2);
        assert_eq!(readiness.completion_ratio, 1.0);
        // The zero-need line contributes nothing; the next copy
        // still needs 1 more Rifter (2*3 - 5).
        assert_eq!(readiness.missing_for_next_copy.len(), 1);
        assert_eq!(readiness.missing_for_next_copy[0].quantity, 1);
        assert_eq!(readiness.multibuy_block, "Rifter x1");
    }

    #[test]
    fn empty_and_all_zero_requirements_are_zero_not_panic() {
        for reqs in [Vec::new(), vec![req(1, "Freebie", 0)]] {
            let readiness = compute_readiness(&reqs, &avail(&[]));
            assert_eq!(readiness.buildable_copies, 0);
            assert_eq!(readiness.completion_ratio, 0.0);
            assert!(readiness.multibuy_block.is_empty());
        }
    }

    #[test]
    fn partial_ratio_counts_capped_progress_toward_one_copy() {
        // Need 10, have 4 -> 40% of one copy, 0 buildable.
        let readiness = compute_readiness(&[req(34, "Tritanium", 10)], &avail(&[(34, 4)]));
        assert_eq!(readiness.buildable_copies, 0);
        assert!((readiness.completion_ratio - 0.4).abs() < 1e-9);
        assert_eq!(readiness.missing_for_next_copy[0].quantity, 6);
        assert_eq!(readiness.multibuy_block, "Tritanium x6");
    }

    #[test]
    fn duplicate_type_lines_merge_before_spending_stock() {
        // Two lines for type 100 (2 + 2 per copy) against 6 in
        // stock: merged need is 4, so exactly 1 copy builds.
        // Unmerged per-line math would claim floor(6/2) = 3.
        let readiness = compute_readiness(
            &[
                req(100, "Gyrostabilizer", 2),
                req(100, "Gyrostabilizer", 2),
                req(587, "Rifter", 1),
            ],
            &avail(&[(100, 6), (587, 9)]),
        );
        assert_eq!(readiness.buildable_copies, 1);
        assert_eq!(readiness.missing_for_next_copy.len(), 1);
        assert_eq!(readiness.missing_for_next_copy[0].type_id, 100);
        assert_eq!(readiness.missing_for_next_copy[0].quantity, 2);
        assert_eq!(readiness.multibuy_block, "Gyrostabilizer x2");
    }

    #[test]
    fn shopping_interchange_pantry_never_copies_active_or_multiline_names() {
        let readiness = compute_readiness(
            &[
                req(1, "\t=unsafe", 4),
                req(2, "A\nRifter x1", 1),
                req(3, "Tritanium", 9),
            ],
            &avail(&[]),
        );
        assert_eq!(readiness.unresolved_missing_count, 2);
        assert_eq!(readiness.multibuy_block, "Tritanium x9");
    }

    #[test]
    fn multibuy_never_emits_unresolved_unknown_item_lines() {
        let readiness = compute_readiness(
            &[req(587, "Rifter", 1), req(999_999, UNKNOWN_ITEM_NAME, 3)],
            &avail(&[]),
        );
        assert_eq!(readiness.buildable_copies, 0);
        assert_eq!(readiness.missing_for_next_copy.len(), 2);
        assert_eq!(readiness.unresolved_missing_count, 1);
        assert_eq!(readiness.multibuy_block, "Rifter x1");
        assert!(!readiness.multibuy_block.contains(UNKNOWN_ITEM_NAME));
        // The block builder itself also refuses the line.
        assert_eq!(
            build_multibuy_block(&[MissingItem {
                type_id: 999_999,
                type_name: UNKNOWN_ITEM_NAME.to_string(),
                quantity: 3,
            }]),
            ""
        );
    }

    #[test]
    fn multibuy_block_sorts_by_name_and_skips_zero_lines() {
        let block = build_multibuy_block(&[
            MissingItem {
                type_id: 2,
                type_name: "Zeta".to_string(),
                quantity: 1,
            },
            MissingItem {
                type_id: 1,
                type_name: "Alpha".to_string(),
                quantity: 2,
            },
            MissingItem {
                type_id: 3,
                type_name: "Zero".to_string(),
                quantity: 0,
            },
        ]);
        assert_eq!(block, "Alpha x2\nZeta x1");
        assert_eq!(build_multibuy_block(&[]), "");
    }

    #[test]
    fn loss_replacement_free_spares_leave_out_reserved_and_protected_units() {
        use crate::pantry::indexer::{PantryItem, StockKey};
        let item = |id: i64, kind: i64, station: i64, quantity: i64| PantryItem {
            character_id: 7,
            item_id: id,
            type_id: kind,
            location_id: station,
            location_flag: "Hangar".into(),
            location_type: "station".into(),
            quantity,
            ..Default::default()
        };
        let snapshot = PantrySnapshot::new(
            vec![item(1, 2889, 60003760, 5), item(2, 2889, 60008494, 9)],
            Vec::new(),
        );
        let key = StockKey {
            kind: 2889,
            owner: 7,
            station: 60003760,
        };
        assert_eq!(free_spares(&snapshot, &[], key, None), Some(5));
        let plan = |number: i64, protected: i64| StationPlan {
            pilot: 7,
            number,
            destination: 60003760,
            copies: 1,
            hull: 587,
            per_copy: BTreeMap::from([(587, 1), (2889, 2)]),
            protected: BTreeMap::from([(2889, protected)]),
        };
        let ledger = vec![
            Reservation {
                plan: plan(1, 1),
                claims: BTreeMap::from([(key, 2)]),
            },
            Reservation {
                plan: plan(2, 0),
                claims: BTreeMap::from([(key, 1)]),
            },
        ];
        // Five held, one protected, three reserved by two plans.
        assert_eq!(free_spares(&snapshot, &ledger, key, None), Some(1));
        // Plan 2 is the caller's own: its unit is not taken from itself.
        assert_eq!(free_spares(&snapshot, &ledger, key, Some((7, 2))), Some(2));
        // Another pilot's plan with the same number is not the caller's.
        assert_eq!(free_spares(&snapshot, &ledger, key, Some((8, 2))), Some(1));
        // More promised than held never goes below zero.
        let greedy = vec![Reservation {
            plan: plan(3, 0),
            claims: BTreeMap::from([(key, 50)]),
        }];
        assert_eq!(free_spares(&snapshot, &greedy, key, None), Some(0));
        // Nothing held there at all.
        let elsewhere = StockKey {
            station: 60011866,
            ..key
        };
        assert_eq!(free_spares(&snapshot, &[], elsewhere, None), Some(0));
        // An uncertain count is no count.
        let mut unsure = snapshot.clone();
        unsure.station_stock.uncertain.insert((7, 2889));
        assert_eq!(free_spares(&unsure, &[], key, None), None);
    }
}
