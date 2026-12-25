//! Made-up ships with answers that can be worked out by hand.

use super::book::STARTS;
use super::craft::*;
use super::plans::{Anchors, Play};
use super::search::*;
use super::sim::*;

fn gun(dps: f64, optimal_m: f64, falloff_m: f64) -> Battery {
    Battery {
        weapon: 1,
        rounds: vec![Round {
            charge: None,
            dps: [dps / 4.0; 4],
            aim: Aim::Turret {
                tracking: 1.0e9,
                signature_m: 40.0,
                optimal_m,
                falloff_m,
            },
            cap_gj_s: 0.0,
            magazine_s: f64::INFINITY,
            reload_s: 0.0,
            swap_s: 0.0,
        }],
    }
}

fn ship(speed_ms: f64, drive_ms: f64) -> Craft {
    let still = Gait {
        speed_ms,
        signature_m: 40.0,
        inertia_s: 3.0,
        ..Gait::default()
    };
    Craft {
        hp: [1_000.0, 1_000.0, 1_000.0],
        resonance: [[0.5; 4]; 3],
        resonance_dry: [[1.0; 4]; 3],
        gaits: vec![
            still,
            Gait {
                speed_ms: drive_ms,
                signature_m: 200.0,
                inertia_s: 4.0,
                cost_gj: 30.0,
                cycle_s: 10.0,
                micro: true,
            },
        ],
        capacitor_gj: 1_000.0,
        cap_recharge_s: 200.0,
        shield_recharge_s: 1.0e9,
        scan_resolution: 1_000.0,
        lock_range_m: 100_000.0,
        drone_range_m: 60_000.0,
        batteries: vec![gun(100.0, 10_000.0, 5_000.0)],
        ..Craft::default()
    }
}

fn stay() -> Plan {
    Plan {
        orbit: 0.0,
        burn_over_m: 1.0e9,
        burn_under: 0.0,
        ..Plan::orbit_at(5_000.0)
    }
}

const SCRAM: Tackle = Tackle {
    reach_m: 9_000.0,
    cost_gj_s: 1.0,
};

#[test]
fn a_still_target_dies_when_the_arithmetic_says() {
    let (a, mut b) = (ship(0.0, 0.0), ship(0.0, 0.0));
    b.batteries = vec![gun(10.0, 10_000.0, 5_000.0)];
    let arena = Arena::new(&a, &b);
    let mut first = None;
    let end = arena.watch([&stay(), &stay()], &Start::plain(5_000.0), |f| {
        if f.hp[1] < 1.0 && first.is_none() {
            first = Some(f.seconds);
        }
    });
    assert_eq!(end.end, End::Destroyed(0));
    // 3,000 hit points at half resistance is 6,000 damage. At 100 a second,
    // with the 1.5% that average hit quality adds, that is 59.1 seconds.
    let fired = end.seconds - first.unwrap() + 1.0;
    assert!((59.0..=61.0).contains(&fired), "{fired}");
}

#[test]
fn hit_chance_and_missile_formulas_match_known_values() {
    // At optimal range plus falloff a still target is hit half of the time.
    let half = turret_share(0.0, 1.0);
    assert!((half - (0.03 + (0.25 - 1e-4) / 2.0 + 0.49 * 0.49)).abs() < 1e-12);
    assert!((turret_share(0.0, 0.0) - 1.015_05).abs() < 1e-12);
    // Tracking counts the same way as range.
    assert_eq!(turret_share(1.0, 0.0), turret_share(0.0, 1.0));
    // A small target standing still limits missiles by size alone.
    assert_eq!(missile_share(40.0, 0.0, 80.0, 100.0, 0.7), 0.5);
    let fast = missile_share(40.0, 1_000.0, 80.0, 100.0, 0.7);
    assert!((fast - (0.05_f64).powf(0.7)).abs() < 1e-12);
}

#[test]
fn changing_sides_changes_nothing_but_the_sign() {
    let mut a = ship(300.0, 2_000.0);
    a.scram = Some(SCRAM);
    let b = ship(250.0, 1_500.0);
    let (p, q) = (Plan::orbit_at(3_000.0), Plan::orbit_at(12_000.0));
    for d in [3_000.0, 12_000.0, 30_000.0] {
        let one = Arena::new(&a, &b).fight([&p, &q], &Start::plain(d));
        let two = Arena::new(&b, &a).fight([&q, &p], &Start::plain(d));
        assert!((one.score() + two.score()).abs() < 1e-9, "{one:?} {two:?}");
        assert_eq!(one.seconds, two.seconds);
    }
}

