//! Reactive hardeners: each cycle they move resistance from the damage types
//! that hurt least to the ones that hurt most, until the pattern settles.

use super::attr;
use super::catalogue::Operator;
use super::engine::{round_decimals, Applied, ItemId, Operand, Sheet, SHIP};

const MAX_CYCLES: usize = 100;
/// Cycles averaged when the pattern loops instead of settling.
const CLOSE: f64 = 1e-9;

/// `resonances` are the ship attributes in EM, thermal, kinetic, explosive
/// order; the hardener carries the same attribute IDs.
pub fn wire(sheet: &mut Sheet<'_>, item: ItemId, resonances: [i64; 4]) {
    let shift = sheet.value(item, attr::RESISTANCE_SHIFT) / 100.0;
    let start = resonances.map(|a| sheet.value(item, a));
    let ship = resonances.map(|a| sheet.value(SHIP, a));
    let settled = settle(start, ship, shift);
    sheet.adapted.insert(item, settled);
    for (attribute, value) in resonances.into_iter().zip(settled) {
        let applied = Applied {
            operator: Operator::PreMul,
            operand: Operand::Constant(value),
            penalised: true,
        };
        sheet.push_modifier(SHIP, attribute, applied);
    }
    sheet.reset();
}

/// Uniform incoming damage, as every other effective hit point figure assumes.
fn settle(start: [f64; 4], ship: [f64; 4], shift: f64) -> [f64; 4] {
    let mut now = start;
    let mut seen = vec![now];
    for _ in 0..MAX_CYCLES {
        let taken: [f64; 4] = std::array::from_fn(|i| ship[i] * now[i]);
        // Least damage first; equal damage counts in this order.
        let mut order = [0, 3, 2, 1];
        order.sort_by(|a, b| taken[*a].total_cmp(&taken[*b]));
        let give0 = shift.min(1.0 - now[order[0]]);
        let give1 = shift.min(1.0 - now[order[1]]);
        let gain = (give0 + give1) / 2.0;
        now[order[0]] += give0;
        now[order[1]] += give1;
        now[order[2]] -= gain;
        now[order[3]] -= gain;
        if let Some(at) = seen
            .iter()
            .position(|s| s.iter().zip(&now).all(|(a, b)| (a - b).abs() < CLOSE))
        {
            let cycle = &seen[at..];
            return std::array::from_fn(|i| {
                let mean = cycle.iter().map(|s| s[i]).sum::<f64>() / cycle.len() as f64;
                round_decimals(mean, 3)
            });
        }
        seen.push(now);
    }
    now
}
