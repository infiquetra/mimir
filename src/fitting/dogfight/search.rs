//! Finds how to fly one ship against another when both pilots play well.
//!
//! The search plays the playbook of both sides against each other, then takes
//! turns: the opponent looks for the best answer to the current advice, and
//! the advice looks for a plan that still holds against every answer so far.

use super::craft::Craft;
use super::plans::{weapon_reach, Anchors, Exit, Genes, Play, Rules, GENES};
use super::sim::{Arena, End, Plan, Start};

/// Small, fast and repeatable. Not for secrets.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut rng = Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..8 {
            rng.bits();
        }
        rng
    }

    fn bits(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Evenly spread over 0 to 1.
    pub fn unit(&mut self) -> f64 {
        (self.bits() >> 11) as f64 / (1_u64 << 53) as f64
    }

    pub fn normal(&mut self) -> f64 {
        (-2.0 * (self.unit() + 1e-12).ln()).sqrt() * (std::f64::consts::TAU * self.unit()).cos()
    }
}

/// Starting distances of the three kinds of fight, metres.
pub const BANDS: [(f64, f64); 3] = [
    (1_000.0, 9_000.0),
    (9_000.0, 26_000.0),
    (26_000.0, 60_000.0),
];

/// Where fights begin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Opening {
    /// Any of the three bands, equally often.
    Any,
    Band(usize),
    /// About this distance.
    Near(f64),
}

/// How much one pilot's damage varies from another's with the same ship.
const LUCK: f64 = 0.10;

pub fn start(rng: &mut Rng, opening: Opening, nth: usize) -> Start {
    let distance_m = match opening {
        Opening::Any | Opening::Band(_) => {
            let band = match opening {
                Opening::Band(b) => b.min(2),
                _ => nth % 3,
            };
            let (low, high) = BANDS[band];
            low + (high - low) * rng.unit()
        }
        Opening::Near(d) => d * (0.85 + 0.3 * rng.unit()),
    };
    let mut drift = || {
        let (sin, cos) = (std::f64::consts::TAU * rng.unit()).sin_cos();
        let part = rng.unit();
        [part * cos, part * sin]
    };
    let drift = [drift(), drift()];
    Start {
        distance_m,
        spin: [0, 1].map(|_| if rng.unit() < 0.5 { 1.0 } else { -1.0 }),
        lag_s: [0, 1].map(|_| 0.5 + 3.0 * rng.unit()),
        luck: [0, 1].map(|_| (1.0 + LUCK * rng.normal()).clamp(0.7, 1.3)),
        drift,
    }
}

pub fn starts(rng: &mut Rng, opening: Opening, count: usize) -> Vec<Start> {
    (0..count).map(|i| start(rng, opening, i)).collect()
}

/// Average score for `side`.
pub fn value(arena: &Arena<'_>, side: usize, me: &Plan, them: &Plan, starts: &[Start]) -> f64 {
    let sum: f64 = starts
        .iter()
        .map(|s| {
            if side == 0 {
                arena.fight([me, them], s).score()
            } else {
                -arena.fight([them, me], s).score()
            }
        })
        .sum();
    sum / starts.len().max(1) as f64
}

/// How a set of fights ended for one side, as shares.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Record {
    pub won: f64,
    pub lost: f64,
    /// Either pilot left, or nobody could finish it.
    pub neither: f64,
    pub score: f64,
}

pub fn record(arena: &Arena<'_>, side: usize, me: &Plan, them: &Plan, starts: &[Start]) -> Record {
    let mut out = Record::default();
    for s in starts {
        let fight = if side == 0 {
            arena.fight([me, them], s)
        } else {
            arena.fight([them, me], s)
        };
        match fight.end {
            End::Destroyed(winner) if winner == side => out.won += 1.0,
            End::Destroyed(_) | End::BothDestroyed => out.lost += 1.0,
            _ => out.neither += 1.0,
        }
        out.score += fight.score() * if side == 0 { 1.0 } else { -1.0 };
    }
    let n = starts.len().max(1) as f64;
    Record {
        won: out.won / n,
        lost: out.lost / n,
        neither: out.neither / n,
        score: out.score / n,
    }
}

/// How hard one improvement step looks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Effort {
    pub tries: usize,
    pub rounds: usize,
    pub starts: usize,
    /// Spread of the first guesses around the starting point.
    pub spread: f64,
}

/// Whose plan to improve, against whom and under which limits.
#[derive(Clone, Copy, Debug)]
pub struct Task<'a> {
    pub side: usize,
    pub rivals: &'a [Plan],
    /// Where to start looking. The middle of everything when unset.
    pub from: Option<Genes>,
    pub rules: Rules,
    pub opening: Opening,
}

