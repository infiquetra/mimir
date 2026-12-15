use super::lp::{self, Depth, Inputs, Verdict};
use super::*;
use crate::esi::endpoints::basket::Book;
use crate::esi::models::{LoyaltyOffer, LoyaltyRequiredItem, RegionalOrder};
use crate::industry_dag::make_vs_buy::basket::{Destination, Snapshot};
use crate::trade_calculator::SaleFees;

const ARIA: i64 = 90_000_001;
const MARCUS: i64 = 90_000_002;
const T0: i64 = 1_795_860_000; // 2026-11-28 10:00 UTC
const MIN: i64 = 60;
const LOOT: i64 = 636;
/// A day after T0: every test run has ended by then.
const LATER: i64 = T0 + 24 * 60 * MIN;

fn run(id: i64, pilot: i64, activity: Activity, start: i64, end: Option<i64>) -> Run {
    Run {
        id,
        pilot,
        activity,
        started_at: start,
        ended_at: end,
        prep_secs: 0,
        travel_secs: 0,
        note: String::new(),
    }
}

fn event(pilot: i64, source: Source, id: i64, at: i64, kind: Kind, cents: i64) -> Observed {
    Observed {
        pilot,
        key: EventKey { source, id },
        at,
        kind,
        part: None,
        cents,
        type_id: 0,
        name: String::new(),
        units: 0,
        estimate: None,
        estimated_at: None,
        what: "Bounty",
    }
}

fn sale(pilot: i64, id: i64, at: i64, units: i64, cents: i64) -> Observed {
    Observed {
        type_id: LOOT,
        units,
        what: "Sale",
        ..event(pilot, Source::Transaction, id, at, Kind::Sale, cents)
    }
}

/// Assign through the same checks the shell uses, giving the line an id.
fn put(ledger: &mut Ledger, e: &Observed, run: i64, now: i64) -> Result<(), Refusal> {
    let mut line = assign(ledger, e, run, now)?;
    line.id = ledger.lines.len() as i64 + 1;
    ledger.lines.push(line);
    Ok(())
}

/// A sale after the run ended, confirmed explicitly.
fn confirm(ledger: &mut Ledger, e: &Observed, run: i64, now: i64) -> Result<(), Refusal> {
    let mut line = assign_late_sale(ledger, e, run, now)?;
    line.id = ledger.lines.len() as i64 + 1;
    ledger.lines.push(line);
    Ok(())
}

fn add(ledger: &mut Ledger, run: i64, entry: Manual) {
    let mut line = manual_line(ledger, run, &entry, LATER).expect("valid manual line");
    line.id = ledger.lines.len() as i64 + 1;
    ledger.lines.push(line);
}

fn cash(kind: Kind, cents: i64, at: i64) -> Manual {
    Manual {
        kind,
        cents,
        type_id: 0,
        units: 0,
        estimate: None,
        at,
    }
}

fn loot(units: i64, estimate: Option<i64>, at: i64) -> Manual {
    Manual {
        kind: Kind::Loot,
        cents: 0,
        type_id: LOOT,
        units,
        estimate,
        at,
    }
}

fn returns(ledger: &Ledger, id: i64) -> RunReturn {
    run_return(ledger, ledger.run(id).unwrap())
}

#[test]
fn activity_returns_worked_example_keeps_unsold_loot_apart_until_sold_once() {
    let now = T0 + 120 * MIN;
    let mut ledger = Ledger {
        runs: vec![run(1, ARIA, Activity::Abyssal, T0, Some(T0 + 30 * MIN))],
        ..Default::default()
    };
    let bounty = event(
        ARIA,
        Source::Journal,
        11,
        T0 + 10 * MIN,
        Kind::Income,
        12_000,
    );
    let filament = event(ARIA, Source::Journal, 12, T0 + MIN, Kind::Spent, 2_000);
    put(&mut ledger, &bounty, 1, now).unwrap();
    put(&mut ledger, &filament, 1, now).unwrap();
    add(&mut ledger, 1, loot(5, Some(1_000), T0 + 30 * MIN));

    let r = returns(&ledger, 1);
    assert_eq!((r.income, r.spent), (12_000, 2_000));
    assert_eq!(r.realized, 10_000, "120 cash - 20 consumables = 100 net");
    assert_eq!(
        r.per_hour,
        Some(20_000),
        "100 over 30 minutes = 200 per hour"
    );
    assert_eq!(r.unsold, 5_000, "50 of loot stays apart");
    assert_eq!(r.elapsed, Elapsed::Secs(1_800));

    // Two of five units sell for 22 after the run: a late sale, counted
    // only once confirmed. 20 of estimate leaves, 22 arrives.
    let first = sale(ARIA, 21, T0 + 60 * MIN, 2, 2_200);
    assert_eq!(put(&mut ledger, &first, 1, now), Err(Refusal::LateSale));
    confirm(&mut ledger, &first, 1, now).unwrap();
    let r = returns(&ledger, 1);
    assert_eq!((r.realized, r.unsold, r.retired), (12_200, 3_000, 2_000));
    // The same sale can never be counted again.
    assert_eq!(confirm(&mut ledger, &first, 1, now), Err(Refusal::Taken));

    // The rest sells: the 50 estimate is fully replaced, never summed.
    let rest = sale(ARIA, 22, T0 + 90 * MIN, 3, 3_300);
    confirm(&mut ledger, &rest, 1, now).unwrap();
    let r = returns(&ledger, 1);
    assert_eq!((r.realized, r.unsold, r.retired), (15_500, 0, 5_000));
    assert_ne!(r.realized + r.unsold, 10_000 + 5_000 + 5_500);
    assert_eq!(r.per_hour, Some(31_000));

    // Nothing is left to sell: a further sale is refused, never stored
    // for zero credit.
    let more = sale(ARIA, 23, T0 + 100 * MIN, 4, 4_400);
    assert_eq!(confirm(&mut ledger, &more, 1, now), Err(Refusal::NoLoot));
    assert_eq!(returns(&ledger, 1).realized, 15_500);
}

#[test]
fn activity_returns_partial_sale_matches_oldest_loot_at_its_own_estimate() {
    let now = T0 + 10 * 60 * MIN;
    let mut ledger = Ledger {
        runs: vec![run(1, ARIA, Activity::Exploration, T0, Some(T0 + 60 * MIN))],
        ..Default::default()
    };
    add(&mut ledger, 1, loot(4, Some(1_000), T0 + MIN));
    add(&mut ledger, 1, loot(6, Some(3_000), T0 + 2 * MIN));
    // Five units sell: all four at 10, then one at 30.
    put(
        &mut ledger,
        &sale(ARIA, 31, T0 + 50 * MIN, 5, 10_000),
        1,
        now,
    )
    .unwrap();
    let r = returns(&ledger, 1);
    assert_eq!(r.retired, 4 * 1_000 + 3_000);
    assert_eq!(r.unsold, 5 * 3_000);
    assert_eq!(r.sales, 10_000);
    assert_eq!(r.loot_lines, 1);
}

