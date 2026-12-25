//! Frozen, pilot-scoped snapshots. Selecting a range reuses the computed
//! crossover series. A change of fit or pressure discards the entire series.
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::{
    dogma::Catalogue,
    esi::models::{CharacterFitting, CharacterSkills},
    fitting::{
        dogfight::{
            advice::{advise, fitted_like_tested, Advice},
            craft::Craft,
            inputs::craft,
            search::Budget,
        },
        duel_sim::{inputs::from_fit, solve, Engagement, Hull, Neut, Projection, Weapon},
        live::{setup, Pilot, Setup},
        variants::Variant,
        ImportedFitting, TurretParams, WeaponParams,
    },
    names::{resolver::is_displayable_name, FittingTypes},
};

#[derive(Debug)]
pub struct Profile {
    pub name: String,
    pub ship: Hull,
    pub notes: Vec<&'static str>,
    /// The real fit behind the numbers. Presets have none.
    pub setup: Option<Setup>,
}

impl Profile {
    pub fn fit(
        fit: &CharacterFitting,
        draft: Option<&ImportedFitting>,
        variant: Option<&Variant>,
        skills: Option<&CharacterSkills>,
        implants: Option<&[i64]>,
        types: &FittingTypes,
    ) -> Option<Self> {
        let (ship, mut notes) = from_fit(fit, draft, variant, skills, implants)?;
        if draft.is_some_and(|d| !d.report.issues.is_empty()) {
            notes.push("Some imported rows could not be resolved.");
        }
        let name = types
            .lookup_by_id(fit.ship_type_id)
            .filter(|r| is_displayable_name(&r.name))?
            .name
            .clone();
        let setup = setup(fit, draft, variant, &Pilot::new(skills, implants));
        Some(Self {
            name,
            ship,
            notes,
            setup,
        })
    }

    /// Illustrative inputs, deliberately not attributed to a particular EVE fit.
    pub fn preset() -> Self {
        Self {
            name: "Scram brawler · preset".into(),
            ship: Hull {
                hp: [900., 900., 600.],
                resonance: [0.7, 0.65, 1.],
                signature_m: 40.,
                capacitor_gj: 600.,
                cap_recharge_s: 180.,
                shield_recharge_s: 500.,
                weapons: vec![Weapon {
                    dps: 85.,
                    cap_gj_s: 0.,
                    params: WeaponParams::Turret(TurretParams {
                        tracking: 0.2,
                        signature_resolution: 40.,
                        optimal_m: 3_000.,
                        falloff_m: 6_000.,
                    }),
                }],
                web_m: 10_000.,
                web_strength: 0.6,
                scram_m: 9_000.,
                web_gj_s: 1.,
                scram_gj_s: 1.,
                neuts: vec![medium_neut()],
                ..Hull::default()
            },
            notes: vec![
                "Preset starts at 85 damage/s, 3 km optimal, 6 km falloff and 40 m signature.",
            ],
            setup: None,
        }
    }
}

pub fn medium_neut() -> Neut {
    Neut {
        gj: 180.,
        cost_gj: 120.,
        reach_m: 12_000.,
        cycle_s: 12,
    }
}

#[derive(Debug)]
pub struct Duel {
    pub all_five: Option<Profile>,
    pub active: Option<Profile>,
    pub use_active: bool,
    pub threats: Vec<Profile>,
    pub orbit: Engagement,
    pub scrub: u16,
    pub paste: String,
    pub error: Option<&'static str>,
    pub cache: Option<Chart>,
    pub coach: Coach,
}

