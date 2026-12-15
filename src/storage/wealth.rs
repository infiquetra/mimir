//! Bounded local wealth history (#690). Each snapshot holds selected pilots'
//! cash, buy-order escrow and Pantry holdings at one moment, with the marks
//! that valued them. Every private row hangs off an owner row that cascades
//! from `characters`, so removing a pilot purges its history everywhere.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, Transaction, TransactionBehavior};

use super::repositories;
use crate::error::{AppError, AppResult};

/// Snapshots kept when the pilot has not chosen a limit.
pub const DEFAULT_RETAINED: usize = 30;
/// Limits a pilot can choose. The largest is the hard bound.
pub const RETENTION_CHOICES: [usize; 5] = [7, 14, 30, 60, 90];
const RETENTION_KEY: &str = "wealth_retention";

/// Whether one source of a pilot's wealth was counted in a snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Basis {
    Included,
    NotObserved,
    Partial,
    Denied,
    /// The saved observation expired before the snapshot.
    Stale,
    /// Listings the asset view may also hold, so they are left out rather
    /// than counted twice.
    Conflict,
}

impl Basis {
    const ALL: [Self; 6] = [
        Self::Included,
        Self::NotObserved,
        Self::Partial,
        Self::Denied,
        Self::Stale,
        Self::Conflict,
    ];

    pub fn included(self) -> bool {
        self == Self::Included
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Included => "Included",
            Self::NotObserved => "Not observed",
            Self::Partial => "Incomplete",
            Self::Denied => "Access denied",
            Self::Stale => "Out of date",
            Self::Conflict => "Overlaps holdings",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Included => "included",
            Self::NotObserved => "not_observed",
            Self::Partial => "partial",
            Self::Denied => "denied",
            Self::Stale => "stale",
            Self::Conflict => "conflict",
        }
    }

    fn parse(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|basis| basis.key() == key)
    }
}

/// One pilot's contribution. ISK is held in hundredths so that totals and
/// their components add up exactly. `balance` counts only when `cash` is
/// included, `escrow` only when `orders` is included.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Owner {
    pub character_id: i64,
    pub cash: Basis,
    pub holdings: Basis,
    pub orders: Basis,
    pub balance: i64,
    pub escrow: i64,
    /// Time of the complete Pantry observation behind the holdings.
    pub observed_at: Option<i64>,
    /// Blueprints and other unique items left out of valuation.
    pub excluded_units: i64,
}

/// Units of one type owned by one pilot at one root place. `held` comes
/// from assets and `listed` from that pilot's open sell orders, which ESI
/// never reports in both places.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Line {
    pub owner: i64,
    pub type_id: i64,
    pub place: i64,
    pub held: i64,
    pub listed: i64,
}

impl Line {
    pub fn units(&self) -> i64 {
        self.held.saturating_add(self.listed)
    }
}

/// One dated view. `prices` holds the mark per quoted type; a type without
/// an entry is unquoted, which is different from being worth nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub id: i64,
    pub taken_at: i64,
    /// Trade hub system name used for the marks.
    pub hub: String,
    /// Oldest market observation behind any mark.
    pub priced_at: Option<i64>,
    pub owners: Vec<Owner>,
    pub lines: Vec<Line>,
    pub prices: BTreeMap<i64, f64>,
}

impl Snapshot {
    /// Drop every trace of one pilot, including marks only it needed.
    pub fn forget(&mut self, owner: i64) {
        self.owners.retain(|o| o.character_id != owner);
        self.lines.retain(|l| l.owner != owner);
        let lines = &self.lines;
        self.prices
            .retain(|kind, _| lines.iter().any(|l| l.type_id == *kind));
    }

    /// Nothing from an excluded source may be stored, and every mark must
    /// be a real positive price.
    fn valid(&self) -> bool {
        let owner = |id: i64| self.owners.iter().find(|o| o.character_id == id);
        !self.owners.is_empty()
            && self.taken_at > 0
            && self.owners.iter().all(|o| {
                o.character_id > 0
                    && o.excluded_units >= 0
                    && o.escrow >= 0
                    && (o.cash.included() || o.balance == 0)
                    && (o.orders.included() || o.escrow == 0)
            })
            && self.lines.iter().all(|l| {
                owner(l.owner).is_some_and(|o| {
                    (l.held == 0 || o.holdings.included()) && (l.listed == 0 || o.orders.included())
                }) && l.type_id > 0
                    && l.held >= 0
                    && l.listed >= 0
                    && l.units() > 0
            })
            && self
                .prices
                .iter()
                .all(|(kind, price)| price.is_finite() && *price > 0.0 && *kind > 0)
    }
}