/// Search for a better plan for `side` against `rivals`: the average of the
/// mean and the worst result counts, so one bad matchup cannot hide.
pub fn improve(arena: &Arena<'_>, task: &Task<'_>, effort: Effort, rng: &mut Rng) -> Genes {
    let Task {
        side,
        rivals,
        from,
        rules,
        opening,
    } = *task;
    let mut middle = rules.limit(from.unwrap_or([0.5; GENES]));
    let mut spread = [effort.spread; GENES];
    let mut best = (f64::NEG_INFINITY, middle);
    let elite = (effort.tries / 5).max(2);
    for _ in 0..effort.rounds {
        let field = starts(rng, opening, effort.starts);
        let mut scored: Vec<(f64, Genes)> = (0..effort.tries)
            .map(|i| {
                let genes: Genes = match i {
                    0 => middle,
                    1 if best.0 > f64::NEG_INFINITY => best.1,
                    _ => std::array::from_fn(|g| {
                        if rng.unit() < 0.08 {
                            rng.unit()
                        } else {
                            (middle[g] + spread[g] * rng.normal()).clamp(0.0, 1.0)
                        }
                    }),
                };
                let genes = rules.limit(genes);
                let plan = Plan::from_genes(&genes);
                let results = rivals.iter().map(|r| value(arena, side, &plan, r, &field));
                let (sum, worst) =
                    results.fold((0.0, f64::INFINITY), |(s, w), v| (s + v, w.min(v)));
                (0.5 * sum / rivals.len().max(1) as f64 + 0.5 * worst, genes)
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        best = scored[0];
        for g in 0..GENES {
            let top = scored[..elite].iter().map(|s| s.1[g]);
            let mean = top.clone().sum::<f64>() / elite as f64;
            let spare = top.map(|v| (v - mean).powi(2)).sum::<f64>() / elite as f64;
            middle[g] = mean;
            spread[g] = (0.4 * spread[g] + 0.6 * spare.sqrt()).max(0.02);
        }
    }
    best.1
}

/// How much work one piece of advice may take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    pub turns: usize,
    pub opponent: Effort,
    pub own: Effort,
    /// The final opponents that the published chances are measured against.
    pub last: Effort,
    /// Fights behind each published chance.
    pub sample: usize,
}

impl Budget {
    /// Far fewer fights: enough to see that everything connects.
    pub fn quick() -> Self {
        let small = Effort {
            tries: 8,
            rounds: 1,
            starts: 2,
            spread: 0.2,
        };
        Self {
            turns: 1,
            opponent: small,
            own: small,
            last: small,
            sample: 6,
        }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            turns: 5,
            opponent: Effort {
                tries: 32,
                rounds: 4,
                starts: 6,
                spread: 0.2,
            },
            own: Effort {
                tries: 28,
                rounds: 3,
                starts: 6,
                spread: 0.12,
            },
            last: Effort {
                tries: 40,
                rounds: 7,
                starts: 9,
                spread: 0.2,
            },
            sample: 90,
        }
    }
}

/// What the search settled on.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// How to fly it when you fight.
    pub plan: Plan,
    /// The strongest answer the search found for the opponent, who may leave.
    pub reply: Plan,
    /// The strongest answer from an opponent who never leaves.
    pub stand: Plan,
    /// Results against `reply`, for each of [`BANDS`].
    pub bands: [Record; 3],
    /// Results against `stand`.
    pub stands: [Record; 3],
    /// Results of warping off at once instead, against an opponent who wants
    /// to stop that.
    pub leave: [Record; 3],
    pub fights: usize,
}

impl Found {
    /// Whether fighting is at least as good as leaving, over `bands`.
    pub fn worth_it(&self, bands: &[usize]) -> bool {
        let sum = |r: &[Record; 3]| bands.iter().map(|b| r[*b].score).sum::<f64>();
        sum(&self.bands) >= sum(&self.leave)
    }

    /// Mean result over all three bands.
    pub fn overall(records: &[Record; 3]) -> Record {
        let mean = |f: fn(&Record) -> f64| records.iter().map(f).sum::<f64>() / 3.0;
        Record {
            won: mean(|r| r.won),
            lost: mean(|r| r.lost),
            neither: mean(|r| r.neither),
            score: mean(|r| r.score),
        }
    }
}

/// Warp off right away.
pub fn leave_now() -> Plan {
    Plan {
        leave_behind: 0.0,
        ..Plan::orbit_at(40_000.0)
    }
}

const ORBITS: [f64; 7] = [
    500.0, 1_500.0, 4_000.0, 8_000.0, 15_000.0, 26_000.0, 45_000.0,
];

