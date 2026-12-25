//! Puts a found plan into the words a pilot needs.

use super::book;
use super::craft::Craft;
use super::search::{find, start, Budget, Found, Opening, Rng};
use super::sim::Arena;

/// What to do about the fight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Fight,
    /// Neither side has a clear edge.
    Even,
    /// Leave if you can.
    Leave,
}

/// Weights of the practice edge and of hit points times damage.
///
/// Fitted once on 2,000 public one-against-one kills (July to 14 November
/// 2026), then frozen and tested once on 800 later ones. A change to either
/// number, or to the practice behind the edge, needs a new sealed test.
const PRACTICE: f64 = 0.8252;
const POWER: f64 = 0.9335;

/// The chance that the pilot is the one left when one of the two ships is lost.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Odds {
    pub win: f64,
}

impl Odds {
    /// `practice` is the mean of [`edge`] over the three starting distances,
    /// `power` the natural log of the pilot's [`power`] over the opponent's.
    pub fn new(practice: f64, power: f64) -> Self {
        Self {
            win: 1.0 / (1.0 + (-(PRACTICE * practice + POWER * power)).exp()),
        }
    }

    /// The pilot's chance in percent, to the nearest five. Both sides of one
    /// fight always add up to 100.
    pub fn percent(self) -> u32 {
        let favourite = (20.0 * self.win.max(1.0 - self.win)).round() as u32 * 5;
        if self.win < 0.5 {
            100 - favourite
        } else {
            favourite
        }
    }

    /// Read off the same rounded number the pilot sees.
    pub fn call(self) -> Call {
        match self.percent() {
            60.. => Call::Fight,
            41..=59 => Call::Even,
            _ => Call::Leave,
        }
    }

    /// The chance in words, with the condition it holds under.
    pub fn sentence(self) -> String {
        let percent = self.percent();
        let whose = match percent {
            50 => return "If one ship is lost, it is as likely yours as theirs".into(),
            51.. => "theirs",
            _ => "yours",
        };
        let favourite = self.win.max(1.0 - self.win);
        let share = if favourite > 0.95 {
            "over 95%".to_owned()
        } else {
            format!("about {}%", percent.max(100 - percent))
        };
        format!("If one ship is lost, it is {whose} {share} of the time")
    }
}

/// Wins minus losses in the pilot's own practice, minus the same for the
/// opponent's, for one kind of start. One side alone is not enough: a plan that
/// leaves when losing hides how badly it was going.
pub fn edge(mine: &Found, theirs: &Found, band: usize) -> f64 {
    let ahead = |f: &Found| f.stands[band].won - f.stands[band].lost;
    ahead(mine) - ahead(theirs)
}

/// Hit points against even damage times the most damage per second on paper.
/// Zero without guns, launchers or drones.
pub fn power(c: &Craft) -> f64 {
    let hit_points: f64 = (0..3)
        .map(|l| c.hp[l] * 4.0 / c.resonance[l].iter().sum::<f64>().max(0.01))
        .sum();
    hit_points * damage(c)
}

fn damage(c: &Craft) -> f64 {
    let guns = c.batteries.iter().map(|b| {
        let rounds = b.rounds.iter().map(|r| r.dps.iter().sum::<f64>());
        rounds.fold(0.0, f64::max)
    });
    let drones = c.drones.iter().map(|d| d.dps.iter().sum::<f64>());
    guns.sum::<f64>() + drones.sum::<f64>()
}

/// Whether a ship is fitted like those the chance was tested on: a drive, a
/// warp scrambler or disruptor, and real damage.
pub fn fitted_like_tested(c: &Craft) -> bool {
    c.gaits.len() > 1 && (c.scram.is_some() || c.point.is_some()) && damage(c) >= 40.0
}