#[test]
fn only_a_ship_that_is_not_held_can_warp_off() {
    let mut hunter = ship(300.0, 2_500.0);
    hunter.scram = Some(SCRAM);
    hunter.batteries = vec![gun(300.0, 10_000.0, 5_000.0)];
    let runner = ship(300.0, 2_000.0);
    let chase = Plan::orbit_at(1_000.0);
    let arena = Arena::new(&hunter, &runner);
    let far = arena.fight([&chase, &leave_now()], &Start::plain(60_000.0));
    assert_eq!(far.end, End::Left(1));
    // Three seconds for the command and about 1.4 time constants to align.
    assert!((3.0..=8.0).contains(&far.seconds), "{far:?}");
    let mut held = false;
    let near = arena.watch([&chase, &leave_now()], &Start::plain(2_000.0), |f| {
        held |= f.held[1];
    });
    assert!(held);
    assert_eq!(near.end, End::Destroyed(0));
}

#[test]
fn range_decides_between_a_brawler_and_a_faster_long_range_ship() {
    let mut brawler = ship(250.0, 1_500.0);
    brawler.batteries = vec![gun(250.0, 1_500.0, 3_000.0)];
    brawler.scram = Some(SCRAM);
    let mut kiter = ship(350.0, 2_500.0);
    kiter.batteries = vec![gun(100.0, 25_000.0, 5_000.0)];
    let close = Plan::orbit_at(1_000.0);
    let kite = Plan {
        burn_under: 0.95,
        burn_over_m: 1_000.0,
        ..Plan::orbit_at(20_000.0)
    };
    let arena = Arena::new(&brawler, &kiter);
    let near = arena.fight([&close, &kite], &Start::plain(3_000.0));
    let far = arena.fight([&close, &kite], &Start::plain(30_000.0));
    assert_eq!(near.end, End::Destroyed(0));
    assert_eq!(far.end, End::Destroyed(1));
}

#[test]
fn a_fast_ship_reaches_and_keeps_its_range() {
    let hunter = ship(300.0, 2_000.0);
    let target = ship(200.0, 200.0);
    let run = Plan {
        free_m: 80_000.0,
        tight_m: 80_000.0,
        ..stay()
    };
    for range in [1_000.0, 5_000.0, 20_000.0] {
        let mut kept = Vec::new();
        Arena::new(&hunter, &target).watch(
            [&Plan::orbit_at(range), &run],
            &Start::plain(30_000.0),
            |f| {
                if f.seconds > 45.0 {
                    kept.push(f.distance_m);
                }
            },
        );
        kept.sort_by(f64::total_cmp);
        let middle = kept[kept.len() / 2];
        // A drive that comes and goes makes a tight circle wide.
        assert!(
            (middle - range).abs() < 0.1 * range + 1_000.0,
            "{range}: {middle}"
        );
    }
}

#[test]
fn an_empty_capacitor_drops_hardeners_and_tackle() {
    let mut victim = ship(300.0, 2_000.0);
    victim.hardeners_gj_s = 5.0;
    victim.scram = Some(SCRAM);
    let mut drainer = ship(300.0, 2_000.0);
    drainer.neuts = vec![Neut {
        gj: 400.0,
        cost_gj: 1.0,
        cycle_s: 2.0,
        optimal_m: 10_000.0,
        falloff_m: 1_000.0,
        steals: false,
    }];
    let arena = Arena::new(&drainer, &victim);
    let (mut early, mut late) = (false, 0);
    arena.watch([&stay(), &stay()], &Start::plain(5_000.0), |f| {
        if f.seconds < 8.0 {
            early |= f.held[0];
        }
        if (20.0..40.0).contains(&f.seconds) {
            late += u32::from(f.held[0]);
        }
    });
    assert!(early && late <= 4, "{late}");
}

#[test]
fn ancillary_repairs_stop_for_their_reload() {
    let mut tank = ship(0.0, 0.0);
    tank.repairs = vec![Repair {
        layer: 0,
        hp: 200.0,
        cost_gj: 0.0,
        cycle_s: 4.0,
        charges: 5,
        reload_s: 60.0,
    }];
    let arena = Arena::new(&tank, &tank);
    let mut shield = Vec::new();
    arena.watch([&stay(), &stay()], &Start::plain(5_000.0), |f| {
        shield.push(f.hp[0]);
    });
    let jumps: Vec<usize> = (1..shield.len())
        .filter(|&i| shield[i] > shield[i - 1])
        .collect();
    assert_eq!(jumps.len(), 5, "{jumps:?}");
    assert!(jumps.windows(2).all(|w| w[1] - w[0] == 4), "{jumps:?}");
}

