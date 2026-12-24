//! From the mix worth running to the steps worth taking today, given what
//! is already listed, building or in the hangar.

use std::collections::{BTreeMap, HashMap};

use super::{
    expected_return, job_cost, job_volume, net_per_unit, sale_price, Account, Candidate, Line,
    Market, Plan, Policy, Quote, Reason, Resources, Step, Way, Work,
};
use crate::trade_calculator::{isk_cents, SaleFees};

/// What a day of having money back is worth when the allocator found no use
/// for more cash: a floor, so stale stock still gets repriced.
const IDLE_MONEY: f64 = 0.002;
/// A listing that never changes still sells about a quarter of what a
/// best-priced one does.
const STALE_PACE: f64 = 0.25;

struct Draft {
    line: Line,
    /// Expected worth after the cash it ties up is paid for.
    value: f64,
    /// Chosen by the allocator, or needed to finish something started.
    first: bool,
    orders: usize,
    job: bool,
    /// Which candidate it came from, so one group acts once a day.
    group: Option<usize>,
}

struct Budget {
    cash: f64,
    minutes: f64,
    orders: HashMap<i64, usize>,
    jobs: HashMap<i64, usize>,
}

fn modify_fee(fees: SaleFees, old: f64, new: f64, units: i64) -> Option<f64> {
    let gross = |price: f64| isk_cents(price * units as f64);
    fees.modify_fee_cents(gross(old)?, gross(new)?)
        .map(|c| c as f64 / 100.0)
}

pub(super) fn today(
    account: &Account,
    market: &Market,
    policy: &Policy,
    sized: &[(Candidate, f64)],
    worth: Resources,
) -> Plan {
    let home = fill(account, market, policy, sized, worth, 0.0, 0.0, Vec::new());
    let Some((trip, minutes, cash)) = trip(account, market, policy, worth, &home) else {
        return home.0;
    };
    let with_trip = fill(account, market, policy, sized, worth, minutes, cash, trip);
    if with_trip.1 > home.1 {
        with_trip.0
    } else {
        home.0
    }
}