/// A simpler plan may cost this much score.
const TIDY_LOSS: f64 = 0.01;

struct Search<'a> {
    arena: Arena<'a>,
    rng: Rng,
    opening: Opening,
    fights: usize,
}

impl Search<'_> {
    fn improve(
        &mut self,
        side: usize,
        rivals: &[Plan],
        from: &Plan,
        rules: Rules,
        effort: Effort,
    ) -> Plan {
        self.fights += effort.tries * effort.rounds * effort.starts * rivals.len();
        let task = Task {
            side,
            rivals,
            from: Some(from.genes()),
            rules,
            opening: self.opening,
        };
        Plan::from_genes(&improve(&self.arena, &task, effort, &mut self.rng))
    }

    /// Score of side 0.
    fn value(&mut self, mine: &Plan, theirs: &Plan, field: &[Start]) -> f64 {
        self.fights += field.len();
        value(&self.arena, 0, mine, theirs, field)
    }

    /// The hardest opponent for `plan`: search from the two best known ones and
    /// from anywhere, then compare all of them on the same fresh starts.
    fn answer(&mut self, plan: &Plan, known: &[Plan], rules: Rules, effort: Effort) -> Plan {
        let mut field: Vec<Plan> = known
            .iter()
            .map(|k| Plan::from_genes(&rules.limit(k.genes())))
            .collect();
        let check = starts(&mut self.rng, self.opening, 30);
        let rank = |s: &mut Self, field: &[Plan]| {
            let scores: Vec<f64> = field.iter().map(|t| s.value(plan, t, &check)).collect();
            hardest(&scores)
        };
        let order = rank(self, &field);
        let mut from = vec![(field[order[0]], effort.spread)];
        if let Some(second) = order.get(1) {
            from.push((field[*second], effort.spread));
        }
        from.push((Plan::orbit_at(8_000.0), 0.35));
        // The best three so far are enough for the last comparison.
        field = order.iter().take(3).map(|i| field[*i]).collect();
        for (start, spread) in from {
            let effort = Effort { spread, ..effort };
            field.push(self.improve(1, &[*plan], &start, rules, effort));
        }
        field[rank(self, &field)[0]]
    }

    /// Drop every instruction that makes no difference here, so the advice
    /// only says what matters.
    fn tidy(&mut self, plan: Plan, rivals: &[Plan]) -> Plan {
        let field = starts(&mut self.rng, self.opening, 24);
        let reach = 0.8 * weapon_reach(self.arena.craft[0]);
        let mut worst = |plan: &Plan| {
            rivals
                .iter()
                .map(|r| self.value(plan, r, &field))
                .fold(f64::INFINITY, f64::min)
        };
        let simpler: [&dyn Fn(&mut Plan); 10] = [
            &|p| (p.free_m, p.tight_m) = (reach, reach),
            &|p| p.cap_keep = 0.0,
            &|p| p.burn_always = false,
            &|p| p.neuts = true,
            &|p| p.straight = 1.0,
            &|p| p.orbit = 1.0,
            &|p| p.orbit = 0.0,
            &|p| p.repair_at = 0.8,
            &|p| p.free_m = p.tight_m,
            &|p| p.leave_behind = 1.0,
        ];
        let mut kept = plan;
        let mut score = worst(&kept);
        for change in simpler {
            let mut other = kept;
            change(&mut other);
            if other == kept {
                continue;
            }
            let now = worst(&other);
            if now >= score - TIDY_LOSS {
                kept = other;
                score = score.max(now);
            }
        }
        kept
    }

    fn bands(&mut self, mine: &Plan, theirs: &Plan, sample: usize) -> [Record; 3] {
        self.fights += 3 * sample;
        std::array::from_fn(|b| {
            let field = starts(&mut self.rng, Opening::Band(b), sample);
            record(&self.arena, 0, mine, theirs, &field)
        })
    }
}

