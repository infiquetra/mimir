//! The ship engine against pyfa 2.71.0 on the same game data (build 3798390).
//!
//! `fixtures/ship_engine_pyfa.json` holds a random sample of fits with the
//! numbers pyfa reports for them: public fits, destroyed ships, every kind of
//! hull, module, charge, drone, fighter, implant and skill set. Pyfa ran as a
//! separate program; only its output is stored here.
//!
//! Left out on purpose, because the game's own data disagrees with pyfa:
//! support fighters (pyfa skips the 5% shield bonus of the Support Fighters
//! skill), the Claw (pyfa applies the stacking penalty to a hull bonus), and
//! the Legion and Higgs Anchor cases listed in the engineering journal.

use mimir::dogma::{
    evaluate, CapState, Catalogue, Fit, FitDrone, FitFighter, FitModule, Skills, State,
};
use serde_json::{json, Value};

const TOLERANCE: f64 = 0.001;

fn whole(v: &Value) -> i64 {
    v.as_i64().unwrap()
}

fn ids(v: &Value) -> Vec<i64> {
    v.as_array().unwrap().iter().map(whole).collect()
}

fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().unwrap().iter()
}

fn read(row: &Value) -> Fit {
    let default = whole(&row["skills"]["default"]) as u8;
    let levels = row["skills"]["levels"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, level)| (id.parse().unwrap(), whole(level) as u8))
        .collect::<std::collections::HashMap<i64, u8>>();
    Fit {
        ship: whole(&row["ship"]),
        mode: row["mode"].as_i64(),
        // Pyfa's "all V" character has perfect security status.
        security_status: if default == 5 && levels.is_empty() {
            5.0
        } else {
            0.0
        },
        skills: Skills { default, levels },
        modules: rows(&row["modules"])
            .map(|m| FitModule {
                type_id: whole(&m[0]),
                state: [
                    State::Offline,
                    State::Online,
                    State::Active,
                    State::Overloaded,
                ][whole(&m[1]) as usize],
                charge: m[2].as_i64(),
                rolled: Vec::new(),
            })
            .collect(),
        drones: rows(&row["drones"])
            .map(|d| FitDrone {
                type_id: whole(&d[0]),
                count: whole(&d[1]) as u32,
                active: whole(&d[2]) as u32,
            })
            .collect(),
        fighters: rows(&row["fighters"])
            .map(|d| FitFighter {
                type_id: whole(&d[0]),
                count: whole(&d[1]) as u32,
                active: d[2].as_bool().unwrap(),
            })
            .collect(),
        implants: ids(&row["implants"]),
        boosters: ids(&row["boosters"]),
    }
}

/// Every number pyfa gives must be there and within 0.1%.
fn agrees(expected: &Value, actual: &Value, slack: f64) -> bool {
    match (expected, actual) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| agrees(x, y, slack))
        }
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(_), Value::Null) => expected.as_f64().unwrap().abs() <= 1e-6,
        _ => match (expected.as_f64(), actual.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() <= (a.abs() * TOLERANCE).max(slack),
            _ => false,
        },
    }
}

#[test]
fn every_number_is_within_a_tenth_of_a_percent_of_pyfa() {
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/ship_engine_pyfa.json")).unwrap();
    let catalogue = Catalogue::bundled();
    assert_eq!(reference["client_build"], catalogue.build);
    assert_eq!(reference["pyfa_version"], "v2.71.0");
    let (mut compared, mut wrong) = (0, Vec::new());
    let fits = reference["fits"].as_array().unwrap();
    for (n, row) in fits.iter().enumerate() {
        let stats = evaluate(&read(row), catalogue).expect("known hull");
        let ship = &stats.ship;
        let (stable, state) = match ship.capacitor_state {
            CapState::Stable(percent) => (true, percent),
            CapState::Lasts(seconds) => (false, seconds),
        };
        let actual = json!({
            "cpu_used": ship.cpu_used, "cpu_out": ship.cpu_output,
            "pg_used": ship.power_used, "pg_out": ship.power_output,
            "cal_used": ship.calibration_used, "cal_out": ship.calibration_output,
            "sh_hp": ship.hp[0], "ar_hp": ship.hp[1], "hu_hp": ship.hp[2],
            "res_sh": ship.resonance[0], "res_ar": ship.resonance[1], "res_hu": ship.resonance[2],
            "ehp_sh": ship.ehp[0], "ehp_ar": ship.ehp[1], "ehp_hu": ship.ehp[2],
            "vel": ship.velocity, "mass": ship.mass, "align_s": ship.align_secs,
            "sig": ship.signature, "warp_au": ship.warp_au,
            "cap_gj": ship.capacitor, "cap_recharge_s": ship.capacitor_recharge_secs,
            "cap_peak": ship.capacitor_peak, "cap_used": ship.capacitor_used,
            "cap_added": ship.capacitor_added, "cap_stable": stable, "cap_state": state,
            "sh_peak": ship.shield_peak, "lock_range": ship.lock_range,
            "scanres": ship.scan_resolution, "max_targets": ship.max_targets,
            "sens": ship.sensors,
            "rep_sh": ship.repair[0], "rep_ar": ship.repair[1], "rep_hu": ship.repair[2],
            "dps_weapon": ship.dps_weapon, "dps_drone": ship.dps_drone,
            "dps_fighter": ship.dps_fighter, "volley_total": ship.volley,
        });
        for (key, expected) in row["expected"].as_object().unwrap() {
            // Pyfa steps its capacitor simulation in whole activations.
            let slack = if key == "cap_state" && !stable {
                1.0
            } else {
                1e-6
            };
            compared += 1;
            if !agrees(expected, &actual[key], slack) {
                wrong.push(format!("fit {n} {key}: {expected} vs {}", actual[key]));
            }
        }
        let modules = row["expected_modules"].as_array().unwrap();
        assert_eq!(modules.len(), stats.modules.len());
        for (slot, (expected, module)) in modules.iter().zip(&stats.modules).enumerate() {
            let actual = json!({
                "cpu": module.cpu, "pg": module.power, "cycle_ms": module.cycle_ms,
                "cap_per_s": module.capacitor_per_sec, "dps": module.dps,
                "volley": module.volley, "optimal": module.optimal,
                "falloff": module.falloff, "tracking": module.tracking,
                "mrange": module.missile_range, "expl_rad": module.explosion_radius,
                "expl_vel": module.explosion_velocity, "rep": module.repair,
            });
            for (key, expected) in expected.as_object().unwrap() {
                compared += 1;
                if !agrees(expected, &actual[key], 1e-6) {
                    wrong.push(format!(
                        "fit {n} module {slot} {key}: {expected} vs {}",
                        actual[key]
                    ));
                }
            }
        }
    }
    println!("{} fits, {compared} numbers", fits.len());
    assert!(fits.len() >= 350 && compared > 30_000);
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
}