#[allow(clippy::too_many_arguments)]
fn fill(
    account: &Account,
    market: &Market,
    policy: &Policy,
    sized: &[(Candidate, f64)],
    worth: Resources,
    trip_minutes: f64,
    trip_cash: f64,
    trip: Vec<Line>,
) -> (Plan, f64) {
    let rate = worth.cash.clamp(IDLE_MONEY, 0.05);
    let mut open: HashMap<i64, usize> = HashMap::new();
    for order in &account.orders {
        *open.entry(order.owner).or_default() += 1;
    }
    let mut running: HashMap<i64, usize> = HashMap::new();
    for job in &account.production {
        *running.entry(job.owner).or_default() += 1;
    }
    let mut budget = Budget {
        cash: account.cash - trip_cash,
        minutes: account.minutes - trip_minutes,
        orders: account
            .pilots
            .iter()
            .map(|p| {
                (
                    p.id,
                    p.order_slots
                        .saturating_sub(open.get(&p.id).copied().unwrap_or(0)),
                )
            })
            .collect(),
        jobs: account
            .pilots
            .iter()
            .map(|p| {
                (
                    p.id,
                    p.job_slots
                        .saturating_sub(running.get(&p.id).copied().unwrap_or(0)),
                )
            })
            .collect(),
    };
    let fees = |pilot: i64| {
        account
            .pilots
            .iter()
            .find(|p| p.id == pilot)
            .map(|p| p.fees)
    };
    let mut supply: BTreeMap<i64, i64> = BTreeMap::new();
    for h in &account.holdings {
        *supply.entry(h.type_id).or_default() += h.units;
    }
    for o in account.orders.iter().filter(|o| !o.buy) {
        *supply.entry(o.type_id).or_default() += o.units;
    }
    for p in &account.production {
        *supply.entry(p.type_id).or_default() += p.units;
    }
    // The size chosen for each traded item, over all its lot sizes.
    let mut trades: HashMap<i64, f64> = HashMap::new();
    for (candidate, size) in sized {
        if matches!(candidate.work, Work::Trade { .. }) {
            *trades.entry(candidate.type_id).or_default() += size;
        }
    }
    let mut drafts: Vec<Draft> = Vec::new();

    // Goods in the hangar earn nothing until they are listed.
    for h in &account.holdings {
        let Some(quote) = market.quotes.get(&h.type_id) else {
            continue;
        };
        let Some(price) = quote.list_price() else {
            continue;
        };
        let sells = policy.sells(quote, price);
        let listed: i64 = account
            .orders
            .iter()
            .filter(|o| !o.buy && o.type_id == h.type_id)
            .map(|o| o.units)
            .sum();
        if h.units <= 0 || (listed as f64) > (sells * 1.5).max(h.units as f64) {
            continue;
        }
        let Some(pilot) = trader_with_slot(account, &budget, &drafts) else {
            continue;
        };
        let Some(net) = fees(pilot).and_then(|f| net_per_unit(f, price, h.units, 0)) else {
            continue;
        };
        let total = net * h.units as f64;
        let profit = (net - h.unit_cost) * h.units as f64;
        let days = (h.units as f64 / sells.max(1e-6)).min(90.0);
        drafts.push(Draft {
            line: Line {
                type_id: h.type_id,
                pilot,
                step: Step::List {
                    price,
                    units: h.units,
                },
                profit,
                cash: (price * h.units as f64) * 0.01,
                minutes: policy.minutes.place,
                reason: Reason {
                    unit_profit: net - h.unit_cost,
                    margin: (net - h.unit_cost) / h.unit_cost.max(0.01),
                    paper: (net - h.unit_cost) / h.unit_cost.max(0.01),
                    sells_per_day: sells,
                    market_per_day: quote.units_per_day,
                    competitors: quote.asks.near,
                    days,
                },
            },
            value: total * 0.1,
            first: true,
            orders: 1,
            job: false,
            group: None,
        });
    }

    for order in &account.orders {
        let Some(quote) = market.quotes.get(&order.type_id) else {
            continue;
        };
        let Some(fee_rates) = fees(order.owner) else {
            continue;
        };
        if order.buy {
            let Some(best) = quote.bids.best() else {
                continue;
            };
            let beaten = best >= order.price;
            let resale = sale_price(quote)
                .and_then(|ask| net_per_unit(fee_rates, ask, order.units.max(1), 1));
            let target = trades.get(&order.type_id).filter(|size| **size > 0.0);
            let price = if beaten {
                quote.bid_price().unwrap_or(order.price)
            } else {
                order.price
            };
            let expected = resale
                .and_then(|net| expected_return(quote, (net - price) / price, Way::Trade, policy))
                .unwrap_or(-1.0);
            let unit_profit = expected * price;
            // A little less than what would open a new order, so an order is
            // not cancelled and placed again over a rounding.
            let pointless = expected < policy.least_margin * 0.5;
            if pointless || (beaten && target.is_none()) {
                let locked = order.price * order.units as f64;
                drafts.push(Draft {
                    line: Line {
                        type_id: order.type_id,
                        pilot: order.owner,
                        step: Step::Cancel { order: order.id },
                        profit: 0.0,
                        cash: -locked,
                        minutes: policy.minutes.cancel,
                        reason: Reason {
                            unit_profit,
                            margin: expected,
                            competitors: quote.bids.near,
                            market_per_day: quote.units_per_day,
                            ..Reason::default()
                        },
                    },
                    // Money that comes back, and a loss avoided if it fills.
                    value: locked * rate + if pointless { locked * 0.02 } else { 0.0 },
                    first: true,
                    orders: 0,
                    job: false,
                    group: None,
                });
                continue;
            }
            if beaten {
                let Some(fee) = modify_fee(fee_rates, order.price, price, order.units) else {
                    continue;
                };
                let buys = policy.buys(quote, price);
                let more = ((1.0 - STALE_PACE) * buys).min(order.units as f64);
                let gain = more * unit_profit - fee;
                if gain > 0.0 {
                    drafts.push(reprice_draft(
                        order,
                        price,
                        gain,
                        fee,
                        quote,
                        unit_profit,
                        policy,
                    ));
                }
            }
        } else {
            let Some(best) = quote.asks.best() else {
                continue;
            };
            if order.price < best {
                continue;
            }
            let Some(price) = quote.list_price() else {
                continue;
            };
            let Some(fee) = modify_fee(fee_rates, order.price, price, order.units) else {
                continue;
            };
            let sells = policy.sells(quote, price);
            let more = ((1.0 - STALE_PACE) * sells).min(order.units as f64);
            // Money that comes back earns again, and a stale listing keeps
            // falling further behind.
            let patience = 0.02 + rate * order.idle_days.min(14.0);
            let gain = more * price * patience - fee;
            if gain > 0.0 {
                drafts.push(reprice_draft(order, price, gain, fee, quote, 0.0, policy));
            }
        }
    }

    for (candidate, size) in sized {
        let have = supply.get(&candidate.type_id).copied().unwrap_or(0) as f64;
        match &candidate.work {
            Work::Trade { bid, lot, .. } => {
                if account
                    .orders
                    .iter()
                    .any(|o| o.buy && o.type_id == candidate.type_id)
                {
                    continue;
                }
                let full = *lot as f64;
                let scale = if *size > 0.0 { *size } else { 1.0 };
                let units = (full * scale - have).round() as i64;
                if units < 1 || (units as f64) < full * scale * 0.35 {
                    continue;
                }
                let Some(pilot) = trader_with_slot(account, &budget, &drafts) else {
                    continue;
                };
                let spend = bid * units as f64;
                let fee = fees(pilot)
                    .and_then(|f| f.listing_fee_cents(isk_cents(spend)?))
                    .map_or(0.0, |c| c as f64 / 100.0);
                let profit = candidate.reason.unit_profit * units as f64;
                drafts.push(Draft {
                    line: Line {
                        type_id: candidate.type_id,
                        pilot,
                        step: Step::Bid { price: *bid, units },
                        profit,
                        cash: spend + fee,
                        minutes: policy.minutes.place,
                        reason: candidate.reason,
                    },
                    value: profit - worth.cash * spend * candidate.reason.days,
                    first: *size > 0.0,
                    orders: 1,
                    job: false,
                    group: Some(candidate.choice.group),
                });
            }
            Work::Build {
                blueprint,
                pilot,
                runs,
                sells,
                days,
                ..
            } => {
                let copy = &account.blueprints[*blueprint];
                let owner = &account.pilots[*pilot];
                let per_run = market
                    .industry
                    .manufacturing_products(copy.type_id)
                    .and_then(|p| p.first().map(|p| p.quantity))
                    .unwrap_or(1);
                if copy.busy || have > sells * policy.build_cover_days {
                    continue;
                }
                let runs = if *size > 0.0 {
                    ((*runs as f64 * size).round() as i64).max(1)
                } else {
                    *runs
                };
                let Some((materials, fee)) = job_cost(market, copy, runs) else {
                    continue;
                };
                let cost: f64 = materials.iter().map(|m| m.2).sum::<f64>() + fee;
                let units = runs * per_run;
                let profit = candidate.reason.unit_profit * units as f64;
                drafts.push(Draft {
                    line: Line {
                        type_id: candidate.type_id,
                        pilot: owner.id,
                        step: Step::Build {
                            blueprint: copy.item_id,
                            runs,
                            units,
                            materials,
                            fee,
                            days: *days,
                        },
                        profit,
                        cash: cost,
                        minutes: policy.minutes.job,
                        reason: candidate.reason,
                    },
                    value: profit - worth.cash * cost * candidate.reason.days - worth.jobs * days,
                    first: *size > 0.0,
                    orders: 0,
                    job: true,
                    group: Some(candidate.choice.group),
                });
            }
        }
    }

    drafts.sort_by(|a, b| {
        let density = |d: &Draft| d.value / d.line.minutes.max(0.05);
        b.first
            .cmp(&a.first)
            .then(density(b).total_cmp(&density(a)))
            .then(a.line.type_id.cmp(&b.line.type_id))
    });
    let mut plan = Plan {
        trip_minutes,
        ..Plan::default()
    };
    let mut value = 0.0;
    for line in trip {
        let slot = match line.step {
            Step::Haul {
                homeward: false, ..
            } => worth.orders * 2.0 * line.reason.days,
            _ => 0.0,
        };
        value += line.profit - worth.cash * line.cash * line.reason.days - slot;
        plan.lines.push(line);
    }
    let mut done = std::collections::HashSet::new();
    let mut moved = 0.0;
    // Cancelling first lets the freed cash be used in the same session.
    let (mut now, rest): (Vec<Draft>, Vec<Draft>) = drafts
        .into_iter()
        .partition(|d| matches!(d.line.step, Step::Cancel { .. }));
    now.extend(rest);
    for draft in now {
        if draft.value <= 0.0 || draft.group.is_some_and(|g| done.contains(&g)) {
            continue;
        }
        let mut line = draft.line;
        let mut moves = moved;
        if let Step::Build {
            units, materials, ..
        } = &line.step
        {
            moves += job_volume(market, line.type_id, *units, materials);
            let hold = account.hold_m3.max(1.0);
            let runs = (moves / hold).ceil().max(1.0) - (moved / hold).ceil();
            line.minutes += runs * policy.minutes.supply_run;
        }
        if line.minutes > budget.minutes + 1e-9 || line.cash > budget.cash {
            continue;
        }
        let mut pilot = line.pilot;
        if draft.orders > 0 {
            if budget.orders.get(&pilot).copied().unwrap_or(0) < draft.orders {
                let Some(other) = trader_with_slot(account, &budget, &[]) else {
                    continue;
                };
                pilot = other;
            }
            *budget.orders.entry(pilot).or_default() -= draft.orders;
        }
        if draft.job {
            let free = budget.jobs.entry(pilot).or_default();
            if *free == 0 {
                continue;
            }
            *free -= 1;
        }
        moved = moves;
        budget.minutes -= line.minutes;
        budget.cash -= line.cash;
        if let Some(group) = draft.group {
            done.insert(group);
        }
        value += draft.value;
        plan.lines.push(Line { pilot, ..line });
    }
    plan.minutes = account.minutes - budget.minutes;
    plan.cash = account.cash - budget.cash;
    plan.profit = plan
        .lines
        .iter()
        .filter(|l| !matches!(l.step, Step::List { .. }))
        .map(|l| l.profit)
        .sum();
    (plan, value)
}