#[test]
fn activity_returns_adjacent_overlapping_runs_never_double_count() {
    let now = T0 + 300 * MIN;
    let mut ledger = Ledger {
        runs: vec![
            run(1, ARIA, Activity::CombatDed, T0, Some(T0 + 60 * MIN)),
            // Starts the minute the first ends, with 10 minutes of prep
            // that overlaps it.
            Run {
                prep_secs: 10 * MIN,
                ..run(
                    2,
                    ARIA,
                    Activity::CombatDed,
                    T0 + 60 * MIN,
                    Some(T0 + 120 * MIN),
                )
            },
        ],
        ..Default::default()
    };
    let inside = event(
        ARIA,
        Source::Journal,
        1,
        T0 + 20 * MIN,
        Kind::Income,
        50_000,
    );
    let boundary = event(
        ARIA,
        Source::Journal,
        2,
        T0 + 55 * MIN,
        Kind::Income,
        70_000,
    );
    let later = event(
        ARIA,
        Source::Journal,
        3,
        T0 + 90 * MIN,
        Kind::Income,
        30_000,
    );
    let observed = vec![inside.clone(), boundary.clone(), later.clone()];

    let first = candidates(&ledger, &observed, 1, now);
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].fit, Fit::Suggested);
    assert_eq!(first[1].fit, Fit::Ambiguous(vec![1, 2]));
    let second = candidates(&ledger, &observed, 2, now);
    assert_eq!(second[0].fit, Fit::Ambiguous(vec![1, 2]));
    assert_eq!(second[1].fit, Fit::Suggested);

    // The pilot puts the shared minute in the first run; the second can
    // then neither see nor take it.
    put(&mut ledger, &boundary, 1, now).unwrap();
    assert_eq!(put(&mut ledger, &boundary, 2, now), Err(Refusal::Taken));
    assert!(candidates(&ledger, &observed, 2, now)
        .iter()
        .all(|c| c.event.key != boundary.key));
    put(&mut ledger, &inside, 1, now).unwrap();
    put(&mut ledger, &later, 2, now).unwrap();
    assert_eq!(put(&mut ledger, &later, 1, now), Err(Refusal::Taken));

    let all = compare(&ledger, &BTreeSet::from([ARIA]));
    let combat = &all.activities[0];
    assert_eq!(combat.runs, vec![1, 2]);
    assert_eq!(combat.realized, 150_000, "each payout counted once");
    let keys: BTreeSet<_> = ledger.lines.iter().filter_map(|l| l.event).collect();
    assert_eq!(keys.len(), ledger.lines.len());
}

#[test]
fn activity_returns_shared_fleet_payout_counts_each_pilots_share_once() {
    let now = T0 + 300 * MIN;
    let mut ledger = Ledger {
        runs: vec![
            run(1, ARIA, Activity::CombatDed, T0, Some(T0 + 60 * MIN)),
            run(2, MARCUS, Activity::CombatDed, T0, Some(T0 + 60 * MIN)),
        ],
        ..Default::default()
    };
    // EVE pays a fleet bounty into each member's own wallet: two journal
    // lines, two owners, same minute and amount.
    let aria = event(
        ARIA,
        Source::Journal,
        501,
        T0 + 30 * MIN,
        Kind::Income,
        300_000,
    );
    let marcus = event(
        MARCUS,
        Source::Journal,
        777,
        T0 + 30 * MIN,
        Kind::Income,
        300_000,
    );
    // Aria passes part of hers on to a pilot outside the roster.
    let donation = event(
        ARIA,
        Source::Journal,
        502,
        T0 + 40 * MIN,
        Kind::Spent,
        100_000,
    );
    let observed = vec![aria.clone(), marcus.clone(), donation.clone()];

    let for_aria = candidates(&ledger, &observed, 1, now);
    assert_eq!(for_aria.len(), 2);
    assert!(for_aria.iter().all(|c| c.event.pilot == ARIA));
    assert!(for_aria.iter().all(|c| c.fit == Fit::Suggested));
    assert_eq!(put(&mut ledger, &marcus, 1, now), Err(Refusal::OtherPilot));

    put(&mut ledger, &aria, 1, now).unwrap();
    put(&mut ledger, &donation, 1, now).unwrap();
    put(&mut ledger, &marcus, 2, now).unwrap();
    assert_eq!(put(&mut ledger, &aria, 2, now), Err(Refusal::OtherPilot));
    assert_eq!(returns(&ledger, 1).realized, 200_000);
    assert_eq!(returns(&ledger, 2).realized, 300_000);
    let both = compare(&ledger, &BTreeSet::from([ARIA, MARCUS]));
    assert_eq!(both.activities[0].realized, 500_000);
    let aria_only = compare(&ledger, &BTreeSet::from([ARIA]));
    assert_eq!(aria_only.activities[0].runs, vec![1]);
}

#[test]
fn activity_returns_ship_loss_run_stays_in_every_figure() {
    let mut ledger = Ledger::default();
    for (id, income, lost) in [(1, 600_000, 0), (2, 500_000, 0), (3, 0, 9_000_000)] {
        let start = T0 + id * 120 * MIN;
        ledger.runs.push(run(
            id,
            ARIA,
            Activity::Abyssal,
            start,
            Some(start + 20 * MIN),
        ));
        if income > 0 {
            add(
                &mut ledger,
                id,
                cash(Kind::Income, income, start + 10 * MIN),
            );
        }
        add(&mut ledger, id, cash(Kind::Spent, 100_000, start));
        if lost > 0 {
            add(
                &mut ledger,
                id,
                cash(Kind::HullLoss, lost, start + 15 * MIN),
            );
        }
    }
    let all = compare(&ledger, &BTreeSet::from([ARIA]));
    let abyssal = &all.activities[0];
    assert_eq!(abyssal.runs, vec![1, 2, 3]);
    assert_eq!(abyssal.loss_runs, 1);
    assert_eq!(abyssal.hull_loss, 9_000_000);
    assert_eq!(abyssal.realized, 500_000 + 400_000 - 9_100_000);
    let spread = abyssal.per_hour.unwrap();
    assert_eq!(spread.runs, 3, "the wiped run is not left out");
    assert_eq!(spread.min, -27_300_000);
    assert_eq!(spread.median, 1_200_000);
    assert_eq!(spread.max, 1_500_000);
    assert_eq!(spread.quartiles, None, "quartiles need four runs");
    assert!(all.runs[2].lost);
}

#[test]
fn activity_returns_unpriced_drop_is_counted_never_valued_at_zero() {
    let mut ledger = Ledger {
        runs: vec![run(1, ARIA, Activity::Exploration, T0, Some(T0 + 60 * MIN))],
        ..Default::default()
    };
    add(&mut ledger, 1, loot(3, Some(2_000), T0 + MIN));
    add(&mut ledger, 1, loot(1, None, T0 + 2 * MIN));
    let r = returns(&ledger, 1);
    assert_eq!((r.unsold, r.loot_lines, r.unpriced_lines), (6_000, 2, 1));
    let s = &compare(&ledger, &BTreeSet::from([ARIA])).activities[0];
    assert_eq!(s.unpriced_share(), Some((1, 2)));
    // A typed 0 ISK estimate is refused: blank means unpriced.
    assert_eq!(
        manual_line(&ledger, 1, &loot(1, Some(0), T0), LATER),
        Err(Refusal::ZeroEstimate)
    );
    assert_eq!(
        manual_line(&ledger, 1, &loot(1, Some(-5), T0), LATER),
        Err(Refusal::ZeroEstimate)
    );
    assert_eq!(
        manual_line(&ledger, 1, &loot(2, Some(MAX_CENTS), T0), LATER),
        Err(Refusal::Amount)
    );
    assert_eq!(
        manual_line(&ledger, 1, &cash(Kind::Income, 0, T0), LATER),
        Err(Refusal::Amount)
    );
}

#[test]
fn activity_returns_open_and_zero_length_runs_have_no_hourly_figure() {
    let now = T0 + 60 * MIN;
    let mut ledger = Ledger {
        runs: vec![
            run(1, ARIA, Activity::Mining, T0, None),
            run(
                2,
                ARIA,
                Activity::Mining,
                T0 + 10 * MIN,
                Some(T0 + 10 * MIN),
            ),
            Run {
                prep_secs: 15 * MIN,
                ..run(
                    3,
                    ARIA,
                    Activity::Mining,
                    T0 + 20 * MIN,
                    Some(T0 + 20 * MIN),
                )
            },
        ],
        ..Default::default()
    };
    for id in [1, 2, 3] {
        add(&mut ledger, id, cash(Kind::Income, 90_000, T0 + 20 * MIN));
    }
    assert_eq!(returns(&ledger, 1).elapsed, Elapsed::Open);
    assert_eq!(returns(&ledger, 1).per_hour, None);
    assert_eq!(returns(&ledger, 2).elapsed, Elapsed::Zero);
    assert_eq!(returns(&ledger, 2).per_hour, None);
    // Prep alone gives a zero-length run a length.
    assert_eq!(returns(&ledger, 3).per_hour, Some(360_000));
    let s = &compare(&ledger, &BTreeSet::from([ARIA])).activities[0];
    assert_eq!(s.unrated, vec![1, 2]);
    assert_eq!(s.per_hour.unwrap().runs, 1);
    assert_eq!(s.realized, 270_000, "unrated runs still count in totals");
    // An open run's window runs to now.
    assert_eq!(ledger.runs[0].window(now), (T0, now));
    assert_eq!(per_hour(5, 0), None);
    assert_eq!(per_hour(1, 7_200), Some(0), "0.5 rounds to even");
    assert_eq!(per_hour(3, 7_200), Some(2), "1.5 rounds to even");
}