#[test]
fn a_finer_clock_gives_the_same_winner() {
    let mut a = ship(300.0, 2_000.0);
    a.scram = Some(SCRAM);
    a.batteries = vec![gun(200.0, 2_000.0, 4_000.0)];
    let b = ship(280.0, 1_800.0);
    for d in [2_000.0, 6_000.0, 20_000.0] {
        let plans = [Plan::orbit_at(1_500.0), Plan::orbit_at(9_000.0)];
        let ends = [1.0, 0.5, 0.25].map(|dt| {
            Arena::with_step(&a, &b, dt)
                .fight([&plans[0], &plans[1]], &Start::plain(d))
                .end
        });
        assert!(ends.iter().all(|e| *e == ends[0]), "{d}: {ends:?}");
    }
}

#[test]
fn plans_survive_the_trip_through_numbers_and_plays() {
    let (a, b) = (ship(300.0, 2_000.0), ship(280.0, 1_800.0));
    let anchors = Anchors::new(&a, &b);
    for play in STARTS {
        let plan = play.plan(&anchors);
        let back = Plan::from_genes(&plan.genes());
        assert!((plan.free_m - back.free_m).abs() < 1.0, "{plan:?} {back:?}");
        assert!((plan.leave_behind - back.leave_behind).abs() < 1e-9);
        let same = Play::new(&plan.genes(), &anchors, 1, 3).plan(&anchors);
        assert!((plan.tight_m - same.tight_m).abs() < 1.0);
    }
}

#[test]
fn advice_repeats_and_finds_the_obvious_plan() {
    let mut brawler = ship(400.0, 3_000.0);
    brawler.batteries = vec![gun(250.0, 1_500.0, 3_000.0)];
    brawler.scram = Some(SCRAM);
    let mut slow = ship(200.0, 1_200.0);
    slow.batteries = vec![gun(100.0, 30_000.0, 5_000.0)];
    let advise = || {
        find(
            &brawler,
            &slow,
            &STARTS,
            Opening::Any,
            &Budget::default(),
            7,
        )
    };
    let found = advise().unwrap();
    assert_eq!(Some(&found), advise().as_ref());
    assert!(found.worth_it(&[0]));
    assert!(found.plan.tight_m < 5_000.0, "{:?}", found.plan);
    assert!(found.stands[1].won > 0.8, "{:?}", found.stands);
    for r in found.bands.iter().chain(&found.stands).chain(&found.leave) {
        assert!((r.won + r.lost + r.neither - 1.0).abs() < 1e-9);
    }
}

#[test]
fn the_headline_and_the_chance_never_disagree() {
    use super::advice::{advise, Call, Odds};
    // Every half percent from almost never to almost always, for both pilots.
    for i in 1..200 {
        let win = f64::from(i) / 200.0;
        let (mine, theirs) = (Odds { win }, Odds { win: 1.0 - win });
        assert_eq!(mine.percent() + theirs.percent(), 100, "{win}");
        let (side, other) = match mine.call() {
            Call::Fight => ("theirs", Call::Leave),
            Call::Leave => ("yours", Call::Fight),
            Call::Even => ("", Call::Even),
        };
        assert_eq!(theirs.call(), other, "{win}");
        assert!(mine.sentence().contains(side), "{win}");
        assert_eq!(
            mine.call() == Call::Even,
            (41..60).contains(&mine.percent())
        );
    }
    let says = |win: f64| Odds { win }.sentence();
    assert_eq!(
        says(0.84),
        "If one ship is lost, it is theirs about 85% of the time"
    );
    assert_eq!(
        says(0.16),
        "If one ship is lost, it is yours about 85% of the time"
    );
    assert_eq!(
        says(0.51),
        "If one ship is lost, it is as likely yours as theirs"
    );
    assert!(says(0.94).contains("about 95%") && says(0.96).contains("over 95%"));
    assert!(says(0.999).contains("over 95%") && says(0.001).contains("yours over 95%"));
    let mut strong = ship(500.0, 5_000.0);
    strong.batteries = vec![gun(300.0, 10_000.0, 5_000.0)];
    strong.scram = Some(SCRAM);
    let mut weak = ship(300.0, 800.0);
    weak.batteries = vec![gun(40.0, 5_000.0, 3_000.0)];
    let budget = Budget::default();
    let leave = |a: &super::advice::Advice| {
        let step = a.steps.iter().find(|s| s.0 == "When to leave");
        step.map(|s| s.1.clone()).unwrap_or_default()
    };
    let bad = advise(&weak, &strong, &budget).unwrap();
    assert_eq!(bad.headline(), "Leave this one", "{bad:?}");
    assert!(leave(&bad).starts_with("At once"));
    let good = advise(&strong, &weak, &budget).unwrap();
    assert_eq!(good.headline(), "Take this fight", "{good:?}");
    assert!(!leave(&good).starts_with("At once"));
    assert!((bad.odds.win + good.odds.win - 1.0).abs() < 1.0e-9);
    weak.batteries.clear();
    assert!(advise(&weak, &strong, &budget).is_none(), "no weapons");
    assert!(
        good.loads.is_empty(),
        "made-up guns have no named ammunition"
    );
}