fn invalid() -> AppError {
    AppError::Message("[DB] wealth snapshot is incomplete".to_owned())
}

/// The pilot's retention limit, falling back to the default when the stored
/// value is missing or no longer one of the offered choices.
pub fn retention(db: &Connection) -> AppResult<usize> {
    let stored = repositories::get_setting(db, RETENTION_KEY)?;
    Ok(stored
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| RETENTION_CHOICES.contains(v))
        .unwrap_or(DEFAULT_RETAINED))
}

/// Store a new limit and drop the oldest snapshots beyond it at once.
pub fn set_retention(db: &Connection, keep: usize) -> AppResult<()> {
    if !RETENTION_CHOICES.contains(&keep) {
        return Err(invalid());
    }
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    repositories::set_setting(&tx, RETENTION_KEY, &keep.to_string())?;
    let removed = prune(&tx, keep)?;
    tx.commit()?;
    tracing::debug!(keep, removed, "[WALLET] wealth retention updated");
    Ok(())
}

fn prune(tx: &Transaction<'_>, keep: usize) -> AppResult<usize> {
    let keep = i64::try_from(keep).map_err(|_| invalid())?;
    Ok(tx.execute(
        "DELETE FROM wealth_snapshots WHERE snapshot_id NOT IN (
            SELECT snapshot_id FROM wealth_snapshots
            ORDER BY taken_at DESC, snapshot_id DESC LIMIT ?1)",
        [keep],
    )?)
}

/// Insert one snapshot and apply the retention limit in the same write.
/// Every owner must still be a linked pilot.
pub fn save(db: &Connection, snapshot: &Snapshot) -> AppResult<i64> {
    if !snapshot.valid() {
        return Err(invalid());
    }
    let keep = retention(db)?;
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO wealth_snapshots (taken_at, hub, priced_at) VALUES (?1, ?2, ?3)",
        params![snapshot.taken_at, snapshot.hub, snapshot.priced_at],
    )?;
    let id = tx.last_insert_rowid();
    {
        let mut owners = tx.prepare(
            "INSERT INTO wealth_owners (snapshot_id, character_id, cash, holdings, orders,
                balance, escrow, observed_at, excluded_units)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for o in &snapshot.owners {
            owners.execute(params![
                id,
                o.character_id,
                o.cash.key(),
                o.holdings.key(),
                o.orders.key(),
                o.balance,
                o.escrow,
                o.observed_at,
                o.excluded_units,
            ])?;
        }
        let mut lines = tx.prepare(
            "INSERT INTO wealth_lines (snapshot_id, character_id, type_id, place_id,
                held, listed, price)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for l in &snapshot.lines {
            lines.execute(params![
                id,
                l.owner,
                l.type_id,
                l.place,
                l.held,
                l.listed,
                snapshot.prices.get(&l.type_id),
            ])?;
        }
    }
    let removed = prune(&tx, keep)?;
    tx.commit()?;
    tracing::debug!(
        owners = snapshot.owners.len(),
        lines = snapshot.lines.len(),
        removed,
        "[WALLET] saved wealth snapshot"
    );
    Ok(id)
}