/// Flying advice for the pilot against a single real opponent, worked out in
/// the background so the screen never waits.
#[derive(Debug, Default)]
pub struct Coach {
    pair: Option<(Setup, Setup)>,
    work: Option<Receiver<Lesson>>,
    pub lesson: Option<Lesson>,
    pub budget: Budget,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Lesson {
    Ready {
        advice: Box<Advice>,
        /// Whether both fits are of the kind the chance was tested on.
        tested: bool,
        /// What the simulator leaves out for these two fits.
        notes: Vec<&'static str>,
    },
    Unavailable(&'static str),
}

/// Combat hull groups from frigates to battleships, tested on real kills.
const TESTED_HULLS: [i64; 24] = [
    25, 26, 27, 324, 358, 419, 420, 540, 541, 830, 831, 833, 834, 893, 894, 898, 900, 906, 963,
    1201, 1283, 1305, 1534, 1972,
];

fn teach(pilot: &Setup, opponent: &Setup, budget: &Budget) -> Lesson {
    let catalogue = Catalogue::bundled();
    let ship = |s: &Setup| craft(&s.fit, &s.hold, catalogue);
    let (Some((me, mut notes)), Some((them, more))) = (ship(pilot), ship(opponent)) else {
        return Lesson::Unavailable("Flying advice needs complete numbers for both fits");
    };
    if !me.has_damage() || !them.has_damage() {
        return Lesson::Unavailable("Flying advice needs loaded weapons or drones on both fits");
    }
    notes.extend(more);
    notes.sort_unstable();
    notes.dedup();
    let usual = |s: &Setup, c: &Craft| {
        let hull = catalogue.type_row(s.fit.ship);
        hull.is_some_and(|h| TESTED_HULLS.contains(&h.group_id)) && fitted_like_tested(c)
    };
    let tested = usual(pilot, &me) && usual(opponent, &them);
    match advise(&me, &them, budget) {
        Some(advice) => {
            tracing::debug!(
                "[FITTING] flying advice ready fights={} tested={tested}",
                advice.fights
            );
            Lesson::Ready {
                advice: Box::new(advice),
                tested,
                notes,
            }
        }
        None => Lesson::Unavailable("No flying advice for these two fits"),
    }
}

impl Coach {
    /// Whether an answer is still on its way.
    pub fn working(&self) -> bool {
        self.work.is_some()
    }

    fn follow(&mut self, pair: Option<(&Setup, &Setup)>) {
        let same = match (&self.pair, pair) {
            (Some((a, b)), Some((c, d))) => a == c && b == d,
            (None, None) => true,
            _ => false,
        };
        if !same {
            // An answer to an older question is dropped with its channel.
            *self = Self {
                budget: self.budget,
                ..Self::default()
            };
            if let Some((me, them)) = pair {
                let (me, them) = (me.clone(), them.clone());
                self.pair = Some((me.clone(), them.clone()));
                let budget = self.budget;
                let (send, work) = mpsc::channel();
                self.work = Some(work);
                std::thread::spawn(move || {
                    // The screen may have closed. Nobody needs the answer then.
                    let _ = send.send(teach(&me, &them, &budget));
                });
            }
        }
        if let Some(work) = &self.work {
            match work.try_recv() {
                Ok(lesson) => {
                    self.lesson = Some(lesson);
                    self.work = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.lesson = Some(Lesson::Unavailable("Flying advice stopped early"));
                    self.work = None;
                }
            }
        }
    }
}

impl Default for Duel {
    fn default() -> Self {
        Self {
            all_five: None,
            active: None,
            use_active: false,
            threats: vec![Profile::preset()],
            orbit: Engagement {
                transversal_ms: 500.,
                ..Default::default()
            },
            scrub: 0,
            paste: String::new(),
            error: None,
            cache: None,
            coach: Coach::default(),
        }
    }
}

impl Duel {
    /// Keep the flying advice in step with the chosen fits. Only one real
    /// opponent at a time is modeled.
    pub fn study(&mut self) {
        let mut coach = std::mem::take(&mut self.coach);
        let opponent = match self.threats.as_slice() {
            [only] => only.setup.as_ref(),
            _ => None,
        };
        let pilot = self.pilot().and_then(|p| p.setup.as_ref());
        coach.follow(pilot.zip(opponent));
        self.coach = coach;
    }

    pub fn pilot(&self) -> Option<&Profile> {
        if self.use_active {
            self.active.as_ref()
        } else {
            self.all_five.as_ref()
        }
    }

    /// One solve per frame at most. Fill in the distance sweep only while
    /// the cursor is steady. No worker thread, mutable solver or I/O.
    pub fn update(&mut self) -> Result<bool, &'static str> {
        let pilot = &self
            .pilot()
            .ok_or("Hull data unavailable · Choose a different fitting")?
            .ship;
        let orbit = self.orbit;
        let far = orbit.distance_m > 30_000.;
        let stale = self.cache.as_ref().is_none_or(|c| {
            &c.pilot != pilot
                || c.stack.iter().ne(self.threats.iter().map(|t| &t.ship))
                || c.orbit
                    != Engagement {
                        distance_m: c.orbit.distance_m,
                        ..orbit
                    }
                || (c.orbit.distance_m > 30_000.) != far
        });
        if stale {
            let stack: Vec<_> = self.threats.iter().map(|t| t.ship.clone()).collect();
            let run = solve(pilot, &stack, orbit)?;
            self.cache = Some(Chart {
                pilot: pilot.clone(),
                stack,
                orbit,
                run,
                bands: Vec::new(),
            });
            return Ok(true);
        }
        let chart = self.cache.as_mut().unwrap();
        if orbit.distance_m != chart.orbit.distance_m {
            chart.run = solve(&chart.pilot, &chart.stack, orbit)?;
            chart.orbit = orbit;
        } else if chart.bands.len() <= 30 {
            let km = (chart.bands.len() as f64 * if far { 5. } else { 1. }).max(0.5);
            let sample = solve(
                &chart.pilot,
                &chart.stack,
                Engagement {
                    distance_m: km * 1000.,
                    ..orbit
                },
            )?;
            chart.bands.push((
                km,
                [sample.pilot_dry, sample.pilot_break, sample.stack_break],
            ));
        }
        Ok(chart.bands.len() <= 30)
    }
}

#[derive(Debug)]
pub struct Chart {
    pub pilot: Hull,
    pub stack: Vec<Hull>,
    pub orbit: Engagement,
    pub run: Projection,
    pub bands: Vec<(f64, [Option<u16>; 3])>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitting::{
        dogfight::advice::Odds,
        live::{numbers, Running},
        parse_eft, EftImportOutcome,
    };