/// Ammunition that did the work, by the distance it was used at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Load {
    pub charge: i64,
    pub from_m: f64,
    pub to_m: f64,
    /// Share of the firing time.
    pub share: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Advice {
    pub found: Found,
    /// Practice fights flown for both pilots.
    pub fights: usize,
    pub odds: Odds,
    /// The practice edge for each kind of start, see [`edge`].
    pub edges: [f64; 3],
    /// Main battery, most used first.
    pub loads: Vec<Load>,
    /// Best start, range, movement, drive, capacitor, repairs and when to leave.
    pub steps: Vec<(&'static str, String)>,
}

/// Advice for flying `me` against `them`.
pub fn advise(me: &Craft, them: &Craft, budget: &Budget) -> Option<Advice> {
    let found = find(me, them, &book::STARTS, Opening::Any, budget, 711)?;
    let theirs = find(them, me, &book::STARTS, Opening::Any, budget, 711)?;
    let edges: [f64; 3] = std::array::from_fn(|b| edge(&found, &theirs, b));
    let practice = edges.iter().sum::<f64>() / 3.0;
    let ratio = (power(me) / power(them)).ln();
    // A ship without a listed weapon has no ratio, and so no tested chance.
    if !ratio.is_finite() {
        return None;
    }
    let odds = Odds::new(practice, ratio);
    let mut steps = steps(me, them, &found, odds.call() == Call::Leave);
    steps.insert(0, ("Best start", best_start(&edges)));
    Some(Advice {
        odds,
        edges,
        loads: loads(me, them, &found),
        steps,
        fights: found.fights + theirs.fights,
        found,
    })
}

impl Advice {
    /// The one thing to know first.
    pub fn headline(&self) -> &'static str {
        match self.odds.call() {
            Call::Fight => "Take this fight",
            Call::Even => "This can go either way",
            Call::Leave => "Leave this one",
        }
    }
}

/// Which starting distance practice liked best. It only compares distances:
/// kill records never show where a fight began, so it says nothing about who
/// wins.
fn best_start(edges: &[f64; 3]) -> String {
    let most = edges.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let least = edges.iter().copied().fold(f64::INFINITY, f64::min);
    if most - least < 0.5 {
        return "Little difference.".into();
    }
    match edges.map(|e| e > (most + least) / 2.0) {
        [true, false, false] => "Inside 9 km.",
        [false, true, false] => "Between 9 and 26 km.",
        [false, false, true] => "Beyond 26 km.",
        [true, true, false] => "Inside 26 km.",
        [false, true, true] => "Beyond 9 km.",
        _ => "Inside 9 km or beyond 26 km.",
    }
    .into()
}

fn km(metres: f64) -> String {
    if metres < 9_950.0 {
        format!("{:.1} km", metres / 1000.0)
    } else {
        format!("{:.0} km", metres / 1000.0)
    }
}

