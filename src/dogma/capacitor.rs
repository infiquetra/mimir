//! Capacitor over time with every module cycling.
//!
//! Identical modules take turns instead of firing together, boosters wait
//! until a charge fits into the capacitor, and the run ends when the
//! capacitor empties or its low point stops moving.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapState {
    /// Settles around this percentage.
    Stable(f64),
    /// Runs dry after this many seconds.
    Lasts(f64),
}

impl Default for CapState {
    fn default() -> Self {
        Self::Stable(100.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Drain {
    pub every_ms: f64,
    /// Positive drains, negative adds.
    pub amount: f64,
    /// Activations before a reload, and the reload in milliseconds.
    pub magazine: Option<(f64, f64)>,
    /// Fires together with its twins, as turrets and launchers do.
    pub volley: bool,
    /// Waits for room instead of wasting a charge.
    pub injector: bool,
}

/// Longest simulated fight.
const LIMIT_MS: u64 = 6 * 3600 * 1000;

struct Source {
    every_ms: u64,
    amount: f64,
    magazine: Option<(u32, u64)>,
    fired: u32,
    injector: bool,
}

pub fn simulate(capacity: f64, recharge_secs: f64, drains: &[Drain]) -> CapState {
    let full = CapState::Stable(100.0);
    if !drains.iter().any(|d| d.amount > 0.0) || capacity <= 0.0 || recharge_secs <= 0.0 {
        return full;
    }
    let tau = recharge_secs * 1000.0 / 5.0;
    let (mut sources, mut queue) = schedule(drains);
    let mut waiting: Vec<usize> = Vec::new();
    let period = sources
        .iter()
        .map(|s| s.every_ms)
        .fold(1, lcm)
        .min(LIMIT_MS);
    let reloads = sources.iter().any(|s| s.magazine.is_some());
    let (mut now, mut last) = (capacity, 0_u64);
    // The lowest levels just after and just before an activation.
    let (mut low, mut before_low) = (capacity, capacity);
    let (mut next_check, mut level) = (period, capacity);
    while let Some(Reverse((at, _, _, i))) = queue.pop() {
        if at >= LIMIT_MS {
            break;
        }
        let root = 1.0 + ((now / capacity).sqrt() - 1.0) * ((last as f64 - at as f64) / tau).exp();
        now = capacity * root * root;
        let same_moment = at == last;
        last = at;
        if !same_moment {
            before_low = before_low.min(now);
        }
        // Reloads keep shifting the pattern, so those runs go the distance.
        if at >= next_check && !reloads {
            if now >= (level * 10.0).round() / 10.0 {
                break;
            }
            level = now;
            next_check += period;
        }
        if sources[i].injector {
            if now - sources[i].amount > capacity {
                waiting.push(i);
                continue;
            }
            now -= sources[i].amount;
            requeue(&mut sources[i], at, i, &mut queue);
            continue;
        }
        // A waiting booster fires early rather than let the capacitor run dry.
        while now < sources[i].amount && !waiting.is_empty() {
            let w = waiting.swap_remove(0);
            now = (now - sources[w].amount).min(capacity);
            requeue(&mut sources[w], at, w, &mut queue);
        }
        now = (now - sources[i].amount).min(capacity);
        if now < 0.0 {
            return CapState::Lasts(at as f64 / 1000.0);
        }
        low = low.min(now);
        requeue(&mut sources[i], at, i, &mut queue);
        // Otherwise it fires as soon as the whole charge fits.
        while let Some(w) = waiting
            .iter()
            .position(|w| now - sources[*w].amount <= capacity)
        {
            let w = waiting.swap_remove(w);
            now -= sources[w].amount;
            requeue(&mut sources[w], at, w, &mut queue);
        }
    }
    CapState::Stable((low + before_low) / (2.0 * capacity) * 100.0)
}

/// Time, cycle length and cost, then the source: within one moment the
/// shortest cycle acts first, and on equal cycles whatever gives capacitor.
type Queue = BinaryHeap<Reverse<(u64, u64, i64, usize)>>;

fn requeue(source: &mut Source, at: u64, index: usize, queue: &mut Queue) {
    source.fired += 1;
    let reload = source
        .magazine
        .filter(|(shots, _)| source.fired.is_multiple_of(*shots))
        .map_or(0, |(_, reload)| reload);
    queue.push(Reverse((
        at + source.every_ms + reload,
        source.every_ms,
        rank(source.amount),
        index,
    )));
}

fn rank(amount: f64) -> i64 {
    (amount * 1000.0) as i64
}

fn schedule(drains: &[Drain]) -> (Vec<Source>, Queue) {
    let mut groups: Vec<(Drain, u64)> = Vec::new();
    for drain in drains {
        match groups.iter_mut().find(|g| g.0 == *drain) {
            Some(group) => group.1 += 1,
            None => groups.push((*drain, 1)),
        }
    }
    let (mut sources, mut queue) = (Vec::new(), Queue::new());
    for (drain, count) in groups {
        let every_ms = (drain.every_ms as u64).max(1);
        let magazine = drain.magazine.map(|(s, r)| (s as u32, r as u64));
        let mut push = |start: u64, every_ms: u64, amount: f64| {
            queue.push(Reverse((start, every_ms, rank(amount), sources.len())));
            sources.push(Source {
                every_ms,
                amount,
                magazine,
                fired: 0,
                injector: drain.injector,
            });
        };
        match magazine {
            // Without reloads, n modules in turn are one module n times as fast.
            None if drain.volley => push(0, every_ms, drain.amount * count as f64),
            None => push(0, (every_ms / count).max(1), drain.amount),
            Some((shots, reload)) => {
                let gap = (every_ms * u64::from(shots) + reload) / (count * u64::from(shots));
                (0..count).for_each(|n| push(n * gap, every_ms, drain.amount));
            }
        }
    }
    (sources, queue)
}

fn lcm(a: u64, b: u64) -> u64 {
    let gcd = |mut a: u64, mut b: u64| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    (a / gcd(a, b)).saturating_mul(b).min(LIMIT_MS)
}