    fn profile(text: &str) -> Profile {
        let types = FittingTypes::shared_bundled().unwrap();
        let EftImportOutcome::Imported(d) = parse_eft(text, &types) else {
            panic!("fixture must import")
        };
        assert!(d.report.issues.is_empty());
        Profile::fit(
            &d.to_character_fitting(),
            Some(&d),
            None,
            None,
            None,
            &types,
        )
        .unwrap()
    }

    const BRAWLER: &str = "[Rifter, Brawler]
Damage Control II

1MN Afterburner II
Warp Scrambler II
Stasis Webifier II

200mm AutoCannon II, Hail S
200mm AutoCannon II, Hail S
200mm AutoCannon II, Hail S

Barrage S x500";
    const SHOOTER: &str = "[Punisher, Scorch]
Damage Control II

5MN Microwarpdrive II
Warp Disruptor II

Dual Light Pulse Laser II, Scorch S
Dual Light Pulse Laser II, Scorch S
Dual Light Pulse Laser II, Scorch S";

    #[test]
    fn the_moving_fight_uses_the_numbers_on_the_fitting_screen() {
        let p = profile(BRAWLER);
        let s = p.setup.unwrap();
        let (c, _) = craft(&s.fit, &s.hold, Catalogue::bundled()).unwrap();
        let types = FittingTypes::shared_bundled().unwrap();
        let EftImportOutcome::Imported(d) = parse_eft(BRAWLER, &types) else {
            panic!("fixture must import")
        };
        let all = numbers(
            &d.to_character_fitting(),
            Some(&d),
            None,
            Running::Fight,
            &Pilot::all_five(),
        )
        .unwrap();
        let ship = &all.stats.ship;
        assert_eq!(c.hp, ship.hp);
        assert_eq!(c.resonance, ship.resonance);
        assert_eq!(c.gaits[1].speed_ms, ship.velocity);
        assert!(!c.gaits[1].micro && c.gaits[0].speed_ms < c.gaits[1].speed_ms);
        let loaded: f64 = c.batteries[0].rounds[0].dps.iter().sum();
        assert!((loaded - ship.dps_weapon).abs() < 1e-9);
        // Hail is loaded, Barrage waits in the hold and reaches farther.
        assert_eq!(c.batteries.len(), 1);
        assert_eq!(c.batteries[0].rounds.len(), 2);
        assert!((c.webs[0].strength - 0.6).abs() < 1e-9);
        assert_eq!(c.scram.unwrap().reach_m, 9_000.0);
        assert!(c.point.is_none());
    }