/// Every retained snapshot, oldest first, read from one SQLite snapshot.
/// This needs no network, so prior views stay comparable offline.
pub fn list(db: &Connection) -> AppResult<Vec<Snapshot>> {
    let tx = db.unchecked_transaction()?;
    let mut snapshots = Vec::new();
    let mut index = BTreeMap::new();
    {
        let mut headers = tx.prepare(
            "SELECT snapshot_id, taken_at, hub, priced_at FROM wealth_snapshots
             ORDER BY taken_at, snapshot_id",
        )?;
        let rows = headers.query_map([], |row| {
            Ok(Snapshot {
                id: row.get(0)?,
                taken_at: row.get(1)?,
                hub: row.get(2)?,
                priced_at: row.get(3)?,
                owners: Vec::new(),
                lines: Vec::new(),
                prices: BTreeMap::new(),
            })
        })?;
        for snapshot in rows {
            let snapshot = snapshot?;
            index.insert(snapshot.id, snapshots.len());
            snapshots.push(snapshot);
        }
        let mut owners = tx.prepare(
            "SELECT snapshot_id, character_id, cash, holdings, orders, balance, escrow,
                observed_at, excluded_units
             FROM wealth_owners ORDER BY snapshot_id, character_id",
        )?;
        let mut rows = owners.query([])?;
        while let Some(row) = rows.next()? {
            let basis = |column: usize| -> AppResult<Basis> {
                Basis::parse(&row.get::<_, String>(column)?).ok_or_else(invalid)
            };
            let owner = Owner {
                character_id: row.get(1)?,
                cash: basis(2)?,
                holdings: basis(3)?,
                orders: basis(4)?,
                balance: row.get(5)?,
                escrow: row.get(6)?,
                observed_at: row.get(7)?,
                excluded_units: row.get(8)?,
            };
            if let Some(&at) = index.get(&row.get::<_, i64>(0)?) {
                snapshots[at].owners.push(owner);
            }
        }
        let mut lines = tx.prepare(
            "SELECT snapshot_id, character_id, type_id, place_id, held, listed, price
             FROM wealth_lines ORDER BY snapshot_id, character_id, type_id, place_id",
        )?;
        let mut rows = lines.query([])?;
        while let Some(row) = rows.next()? {
            let Some(&at) = index.get(&row.get::<_, i64>(0)?) else {
                continue;
            };
            let line = Line {
                owner: row.get(1)?,
                type_id: row.get(2)?,
                place: row.get(3)?,
                held: row.get(4)?,
                listed: row.get(5)?,
            };
            let snapshot = &mut snapshots[at];
            if let Some(price) = row.get::<_, Option<f64>>(6)? {
                snapshot.prices.insert(line.type_id, price);
            }
            snapshot.lines.push(line);
        }
    }
    tx.commit()?;
    snapshots.retain(|s| !s.owners.is_empty());
    tracing::debug!(count = snapshots.len(), "[WALLET] loaded wealth history");
    Ok(snapshots)
}

/// Remove one pilot's contributions from every snapshot. Snapshots left
/// without any pilot disappear with it. Succeeds only once a committed
/// write leaves no row of that pilot behind.
pub fn forget(db: &Connection, owner: i64) -> AppResult<usize> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let removed = tx.execute("DELETE FROM wealth_owners WHERE character_id = ?1", [owner])?;
    let left: i64 = tx.query_row(
        "SELECT (SELECT COUNT(*) FROM wealth_owners WHERE character_id = ?1)
              + (SELECT COUNT(*) FROM wealth_lines WHERE character_id = ?1)",
        [owner],
        |row| row.get(0),
    )?;
    if left != 0 {
        return Err(AppError::Message(
            "[DB] wealth history purge left rows behind".to_owned(),
        ));
    }
    tx.commit()?;
    tracing::debug!(removed, "[WALLET] forgot one pilot's wealth history");
    Ok(removed)
}