fn reprice_draft(
    order: &super::OpenOrder,
    price: f64,
    gain: f64,
    fee: f64,
    quote: &Quote,
    unit_profit: f64,
    policy: &Policy,
) -> Draft {
    let extra = if order.buy {
        ((price - order.price) * order.units as f64).max(0.0)
    } else {
        0.0
    };
    Draft {
        line: Line {
            type_id: order.type_id,
            pilot: order.owner,
            step: Step::Reprice {
                order: order.id,
                price,
            },
            profit: 0.0,
            cash: fee + extra,
            minutes: policy.minutes.reprice,
            reason: Reason {
                unit_profit,
                margin: unit_profit / price,
                paper: unit_profit / price,
                sells_per_day: policy.sells(quote, price),
                market_per_day: quote.units_per_day,
                competitors: if order.buy {
                    quote.bids.near
                } else {
                    quote.asks.near
                },
                days: 0.0,
            },
        },
        value: gain,
        first: true,
        orders: 0,
        job: false,
        group: None,
    }
}

/// The pilot with the cheapest fees who still has a free order slot.
fn trader_with_slot(account: &Account, budget: &Budget, _drafts: &[Draft]) -> Option<i64> {
    let mut pilots: Vec<&super::Pilot> = account
        .pilots
        .iter()
        .filter(|p| budget.orders.get(&p.id).copied().unwrap_or(0) > 0)
        .collect();
    pilots.sort_by(|a, b| {
        let net = |p: &super::Pilot| net_per_unit(p.fees, 1e6, 1, 1).unwrap_or(f64::MIN);
        net(b).total_cmp(&net(a)).then(a.id.cmp(&b.id))
    });
    pilots.first().map(|p| p.id)
}