#[test]
fn activity_returns_candidates_stay_inside_the_pilot_and_window() {
    let now = T0 + 300 * MIN;
    let ledger = Ledger {
        runs: vec![Run {
            prep_secs: 5 * MIN,
            travel_secs: 10 * MIN,
            ..run(1, ARIA, Activity::CombatDed, T0, Some(T0 + 60 * MIN))
        }],
        ..Default::default()
    };
    let observed = vec![
        event(ARIA, Source::Journal, 1, T0 - 15 * MIN, Kind::Spent, 1),
        event(ARIA, Source::Journal, 2, T0 - 16 * MIN, Kind::Spent, 1),
        event(ARIA, Source::Journal, 3, T0 + 60 * MIN, Kind::Income, 1),
        event(ARIA, Source::Journal, 4, T0 + 61 * MIN, Kind::Income, 1),
        event(MARCUS, Source::Journal, 5, T0 + 30 * MIN, Kind::Income, 1),
        // A sale of an item the run never brought back.
        sale(ARIA, 6, T0 + 30 * MIN, 1, 1),
    ];
    let ids: Vec<i64> = candidates(&ledger, &observed, 1, now)
        .iter()
        .map(|c| c.event.key.id)
        .collect();
    assert_eq!(ids, vec![1, 3]);
    assert_eq!(
        assign(&ledger, &observed[1], 1, now),
        Err(Refusal::OutsideWindow)
    );
    assert_eq!(assign(&ledger, &observed[5], 1, now), Err(Refusal::NoLoot));
    assert_eq!(
        assign(&ledger, &observed[0], 9, now),
        Err(Refusal::UnknownRun)
    );
}

#[test]
fn activity_returns_edits_keep_the_pilot_and_every_assigned_event() {
    let now = T0 + 300 * MIN;
    let mut ledger = Ledger {
        runs: vec![run(1, ARIA, Activity::CombatDed, T0, Some(T0 + 60 * MIN))],
        ..Default::default()
    };
    put(
        &mut ledger,
        &event(ARIA, Source::Journal, 1, T0 + 50 * MIN, Kind::Income, 10),
        1,
        now,
    )
    .unwrap();
    let shorter = run(1, ARIA, Activity::CombatDed, T0, Some(T0 + 40 * MIN));
    assert_eq!(
        check_run(&ledger, &shorter, now),
        Err(Refusal::AssignedOutside)
    );
    let moved = run(1, MARCUS, Activity::CombatDed, T0, Some(T0 + 60 * MIN));
    assert_eq!(check_run(&ledger, &moved, now), Err(Refusal::PilotChanged));
    let longer = run(1, ARIA, Activity::Abyssal, T0, Some(T0 + 90 * MIN));
    assert_eq!(check_run(&ledger, &longer, now), Ok(()));
    let backwards = run(2, ARIA, Activity::Mining, T0, Some(T0 - 1));
    assert_eq!(
        check_run(&ledger, &backwards, now),
        Err(Refusal::EndsBeforeStart)
    );
    let week = run(2, ARIA, Activity::Mining, T0, Some(T0 + MAX_RUN_SECS + 1));
    assert_eq!(check_run(&ledger, &week, now), Err(Refusal::TooLong));
    let prep = Run {
        prep_secs: MAX_EXTRA_SECS + 1,
        ..run(2, ARIA, Activity::Mining, T0, None)
    };
    assert_eq!(check_run(&ledger, &prep, now), Err(Refusal::ExtraTime));
}

#[test]
fn activity_returns_mining_log_lines_become_base_critical_and_residue_events() {
    let line = |ts: &str, body: &str, listener: &str| LogEvent {
        source: crate::daemon::LogSource::GameLog,
        kind: LogEventKind::Mining,
        timestamp: Some(ts.into()),
        listener: Some(listener.into()),
        channel: None,
        speaker: None,
        body: body.into(),
    };
    let base = "You mined <font size=12>1,000<font size=10> units of Veldspar";
    let crit = "Critical mining success! You mined an additional 2,000 units of Veldspar";
    let residue = "Additional 40 units depleted from asteroid as residue";
    let events = vec![
        line("2026.11.28 10:00:00", base, "Aria Voss"),
        line("2026.11.28 10:00:00", base, "Aria Voss"),
        line("2026.11.28 10:00:00", crit, "Aria Voss"),
        line("2026.11.28 10:00:00", residue, "Aria Voss"),
        line("2026.11.28 10:00:00", base, "Marcus Hale"),
    ];
    let ore = |name: &str| {
        (
            Some(if name == "Veldspar" { 1230 } else { 0 }),
            Some(OreQuote {
                cents: 1_500,
                at: T0 - MIN,
            }),
        )
    };
    let ordinals = LogIds::default().align(&events);
    let (seen, unreadable) = from_mining_log(ARIA, "Aria Voss", &events, &ordinals, &ore);
    assert_eq!(unreadable, 0);
    assert_eq!(seen.len(), 4, "another listener's lines are never read");
    let parts: Vec<_> = seen.iter().map(|e| (e.kind, e.part, e.units)).collect();
    assert_eq!(
        parts,
        vec![
            (Kind::Loot, Some(CyclePart::Base), 1_000),
            (Kind::Loot, Some(CyclePart::Base), 1_000),
            (Kind::Loot, Some(CyclePart::Critical), 2_000),
            (Kind::Residue, Some(CyclePart::Residue), 40),
        ]
    );
    assert_eq!(seen[3].name, "Veldspar");
    assert_eq!(seen[3].estimate, None, "residue is never valued");
    let keys: BTreeSet<_> = seen.iter().map(|e| e.key).collect();
    assert_eq!(keys.len(), 4, "identical lines in one second stay distinct");
    // Reading the same log again gives the same keys.
    assert_eq!(
        from_mining_log(ARIA, "Aria Voss", &events, &ordinals, &ore).0,
        seen
    );
    // The estimate keeps the quote's own time, not when it was read.
    assert_eq!(seen[0].estimated_at, Some(T0 - MIN));

    let now = T0 + 300 * MIN;
    let mut ledger = Ledger {
        runs: vec![run(
            1,
            ARIA,
            Activity::Mining,
            T0 - 10 * MIN,
            Some(T0 + 10 * MIN),
        )],
        ..Default::default()
    };
    for e in &seen {
        put(&mut ledger, e, 1, now).unwrap();
    }
    let r = returns(&ledger, 1);
    assert_eq!(
        r.mining,
        MiningUnits {
            base: 2_000,
            critical: 2_000,
            residue: 40,
            criticals: 1,
        }
    );
    // Ore is unsold loot: 4,000 units at 15.00, residue adds nothing.
    assert_eq!(r.unsold, 4_000 * 1_500);
    assert_eq!(r.realized, 0);
}

#[test]
fn activity_returns_spread_reports_median_range_and_quartiles() {
    assert_eq!(spread(&[]), None);
    let one = spread(&[7]).unwrap();
    assert_eq!(
        (one.min, one.median, one.max, one.quartiles),
        (7, 7, 7, None)
    );
    assert_eq!(spread(&[1, 2]).unwrap().median, 2, "1.5 rounds to even");
    assert_eq!(spread(&[2, 3]).unwrap().median, 2, "2.5 rounds to even");
    let five = spread(&[50, 10, 40, 20, 30]).unwrap();
    assert_eq!((five.min, five.median, five.max), (10, 30, 50));
    assert_eq!(five.quartiles, Some((15, 45)));
    let four = spread(&[-40, 10, 20, 100]).unwrap();
    assert_eq!(four.median, 15);
    assert_eq!(four.quartiles, Some((-15, 60)));
}

