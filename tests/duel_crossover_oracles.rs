//! Controlled projections, not a claim that a particular opponent has these stats.
use mimir::fitting::{
    duel_sim::{solve, Engagement, Hull, Injector, Neut, Repair, Weapon, HORIZON},
    MissileParams, TurretParams, WeaponParams, SCARAB_POD_M, SCARAB_POD_S,
};

fn hull() -> Hull {
    Hull {
        hp: [120., 20., 20.],
        resonance: [1.; 3],
        capacitor_gj: 500.,
        signature_m: 40.,
        ..Hull::default()
    }
}

fn pressure(dps: f64) -> Hull {
    Hull {
        weapons: vec![Weapon {
            dps,
            cap_gj_s: 0.,
            params: WeaponParams::Missile(MissileParams {
                explosion_radius_m: 10.,
                explosion_velocity_ms: 500.,
                damage_reduction_factor: 1.,
                max_range_m: 50_000.,
            }),
        }],
        ..hull()
    }
}

fn turret(dps: f64, optimal_m: f64, falloff_m: f64, tracking: f64) -> Weapon {
    Weapon {
        dps,
        cap_gj_s: 0.,
        params: WeaponParams::Turret(TurretParams {
            optimal_m,
            falloff_m,
            tracking,
            signature_resolution: 40.,
        }),
    }
}

fn asb() -> Repair {
    Repair {
        layer: 0,
        hp: 15.,
        cost_gj: 0.,
        cycle_s: 3,
        charges: 9,
    }
}

#[test]
fn duel_crossover_dual_asb_breaks_during_reload() {
    // Incoming 10/s. Two 15 HP boosts at 2, 5, ..., 26. At 26 s the
    // shield is back to 110 after incoming damage, plus 40 armor + hull.
    let pilot = Hull {
        repairs: vec![asb(); 2],
        ..hull()
    };
    let run = solve(&pilot, &[pressure(10.)], Engagement::default()).unwrap();
    assert_eq!(run.ticks.len(), 301);
    assert_eq!(run.ticks[0].pilot.hp, pilot.hp);
    assert_eq!(run.ticks[25].pilot.hp[0], 90.);
    assert_eq!(run.ticks[26].pilot.hp[0], 110.);
    assert_eq!(run.ticks[29].pilot.reloading, 2);
    assert_eq!(run.ticks[40].pilot.hp, [0., 0., 10.]);
    assert_eq!(run.pilot_break, Some(41));
    assert_eq!(run.ticks[300].pilot.hp, [0.; 3]);

    // A larger buffer lasts to the next activation. The cycle ends at 29,
    // followed by exactly 60 ticks of reload, then both modules boost again.
    let long = Hull {
        hp: [900., 20., 20.],
        ..pilot
    };
    let run = solve(&long, &[pressure(10.)], Engagement::default()).unwrap();
    assert_eq!(run.ticks[88].pilot.reloading, 2);
    assert_eq!(run.ticks[89].pilot.hp[0] - run.ticks[88].pilot.hp[0], 20.);
}

#[test]
fn duel_crossover_cap_injected_brawler_vs_double_medium_neut_curse() {
    let brawler = Hull {
        injector: Some(Injector {
            gj: 100.,
            cycle_s: 12,
            charges: 1,
            reload_s: 10,
        }),
        ..hull()
    };
    let curse = Hull {
        neuts: vec![
            Neut {
                gj: 100.,
                cost_gj: 0.,
                reach_m: 15_000.,
                cycle_s: 12
            };
            2
        ],
        ..hull()
    };
    let run = solve(
        &brawler,
        std::slice::from_ref(&curse),
        Engagement::default(),
    )
    .unwrap();
    // 500 - 4 paired pulses of 200 + 2 injections of 100 (at 2 and 24).
    for (tick, gj) in [
        (1, 300.),
        (2, 400.),
        (13, 200.),
        (23, 200.),
        (24, 300.),
        (25, 100.),
        (37, 0.),
        (46, 100.),
    ] {
        assert_eq!(run.ticks[tick].pilot.cap_gj, gj, "tick {tick}");
    }
    assert_eq!(run.pilot_dry, Some(37));
    let outside = Engagement {
        distance_m: 15_001.,
        ..Default::default()
    };
    assert_eq!(solve(&brawler, &[curse], outside).unwrap().pilot_dry, None);
}