fn steps(me: &Craft, them: &Craft, found: &Found, avoid: bool) -> Vec<(&'static str, String)> {
    let p = &found.plan;
    let mut out = Vec::new();
    let differs = (p.free_m / p.tight_m).ln().abs() > 0.25;
    let can_tackle = |c: &Craft| c.scram.is_some() || !c.webs.is_empty();
    let tackle = can_tackle(me) || can_tackle(them);
    out.push((
        "Range",
        if differs && tackle {
            format!(
                "Hold {}. Go to {} once a web or scrambler is on.",
                km(p.free_m),
                km(p.tight_m)
            )
        } else if tackle {
            format!("Hold {}.", km(p.tight_m))
        } else {
            format!("Hold {}.", km(p.free_m))
        },
    ));
    let turn = match p.orbit {
        o if o > 0.65 => "Circle at full speed.",
        o if o > 0.25 => "Circle at part speed.",
        _ => "Keep at range without circling.",
    };
    let close = if p.straight > 0.85 {
        "Fly straight to that range."
    } else {
        "Spiral in and out instead of flying straight."
    };
    out.push(("Movement", format!("{turn} {close}")));
    if let Some(drive) = me.gaits.get(1) {
        let name = if drive.micro {
            "microwarpdrive"
        } else {
            "afterburner"
        };
        let range = if tackle { p.tight_m } else { p.free_m };
        let inner = p.burn_under * range;
        let mut text = if p.burn_always {
            format!("Leave the {name} running.")
        } else {
            format!("Run the {name} only beyond {}.", km(range + p.burn_over_m))
        };
        if !p.burn_always && inner > 1_000.0 {
            text.push_str(&format!(" Also run it if they get inside {}.", km(inner)));
        }
        out.push(("Drive", text));
    }
    let mut capacitor = Vec::new();
    if p.cap_keep > 0.05 {
        capacitor.push(format!(
            "Switch the drive off below {:.0}% capacitor.",
            100.0 * p.cap_keep
        ));
    }
    if me.neuts.iter().any(|n| !n.steals) {
        capacitor.push(
            if p.neuts {
                "Run the neutralizers."
            } else {
                "Leave the neutralizers off."
            }
            .to_owned(),
        );
    }
    if !capacitor.is_empty() {
        out.push(("Capacitor", capacitor.join(" ")));
    }
    if !me.repairs.is_empty() {
        out.push((
            "Repairs",
            format!("Start repairing below {:.0}%.", 100.0 * p.repair_at),
        ));
    }
    let hold = them
        .scram
        .into_iter()
        .chain(them.point)
        .map(|t| t.reach_m)
        .fold(0.0, f64::max);
    let mut leave = if avoid {
        "At once, if you can.".to_owned()
    } else if p.leave_behind >= 1.0 {
        "Stay until it is decided.".to_owned()
    } else {
        format!(
            "Leave once you are {:.0} points of health behind them.",
            100.0 * p.leave_behind.max(0.01)
        )
    };
    leave.push_str(&if hold > 0.0 {
        format!(" They can hold you inside {}.", km(hold))
    } else {
        " They have nothing that can hold you.".to_owned()
    });
    out.push(("When to leave", leave));
    if !avoid {
        // About escapes only. Who wins is the headline's business.
        let unharmed = Found::overall(&found.bands).neither;
        out.push((
            "Escapes",
            if unharmed >= 0.6 {
                "Most practice fights end with nobody lost."
            } else if unharmed >= 0.25 {
                "Many practice fights end with nobody lost."
            } else {
                "Few practice fights end with nobody lost."
            }
            .to_owned(),
        ));
    }
    out
}

/// Which ammunition the plan ends up firing, and from how far.
fn loads(me: &Craft, them: &Craft, found: &Found) -> Vec<Load> {
    let Some(battery) = me.batteries.first() else {
        return Vec::new();
    };
    let arena = Arena::new(me, them);
    let mut rng = Rng::new(3);
    let mut seen: Vec<Vec<f64>> = vec![Vec::new(); battery.rounds.len()];
    for i in 0..12 {
        let begin = start(&mut rng, Opening::Any, i);
        for rival in [&found.stand, &found.reply] {
            arena.watch([&found.plan, rival], &begin, |f| {
                if f.seconds > 5.0 && f.firing[0] {
                    seen[f.round[0]].push(f.distance_m);
                }
            });
        }
    }
    let all: usize = seen.iter().map(Vec::len).sum();
    let mut loads: Vec<Load> = seen
        .iter_mut()
        .zip(&battery.rounds)
        .filter(|(d, _)| !d.is_empty() && d.len() * 20 >= all)
        .filter_map(|(d, round)| {
            d.sort_by(f64::total_cmp);
            Some(Load {
                charge: round.charge?,
                from_m: d[d.len() / 10],
                to_m: d[d.len() * 9 / 10],
                share: d.len() as f64 / all as f64,
            })
        })
        .collect();
    loads.sort_by(|a, b| b.share.total_cmp(&a.share));
    loads
}