    #[test]
    fn empty_modules_are_loaded_from_the_hold_before_the_fight() {
        let empty = "[Vexor, Ancillary]
Medium Ancillary Armor Repairer

Medium Capacitor Booster II

Heavy Neutron Blaster II
Heavy Neutron Blaster II, Null M

Nanite Repair Paste x100
Navy Cap Booster 400 x10
Void M x1000";
        let ship = |text: &str| {
            let s = profile(text).setup.unwrap();
            craft(&s.fit, &s.hold, Catalogue::bundled()).unwrap().0
        };
        let c = ship(empty);
        assert_eq!((c.repairs.len(), c.injector.is_some()), (1, true));
        assert_eq!(c.batteries.iter().map(|b| b.rounds.len()).max(), Some(2));
        let nothing_aboard = ship("[Vexor, Dry]\nMedium Ancillary Armor Repairer");
        assert!(nothing_aboard.repairs.is_empty() && !nothing_aboard.has_damage());
    }

    /// Five public kills, the first of each month in the lab's fitting data,
    /// with what the lab worked out for them. The chance was tested with the
    /// lab's numbers, so the app has to arrive at the same ones.
    #[test]
    fn the_chance_matches_the_one_that_was_tested() {
        #[derive(serde::Deserialize)]
        struct Row {
            winner: String,
            loser: String,
            edges: [f64; 3],
            power: f64,
            chance: f64,
        }
        let rows: Vec<Row> =
            serde_json::from_str(include_str!("../../tests/fixtures/duel_chance_lab.json"))
                .unwrap();
        assert_eq!(rows.len(), 5);
        for r in &rows {
            let (winner, loser) = (profile(&r.winner), profile(&r.loser));
            let pair = format!("{} and {}", winner.name, loser.name);
            let practice = r.edges.iter().sum::<f64>() / 3.0;
            let by_hand = Odds::new(practice, r.power).win;
            assert!((by_hand - r.chance).abs() < 1.0e-12, "{pair}: {by_hand}");
            // From the pasted fits to the chance, the way the screen does it.
            let (winner, loser) = (winner.setup.unwrap(), loser.setup.unwrap());
            let budget = Budget::default();
            let Lesson::Ready { advice, tested, .. } = teach(&winner, &loser, &budget) else {
                panic!("{pair}: no advice")
            };
            assert!(tested, "{pair}");
            for (app, lab) in advice.edges.iter().zip(&r.edges) {
                assert!((app - lab).abs() < 1.0e-9, "{pair}: {:?}", advice.edges);
            }
            let win = advice.odds.win;
            assert!(
                (win - r.chance).abs() < 1.0e-9,
                "{pair}: {win} {}",
                r.chance
            );
        }
    }

    #[test]
    fn advice_arrives_for_one_real_opponent_and_not_for_presets_or_stacks() {
        let mut duel = Duel {
            all_five: Some(profile(BRAWLER)),
            ..Duel::default()
        };
        duel.coach.budget = Budget::quick();
        duel.study();
        assert!(!duel.coach.working() && duel.coach.lesson.is_none());
        duel.threats = vec![profile(SHOOTER)];
        duel.study();
        assert!(duel.coach.working());
        for _ in 0..600 {
            if !duel.coach.working() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            duel.study();
        }
        let Some(Lesson::Ready { advice, .. }) = &duel.coach.lesson else {
            panic!("expected advice, got {:?}", duel.coach.lesson)
        };
        assert!(advice.steps.iter().any(|(what, _)| *what == "Range"));
        assert!(!advice.headline().is_empty());
        duel.threats.push(Profile::preset());
        duel.study();
        assert!(!duel.coach.working() && duel.coach.lesson.is_none());
    }
}