#[test]
fn activity_returns_generated_ledgers_conserve_every_figure() {
    let mut seed: u64 = 0x5eed_0701;
    let mut next = |n: i64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as i64).rem_euclid(n.max(1))
    };
    for _ in 0..300 {
        let mut ledger = Ledger::default();
        let runs = next(4) + 1;
        for id in 1..=runs {
            let start = T0 + next(600) * MIN;
            let end = match next(4) {
                0 => None,
                1 => Some(start),
                _ => Some(start + next(240) * MIN),
            };
            ledger.runs.push(Run {
                prep_secs: next(3) * 5 * MIN,
                ..run(
                    id,
                    if next(2) == 0 { ARIA } else { MARCUS },
                    Activity::ALL[next(5) as usize],
                    start,
                    end,
                )
            });
        }
        let now = T0 + 2_000 * MIN;
        let mut observed = Vec::new();
        for n in 0..next(30) {
            let pilot = if next(2) == 0 { ARIA } else { MARCUS };
            let at = T0 + next(900) * MIN;
            let e = match next(4) {
                0 => event(
                    pilot,
                    Source::Journal,
                    n,
                    at,
                    Kind::Income,
                    next(1_000_000) + 1,
                ),
                1 => event(
                    pilot,
                    Source::Journal,
                    n,
                    at,
                    Kind::Spent,
                    next(100_000) + 1,
                ),
                _ => sale(pilot, n, at, next(10) + 1, next(500_000) + 1),
            };
            observed.push(e);
        }
        for id in 1..=runs {
            if next(2) == 0 {
                let at = ledger.run(id).unwrap().started_at;
                let estimate = (next(3) > 0).then(|| next(10_000) + 1);
                add(&mut ledger, id, loot(next(20) + 1, estimate, at));
            }
            if next(3) == 0 {
                let at = ledger.run(id).unwrap().started_at;
                add(
                    &mut ledger,
                    id,
                    cash(Kind::HullLoss, next(5_000_000) + 1, at),
                );
            }
        }
        // Try every event against every run, in a random order.
        for _ in 0..observed.len() * runs as usize {
            let e = &observed[next(observed.len() as i64) as usize];
            let id = next(runs) + 1;
            let before = ledger.taken(e.pilot, e.key);
            let counted = if next(3) == 0 {
                confirm(&mut ledger, e, id, now)
            } else {
                put(&mut ledger, e, id, now)
            };
            match counted {
                Ok(()) => assert_eq!(before, None),
                Err(Refusal::Taken) => assert!(before.is_some()),
                Err(_) => {}
            }
        }
        let keys: BTreeSet<_> = ledger
            .lines
            .iter()
            .filter_map(|l| l.event.map(|k| (l.pilot, k)))
            .collect();
        assert_eq!(
            keys.len(),
            ledger.lines.iter().filter(|l| l.event.is_some()).count()
        );
        for line in &ledger.lines {
            assert_eq!(line.pilot, ledger.run(line.run).unwrap().pilot);
        }
        let pilots = BTreeSet::from([ARIA, MARCUS]);
        let all = compare(&ledger, &pilots);
        for r in &all.runs {
            let lines: Vec<&Line> = ledger.lines_of(r.run).collect();
            let total = |k: Kind| {
                lines
                    .iter()
                    .filter(|l| l.kind == k)
                    .map(|l| l.cents)
                    .sum::<i64>()
            };
            assert_eq!(r.realized, r.income + r.sales - r.spent - r.hull_loss);
            assert!(r.sales <= total(Kind::Sale));
            let priced: i64 = lines
                .iter()
                .filter(|l| l.kind == Kind::Loot)
                .filter_map(|l| l.estimate.map(|e| e * l.units))
                .sum();
            assert_eq!(
                r.unsold + r.retired,
                priced,
                "estimates move, never vanish or grow"
            );
            let loot_units: i64 = lines
                .iter()
                .filter(|l| l.kind == Kind::Loot)
                .map(|l| l.units)
                .sum();
            let sold_units: i64 = lines
                .iter()
                .filter(|l| l.kind == Kind::Sale)
                .map(|l| l.units)
                .sum();
            assert!(sold_units - r.sold_beyond_loot <= loot_units);
            assert_eq!(r.per_hour.is_some(), r.elapsed.secs().is_some());
            // Every counted sale took loot acquired by its own time: none
            // sits in a run for zero credit.
            for (sale, units) in fifo(&lines).taken {
                assert!(units > 0, "a sale counted for nothing");
                assert!(lines
                    .iter()
                    .any(|l| l.kind == Kind::Loot && l.type_id == sale.type_id && l.at <= sale.at));
            }
        }
        let mut listed: Vec<i64> = all.activities.iter().flat_map(|s| s.runs.clone()).collect();
        listed.sort_unstable();
        let mut every: Vec<i64> = all.runs.iter().map(|r| r.run).collect();
        every.sort_unstable();
        assert_eq!(listed, every, "each run sits in exactly one activity");
        for s in &all.activities {
            let rated = s.runs.len() - s.unrated.len();
            assert_eq!(s.per_hour.map_or(0, |p| p.runs), rated);
            let realized: i64 = all
                .runs
                .iter()
                .filter(|r| s.runs.contains(&r.run))
                .map(|r| r.realized)
                .sum();
            assert_eq!(s.realized, realized);
        }
    }
}

// LP store cash-out.

const NOW: i64 = 1_795_867_200;
const HUB: Destination = Destination {
    region: 10_000_002,
    station: 60_003_760,
};
const MISSILE: i64 = 636;
const IMPLANT: i64 = 22_119;
const BOOSTER: i64 = 1_225;
const RAILGUN: i64 = 2_048;
const TRIT: i64 = 34;

fn order(id: i64, kind: i64, buy: bool, price: f64, units: i64) -> RegionalOrder {
    RegionalOrder {
        order_id: id,
        type_id: kind,
        location_id: HUB.station,
        price,
        volume_remain: units,
        volume_total: units,
        min_volume: 1,
        is_buy_order: buy,
        issued: "2026-11-27T12:00:00Z".into(),
        duration: 90,
        range: "station".into(),
        ..Default::default()
    }
}

fn snapshot(orders: &[RegionalOrder], kinds: &[i64]) -> Snapshot {
    Snapshot {
        destination: HUB,
        books: kinds
            .iter()
            .map(|&k| {
                (
                    k,
                    Book {
                        orders: orders.iter().filter(|o| o.type_id == k).cloned().collect(),
                        observed_at: NOW - 30,
                        expires_at: NOW + 270,
                        pages: 1,
                        expected: 1,
                        issue: None,
                    },
                )
            })
            .collect(),
    }
}

fn offer(
    id: i64,
    kind: i64,
    quantity: i64,
    lp: i64,
    isk: i64,
    needs: &[(i64, i64)],
) -> LoyaltyOffer {
    LoyaltyOffer {
        offer_id: id,
        type_id: kind,
        quantity,
        lp_cost: lp,
        isk_cost: isk,
        ak_cost: 0,
        required_items: needs
            .iter()
            .map(|&(type_id, quantity)| LoyaltyRequiredItem { type_id, quantity })
            .collect(),
    }
}

fn market() -> Vec<RegionalOrder> {
    vec![
        order(1, MISSILE, true, 105.0, 30_000),
        order(2, MISSILE, true, 100.0, 40_000),
        order(3, TRIT, false, 4.0, 500_000),
        order(4, TRIT, true, 3.5, 400_000),
        order(5, IMPLANT, true, 5_000_000.0, 2),
        order(6, BOOSTER, true, 1_200_000.0, 40),
        order(7, RAILGUN, false, 150_000.0, 100),
        order(8, RAILGUN, true, 120_000.0, 50),
    ]
}

