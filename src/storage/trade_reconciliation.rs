//! Realized trading ledger rows (#691). Only what lot matching needs is
//! copied out of wallet transactions and journal lines, in hundredths of
//! ISK. Every row cascades from `characters`, and replaying an ESI page
//! rewrites the same `(pilot, id)` row instead of adding a second one.
//! Moves between pilots exist only when a pilot records one explicitly.

use rusqlite::{params, Connection, Transaction, TransactionBehavior};

use crate::error::AppResult;
use crate::esi::models::{WalletJournalItem, WalletTransactionItem};
use crate::trade_calculator::{isk_cents, MAX_CENTS};

/// One wallet transaction. `id` is the ESI transaction id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fill {
    pub owner: i64,
    pub id: i64,
    pub at: i64,
    pub type_id: i64,
    pub location: i64,
    pub units: i64,
    pub unit_cents: i64,
    pub buy: bool,
    /// False when the trade used a corporation wallet.
    pub personal: bool,
}

impl Fill {
    pub fn gross(&self) -> i64 {
        self.unit_cents.saturating_mul(self.units)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FeeKind {
    SalesTax,
    Broker,
}

impl FeeKind {
    pub const ALL: [Self; 2] = [Self::SalesTax, Self::Broker];

    fn key(self) -> &'static str {
        match self {
            Self::SalesTax => "sales_tax",
            Self::Broker => "broker",
        }
    }

    fn parse(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }

    /// The wallet journal entries this ledger reads. Every other journal
    /// line, such as donations, contracts and bounties, is not a trade.
    fn from_ref_type(ref_type: &str) -> Option<Self> {
        match ref_type {
            "transaction_tax" => Some(Self::SalesTax),
            "brokers_fee" => Some(Self::Broker),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SalesTax => "Sales tax",
            Self::Broker => "Broker and relist fees",
        }
    }
}

/// One fee line from the wallet journal. `cents` is positive when paid.
/// `trade` is the transaction the journal names, if it names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fee {
    pub owner: i64,
    pub id: i64,
    pub at: i64,
    pub kind: FeeKind,
    pub cents: i64,
    pub trade: Option<i64>,
}

/// Units a pilot moved to another of their pilots, recorded against the
/// receiving pilot's sale they back. Applied just before that sale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub id: i64,
    pub from: i64,
    pub to: i64,
    pub type_id: i64,
    pub units: i64,
    pub sale: i64,
    pub at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    pub fills: Vec<Fill>,
    pub fees: Vec<Fee>,
    pub transfers: Vec<Transfer>,
}

impl Ledger {
    /// Drop every row that mentions `owner`.
    pub fn forget(&mut self, owner: i64) {
        self.fills.retain(|f| f.owner != owner);
        self.fees.retain(|f| f.owner != owner);
        self.transfers.retain(|t| t.from != owner && t.to != owner);
    }

    /// Keep only rows whose pilots are all still on the roster.
    pub fn retain_pilots(&mut self, roster: &[i64]) {
        self.fills.retain(|f| roster.contains(&f.owner));
        self.fees.retain(|f| roster.contains(&f.owner));
        self.transfers
            .retain(|t| roster.contains(&t.from) && roster.contains(&t.to));
    }
}

fn timestamp(date: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|t| t.timestamp())
}

/// Wallet transactions as fills. Rows with a missing id, item, quantity,
/// price or date are rejected and counted, never guessed.
pub fn fills_from(owner: i64, rows: &[WalletTransactionItem]) -> (Vec<Fill>, usize) {
    let mut fills = Vec::with_capacity(rows.len());
    for row in rows {
        let unit_cents = isk_cents(row.unit_price).filter(|c| *c > 0);
        let fill = (row.transaction_id > 0 && row.type_id > 0 && row.quantity > 0)
            .then_some(())
            .and(unit_cents)
            .filter(|c| c.checked_mul(row.quantity).is_some_and(|g| g <= MAX_CENTS))
            .zip(timestamp(&row.date))
            .map(|(unit_cents, at)| Fill {
                owner,
                id: row.transaction_id,
                at,
                type_id: row.type_id,
                location: row.location_id,
                units: row.quantity,
                unit_cents,
                buy: row.is_buy,
                personal: row.is_personal,
            });
        fills.extend(fill);
    }
    let rejected = rows.len() - fills.len();
    (fills, rejected)
}

