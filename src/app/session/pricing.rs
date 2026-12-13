//! Price only the materials still missing at the selected preparation station.
use crate::{
    app::basket::Hub,
    esi::endpoints::basket::{BasketClient, MAX_TYPES},
    industry_dag::make_vs_buy::{basket::Snapshot, station_fill},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quote {
    /// Best eligible ask times each shortage, ignoring depth. A lower bound only.
    pub low: f64,
    /// Cost to fill every shortage across the visible sell orders.
    pub total: f64,
    pub observed_at: i64,
}

pub async fn fetch(client: BasketClient, hub: Hub, types: BTreeSet<i64>) -> Snapshot {
    let destination = hub.destination;
    if destination.region <= 0
        || destination.station <= 0
        || types.is_empty()
        || types.len() > MAX_TYPES
        || types.iter().any(|&kind| kind <= 0)
    {
        return Snapshot {
            destination,
            books: BTreeMap::new(),
        };
    }
    let ids: Vec<_> = types.into_iter().collect();
    let mut books = client.fetch(destination.region, &ids).await;
    for book in books.values_mut() {
        book.orders
            .retain(|o| !o.is_buy_order && o.location_id == destination.station);
    }
    tracing::debug!(types = books.len(), "[MARKET] fetched session station asks");
    Snapshot { destination, books }
}

pub fn quote(
    snapshot: Option<&Snapshot>,
    hub: Hub,
    missing: &BTreeMap<i64, i64>,
    now: i64,
) -> Result<Quote, &'static str> {
    const INVALID: &str = "Invalid sell order · refresh station quotes";
    const SHORT: &str = "Too few units for sale · check another station";
    const MAX_EXACT_UNITS: i64 = 1_i64 << f64::MANTISSA_DIGITS;
    if missing.len() > MAX_TYPES {
        return Err("Too many materials · split the goal into smaller purchases");
    }
    if missing.is_empty()
        || missing
            .iter()
            .any(|(&kind, &units)| kind <= 0 || !(1..=MAX_EXACT_UNITS).contains(&units))
    {
        return Err("Check the missing material quantities");
    }
    let snapshot = snapshot.ok_or("Prices unknown · refresh station quotes")?;
    let station = hub.destination.station;
    let mut result = Quote {
        low: 0.0,
        total: 0.0,
        observed_at: now,
    };
    for (&kind, &units) in missing {
        let book = snapshot
            .book(hub.destination, kind, now)
            .map_err(|issue| match issue {
                "Destination changed" => "Station changed · refresh station quotes",
                "Expired quote" => "Stale price · refresh station quotes",
                "Market rate limit" => "Market rate limit · retry later",
                "Refresh limit reached" => "Market page limit · try a smaller purchase",
                _ => "Missing or incomplete market page · refresh station quotes",
            })?;
        let mut best = f64::INFINITY;
        for ask in book
            .orders
            .iter()
            .filter(|o| !o.is_buy_order && o.location_id == station && o.type_id == kind)
        {
            // station_fill skips malformed levels. A session must not base a
            // spending decision on the surviving fraction of a broken book.
            if !ask.price.is_finite()
                || ask.price <= 0.0
                || ask.price > 1e18
                || ask.volume_total > i64::from(i32::MAX)
                || !(1..=ask.volume_total).contains(&ask.volume_remain)
                || !(1..=ask.volume_total).contains(&ask.min_volume)
            {
                return Err(INVALID);
            }
            if units >= ask.min_volume.min(ask.volume_remain) {
                best = best.min(ask.price);
            }
        }
        let fill = station_fill(&book.orders, station, kind, units, false);
        if !fill.complete {
            return Err(SHORT);
        }
        result.low += best * units as f64;
        result.total += fill.total_cost;
        result.observed_at = result.observed_at.min(book.observed_at);
        if !result.low.is_finite() || !result.total.is_finite() {
            return Err(INVALID);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::basket::HUBS,
        esi::{
            endpoints::basket::{Book, BookIssue},
            models::RegionalOrder,
        },
    };

    const NOW: i64 = 1_700_000_000;
    const HUB: Hub = HUBS[0];

    fn ask(kind: i64, units: i64, price: f64) -> RegionalOrder {
        RegionalOrder {
            type_id: kind,
            location_id: HUB.destination.station,
            volume_total: units,
            volume_remain: units,
            min_volume: 1,
            price,
            ..Default::default()
        }
    }

    fn fixture() -> Snapshot {
        let book = |age, orders| Book {
            orders,
            pages: 1,
            expected: 1,
            observed_at: NOW - age,
            expires_at: NOW + 60,
            issue: None,
        };
        Snapshot {
            destination: HUB.destination,
            books: BTreeMap::from([
                (1, book(10, vec![ask(1, 3, 8.), ask(1, 1, 5.)])),
                (2, book(20, vec![ask(2, 2, 10.)])),
            ]),
        }
    }

    #[test]
    fn session_next_step_quotes_only_eligible_station_asks_at_full_depth() {
        let mut snapshot = fixture();
        let orders = &mut snapshot.books.get_mut(&1).unwrap().orders;
        orders.push(RegionalOrder {
            is_buy_order: true,
            ..ask(1, 10, 1.)
        });
        orders.push(RegionalOrder {
            location_id: HUBS[1].destination.station,
            ..ask(1, 10, 2.)
        });
        orders.push(RegionalOrder {
            min_volume: 5,
            ..ask(1, 10, 3.)
        });
        let needs = BTreeMap::from([(1, 4), (2, 2)]);
        assert_eq!(
            quote(Some(&snapshot), HUB, &needs, NOW),
            Ok(Quote {
                low: 40.,
                total: 49.,
                observed_at: NOW - 20
            })
        );
        assert!(quote(Some(&snapshot), HUBS[1], &needs, NOW).is_err());
        let larger = quote(Some(&snapshot), HUB, &BTreeMap::from([(1, 6)]), NOW).unwrap();
        assert_eq!(larger.total, 18.);
        assert!(quote(Some(&snapshot), HUB, &BTreeMap::from([(2, 3)]), NOW).is_err());
    }

    #[test]
    fn session_next_step_missing_market_page_or_expired_book_blocks_whole_quote() {
        let needs = BTreeMap::from([(1, 4), (2, 2)]);
        assert!(quote(None, HUB, &needs, NOW).is_err());
        let mut snapshot = fixture();
        snapshot.books.remove(&2);
        assert!(quote(Some(&snapshot), HUB, &needs, NOW).is_err());
        let changes: [fn(&mut Book); 4] = [
            |b| b.expected = 2,
            |b| b.issue = Some(BookIssue::Unavailable),
            |b| b.observed_at = NOW + 1,
            |b| b.expires_at = NOW,
        ];
        for change in changes {
            let mut snapshot = fixture();
            change(snapshot.books.get_mut(&2).unwrap());
            assert!(quote(Some(&snapshot), HUB, &needs, NOW).is_err());
        }
    }

    #[test]
    fn session_next_step_bad_amounts_never_count_as_affordable() {
        let snapshot = fixture();
        for units in [-1, 0, i64::MAX] {
            assert!(quote(Some(&snapshot), HUB, &BTreeMap::from([(1, units)]), NOW).is_err());
        }
        for price in [0., -1., f64::NAN, f64::INFINITY, f64::MAX] {
            let mut snapshot = fixture();
            snapshot.books.get_mut(&1).unwrap().orders[0].price = price;
            assert!(quote(Some(&snapshot), HUB, &BTreeMap::from([(1, 1)]), NOW).is_err());
        }
        let mut snapshot = fixture();
        snapshot.books.get_mut(&1).unwrap().orders[0].volume_remain = i64::MAX;
        assert!(quote(Some(&snapshot), HUB, &BTreeMap::from([(1, 1)]), NOW).is_err());
    }
}