/// The best load for one round trip to the other hub, as lines with the
/// minutes and cash they use. `None` when no load pays for the time.
fn trip(
    account: &Account,
    market: &Market,
    policy: &Policy,
    worth: Resources,
    home: &(Plan, f64),
) -> Option<(Vec<Line>, f64, f64)> {
    let away = market.away?;
    let jumps = 2.0 * f64::from(away.jumps);
    let travel = jumps * policy.minutes.jump + 3.0 * policy.minutes.dock;
    if travel > account.minutes || account.hold_m3 <= 0.0 {
        return None;
    }
    let pilot = account.pilots.iter().max_by(|a, b| {
        let net = |p: &super::Pilot| net_per_unit(p.fees, 1e6, 1, 1).unwrap_or(f64::MIN);
        net(a).total_cmp(&net(b)).then(b.id.cmp(&a.id))
    })?;
    // Cash that the home steps would tie up can be spent here instead, but
    // never money that is not there.
    let mut cash = account.cash;
    let mut minutes = account.minutes - travel;
    let mut free = away.free_orders;
    let mut lines = Vec::new();
    let _ = home;
    for homeward in [false, true] {
        let (from, to) = if homeward {
            (&away.quotes, market.quotes)
        } else {
            (market.quotes, &away.quotes)
        };
        let mut loads: Vec<(f64, f64, Line)> = Vec::new();
        for (&type_id, source) in from {
            let Some(target) = to.get(&type_id) else {
                continue;
            };
            let Some(ask) = source.asks.best() else {
                continue;
            };
            let Some(price) = sale_price(target) else {
                continue;
            };
            if price < ask * (1.0 + policy.least_margin) {
                continue;
            }
            let Some(m3) = (market.volume)(type_id).filter(|v| *v > 0.0) else {
                continue;
            };
            let sells = policy.sells(target, price);
            let listed = if homeward {
                account
                    .holdings
                    .iter()
                    .filter(|h| h.type_id == type_id)
                    .map(|h| h.units)
                    .sum::<i64>()
                    + account
                        .orders
                        .iter()
                        .filter(|o| !o.buy && o.type_id == type_id)
                        .map(|o| o.units)
                        .sum::<i64>()
            } else {
                away.listed.get(&type_id).copied().unwrap_or(0)
            };
            let mut units = (sells * 5.0).floor() as i64 - listed;
            units = units.min((account.hold_m3 * 0.5 / m3) as i64);
            units =
                units.min((super::working_capital(account) * policy.largest_share / ask) as i64);
            if units < 1 {
                continue;
            }
            // Take less when the visible sell orders get expensive.
            let Some(cost) = source.asks.take(units).or_else(|| {
                units = (units / 4).max(1);
                source.asks.take(units)
            }) else {
                continue;
            };
            let Some(net) = net_per_unit(pilot.fees, price, units, 1) else {
                continue;
            };
            let Some(expected) = expected_return(
                target,
                (net * units as f64 - cost) / cost,
                Way::Haul,
                policy,
            ) else {
                continue;
            };
            let profit = expected * cost;
            let days = units as f64 / sells / 2.0 + 1.0;
            let slot = if homeward {
                0.0
            } else {
                worth.orders * 2.0 * days
            };
            let value = profit - worth.cash * cost * days - slot;
            if value <= 0.0 || profit < cost * policy.least_margin {
                continue;
            }
            let volume = m3 * units as f64;
            let score = value / (volume / account.hold_m3 + cost / account.cash.max(1.0) + 0.02);
            loads.push((
                score,
                volume,
                Line {
                    type_id,
                    pilot: pilot.id,
                    step: Step::Haul {
                        units,
                        buy_cost: cost,
                        price,
                        homeward,
                    },
                    profit,
                    cash: cost,
                    minutes: 2.0 * policy.minutes.place,
                    reason: Reason {
                        unit_profit: profit / units as f64,
                        margin: expected,
                        paper: (net * units as f64 - cost) / cost,
                        sells_per_day: sells,
                        market_per_day: target.units_per_day,
                        competitors: target.asks.near,
                        days,
                    },
                },
            ));
        }
        loads.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.2.type_id.cmp(&b.2.type_id)));
        let mut room = account.hold_m3;
        for (_, volume, line) in loads {
            if volume > room
                || line.cash > cash
                || line.minutes > minutes
                || (!homeward && free == 0)
            {
                continue;
            }
            room -= volume;
            cash -= line.cash;
            minutes -= line.minutes;
            if !homeward {
                free -= 1;
            }
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some((lines, account.minutes - minutes, account.cash - cash))
}