/// Sales tax and broker fee lines from the journal. A fee is tied to a
/// trade only when the journal names that market transaction.
pub fn fees_from(owner: i64, rows: &[WalletJournalItem]) -> Vec<Fee> {
    rows.iter()
        .filter(|row| row.id > 0)
        .filter_map(|row| {
            let kind = FeeKind::from_ref_type(&row.ref_type)?;
            let cents = isk_cents(-row.amount).filter(|c| *c != 0)?;
            let trade = row
                .context_id
                .filter(|id| *id > 0)
                .filter(|_| row.context_id_type.as_deref() == Some("market_transaction_id"));
            Some(Fee {
                owner,
                id: row.id,
                at: timestamp(&row.date)?,
                kind,
                cents,
                trade,
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    pub fills: usize,
    pub fees: usize,
    pub rejected: usize,
}

fn immediate(db: &Connection) -> AppResult<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        db,
        TransactionBehavior::Immediate,
    )?)
}

/// Store one pilot's wallet pages. Replaying pages already stored changes
/// nothing: each `(pilot, transaction)` and `(pilot, journal line)` is one
/// row, rewritten in place.
pub fn record(
    db: &Connection,
    owner: i64,
    journal: &[WalletJournalItem],
    transactions: &[WalletTransactionItem],
) -> AppResult<Recorded> {
    let (fills, rejected) = fills_from(owner, transactions);
    let fees = fees_from(owner, journal);
    let tx = immediate(db)?;
    {
        let mut put = tx.prepare(
            "INSERT INTO trade_fills (character_id, transaction_id, at, type_id, location_id, \
             units, unit_cents, is_buy, is_personal) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(character_id, transaction_id) DO UPDATE SET at = excluded.at, \
             type_id = excluded.type_id, location_id = excluded.location_id, \
             units = excluded.units, unit_cents = excluded.unit_cents, \
             is_buy = excluded.is_buy, is_personal = excluded.is_personal",
        )?;
        for f in &fills {
            put.execute(params![
                f.owner,
                f.id,
                f.at,
                f.type_id,
                f.location,
                f.units,
                f.unit_cents,
                f.buy,
                f.personal
            ])?;
        }
        let mut put = tx.prepare(
            "INSERT INTO trade_fees (character_id, journal_id, at, kind, cents, trade_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(character_id, journal_id) DO UPDATE \
             SET at = excluded.at, kind = excluded.kind, cents = excluded.cents, \
             trade_id = excluded.trade_id",
        )?;
        for f in &fees {
            put.execute(params![f.owner, f.id, f.at, f.kind.key(), f.cents, f.trade])?;
        }
    }
    tx.commit()?;
    let recorded = Recorded {
        fills: fills.len(),
        fees: fees.len(),
        rejected,
    };
    tracing::debug!(
        fills = recorded.fills,
        fees = recorded.fees,
        rejected = recorded.rejected,
        "[DB] stored trade ledger rows"
    );
    Ok(recorded)
}

/// Every stored row for pilots still on the roster.
pub fn load(db: &Connection) -> AppResult<Ledger> {
    let mut ledger = Ledger::default();
    let mut rows = db.prepare(
        "SELECT character_id, transaction_id, at, type_id, location_id, units, unit_cents, \
         is_buy, is_personal FROM trade_fills ORDER BY at, transaction_id",
    )?;
    ledger.fills = rows
        .query_map([], |r| {
            Ok(Fill {
                owner: r.get(0)?,
                id: r.get(1)?,
                at: r.get(2)?,
                type_id: r.get(3)?,
                location: r.get(4)?,
                units: r.get(5)?,
                unit_cents: r.get(6)?,
                buy: r.get(7)?,
                personal: r.get(8)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let mut rows = db.prepare(
        "SELECT character_id, journal_id, at, kind, cents, trade_id FROM trade_fees \
         ORDER BY at, journal_id",
    )?;
    let fees = rows
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    ledger.fees = fees
        .into_iter()
        .filter_map(|(owner, id, at, kind, cents, trade)| {
            Some(Fee {
                owner,
                id,
                at,
                kind: FeeKind::parse(&kind)?,
                cents,
                trade,
            })
        })
        .collect();
    let mut rows = db.prepare(
        "SELECT transfer_id, from_id, to_id, type_id, units, sale_id, at FROM trade_transfers \
         ORDER BY transfer_id",
    )?;
    ledger.transfers = rows
        .query_map([], |r| {
            Ok(Transfer {
                id: r.get(0)?,
                from: r.get(1)?,
                to: r.get(2)?,
                type_id: r.get(3)?,
                units: r.get(4)?,
                sale: r.get(5)?,
                at: r.get(6)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    tracing::debug!(
        fills = ledger.fills.len(),
        fees = ledger.fees.len(),
        transfers = ledger.transfers.len(),
        "[DB] loaded trade ledger"
    );
    Ok(ledger)
}

/// Keep one explicit move. Recording the same move for the same sale
/// twice keeps the first.
pub fn add_transfer(db: &Connection, t: &Transfer) -> AppResult<()> {
    db.execute(
        "INSERT INTO trade_transfers (from_id, to_id, type_id, units, sale_id, at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(to_id, sale_id, from_id) DO NOTHING",
        params![t.from, t.to, t.type_id, t.units, t.sale, t.at],
    )?;
    tracing::debug!("[DB] recorded a move between pilots");
    Ok(())
}

pub fn remove_transfer(db: &Connection, id: i64) -> AppResult<()> {
    db.execute(
        "DELETE FROM trade_transfers WHERE transfer_id = ?1",
        params![id],
    )?;
    tracing::debug!("[DB] removed a move between pilots");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db, repositories};

    const LYRA: i64 = 900_000_001;
    const ORION: i64 = 900_000_002;

    fn pilot(conn: &Connection, id: i64) {
        repositories::upsert_character(
            conn,
            &repositories::CharacterRow {
                character_id: id,
                name: "Pilot".into(),
                corporation_id: 1,
                alliance_id: None,
                is_active: false,
            },
        )
        .unwrap();
    }

    fn sale(id: i64, quantity: i64, price: f64) -> WalletTransactionItem {
        WalletTransactionItem {
            transaction_id: id,
            journal_ref_id: id + 1,
            date: "2026-12-01T10:00:00Z".into(),
            type_id: 34,
            quantity,
            unit_price: price,
            is_buy: false,
            is_personal: true,
            client_id: 1,
            location_id: 60003760,
        }
    }

    fn journal(id: i64, ref_type: &str, amount: f64, trade: Option<i64>) -> WalletJournalItem {
        WalletJournalItem {
            id,
            amount,
            date: "2026-12-01T10:00:00Z".into(),
            ref_type: ref_type.into(),
            context_id: trade,
            context_id_type: trade.map(|_| "market_transaction_id".into()),
            ..Default::default()
        }
    }

    fn count(conn: &Connection, table: &str, owner: i64) -> i64 {
        let column = if table == "trade_transfers" {
            "from_id = ?1 OR to_id"
        } else {
            "character_id"
        };
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
            params![owner],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn realized_trade_return_replayed_pages_store_each_row_once() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        let transactions = vec![sale(7, 1, 130.0), sale(8, 2, 0.0)];
        let journal = vec![
            journal(70, "transaction_tax", -5.0, Some(7)),
            journal(71, "brokers_fee", -3.0, None),
            journal(72, "player_donation", -1_000.0, None),
            journal(73, "market_transaction", 130.0, Some(7)),
        ];
        let first = record(&conn, LYRA, &journal, &transactions).unwrap();
        assert_eq!(
            first,
            Recorded {
                fills: 1,
                fees: 2,
                rejected: 1
            }
        );
        let once = load(&conn).unwrap();
        // The same pages again, and again overlapping themselves.
        let doubled: Vec<_> = transactions.iter().chain(&transactions).cloned().collect();
        let doubled_journal: Vec<_> = journal.iter().chain(&journal).cloned().collect();
        record(&conn, LYRA, &doubled_journal, &doubled).unwrap();
        assert_eq!(load(&conn).unwrap(), once);
        assert_eq!(count(&conn, "trade_fills", LYRA), 1);
        assert_eq!(count(&conn, "trade_fees", LYRA), 2);
        let tax = &once.fees[0];
        assert_eq!(
            (tax.kind, tax.cents, tax.trade),
            (FeeKind::SalesTax, 500, Some(7))
        );
        assert_eq!(once.fills[0].unit_cents, 13_000);
    }

    #[test]
    fn realized_trade_return_removed_pilot_rows_cascade_with_the_character() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        pilot(&conn, ORION);
        for owner in [LYRA, ORION] {
            record(
                &conn,
                owner,
                &[journal(70, "transaction_tax", -5.0, Some(7))],
                &[sale(7, 1, 130.0)],
            )
            .unwrap();
        }
        let move_ = Transfer {
            id: 0,
            from: LYRA,
            to: ORION,
            type_id: 34,
            units: 1,
            sale: 7,
            at: 1,
        };
        add_transfer(&conn, &move_).unwrap();
        add_transfer(&conn, &move_).unwrap();
        assert_eq!(load(&conn).unwrap().transfers.len(), 1, "one move per sale");
        assert!(repositories::delete_character(&conn, LYRA).unwrap());
        for table in ["trade_fills", "trade_fees", "trade_transfers"] {
            assert_eq!(count(&conn, table, LYRA), 0, "{table} kept a removed pilot");
        }
        let left = load(&conn).unwrap();
        assert!(left.fills.iter().all(|f| f.owner == ORION));
        assert_eq!(left.fills.len(), 1);
        assert!(left.transfers.is_empty(), "a move needs both pilots");
        // A pilot that was never linked cannot gain rows.
        assert!(record(&conn, LYRA, &[], &[sale(9, 1, 1.0)]).is_err());
    }

    #[test]
    fn realized_trade_return_rejects_self_moves_and_removes_on_request() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, LYRA);
        pilot(&conn, ORION);
        let mut move_ = Transfer {
            id: 0,
            from: LYRA,
            to: LYRA,
            type_id: 34,
            units: 1,
            sale: 7,
            at: 1,
        };
        assert!(add_transfer(&conn, &move_).is_err());
        move_.to = ORION;
        move_.units = 0;
        assert!(add_transfer(&conn, &move_).is_err());
        move_.units = 2;
        add_transfer(&conn, &move_).unwrap();
        let id = load(&conn).unwrap().transfers[0].id;
        remove_transfer(&conn, id).unwrap();
        assert!(load(&conn).unwrap().transfers.is_empty());
    }
}