fn inputs<'a>(
    offers: &'a [LoyaltyOffer],
    snap: Option<&'a Snapshot>,
    held: Option<&'a BTreeMap<i64, i64>>,
) -> Inputs<'a> {
    Inputs {
        offers,
        snapshot: snap,
        destination: HUB,
        held,
        fees: SaleFees::default(),
        redemptions: 10,
        now: NOW,
        offers_expire_at: NOW + 3_600,
    }
}

fn ranked(row: &lp::Row) -> &lp::Quote {
    match &row.verdict {
        Verdict::Ranked(q) => q,
        Verdict::NotRanked(why) => panic!("not ranked: {why}"),
    }
}

#[test]
fn activity_returns_liquid_offer_outranks_a_thin_book_trap_at_target_redemptions() {
    let offers = vec![
        // The trap: 5,000,000 bid against a 1,000,000 ISK price looks like
        // 2,000 ISK per LP from the top of the book, but only 2 of 10 sell.
        offer(102, IMPLANT, 1, 2_000, 1_000_000, &[]),
        offer(101, MISSILE, 5_000, 1_000, 200_000, &[(TRIT, 1_000)]),
    ];
    let snap = snapshot(&market(), &[MISSILE, TRIT, IMPLANT]);
    let rows = lp::rank(&inputs(&offers, Some(&snap), None));
    assert_eq!(rows[0].offer.offer_id, 101);
    let liquid = ranked(&rows[0]);
    // 30,000 x 105 + 20,000 x 100 = 5,150,000 gross for 50,000 missiles.
    assert_eq!(liquid.gross, 515_000_000);
    assert_eq!(liquid.depth, Depth::Liquid);
    assert_eq!(liquid.isk, 200_000_000);
    assert_eq!(liquid.inputs, 4_000_000, "10,000 Tritanium bought at 4.00");
    assert_eq!(liquid.tax, 38_625_000, "7.5% sales tax, no broker fee");
    assert_eq!(liquid.net, 272_375_000);
    assert_eq!(liquid.lp, 10_000);
    assert_eq!(
        liquid.per_lp(),
        Some(27_238),
        "272.375 rounds to even cents"
    );

    let trap = ranked(&rows[1]);
    assert_eq!(rows[1].offer.offer_id, 102);
    assert_eq!(
        trap.depth,
        Depth::Thin {
            sold: 2,
            wanted: 10
        }
    );
    assert_eq!(trap.gross, 1_000_000_000, "only the two bids that exist");
    assert_eq!(trap.net, 1_000_000_000 - 1_000_000_000 - 75_000_000);
    assert!(trap.per_lp().unwrap() < 0);

    // At one redemption the trap's whole order fits and it would lead:
    // depth at the chosen quantity is what decides.
    let single = Inputs {
        redemptions: 1,
        ..inputs(&offers, Some(&snap), None)
    };
    assert_eq!(lp::rank(&single)[0].offer.offer_id, 102);
}

#[test]
fn activity_returns_held_trade_in_items_cost_their_sale_value_never_zero() {
    let offers = vec![offer(103, BOOSTER, 1, 1_500, 500_000, &[(RAILGUN, 2)])];
    let snap = snapshot(&market(), &[BOOSTER, RAILGUN]);
    let bought = ranked(&lp::rank(&inputs(&offers, Some(&snap), None))[0]).clone();
    assert_eq!(bought.inputs, 20 * 15_000_000, "all 20 bought at 150,000");

    let held = BTreeMap::from([(RAILGUN, 8)]);
    let some = ranked(&lp::rank(&inputs(&offers, Some(&snap), Some(&held)))[0]).clone();
    // 8 held would sell for 960,000 less 72,000 tax; 12 more are bought.
    assert_eq!(some.trade_ins[0].held, 8);
    assert_eq!(some.trade_ins[0].held_cents, 88_800_000);
    assert_eq!(some.trade_ins[0].bought_cents, 12 * 15_000_000);
    assert_eq!(some.inputs, 88_800_000 + 180_000_000);
    assert!(some.inputs > 0);
    assert_eq!(
        some.net,
        1_200_000_000 - 500_000_000 - some.inputs - 90_000_000
    );

    // Holding more than the bids can take: the rest is charged at what
    // replacing it costs, not at zero.
    let lots = BTreeMap::from([(RAILGUN, 1_000)]);
    let all = ranked(&lp::rank(&inputs(&offers, Some(&snap), Some(&lots)))[0]).clone();
    assert_eq!(all.trade_ins[0].held, 20);
    // Held units with no market at all leave the offer unranked.
    let no_market = snapshot(
        &market()
            .into_iter()
            .filter(|o| o.type_id != RAILGUN)
            .collect::<Vec<_>>(),
        &[BOOSTER, RAILGUN],
    );
    let rows = lp::rank(&inputs(&offers, Some(&no_market), Some(&held)));
    assert_eq!(
        rows[0].verdict,
        Verdict::NotRanked("Held trade-in items have no price here")
    );
    let rows = lp::rank(&inputs(&offers, Some(&no_market), None));
    assert_eq!(
        rows[0].verdict,
        Verdict::NotRanked("Not enough trade-in items for sale")
    );
}

#[test]
fn activity_returns_unverified_books_and_unsafe_offers_are_never_ranked() {
    let good = offer(101, MISSILE, 5_000, 1_000, 200_000, &[(TRIT, 1_000)]);
    let kredits = LoyaltyOffer {
        offer_id: 104,
        ak_cost: 50,
        ..offer(104, MISSILE, 1, 10, 0, &[])
    };
    let zero_lp = LoyaltyOffer {
        lp_cost: 0,
        ..offer(105, MISSILE, 1, 10, 0, &[])
    };
    let huge = offer(106, MISSILE, i64::MAX / 2, 1, 0, &[]);
    let offers = vec![good.clone(), kredits, zero_lp, huge];
    let snap = snapshot(&market(), &[MISSILE, TRIT]);
    let rows = lp::rank(&inputs(&offers, Some(&snap), None));
    assert!(matches!(rows[0].verdict, Verdict::Ranked(_)));
    assert_eq!(
        rows[1].verdict,
        Verdict::NotRanked("Needs analysis kredits")
    );
    assert_eq!(rows[2].verdict, Verdict::NotRanked("Not a valid offer"));
    assert_eq!(rows[3].verdict, Verdict::NotRanked("Too large to price"));

    let one = [good];
    let none = lp::rank(&inputs(&one, None, None));
    assert_eq!(none[0].verdict, Verdict::NotRanked("No market quote yet"));
    let mut stale = snap.clone();
    stale.books.get_mut(&MISSILE).unwrap().expires_at = NOW;
    assert_eq!(
        lp::rank(&inputs(&one, Some(&stale), None))[0].verdict,
        Verdict::NotRanked("Expired quote")
    );
    let mut partial = snap.clone();
    partial.books.get_mut(&MISSILE).unwrap().expected = 2;
    assert_eq!(
        lp::rank(&inputs(&one, Some(&partial), None))[0].verdict,
        Verdict::NotRanked("Incomplete pages")
    );
    let mut limited = snap.clone();
    limited.books.get_mut(&MISSILE).unwrap().issue =
        Some(crate::esi::endpoints::basket::BookIssue::Limit);
    assert!(matches!(
        lp::rank(&inputs(&one, Some(&limited), None))[0].verdict,
        Verdict::NotRanked(_)
    ));
    let missing = snapshot(&market(), &[MISSILE]);
    assert_eq!(
        lp::rank(&inputs(&one, Some(&missing), None))[0].verdict,
        Verdict::NotRanked("Trade-in item not quoted")
    );
    let elsewhere = Inputs {
        destination: Destination {
            region: 10_000_043,
            station: 60_008_494,
        },
        ..inputs(&one, Some(&snap), None)
    };
    assert_eq!(
        lp::rank(&elsewhere)[0].verdict,
        Verdict::NotRanked("Destination changed")
    );
    for redemptions in [0, -1, lp::MAX_REDEMPTIONS + 1] {
        let bad = Inputs {
            redemptions,
            ..inputs(&one, Some(&snap), None)
        };
        assert_eq!(
            lp::rank(&bad)[0].verdict,
            Verdict::NotRanked("Choose 1 to 10,000 redemptions")
        );
    }
    // Only expired bids: nobody is buying.
    let mut old = market();
    for o in &mut old {
        o.issued = "2026-06-01T00:00:00Z".into();
    }
    let expired = snapshot(&old, &[MISSILE, TRIT]);
    assert_eq!(
        lp::rank(&inputs(&one, Some(&expired), None))[0].verdict,
        Verdict::NotRanked("No buyers at this hub")
    );
}

