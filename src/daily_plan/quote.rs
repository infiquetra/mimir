//! What one item's market at one hub says this morning: the live order
//! book plus the daily trade history up to yesterday.
//!
//! Nothing here predicts prices. The history is only used to answer two
//! plain questions: how many units change hands on a normal day, and do
//! trades really happen at the prices the book shows today.

use crate::industry_dag::make_vs_buy::{walk_book, BookLevel};
use crate::trade_calculator::{isk_cents, outbid, undercut};

/// Days of history the digest reads.
pub const HISTORY_DAYS: usize = 14;

/// One day of regional trade history.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Day {
    pub average: f64,
    pub highest: f64,
    pub lowest: f64,
    pub volume: f64,
}

/// One side of the book, best price first, without the player's own orders.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Side {
    pub levels: Vec<BookLevel>,
    /// Competing orders within 1% of the best price.
    pub near: u32,
}

impl Side {
    pub fn best(&self) -> Option<f64> {
        self.levels.first().map(|level| level.price)
    }

    /// What `units` cost (or fetch) when taken from this side right now, or
    /// `None` when the visible orders cannot cover them.
    pub fn take(&self, units: i64) -> Option<f64> {
        let fill = walk_book(&self.levels, units);
        (fill.complete && fill.total_cost.is_finite()).then_some(fill.total_cost)
    }
}

/// One item's market digest.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quote {
    pub asks: Side,
    pub bids: Side,
    /// Units traded on a normal day, both sides together.
    pub units_per_day: f64,
    /// The part of those units that buyers take from sell orders.
    pub from_sells: f64,
    /// The part that sellers drop into buy orders.
    pub into_bids: f64,
    /// Medians of the daily average, high and low.
    pub usual: f64,
    pub usual_high: f64,
    pub usual_low: f64,
    history: Vec<Day>,
}

fn median(mut values: Vec<f64>) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

impl Quote {
    /// `history` is oldest first and ends at the latest finished day. Days
    /// without a trade must be present with zero volume, or be passed as a
    /// shorter list together with `days`, the span the list covers.
    pub fn digest(asks: Side, bids: Side, history: &[Day], days: usize) -> Self {
        let start = history.len().saturating_sub(HISTORY_DAYS);
        let traded: Vec<Day> = history[start..]
            .iter()
            .copied()
            .filter(|d| d.volume > 0.0 && d.average > 0.0)
            .collect();
        let span = days.min(HISTORY_DAYS).max(traded.len()).max(1);
        // The two busiest days are left out, so one bulk sale does not set
        // the pace for two weeks.
        let mut volumes: Vec<f64> = traded.iter().map(|d| d.volume).collect();
        volumes.sort_by(f64::total_cmp);
        let kept = volumes.len().saturating_sub(2);
        let units_per_day = if span > 2 {
            volumes[..kept].iter().sum::<f64>() / (span - 2) as f64
        } else {
            0.0
        };
        let usual = median(traded.iter().map(|d| d.average).collect());
        let usual_high = median(traded.iter().map(|d| d.highest).collect());
        let usual_low = median(traded.iter().map(|d| d.lowest).collect());
        // An average close to the ask means most trades took sell orders.
        let share = match (asks.best(), bids.best()) {
            (Some(ask), Some(bid)) if ask > bid && usual > 0.0 => {
                ((usual - bid) / (ask - bid)).clamp(0.1, 0.9)
            }
            _ => 0.5,
        };
        Self {
            asks,
            bids,
            units_per_day,
            from_sells: units_per_day * share,
            into_bids: units_per_day * (1.0 - share),
            usual,
            usual_high,
            usual_low,
            history: traded,
        }
    }

    /// One tick under the cheapest competing sell order.
    pub fn list_price(&self) -> Option<f64> {
        let cents = isk_cents(self.asks.best()?)?;
        undercut(cents).map(|c| c as f64 / 100.0)
    }

    /// One tick over the best competing buy order.
    pub fn bid_price(&self) -> Option<f64> {
        let cents = isk_cents(self.bids.best()?)?;
        outbid(cents).map(|c| c as f64 / 100.0)
    }

    /// Share of recent trading days on which something sold at `price` or
    /// more. A listing above what the item ever fetches does not sell.
    pub fn reaches_up_to(&self, price: f64) -> f64 {
        self.share(|d| d.highest >= price)
    }

    /// Share of recent trading days on which something sold at `price` or
    /// less, so a buy order there would have had a seller.
    pub fn reaches_down_to(&self, price: f64) -> f64 {
        self.share(|d| d.lowest <= price)
    }

    fn share(&self, test: impl Fn(&Day) -> bool) -> f64 {
        if self.history.is_empty() {
            return 0.0;
        }
        self.history.iter().filter(|d| test(d)).count() as f64 / self.history.len() as f64
    }

    pub fn recent(&self) -> &[Day] {
        &self.history
    }
}