#[test]
fn duel_crossover_pods_use_single_ceiling_beside_turret_damage() {
    let pilot = Hull {
        hp: [90_000., 9_000., 1_000.],
        resonance: [0.5; 3],
        ..hull()
    };
    let small = Hull {
        pod: Some(SCARAB_POD_S),
        ..hull()
    };
    let large = Hull {
        pod: Some(SCARAB_POD_M),
        weapons: vec![turret(100., 10_000., 1_000., 1.)],
        ..hull()
    };
    let run = solve(
        &pilot,
        &[small, large.clone(), large],
        Engagement::default(),
    )
    .unwrap();
    // max(200,600,600) bypasses resistance. Two perfect-hit 100 DPS
    // turrets: each expected multiplier = .03 + .49995 + .4851.
    let loss = 600. + 2. * 100. * 1.01505 * 0.5;
    assert!((run.ticks[1].pilot.hp[0] - (90_000. - loss)).abs() < 1e-8);
    assert_eq!(run.pilot_break, Some(143));
}

#[test]
fn duel_crossover_scram_kite_tracking_and_falloff_flip_first_break() {
    let kite = Hull {
        weapons: vec![turret(10., 15_000., 4_000., 0.1)],
        ..hull()
    };
    let close = Hull {
        weapons: vec![turret(20., 3_000., 4_000., 0.2)],
        web_m: 10_000.,
        web_strength: 0.5,
        scram_m: 9_000.,
        ..hull()
    };
    let mut orbit = Engagement {
        distance_m: 3_000.,
        transversal_ms: 500.,
        ..Default::default()
    };
    let near = solve(&kite, std::slice::from_ref(&close), orbit).unwrap();
    assert_eq!(near.transversal_ms, 50.);
    assert_eq!(near.pilot_break, Some(8));
    assert_eq!(near.stack_break, None);
    orbit.distance_m = 14_000.;
    let far = solve(&kite, &[close], orbit).unwrap();
    assert_eq!(far.transversal_ms, 500.);
    assert_eq!(far.pilot_break, None);
    // 0.5^((500 / 14,000 / 0.1)^2) = 0.915384 hit chance,
    // 0.892552 expected damage multiplier. 160 / 8.92552 = 17.926 s.
    assert_eq!(far.stack_break, Some(18));
}

#[test]
fn duel_crossover_armor_lands_at_cycle_end_and_reloads() {
    let mut ship = hull();
    ship.hp = [0., 1_000., 100.];
    ship.repairs.push(Repair {
        layer: 1,
        hp: 3.,
        cost_gj: 5.,
        cycle_s: 3,
        charges: 2,
    });
    let run = solve(&ship, &[pressure(1.)], Engagement::default()).unwrap();
    // Armor activates at 2 and 5, lands at 5 and 8. Reload [8, 68).
    for (tick, armor, cap) in [
        (4, 996., 495.),
        (5, 998., 490.),
        (8, 998., 490.),
        (67, 939., 490.),
        (68, 938., 485.),
        (71, 938., 480.),
    ] {
        assert_eq!(run.ticks[tick].pilot.hp[1], armor);
        assert_eq!(run.ticks[tick].pilot.cap_gj, cap);
    }
    assert_eq!(run.ticks[8].pilot.reloading, 1);
    assert_eq!(run.ticks[67].pilot.reloading, 1);
    assert_eq!(run.ticks[68].pilot.reloading, 0);
}