/// `opening` steers the search. The published chances always cover all three
/// kinds of start.
pub fn find(
    me: &Craft,
    them: &Craft,
    book: &[Play],
    opening: Opening,
    budget: &Budget,
    seed: u64,
) -> Option<Found> {
    let mut s = Search {
        arena: Arena::new(me, them),
        rng: Rng::new(seed),
        opening,
        fights: 0,
    };
    let open = |a: &Craft, b: &Craft, rules: Rules| {
        let anchors = Anchors::new(a, b);
        let mut plans: Vec<Plan> = Vec::new();
        // The plain rule, orbiting at one range, is always a candidate, so the
        // search never settles for less than it.
        let genes = book.iter().map(|play| play.genes(&anchors));
        let plain = ORBITS.iter().map(|r| Plan::orbit_at(*r).genes());
        for genes in genes.chain(plain) {
            let plan = Plan::from_genes(&rules.limit(genes));
            if !plans.contains(&plan) {
                plans.push(plan);
            }
        }
        plans
    };
    let fighting = Rules::fighting(me, Exit::IfLosing);
    let staying = Rules::fighting(them, Exit::Never);
    let mut mine = open(me, them, fighting);
    let mut theirs = open(them, me, Rules::FREE);
    if mine.is_empty() || theirs.is_empty() {
        return None;
    }
    let field = starts(&mut s.rng, opening, 3);
    let mut table: Vec<Vec<f64>> = mine
        .iter()
        .map(|m| theirs.iter().map(|t| s.value(m, t, &field)).collect())
        .collect();
    for _ in 0..budget.turns {
        // The opponent answers the current advice.
        let lead = strongest(&table);
        let hardest = hardest(&table[lead])[0];
        let answer = s.improve(
            1,
            &[mine[lead]],
            &theirs[hardest],
            Rules::FREE,
            budget.opponent,
        );
        for (row, plan) in table.iter_mut().zip(&mine) {
            row.push(s.value(plan, &answer, &field));
        }
        theirs.push(answer);
        // The advice then has to hold against the answers that hurt it most.
        let lead = strongest(&table);
        let rivals: Vec<Plan> = self::hardest(&table[lead])
            .into_iter()
            .take(4)
            .map(|i| theirs[i])
            .collect();
        let better = s.improve(0, &rivals, &mine[lead], fighting, budget.own);
        table.push(theirs.iter().map(|t| s.value(&better, t, &field)).collect());
        mine.push(better);
    }
    // Judge the finalists on more starts than the quick table used.
    let mut order: Vec<usize> = (0..mine.len()).collect();
    order.sort_by(|a, b| worth(&table[*b]).total_cmp(&worth(&table[*a])));
    let judge = starts(&mut s.rng, opening, 12);
    let mut finalists: Vec<(f64, Plan, Plan)> = Vec::new();
    for r in order.iter().take(8) {
        let mut worst = (f64::INFINITY, theirs[0]);
        for t in hardest(&table[*r]).into_iter().take(8) {
            let v = s.value(&mine[*r], &theirs[t], &judge);
            if v < worst.0 {
                worst = (v, theirs[t]);
            }
        }
        finalists.push((worst.0, mine[*r], worst.1));
    }
    finalists.sort_by(|a, b| b.0.total_cmp(&a.0));
    // The best few each meet an opponent who trained against them alone.
    let mut best = (f64::NEG_INFINITY, finalists[0].1, finalists[0].2);
    for (known, plan, rival) in finalists.into_iter().take(3) {
        let trained = s.answer(&plan, &[rival], Rules::FREE, budget.opponent);
        let v = s.value(&plan, &trained, &judge).min(known);
        if v > best.0 {
            best = (v, plan, trained);
        }
    }
    let (_, plan, known) = best;
    let mut rivals = vec![known];
    rivals.extend(theirs.iter().rev().take(3).copied());
    let plan = s.tidy(plan, &rivals);
    // Fresh answers to the finished plan, so the published chance is not the
    // search's own luck.
    let mut everyone = theirs.clone();
    everyone.push(known);
    let reply = s.answer(&plan, &everyone, Rules::FREE, budget.last);
    everyone.push(reply);
    let stand = s.answer(&plan, &everyone, staying, budget.last);
    let gone = leave_now();
    let chaser = s.answer(&gone, &rivals[..1], staying, budget.opponent);
    let bands = s.bands(&plan, &reply, budget.sample);
    let stands = s.bands(&plan, &stand, budget.sample);
    let leave = s.bands(&gone, &chaser, budget.sample);
    tracing::debug!("[FITTING] moving fight search done fights={}", s.fights);
    Some(Found {
        plan,
        reply,
        stand,
        bands,
        stands,
        leave,
        fights: s.fights,
    })
}

/// Columns of one row, worst first.
fn hardest(row: &[f64]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..row.len()).collect();
    order.sort_by(|a, b| row[*a].total_cmp(&row[*b]));
    order
}

/// Worst case first, with the average as a tie-break.
fn worth(row: &[f64]) -> f64 {
    let worst = row.iter().copied().fold(f64::INFINITY, f64::min);
    worst + 0.1 * row.iter().sum::<f64>() / row.len().max(1) as f64
}

fn strongest(table: &[Vec<f64>]) -> usize {
    (0..table.len())
        .max_by(|a, b| worth(&table[*a]).total_cmp(&worth(&table[*b])))
        .unwrap_or(0)
}