#[test]
fn activity_returns_lp_choice_stays_within_one_quote_request() {
    let mut state = lp::LpState::default();
    let store = crate::esi::endpoints::LoyaltyStore {
        corporation_id: 1,
        offers: (1..=40)
            .map(|i| offer(i, 1_000 + i, 1, 10, 0, &[]))
            .collect(),
        rejected: 0,
        fetched_at: NOW,
        expires_at: NOW + 1,
    };
    let offers = store.offers.clone();
    state.store = Some(std::sync::Arc::new(store));
    for o in &offers[..32] {
        assert!(state.toggle(o));
    }
    assert!(!state.toggle(&offers[32]));
    assert_eq!(state.chosen.len(), 32);
    assert!(state.toggle(&offers[0]), "dropping always works");
    assert_eq!(lp::quote_types(&state.chosen_offers()).len(), 31);
    state.select_store(2);
    assert!(state.chosen.is_empty() && state.store.is_none());
    assert_eq!(state.redemptions(), Some(lp::DEFAULT_REDEMPTIONS));
    state.redemptions = "10,001".into();
    assert_eq!(state.redemptions(), None);
}

#[test]
fn activity_returns_draft_times_parse_as_eve_time_and_refuse_bad_input() {
    let draft = RunDraft {
        start: "2026-11-28 10:00".into(),
        end: "2026-11-28 10:30".into(),
        prep: "5".into(),
        travel: "".into(),
        ..RunDraft::default()
    };
    let r = draft.run(ARIA).unwrap();
    assert_eq!((r.started_at, r.ended_at), (T0, Some(T0 + 30 * MIN)));
    assert_eq!((r.prep_secs, r.travel_secs), (300, 0));
    assert_eq!(
        RunDraft::of(&r).run(ARIA).unwrap(),
        Run { id: 0, ..r.clone() }
    );
    let open = RunDraft {
        end: " ".into(),
        ..draft.clone()
    };
    assert_eq!(open.run(ARIA).unwrap().ended_at, None);
    for bad in [
        RunDraft {
            start: "yesterday".into(),
            ..draft.clone()
        },
        RunDraft {
            end: "2026-11-28 09:00".into(),
            ..draft.clone()
        },
        RunDraft {
            prep: "-5".into(),
            ..draft.clone()
        },
        RunDraft {
            travel: "2000".into(),
            ..draft.clone()
        },
    ] {
        assert!(bad.run(ARIA).is_err(), "{bad:?}");
    }
    assert_eq!(parse_isk("1,250.50"), Some(Some(125_050)));
    assert_eq!(parse_isk(""), Some(None));
    assert_eq!(parse_isk("abc"), None);
    assert_eq!(parse_isk("inf"), None);
}

#[test]
fn activity_returns_wallet_rows_become_events_only_when_sane() {
    let journal = |id, ref_type: &str, amount: f64| WalletJournalItem {
        id,
        amount,
        date: "2026-11-28T10:20:00Z".into(),
        ref_type: ref_type.into(),
        ..Default::default()
    };
    let bounty = from_journal(ARIA, &journal(1, "bounty_prizes", 1_250.5)).unwrap();
    assert_eq!(
        (bounty.kind, bounty.cents, bounty.what),
        (Kind::Income, 125_050, "Bounty")
    );
    let paid = from_journal(ARIA, &journal(2, "player_donation", -10.0)).unwrap();
    assert_eq!((paid.kind, paid.cents), (Kind::Spent, 1_000));
    assert!(from_journal(ARIA, &journal(3, "market_transaction", 5.0)).is_none());
    assert!(from_journal(ARIA, &journal(0, "bounty_prizes", 5.0)).is_none());
    assert!(from_journal(ARIA, &journal(4, "bounty_prizes", f64::NAN)).is_none());
    assert!(from_journal(ARIA, &journal(5, "bounty_prizes", 0.0)).is_none());
    let tx = |id, buy, personal, quantity, price: f64| WalletTransactionItem {
        transaction_id: id,
        date: "2026-11-28T10:20:00Z".into(),
        type_id: LOOT,
        quantity,
        unit_price: price,
        is_buy: buy,
        is_personal: personal,
        ..Default::default()
    };
    let sold = from_transaction(ARIA, &tx(9, false, true, 3, 2.5)).unwrap();
    assert_eq!((sold.kind, sold.cents, sold.units), (Kind::Sale, 750, 3));
    let bought = from_transaction(ARIA, &tx(10, true, true, 1, 9.0)).unwrap();
    assert_eq!(bought.kind, Kind::Spent);
    assert!(from_transaction(ARIA, &tx(11, false, false, 3, 2.5)).is_none());
    assert!(from_transaction(ARIA, &tx(12, false, true, 0, 2.5)).is_none());
    assert!(from_transaction(ARIA, &tx(13, false, true, 3, -1.0)).is_none());
    assert!(from_transaction(ARIA, &tx(14, false, true, i64::MAX, 1e9)).is_none());
}

fn mining_line(ts: &str, body: &str) -> LogEvent {
    LogEvent {
        source: crate::daemon::LogSource::GameLog,
        kind: LogEventKind::Mining,
        timestamp: Some(ts.into()),
        listener: Some("Aria Voss".into()),
        channel: None,
        speaker: None,
        body: body.into(),
    }
}

#[test]
fn activity_returns_a_mining_line_keeps_its_identity_after_an_identical_one_leaves_the_ring() {
    let same = "You mined 50 units of Veldspar";
    let mut ring: Vec<LogEvent> = Vec::new();
    let mut ids = LogIds::default();
    let push = |ring: &mut Vec<LogEvent>, ids: &mut LogIds, e: LogEvent| {
        ids.ingest(&e);
        ring.push(e);
        if ring.len() > 100 {
            let excess = ring.len() - 100;
            ring.drain(..excess);
        }
        ids.trim(ring.len());
    };
    for _ in 0..2 {
        push(
            &mut ring,
            &mut ids,
            mining_line("2026.11.28 10:00:00", same),
        );
    }
    let ore = |_: &str| (Some(1230), None);
    let (before, _) = from_mining_log(ARIA, "Aria Voss", &ring, &ids.align(&ring), &ore);
    assert_ne!(before[0].key, before[1].key);
    let second = before[1].key;
    // Ninety-nine newer lines push the first identical line out.
    for n in 0..99 {
        let ts = format!("2026.11.28 10:{:02}:{:02}", 1 + n / 60, n % 60);
        push(
            &mut ring,
            &mut ids,
            mining_line(&ts, "You mined 7 units of Scordite"),
        );
    }
    assert_eq!(ring.len(), 100);
    let (after, _) = from_mining_log(ARIA, "Aria Voss", &ring, &ids.align(&ring), &ore);
    let survivor = after.iter().find(|e| e.units == 50).unwrap();
    assert_eq!(
        survivor.key, second,
        "the survivor is still the second line"
    );
    // A third identical line in the same second is a new event, whichever
    // of the earlier two the ring still holds.
    push(
        &mut ring,
        &mut ids,
        mining_line("2026.11.28 10:00:00", same),
    );
    let (later, _) = from_mining_log(ARIA, "Aria Voss", &ring, &ids.align(&ring), &ore);
    let third = later.iter().find(|e| e.units == 50).unwrap().key;
    assert!(third != second && third != before[0].key);
    // A ring seeded without ingest (the demo) is numbered once, in order.
    let seeded = vec![mining_line("2026.11.28 10:00:00", same); 2];
    let mut fresh = LogIds::default();
    assert_eq!(fresh.align(&seeded), vec![0, 1]);
    assert_eq!(fresh.align(&seeded), vec![0, 1], "numbered only once");
}