#[test]
fn duel_crossover_full_drain_recovers_and_large_charge_can_fire() {
    let mut ship = hull();
    ship.cap_recharge_s = 100.;
    let pulse = Hull {
        neuts: vec![Neut {
            gj: 500.,
            cost_gj: 0.,
            reach_m: 10_000.,
            cycle_s: 24,
        }],
        ..hull()
    };
    let run = solve(&ship, std::slice::from_ref(&pulse), Engagement::default()).unwrap();
    assert_eq!(run.pilot_dry, Some(1));
    let recovery = 500. * (1. - (-0.05_f64).exp()).powi(2);
    assert!((run.ticks[2].pilot.cap_gj - recovery).abs() < 1e-10);
    ship.injector = Some(Injector {
        gj: 800.,
        cycle_s: 12,
        charges: 1,
        reload_s: 10,
    });
    let run = solve(&ship, &[pulse], Engagement::default()).unwrap();
    assert_eq!(run.ticks[2].pilot.cap_gj, 500.);
}

#[test]
fn duel_crossover_bounded_stack_retargets_and_preserves_simultaneous_breaks() {
    let own = pressure(160.);
    let mut threats = vec![pressure(1.); 5];
    let orbit = Engagement::default();
    let run = solve(&own, &threats, orbit).unwrap();
    assert_eq!(run.stack_break, Some(5));
    assert_eq!(run.ticks[5].pilot.hp[0], 105.); // 5 + 4 + 3 + 2 + 1
    assert_eq!(run.ticks[1].threats[1].hp, threats[1].hp);
    let draw = solve(&own, std::slice::from_ref(&own), orbit).unwrap();
    assert_eq!((draw.pilot_break, draw.stack_break), (Some(1), Some(1)));
    threats.push(hull());
    assert!(solve(&own, &threats, orbit).is_err());
    assert!(solve(&own, &[], orbit).is_err());
    for distance_m in [499., 150_001., f64::NAN] {
        assert!(solve(
            &own,
            &[hull()],
            Engagement {
                distance_m,
                ..orbit
            }
        )
        .is_err());
    }
}

#[test]
fn duel_crossover_web_requires_range_and_energy_every_tick() {
    let ship = Hull {
        capacitor_gj: 1.,
        web_m: 10_000.,
        web_strength: 0.5,
        web_gj_s: 1.,
        weapons: vec![turret(10., 15_000., 4_000., 0.05)],
        ..hull()
    };
    let orbit = Engagement {
        distance_m: 10_000.,
        transversal_ms: 500.,
        ..Engagement::default()
    };
    let run = solve(&hull(), std::slice::from_ref(&ship), orbit).unwrap();
    assert_eq!(run.ticks[1].threats[0].cap_gj, 0.);
    let shield = |i: usize| run.ticks[i].pilot.hp[0];
    assert!(shield(0) - shield(1) > shield(1) - shield(2));
    let outside = solve(
        &hull(),
        &[ship],
        Engagement {
            distance_m: 10_001.,
            ..orbit
        },
    )
    .unwrap();
    assert_eq!(outside.ticks[1].threats[0].cap_gj, 1.);
}

#[test]
fn duel_crossover_five_hull_budget() {
    use std::{
        hint::black_box,
        time::{Duration, Instant},
    };
    let mut ship = pressure(10.);
    ship.hp = [90_000., 9_000., 1_000.];
    ship.repairs = vec![asb(); 2];
    ship.neuts = vec![
        Neut {
            gj: 5.,
            cost_gj: 1.,
            reach_m: 15_000.,
            cycle_s: 12
        };
        2
    ];
    ship.cap_recharge_s = 180.;
    ship.shield_recharge_s = 240.;
    ship.weapons.push(turret(5., 5_000., 3_000., 0.1));
    let stack = vec![ship.clone(); 5];
    let project = || solve(black_box(&ship), black_box(&stack), Engagement::default()).unwrap();
    assert_eq!(project().ticks.len(), usize::from(HORIZON) + 1);
    let mut elapsed = [Duration::ZERO; 25];
    for sample in &mut elapsed {
        let start = Instant::now();
        black_box(project());
        *sample = start.elapsed();
    }
    elapsed.sort_unstable();
    let budget = Duration::from_millis(if cfg!(debug_assertions) { 20 } else { 2 });
    eprintln!(
        "[FITTING] 300 ticks vs five hulls · best {:?} · median {:?} · budget {budget:?}",
        elapsed[0], elapsed[12]
    );
    assert!(elapsed[0] < budget);
}
