//! Share a player's cash, minutes, order slots and job slots across every
//! option at once.
//!
//! Ranking items one by one spends the scarce thing badly: the item with
//! the best margin may eat the minutes that three quieter items needed.
//! This module finds what one ISK of cash, one minute, one order slot and
//! one job slot are each worth to this player today, then keeps the options
//! that pay more than the things they use up. The worth of each resource is
//! also the honest answer to "what is holding me back".
//!
//! Method: prices for the four resources are adjusted until demand matches
//! what is available (a dual ascent), and every round is turned into a plan
//! that respects all limits. The best such plan is kept. It is a heuristic
//! with a bound, not a proof of the best plan.

/// Amounts of the four shared resources. Cash is ISK tied up on an average
/// day, minutes are per day, orders and jobs are slots held on an average day.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Resources {
    pub cash: f64,
    pub minutes: f64,
    pub orders: f64,
    pub jobs: f64,
}

impl Resources {
    fn array(self) -> [f64; 4] {
        [self.cash, self.minutes, self.orders, self.jobs]
    }
}

/// One thing the player could keep doing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choice {
    /// At most one choice of each group is picked.
    pub group: usize,
    /// Expected ISK per day at full size.
    pub profit: f64,
    pub needs: Resources,
}

/// How large each choice should be (0 to 1), what each resource is worth to
/// the plan, and an upper bound on the profit any plan could reach.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Allocation {
    pub sizes: Vec<f64>,
    pub worth: Resources,
    pub profit: f64,
    pub bound: f64,
}

const ROUNDS: usize = 120;
/// The smallest part of a choice worth doing: below this the fixed minutes
/// and slots cost more attention than the cash earns.
const SMALLEST: f64 = 0.15;

fn fill(choices: &[Choice], order: &[usize], limits: [f64; 4], groups: usize) -> (Vec<f64>, f64) {
    let mut left = limits;
    let mut sizes = vec![0.0; choices.len()];
    let mut taken = vec![false; groups];
    let mut profit = 0.0;
    for &i in order {
        let choice = &choices[i];
        if taken[choice.group] || choice.profit <= 0.0 {
            continue;
        }
        let need = choice.needs.array();
        // Minutes and order slots are needed in full whatever the size.
        if need[1] > left[1] + 1e-9 || need[2] > left[2] + 1e-9 {
            continue;
        }
        let mut size = 1.0f64;
        for r in [0, 3] {
            if need[r] > 0.0 {
                size = size.min(left[r] / need[r]);
            }
        }
        if size < SMALLEST {
            continue;
        }
        left[0] -= need[0] * size;
        left[1] -= need[1];
        left[2] -= need[2];
        left[3] -= need[3] * size;
        sizes[i] = size;
        taken[choice.group] = true;
        profit += choice.profit * size;
    }
    (sizes, profit)
}