#[test]
fn activity_returns_late_sales_are_never_suggested_or_counted_in_bulk() {
    let now = LATER + 60 * MIN;
    let end = T0 + 30 * MIN;
    let mut ledger = Ledger {
        runs: vec![run(1, ARIA, Activity::Exploration, T0, Some(end))],
        ..Default::default()
    };
    add(&mut ledger, 1, loot(10, Some(1_000), T0 + 5 * MIN));
    let inside = sale(ARIA, 40, end, 2, 2_000);
    let second_after = sale(ARIA, 41, end + 1, 2, 2_000);
    let next_day = sale(ARIA, 42, LATER, 2, 2_000);
    let observed = vec![inside.clone(), second_after.clone(), next_day.clone()];
    let found = candidates(&ledger, &observed, 1, now);
    let fits: Vec<_> = found
        .iter()
        .map(|c| (c.event.key.id, c.fit.clone()))
        .collect();
    assert_eq!(
        fits,
        vec![
            (40, Fit::Suggested),
            (41, Fit::LateSale(vec![1])),
            (42, Fit::LateSale(vec![1])),
        ]
    );
    // What a bulk count takes: suggested events only.
    let bulk: Vec<_> = found
        .iter()
        .filter(|c| c.fit == Fit::Suggested)
        .map(|c| c.event.key.id)
        .collect();
    assert_eq!(bulk, vec![40]);
    // Ordinary assignment refuses a late sale; only the explicit
    // confirmation counts it, one at a time.
    assert_eq!(
        put(&mut ledger, &second_after, 1, now),
        Err(Refusal::LateSale)
    );
    assert_eq!(put(&mut ledger, &next_day, 1, now), Err(Refusal::LateSale));
    confirm(&mut ledger, &next_day, 1, now).unwrap();
    // Confirmation never pulls in an event inside the window or a sale
    // not yet made.
    assert_eq!(
        confirm(&mut ledger, &inside, 1, now),
        Err(Refusal::OutsideWindow)
    );
    let future = sale(ARIA, 43, now + 1, 1, 1_000);
    assert_eq!(
        confirm(&mut ledger, &future, 1, now),
        Err(Refusal::OutsideWindow)
    );
    // An open run has no "after": its sales are in the window.
    let open = Ledger {
        runs: vec![run(2, ARIA, Activity::Exploration, T0, None)],
        ..Default::default()
    };
    assert!(
        candidates(&open, &observed, 2, now).is_empty(),
        "no loot yet"
    );
}

#[test]
fn activity_returns_sales_take_only_loot_held_at_sale_time_and_never_lock_for_nothing() {
    let now = LATER;
    let mut ledger = Ledger {
        runs: vec![run(1, ARIA, Activity::Exploration, T0, Some(T0 + 60 * MIN))],
        ..Default::default()
    };
    add(&mut ledger, 1, loot(10, Some(1_000), T0 + 20 * MIN));
    // Sold before the drop: nothing to take, so not offered and refused.
    let early = sale(ARIA, 50, T0 + 10 * MIN, 5, 5_000);
    assert!(candidates(&ledger, std::slice::from_ref(&early), 1, now).is_empty());
    assert_eq!(put(&mut ledger, &early, 1, now), Err(Refusal::NoLoot));
    assert!(ledger.taken(ARIA, early.key).is_none(), "left free");
    // A partial sale: 15 sold, 10 held, the 5 beyond earn nothing.
    let big = sale(ARIA, 51, T0 + 30 * MIN, 15, 15_000);
    put(&mut ledger, &big, 1, now).unwrap();
    let r = returns(&ledger, 1);
    assert_eq!((r.sales, r.sold_beyond_loot, r.unsold), (10_000, 5, 0));
    // Sold out: a later sale is refused, not stored for zero credit.
    let after = sale(ARIA, 52, T0 + 40 * MIN, 5, 5_000);
    assert!(candidates(&ledger, std::slice::from_ref(&after), 1, now).is_empty());
    assert_eq!(put(&mut ledger, &after, 1, now), Err(Refusal::NoLoot));
    // Remove the big sale: the later one now finds the loot.
    ledger.lines.retain(|l| l.event != Some(big.key));
    assert_eq!(
        candidates(&ledger, std::slice::from_ref(&after), 1, now).len(),
        1
    );
    put(&mut ledger, &after, 1, now).unwrap();
    // Re-adding the big sale takes only what is left: counting it never
    // changes what the earlier-counted sale received.
    put(&mut ledger, &big, 1, now).unwrap();
    let r = returns(&ledger, 1);
    assert_eq!(r.sales, 5_000 + 5_000, "5 of 5 sold, then 5 of 15");
    assert_eq!(r.sold_beyond_loot, 10);
    // A typed sale follows the same rule; typed loot keeps its time.
    let mut typed = Ledger {
        runs: ledger.runs.clone(),
        ..Default::default()
    };
    let sold = Manual {
        kind: Kind::Sale,
        cents: 900,
        type_id: LOOT,
        units: 1,
        estimate: None,
        at: T0 + 50 * MIN,
    };
    assert_eq!(manual_line(&typed, 1, &sold, now), Err(Refusal::NoLoot));
    add(&mut typed, 1, loot(1, None, T0 + 45 * MIN));
    assert_eq!(typed.lines[0].at, T0 + 45 * MIN);
    assert!(manual_line(&typed, 1, &sold, now).is_ok());
    assert_eq!(
        manual_line(&typed, 1, &loot(1, None, T0 + 61 * MIN), now),
        Err(Refusal::OutsideWindow),
        "loot is acquired inside the run"
    );
    assert_eq!(
        manual_line(&typed, 1, &cash(Kind::Income, 100, now + 1), now),
        Err(Refusal::OutsideWindow),
        "nothing typed in the future"
    );
}

#[test]
fn activity_returns_rows_without_a_readable_time_are_counted_not_offered() {
    let journal = |id, date: &str| WalletJournalItem {
        id,
        amount: 100.0,
        date: date.into(),
        ref_type: "bounty_prizes".into(),
        ..Default::default()
    };
    let tx = |id, date: &str| WalletTransactionItem {
        transaction_id: id,
        date: date.into(),
        type_id: LOOT,
        quantity: 1,
        unit_price: 5.0,
        is_personal: true,
        ..Default::default()
    };
    let journal_rows = vec![
        journal(1, "2026-11-28T10:20:00Z"),
        journal(2, "not a date"),
        journal(3, ""),
    ];
    let transactions = vec![tx(9, "2026-11-28T10:20:00Z"), tx(10, "28/11/2026")];
    let logs = vec![
        mining_line("2026.11.28 10:00:00", "You mined 50 units of Veldspar"),
        mining_line("yesterday", "You mined 50 units of Veldspar"),
        mining_line(
            "yesterday",
            "Additional 3 units depleted from asteroid as residue",
        ),
    ];
    let ore = |_: &str| (Some(1230), None);
    let seen = observe(
        ARIA,
        Some((&journal_rows, &transactions)),
        "Aria Voss",
        &logs,
        &LogIds::default().align(&logs),
        &ore,
    );
    assert_eq!(
        seen.unreadable,
        Unreadable {
            journal: 2,
            transactions: 1,
            mining: 2,
        }
    );
    assert_eq!(seen.unreadable.total(), 5);
    let ids: Vec<_> = seen.events.iter().map(|e| e.key.source).collect();
    assert_eq!(
        ids,
        vec![Source::Journal, Source::Transaction, Source::MiningLog]
    );
    // A row that is not an event at all is not counted as unreadable.
    let market = WalletJournalItem {
        ref_type: "market_transaction".into(),
        ..journal(4, "garbage")
    };
    let none = observe(ARIA, Some((&[market], &[])), "Aria Voss", &[], &[], &ore);
    assert_eq!(none.unreadable.total(), 0);
}