/// Remove all wealth history.
pub fn clear(db: &Connection) -> AppResult<()> {
    let removed = db.execute("DELETE FROM wealth_snapshots", [])?;
    tracing::debug!(removed, "[WALLET] cleared wealth history");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db, repositories::CharacterRow};

    const LYRA: i64 = 90_000_001;
    const ORION: i64 = 90_000_002;

    fn pilot(conn: &Connection, id: i64) {
        repositories::upsert_character(
            conn,
            &CharacterRow {
                character_id: id,
                name: "Pilot".into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn owner(id: i64, balance: i64) -> Owner {
        Owner {
            character_id: id,
            cash: Basis::Included,
            holdings: Basis::Included,
            orders: Basis::Included,
            balance,
            escrow: 500,
            observed_at: Some(100),
            excluded_units: 1,
        }
    }

    fn snapshot(taken_at: i64, owners: &[i64]) -> Snapshot {
        Snapshot {
            id: 0,
            taken_at,
            hub: "Jita".into(),
            priced_at: Some(taken_at - 10),
            owners: owners.iter().map(|&id| owner(id, 1_000)).collect(),
            lines: owners
                .iter()
                .map(|&id| Line {
                    owner: id,
                    type_id: 34,
                    place: 60_003_760,
                    held: 10,
                    listed: 2,
                })
                .collect(),
            prices: BTreeMap::from([(34, 5.25)]),
        }
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn wealth_reconciliation_history_round_trips_and_honors_retention() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        pilot(&conn, ORION);
        assert_eq!(retention(&conn).unwrap(), DEFAULT_RETAINED);
        let first = snapshot(1_000, &[LYRA, ORION]);
        let id = save(&conn, &first).unwrap();
        let loaded = list(&conn).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], Snapshot { id, ..first });

        for at in 2..=8 {
            save(&conn, &snapshot(at * 1_000, &[LYRA])).unwrap();
        }
        set_retention(&conn, 7).unwrap();
        let kept = list(&conn).unwrap();
        assert_eq!(kept.len(), 7);
        assert_eq!(kept[0].taken_at, 2_000, "oldest snapshot is pruned first");
        assert_eq!(retention(&conn).unwrap(), 7);
        save(&conn, &snapshot(9_000, &[LYRA])).unwrap();
        assert_eq!(list(&conn).unwrap().len(), 7, "save applies the limit");
        assert!(set_retention(&conn, 3).is_err(), "only offered limits");
        repositories::set_setting(&conn, RETENTION_KEY, "100000").unwrap();
        assert_eq!(retention(&conn).unwrap(), DEFAULT_RETAINED);
    }

    #[test]
    fn wealth_reconciliation_character_delete_cascades_private_history() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        pilot(&conn, ORION);
        save(&conn, &snapshot(1_000, &[LYRA, ORION])).unwrap();
        save(&conn, &snapshot(2_000, &[ORION])).unwrap();

        // Foreign-key cascade alone, without the explicit delete list.
        conn.execute("DELETE FROM characters WHERE character_id = ?1", [ORION])
            .unwrap();
        let left = list(&conn).unwrap();
        assert_eq!(left.len(), 1, "a snapshot left without pilots is removed");
        assert!(left[0].owners.iter().all(|o| o.character_id == LYRA));
        assert!(left[0].lines.iter().all(|l| l.owner == LYRA));
        let orphans: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM wealth_lines WHERE character_id = ?1",
                [ORION],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);

        assert!(repositories::delete_character(&conn, LYRA).unwrap());
        for table in ["wealth_snapshots", "wealth_owners", "wealth_lines"] {
            assert_eq!(count(&conn, table), 0, "{table} keeps removed history");
        }
    }

    #[test]
    fn wealth_reconciliation_forget_and_clear_are_pilot_controlled() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        pilot(&conn, ORION);
        save(&conn, &snapshot(1_000, &[LYRA, ORION])).unwrap();
        save(&conn, &snapshot(2_000, &[LYRA])).unwrap();
        assert_eq!(forget(&conn, LYRA).unwrap(), 2);
        let left = list(&conn).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].owners.len(), 1);
        assert_eq!(left[0].owners[0].character_id, ORION);
        assert!(repositories::get_character(&conn, LYRA).unwrap().is_some());
        clear(&conn).unwrap();
        for table in ["wealth_snapshots", "wealth_owners", "wealth_lines"] {
            assert_eq!(count(&conn, table), 0);
        }
    }

    #[test]
    fn wealth_reconciliation_rejects_excluded_source_rows_and_unlinked_pilots() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        let mut hidden = snapshot(1_000, &[LYRA]);
        hidden.owners[0].holdings = Basis::Denied;
        assert!(save(&conn, &hidden).is_err(), "denied holdings stored");
        let mut escrow = snapshot(1_000, &[LYRA]);
        escrow.owners[0].orders = Basis::NotObserved;
        escrow.lines[0].listed = 0;
        assert!(save(&conn, &escrow).is_err(), "unobserved escrow stored");
        let mut free = snapshot(1_000, &[LYRA]);
        free.prices.insert(34, 0.0);
        assert!(
            save(&conn, &free).is_err(),
            "a zero mark stands in for a quote"
        );
        assert!(save(&conn, &snapshot(1_000, &[ORION])).is_err());
        let mut overlap = snapshot(1_000, &[LYRA]);
        overlap.owners[0].orders = Basis::Conflict;
        assert!(
            save(&conn, &overlap).is_err(),
            "overlapping listings stored"
        );
        assert_eq!(
            count(&conn, "wealth_snapshots"),
            0,
            "failed saves roll back"
        );

        // Isolated sources are kept as labels only and read back intact.
        for basis in Basis::ALL {
            assert_eq!(Basis::parse(basis.key()), Some(basis));
        }
        let mut isolated = snapshot(1_000, &[LYRA]);
        isolated.owners[0].orders = Basis::Conflict;
        isolated.owners[0].escrow = 0;
        isolated.lines[0].listed = 0;
        let id = save(&conn, &isolated).unwrap();
        assert_eq!(list(&conn).unwrap(), vec![Snapshot { id, ..isolated }]);
        let mut expired = snapshot(2_000, &[LYRA]);
        expired.owners[0].holdings = Basis::Stale;
        assert!(save(&conn, &expired).is_err(), "expired holdings stored");
    }
}
