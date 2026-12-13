//! Frozen, pilot-scoped snapshots. Selecting a range reuses the computed
//! crossover series. A change of fit or pressure discards the entire series.
use crate::{
    esi::models::{CharacterFitting, CharacterSkills},
    fitting::{
        duel_sim::{inputs::from_fit, solve, Engagement, Hull, Neut, Projection, Weapon},
        variants::Variant,
        DogmaCatalogue, ImportedFitting, TurretParams, WeaponParams,
    },
    names::{resolver::is_displayable_name, FittingTypes},
};

#[derive(Debug)]
pub struct Profile {
    pub name: String,
    pub ship: Hull,
    pub notes: Vec<&'static str>,
}

impl Profile {
    pub fn fit(
        fit: &CharacterFitting,
        draft: Option<&ImportedFitting>,
        variant: Option<&Variant>,
        skills: Option<&CharacterSkills>,
        implants: Option<&[i64]>,
        types: &FittingTypes,
        dogma: &DogmaCatalogue,
    ) -> Option<Self> {
        let (ship, mut notes) = from_fit(fit, draft, variant, skills, implants, types, dogma)?;
        if draft.is_some_and(|d| !d.report.issues.is_empty()) {
            notes.push("Some imported rows could not be resolved.");
        }
        let name = types
            .lookup_by_id(fit.ship_type_id)
            .filter(|r| is_displayable_name(&r.name))?
            .name
            .clone();
        Some(Self { name, ship, notes })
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
        }
    }
}

impl Duel {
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