/// Pick sizes for every choice within `limits`.
pub fn allocate(choices: &[Choice], limits: Resources) -> Allocation {
    let limit = limits.array().map(|v| v.max(0.0));
    let groups = choices.iter().map(|c| c.group + 1).max().unwrap_or(0);
    let mut best = Allocation {
        sizes: vec![0.0; choices.len()],
        bound: f64::INFINITY,
        ..Allocation::default()
    };
    if choices.is_empty() {
        best.bound = 0.0;
        return best;
    }
    let mut gains: Vec<f64> = choices
        .iter()
        .map(|c| c.profit)
        .filter(|p| *p > 0.0)
        .collect();
    gains.sort_by(|a, b| b.total_cmp(a));
    let scale: f64 = gains.iter().take(50).sum::<f64>().max(1.0);
    let mut worth = limit.map(|l| {
        if l > 0.0 {
            0.25 * scale / l
        } else {
            f64::MAX.sqrt()
        }
    });
    let mut group_best: Vec<Option<(usize, f64)>> = vec![None; groups];
    for round in 0..ROUNDS {
        group_best.fill(None);
        for (i, choice) in choices.iter().enumerate() {
            let need = choice.needs.array();
            let cost: f64 = (0..4).map(|r| worth[r] * need[r]).sum();
            let net = choice.profit - cost;
            if net > 0.0 && group_best[choice.group].is_none_or(|(_, other)| net > other) {
                group_best[choice.group] = Some((i, net));
            }
        }
        let mut used = [0.0f64; 4];
        let mut bound: f64 = (0..4)
            .filter(|&r| limit[r] > 0.0)
            .map(|r| worth[r] * limit[r])
            .sum();
        let mut order: Vec<(usize, f64)> = Vec::new();
        for &(i, net) in group_best.iter().flatten() {
            let need = choices[i].needs.array();
            let cost: f64 = (0..4).map(|r| worth[r] * need[r]).sum();
            for r in 0..4 {
                used[r] += need[r];
            }
            bound += net;
            order.push((i, choices[i].profit / cost.max(1e-9)));
        }
        // Everything else follows, so what is left over still gets used.
        for (i, choice) in choices.iter().enumerate() {
            if choice.profit > 0.0 && group_best[choice.group].is_none_or(|(j, _)| j != i) {
                let need = choice.needs.array();
                let cost: f64 = (0..4).map(|r| worth[r] * need[r]).sum();
                order.push((i, (choice.profit / cost.max(1e-9)).min(1.0) - 1.0));
            }
        }
        order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let order: Vec<usize> = order.into_iter().map(|(i, _)| i).collect();
        let (sizes, profit) = fill(choices, &order, limit, groups);
        best.bound = best.bound.min(bound);
        if profit > best.profit {
            best.sizes = sizes;
            best.profit = profit;
            best.worth = Resources {
                cash: worth[0],
                minutes: worth[1],
                orders: worth[2],
                jobs: worth[3],
            };
        }
        let step = 1.0 / (1.0 + round as f64 / 12.0);
        for r in 0..4 {
            if limit[r] > 0.0 {
                let ratio = (used[r] / limit[r]).clamp(0.25, 4.0);
                worth[r] *= ratio.powf(0.7 * step);
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(group: usize, profit: f64, cash: f64, minutes: f64) -> Choice {
        Choice {
            group,
            profit,
            needs: Resources {
                cash,
                minutes,
                orders: 1.0,
                jobs: 0.0,
            },
        }
    }

    fn limits(cash: f64, minutes: f64, orders: f64) -> Resources {
        Resources {
            cash,
            minutes,
            orders,
            jobs: 0.0,
        }
    }

    #[test]
    fn several_small_options_beat_one_that_eats_all_the_minutes() {
        let choices = [
            choice(0, 100.0, 10.0, 10.0),
            choice(1, 60.0, 10.0, 3.0),
            choice(2, 60.0, 10.0, 3.0),
            choice(3, 60.0, 10.0, 3.0),
        ];
        let plan = allocate(&choices, limits(1_000.0, 10.0, 10.0));
        assert_eq!(plan.sizes, vec![0.0, 1.0, 1.0, 1.0]);
        assert_eq!(plan.profit, 180.0);
        assert!(plan.bound >= plan.profit);
    }

    #[test]
    fn limits_and_groups_are_never_broken() {
        let choices: Vec<Choice> = (0..60)
            .map(|i| {
                let f = i as f64;
                choice(
                    i / 2,
                    10.0 + (f * 7.0) % 13.0,
                    5.0 + (f * 3.0) % 11.0,
                    1.0 + f % 3.0,
                )
            })
            .collect();
        let limit = limits(60.0, 12.0, 9.0);
        let plan = allocate(&choices, limit);
        let total = |f: &dyn Fn(&Choice) -> f64, scaled: bool| -> f64 {
            choices
                .iter()
                .zip(&plan.sizes)
                .filter(|(_, s)| **s > 0.0)
                .map(|(c, s)| f(c) * if scaled { *s } else { 1.0 })
                .sum()
        };
        assert!(total(&|c| c.needs.cash, true) <= limit.cash + 1e-6);
        assert!(total(&|c| c.needs.minutes, false) <= limit.minutes + 1e-6);
        assert!(total(&|c| c.needs.orders, false) <= limit.orders + 1e-6);
        for g in 0..30 {
            let picked = (0..60)
                .filter(|i| i / 2 == g && plan.sizes[*i] > 0.0)
                .count();
            assert!(picked <= 1);
        }
    }

    #[test]
    fn nothing_profitable_means_an_empty_plan() {
        let plan = allocate(&[choice(0, -5.0, 1.0, 1.0)], limits(10.0, 10.0, 10.0));
        assert_eq!(plan.profit, 0.0);
        assert_eq!(plan.sizes, vec![0.0]);
        assert_eq!(allocate(&[], limits(1.0, 1.0, 1.0)).bound, 0.0);
    }
}