#[test]
fn activity_returns_times_keep_their_seconds_through_save_and_edit() {
    let draft = RunDraft {
        start: "2026-11-28 10:00:10".into(),
        end: "2026-11-28 10:00:50".into(),
        ..RunDraft::default()
    };
    let r = draft.run(ARIA).unwrap();
    assert_eq!((r.started_at, r.ended_at), (T0 + 10, Some(T0 + 50)));
    let edited = RunDraft::of(&r);
    assert_eq!(edited.start, "2026-11-28 10:00:10");
    assert_eq!(edited.end, "2026-11-28 10:00:50");
    assert_eq!(edited.run(ARIA).unwrap(), Run { id: 0, ..r.clone() });
    assert_eq!(format_eve_time(T0 + 59), "2026-11-28 10:00:59");
    // A run inside one minute holds its own seconds and nothing either side.
    let ledger = Ledger {
        runs: vec![Run { id: 1, ..r }],
        ..Default::default()
    };
    let bounty = |id, at| event(ARIA, Source::Journal, id, at, Kind::Income, 100);
    let observed = [
        bounty(1, T0 + 9),
        bounty(2, T0 + 10),
        bounty(3, T0 + 50),
        bounty(4, T0 + 51),
    ];
    let found: Vec<_> = candidates(&ledger, &observed, 1, LATER)
        .iter()
        .map(|c| c.event.key.id)
        .collect();
    assert_eq!(found, vec![2, 3]);
}

#[test]
fn activity_returns_repeated_trade_ins_read_depth_and_stock_once() {
    // Ten railguns needed as one line, or as two lines of five: the same
    // cost, through the dearer second level of the book.
    let book = vec![
        order(1, BOOSTER, true, 600_000.0, 50),
        order(2, RAILGUN, false, 1_000.0, 6),
        order(3, RAILGUN, false, 5_000.0, 100),
        order(4, RAILGUN, true, 900.0, 100),
    ];
    let snap = snapshot(&book, &[BOOSTER, RAILGUN]);
    let one = vec![offer(201, BOOSTER, 1, 1_000, 0, &[(RAILGUN, 10)])];
    let split = vec![offer(
        202,
        BOOSTER,
        1,
        1_000,
        0,
        &[(RAILGUN, 5), (RAILGUN, 5)],
    )];
    let price = |offers: &[LoyaltyOffer], held| {
        let held: Option<BTreeMap<i64, i64>> = held;
        let i = Inputs {
            redemptions: 1,
            ..inputs(offers, Some(&snap), held.as_ref())
        };
        ranked(&lp::rank(&i)[0]).clone()
    };
    let whole = price(&one, None);
    let halves = price(&split, None);
    // 6 at 1,000 and 4 at 5,000 either way.
    assert_eq!(whole.inputs, (6 * 1_000 + 4 * 5_000) * 100);
    assert_eq!(halves.inputs, whole.inputs);
    assert_eq!(halves.trade_ins.len(), 1);
    // Five held units count once, not once per line.
    let held = Some(BTreeMap::from([(RAILGUN, 5)]));
    let whole = price(&one, held.clone());
    let halves = price(&split, held);
    assert_eq!(halves.inputs, whole.inputs);
    assert_eq!(halves.trade_ins[0].held, 5);
}

#[test]
fn activity_returns_complete_fills_rank_before_partial_fills_whatever_the_rate() {
    // One bid at 5,000 against ten bids at 100: the partial fill pays more
    // per LP, but a complete fill ranks first.
    let book = vec![
        order(1, IMPLANT, true, 5_000.0, 1),
        order(2, MISSILE, true, 100.0, 10),
    ];
    let snap = snapshot(&book, &[IMPLANT, MISSILE]);
    let offers = vec![
        offer(301, IMPLANT, 1, 10, 0, &[]),
        offer(302, MISSILE, 1, 10, 0, &[]),
    ];
    let rows = lp::rank(&inputs(&offers, Some(&snap), None));
    let (first, second) = (ranked(&rows[0]), ranked(&rows[1]));
    assert_eq!(rows[0].offer.offer_id, 302);
    assert_eq!(first.depth, Depth::Liquid);
    assert!(matches!(
        second.depth,
        Depth::Thin {
            sold: 1,
            wanted: 10
        }
    ));
    assert!(
        second.per_lp() > first.per_lp(),
        "the partial fill pays more"
    );
    // An exact tie between two complete fills: the lower offer id first.
    let tie = vec![
        offer(304, MISSILE, 1, 10, 0, &[]),
        offer(303, MISSILE, 1, 10, 0, &[]),
    ];
    let snap = snapshot(&[order(2, MISSILE, true, 100.0, 40)], &[MISSILE]);
    let rows = lp::rank(&inputs(&tie, Some(&snap), None));
    assert_eq!(ranked(&rows[0]).net, ranked(&rows[1]).net);
    assert_eq!(rows[0].offer.offer_id, 303);
}

#[test]
fn activity_returns_an_expired_store_copy_never_ranks() {
    let offers = vec![offer(101, MISSILE, 5_000, 1_000, 200_000, &[(TRIT, 1_000)])];
    let snap = snapshot(&market(), &[MISSILE, TRIT]);
    let live = inputs(&offers, Some(&snap), None);
    assert!(matches!(lp::rank(&live)[0].verdict, Verdict::Ranked(_)));
    for expires in [NOW, NOW - 1] {
        let expired = Inputs {
            offers_expire_at: expires,
            ..inputs(&offers, Some(&snap), None)
        };
        assert_eq!(
            lp::rank(&expired)[0].verdict,
            Verdict::NotRanked(lp::OFFERS_EXPIRED)
        );
    }
}

#[test]
fn activity_returns_held_trade_ins_exclude_reservations_and_protected_stock() {
    use crate::pantry::indexer::StockKey;
    use crate::pantry::readiness::Reservation;
    let key = StockKey {
        kind: RAILGUN,
        owner: ARIA,
        station: HUB.station,
    };
    let mut pantry = crate::pantry::PantrySnapshot::default();
    pantry.observed.insert(ARIA, NOW - 60);
    pantry.station_stock.units.insert(key, 10);
    let kinds = BTreeSet::from([RAILGUN]);
    let held = |pantry: &crate::pantry::PantrySnapshot, rows: Option<&[Reservation]>| {
        lp::held_at(pantry, rows, ARIA, HUB.station, &kinds, NOW)
    };
    assert_eq!(
        held(&pantry, Some(&[])),
        Ok(BTreeMap::from([(RAILGUN, 10)]))
    );
    assert!(held(&pantry, None).is_err(), "reservations must be known");
    let mut claim = Reservation::default();
    claim.plan.pilot = ARIA;
    claim.plan.destination = HUB.station;
    claim.plan.protected.insert(RAILGUN, 2);
    claim.claims.insert(key, 3);
    assert_eq!(
        held(&pantry, Some(std::slice::from_ref(&claim))),
        Ok(BTreeMap::from([(RAILGUN, 5)]))
    );
    // A stack reserved in full is not held at all.
    claim.claims.insert(key, 8);
    assert_eq!(
        held(&pantry, Some(std::slice::from_ref(&claim))),
        Ok(BTreeMap::new())
    );
    claim.claims.insert(key, 9);
    assert!(held(&pantry, Some(std::slice::from_ref(&claim))).is_err());
    // Stale or step-up pantry reads establish nothing.
    pantry.observed.insert(ARIA, NOW - 86_400);
    assert!(held(&pantry, Some(&[])).is_err());
    pantry.observed.insert(ARIA, NOW - 60);
    pantry.step_up_character_ids.push(ARIA);
    assert!(held(&pantry, Some(&[])).is_err());
}
