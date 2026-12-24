//! Compare one adjusted production tree against a station snapshot. Each
//! distinct input competes for visible depth once, even across shared jobs.
use super::{
    station_fill, ChainNode, ChainNodeKind, JobFeeRates, VwapFill, MAX_EXACT_FLOAT_QUANTITY,
    SCC_JOB_SURCHARGE_RATE,
};
use crate::esi::endpoints::basket::{Book, MAX_TYPES};
use crate::trade_calculator::{SaleFees, SaleProceeds};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requirements {
    pub product: i64,
    pub quantities: BTreeMap<i64, i64>,
    pub purchases: BTreeMap<i64, i64>,
    /// Direct materials of every built job as an unresearched blueprint
    /// would need them. EVE charges job fees on this quantity, so it is
    /// never reduced by material efficiency.
    pub job_value_units: BTreeMap<i64, i64>,
    pub incomplete: bool,
}

impl Requirements {
    pub(super) fn new(product: i64) -> Self {
        Self {
            product,
            quantities: Default::default(),
            purchases: Default::default(),
            job_value_units: Default::default(),
            incomplete: false,
        }
    }

    pub(super) fn add(&mut self, node: &ChainNode, units: i64) -> Option<()> {
        let quantity = self.quantities.entry(node.type_id).or_default();
        *quantity = quantity.checked_add(units)?;
        self.incomplete |= !matches!(
            node.kind,
            ChainNodeKind::Produced | ChainNodeKind::RawMaterial
        ) || node.type_id <= 0
            || !(1..=MAX_EXACT_FLOAT_QUANTITY).contains(quantity);
        Some(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Destination {
    pub region: i64,
    pub station: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub destination: Destination,
    pub books: BTreeMap<i64, Book>,
}

impl Snapshot {
    pub fn book(
        &self,
        destination: Destination,
        kind: i64,
        now: i64,
    ) -> Result<&Book, &'static str> {
        if destination != self.destination || destination.region <= 0 || destination.station <= 0 {
            return Err("Destination changed");
        }
        let book = self.books.get(&kind).ok_or("Missing market pages")?;
        if let Some(issue) = book.issue {
            return Err(issue.label());
        }
        if book.pages == 0 || book.pages != book.expected {
            return Err("Incomplete pages");
        }
        if book.observed_at <= 0 || book.observed_at > now || book.expires_at <= now {
            return Err("Expired quote");
        }
        Ok(book)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assumptions {
    pub sale: Option<SaleFees>,
    pub system_index: Option<f64>,
    /// Structure bonus that reduces the index fee, as a fraction.
    pub structure_cost_bonus: Option<f64>,
    /// Facility tax as a fraction of the job value.
    pub facility: Option<f64>,
    /// None means requested stock could not be established. An explicit
    /// purchase-all scenario is Some(empty) and needs no private inputs.
    pub available: Option<BTreeMap<i64, i64>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub kind: i64,
    pub units: i64,
    pub bought: i64,
    pub owned: i64,
    pub ask: VwapFill,
    pub bid: VwapFill,
    pub missing: i64,
    pub issue: Option<&'static str>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Report {
    pub lines: Vec<Line>,
    pub exclusions: Vec<&'static str>,
    pub subtotal: f64,
    pub cash: Option<f64>,
    pub opportunity: Option<f64>,
    pub job_fees: Option<f64>,
    pub buy_finished: Option<f64>,
    pub build: Option<f64>,
    pub immediate: Option<SaleProceeds>,
    pub listed: Option<SaleProceeds>,
    pub profit: Option<f64>,
    pub winner: Option<&'static str>,
    pub relist_risk: bool,
}

fn complete(fill: &VwapFill) -> Option<f64> {
    (fill.complete && fill.total_cost.is_finite() && fill.total_cost >= 0.0)
        .then_some(fill.total_cost)
}

/// The fee base is a disclosed estimate: each job's direct materials, as an
/// unresearched blueprint needs them, at the average replacement ask for the
/// units the plan uses. Finished product asks are the separate Buy alternative.
pub fn price(
    needs: &Requirements,
    destination: Destination,
    snapshot: Option<&Snapshot>,
    assumptions: &Assumptions,
    now: i64,
) -> Report {
    let mut out = Report::default();
    if needs.incomplete
        || needs.purchases.is_empty()
        || needs.purchases.contains_key(&needs.product)
        || !needs.quantities.contains_key(&needs.product)
        || needs
            .purchases
            .iter()
            .any(|(id, count)| needs.quantities.get(id) != Some(count))
        || needs
            .quantities
            .iter()
            .any(|(&id, &count)| id <= 0 || !(1..=MAX_EXACT_FLOAT_QUANTITY).contains(&count))
    {
        out.exclusions.push("Unverified material quantities");
    }
    if needs.quantities.len() > MAX_TYPES {
        out.exclusions.push("Basket exceeds the refresh limit");
    }
    let mut inputs_complete = out.exclusions.is_empty();
    if assumptions.available.is_none() {
        out.exclusions.push("Local stock unverified");
    }
    let mut basis = 0.;
    let mut opportunity = 0.;
    let mut gross = None;
    let mut have_cash = assumptions.available.is_some();
    let mut have_owned = have_cash;
    for (&kind, &units) in &needs.quantities {
        let book = snapshot
            .ok_or("Refresh needed")
            .and_then(|s| s.book(destination, kind, now));
        let orders = book.map(|b| b.orders.as_slice()).unwrap_or_default();
        let mut issue = book.err();
        let leaf = needs.purchases.contains_key(&kind);
        let product = kind == needs.product;
        let owned = if leaf {
            assumptions
                .available
                .as_ref()
                .and_then(|s| s.get(&kind))
                .copied()
                .unwrap_or(0)
                .max(0)
                .min(units.max(0))
        } else {
            0
        };
        let bought = if leaf { units.saturating_sub(owned) } else { 0 };
        let fill =
            |quantity, selling| station_fill(orders, destination.station, kind, quantity, selling);
        let replacement = fill(units, false);
        let ask = if leaf && owned > 0 {
            fill(bought, false)
        } else {
            replacement
        };
        let bid = fill(if product { units } else { owned }, true);
        if leaf {
            if assumptions.available.is_some() {
                out.subtotal += ask.total_cost;
            }
            have_cash &= ask.complete;
            have_owned &= bid.complete;
            opportunity += bid.total_cost;
        }
        if product {
            out.buy_finished = complete(&replacement);
            gross = complete(&bid);
        } else {
            inputs_complete &= replacement.complete;
            let job_units = needs.job_value_units.get(&kind).copied().unwrap_or(units);
            basis += replacement.total_cost * (job_units as f64 / units.max(1) as f64);
        }
        let missing = if !ask.complete {
            ask.wanted - ask.filled
        } else if !bid.complete {
            bid.wanted - bid.filled
        } else {
            replacement.wanted - replacement.filled
        };
        if issue.is_none() && missing > 0 {
            issue = Some(if !ask.complete {
                "Ask shortfall"
            } else if !bid.complete {
                "Bid shortfall"
            } else {
                "Job value lacks depth"
            });
        }
        out.lines.push(Line {
            kind,
            units,
            bought,
            owned,
            ask,
            bid,
            issue,
            missing,
        });
    }

    let rates = (|| {
        let rates = JobFeeRates {
            system_index: assumptions.system_index?,
            structure_cost_bonus: assumptions.structure_cost_bonus?,
            facility_tax: assumptions.facility?,
            scc_surcharge: SCC_JOB_SURCHARGE_RATE,
        };
        rates.combined().map(|_| rates)
    })();
    if rates.is_none() {
        out.exclusions
            .push("System cost index, structure bonus and facility tax required");
    }
    out.job_fees = rates
        .filter(|_| inputs_complete)
        .and_then(|rates| rates.fee(basis));
    if have_cash {
        out.cash = out
            .job_fees
            .map(|fees| fees + out.subtotal)
            .filter(|v| v.is_finite());
    }
    let Some(fees) = assumptions.sale.filter(|f| f.valid()) else {
        out.exclusions
            .push("Check tax, broker and relist assumptions");
        return out;
    };
    if have_owned {
        // Selling stock now would pay sales tax but no posted-order fees.
        out.opportunity = if opportunity == 0. {
            Some(0.)
        } else {
            fees.instant_proceeds(opportunity).map(|p| p.net)
        };
    }
    if !out.exclusions.is_empty() || out.lines.iter().any(|line| line.issue.is_some()) {
        return out;
    }
    let (Some(cash), Some(stock), Some(gross), Some(buy)) =
        (out.cash, out.opportunity, gross, out.buy_finished)
    else {
        return out;
    };
    let cost = cash + stock;
    let (Some(immediate), Some(listed)) = (fees.instant_proceeds(gross), fees.proceeds(gross))
    else {
        return out;
    };
    if !cost.is_finite() || !(listed.net - cost).is_finite() {
        return out;
    }
    out.build = Some(cost);
    out.immediate = Some(immediate);
    out.profit = Some(listed.net - cost);
    out.listed = Some(listed);
    out.relist_risk = fees.one_relist_erases_profit(gross, cost).unwrap_or(false);
    out.winner = Some(if cost < buy {
        "Build"
    } else if cost > buy {
        "Buy"
    } else {
        "Equal cost"
    });
    out
}

#[cfg(test)]
mod tests;
