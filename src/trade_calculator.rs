//! Order proceeds for Market and Industry, plus the Market view's
//! manual per-unit Trade Calculator.
//!
//! Use [`SaleFees`] for a whole batch, including the broker minimum.
//! The manual per-unit calculator has no order quantity. Its two
//! user-entered percentages model proportional fees on posted buy
//! and sell orders, without order minimums or price changes.
//!
//! The module is pure computation — no egui, no state, no network,
//! no database. It logs nothing: it runs at render cadence, so
//! per-frame logging would spam the log.

/// Station defaults before skills or standings, in percentage points.
/// <https://support.eveonline.com/hc/en-us/articles/203218962-Broker-Fee-and-Sales-Tax>
pub const DEFAULT_BROKER_FEE_PERCENT: f64 = 3.0;
pub const DEFAULT_SALES_TAX_PERCENT: f64 = 7.5;
pub const BASE_SALES_TAX_RATE: f64 = DEFAULT_SALES_TAX_PERCENT / 100.0;

/// Percentage points each Broker Relations level takes off the broker fee
/// at an NPC station. It does nothing at player structures.
/// <https://support.eveonline.com/hc/en-us/articles/203218962-Broker-Fee-and-Sales-Tax>
pub const BROKER_RELATIONS_POINTS_PER_LEVEL: f64 = 0.3;

/// NPC station broker fee in percentage points for a Broker Relations
/// level, before standings: 3% at level 0, 1.5% at level 5.
pub fn station_broker_percent(broker_relations_level: i64) -> f64 {
    DEFAULT_BROKER_FEE_PERCENT
        - BROKER_RELATIONS_POINTS_PER_LEVEL * broker_relations_level.clamp(0, 5) as f64
}

/// <https://www.eveonline.com/news/view/updates-to-sales-taxes-and-brokers-fees>
pub const ACCOUNTING_TAX_REDUCTION_PER_LEVEL: f64 = 0.11;

/// Fraction of gross paid as sales tax. Clamp for existing display callers.
/// New basket quotes reject invalid levels before calculating proceeds.
pub fn sales_tax_rate(accounting_level: i64) -> f64 {
    let level = accounting_level.clamp(0, 5) as f64;
    BASE_SALES_TAX_RATE * (1.0 - ACCOUNTING_TAX_REDUCTION_PER_LEVEL * level)
}

/// One order for the whole batch. Enter the effective station rate or
/// the structure owner's rate **excluding** the Secure Commerce Commission
/// (SCC) surcharge. The usual surcharge is 0 at stations and 0.5 at Upwell
/// structures. See the worked example in the Viridian expansion notes.
/// <https://www.eveonline.com/news/view/viridian-expansion-notes>
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SaleFees {
    pub accounting_level: i64,
    pub broker_percent: f64,
    pub scc_percent: f64,
    pub advanced_broker_relations: i64,
    pub relists: u32,
}

impl Default for SaleFees {
    fn default() -> Self {
        Self {
            accounting_level: 0,
            broker_percent: DEFAULT_BROKER_FEE_PERCENT,
            scc_percent: 0.0,
            advanced_broker_relations: 0,
            relists: 0,
        }
    }
}

/// Batch totals in ISK. Broker and SCC split the initial charge.
/// Each subsequent modification is included in `relist` only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SaleProceeds {
    pub tax: f64,
    pub broker: f64,
    pub scc: f64,
    pub relist: f64,
    pub net: f64,
}

impl SaleFees {
    pub(crate) fn valid(self) -> bool {
        let commission = self.broker_percent + self.scc_percent;
        (0..=5).contains(&self.accounting_level)
            && (0..=5).contains(&self.advanced_broker_relations)
            && self.broker_percent >= 0.0
            && self.scc_percent >= 0.0
            && commission > 0.0
            && commission < 100.0
    }

    /// Selling directly into visible bids creates no resting order.
    pub fn instant_proceeds(self, gross: f64) -> Option<SaleProceeds> {
        if !gross.is_finite() || gross <= 0.0 || !(0..=5).contains(&self.accounting_level) {
            return None;
        }
        let tax = gross * sales_tax_rate(self.accounting_level);
        Some(SaleProceeds {
            tax,
            broker: 0.0,
            scc: 0.0,
            relist: 0.0,
            net: gross - tax,
        })
    }

    /// Model a posted sell order, assuming the full batch eventually sells.
    /// Each relist uses the same gross and unsold quantity, so there's no
    /// extra fee for a price increase. The market may never fill this order.
    /// <https://www.eveonline.com/news/view/broker-relations> (formula and minimum)
    /// <https://www.eveonline.com/news/view/patch-notes-version-19-06> (updated discount)
    pub fn proceeds(self, gross: f64) -> Option<SaleProceeds> {
        const MINIMUM_FEE: f64 = 100.0;
        let sale = self.instant_proceeds(gross)?;
        let commission = self.broker_percent + self.scc_percent;
        if !self.valid() {
            return None;
        }
        let scc = gross * (self.scc_percent / 100.0);
        let base_fee = gross * (commission / 100.0);
        let listing = base_fee.max(MINIMUM_FEE);
        let relist_rate = 0.50 - 0.06 * self.advanced_broker_relations as f64;
        let relist = (base_fee * relist_rate).max(MINIMUM_FEE) * f64::from(self.relists);
        let net = sale.net - listing - relist;
        net.is_finite().then_some(SaleProceeds {
            broker: listing - scc,
            scc,
            relist,
            net,
            ..sale
        })
    }

    /// Broker commission (broker fee plus SCC surcharge) in parts per
    /// million of order value, rounded half to even at 0.0001%. Fee math in
    /// cents uses this exact integer rate instead of a binary fraction.
    pub fn commission_ppm(self) -> Option<i64> {
        if !self.valid() {
            return None;
        }
        let ppm = ((self.broker_percent + self.scc_percent) * 10_000.0).round_ties_even();
        (ppm.is_finite() && ppm > 0.0 && ppm < 1_000_000.0).then_some(ppm as i64)
    }

    /// Broker fee for posting an order worth `gross` cents: the commission,
    /// at least 100 ISK, rounded half to even.
    pub fn listing_fee_cents(self, gross: i64) -> Option<i64> {
        let ppm = self.commission_ppm()?;
        if gross <= 0 {
            return None;
        }
        ratio_half_even(i128::from(gross) * i128::from(ppm), 1_000_000)
            .map(|fee| fee.max(MINIMUM_FEE_CENTS))
    }

    /// Fee for modifying a posted order from `old_gross` to `new_gross`
    /// cents of order value, per EVE's relist rule: the commission on the
    /// new order value, discounted by 50% plus 6% per Advanced Broker
    /// Relations level, plus the full commission on any increase in order
    /// value. At least 100 ISK for the whole fee, rounded once, half to even.
    /// <https://www.eveonline.com/news/view/broker-relations>
    /// <https://www.eveonline.com/news/view/patch-notes-version-19-06>
    pub fn modify_fee_cents(self, old_gross: i64, new_gross: i64) -> Option<i64> {
        let ppm = i128::from(self.commission_ppm()?);
        if old_gross <= 0 || new_gross <= 0 {
            return None;
        }
        let kept = i128::from(50 - 6 * self.advanced_broker_relations);
        let increase = i128::from(new_gross.saturating_sub(old_gross).max(0));
        let numerator = i128::from(new_gross) * ppm * kept + increase * ppm * 100;
        ratio_half_even(numerator, 100_000_000).map(|fee| fee.max(MINIMUM_FEE_CENTS))
    }

    /// Compare zero and one relist regardless of the selected relist count.
    pub fn one_relist_erases_profit(self, gross: f64, cost: f64) -> Option<bool> {
        if !cost.is_finite() || cost < 0.0 {
            return None;
        }
        let initial = Self { relists: 0, ..self }.proceeds(gross)?;
        let once = Self { relists: 1, ..self }.proceeds(gross)?;
        Some(initial.net > cost && once.net <= cost)
    }
}

/// Realized trading figures are whole hundredths of ISK. A float becomes
/// cents by rounding to the nearest 0.01 ISK with ties to even, so the same
/// inputs always give the same cents and repeated halves do not drift up.
pub const ROUNDING_POLICY: &str = "Amounts round to 0.01 ISK, ties to even";

/// Largest magnitude accepted as cents: far above any wallet, and small
/// enough that sums and products checked in `i128` stay exact.
pub const MAX_CENTS: i64 = 1_000_000_000_000_000;

/// `isk` in hundredths, rounded half to even. `None` when not finite or
/// beyond [`MAX_CENTS`].
pub fn isk_cents(isk: f64) -> Option<i64> {
    let scaled = (isk * 100.0).round_ties_even();
    (scaled.is_finite() && scaled.abs() <= MAX_CENTS as f64).then_some(scaled as i64)
}

/// The broker's minimum fee on posting or modifying an order: 100 ISK.
const MINIMUM_FEE_CENTS: i64 = 10_000;

/// `numerator ÷ denominator` rounded to the nearest whole number with ties
/// to even. `None` when the denominator is not positive or the result
/// leaves the cents range.
fn ratio_half_even(numerator: i128, denominator: i128) -> Option<i64> {
    if denominator <= 0 {
        return None;
    }
    let floor = numerator.div_euclid(denominator);
    let twice = 2 * numerator.rem_euclid(denominator);
    let rounded = if twice > denominator || (twice == denominator && floor % 2 != 0) {
        floor + 1
    } else {
        floor
    };
    i64::try_from(rounded).ok().filter(|v| v.abs() <= MAX_CENTS)
}

/// `total × part ÷ whole`, rounded to the nearest cent with ties to even.
/// Taking `part` of `whole` and then the rest always adds back to `total`
/// exactly, so splitting a lot or a fee never creates or loses a cent.
pub fn cents_share(total: i64, part: i64, whole: i64) -> i64 {
    if whole <= 0 || part <= 0 {
        return 0;
    }
    if part >= whole {
        return total;
    }
    // |total × part ÷ whole| < |total| here, so the result always fits.
    ratio_half_even(i128::from(total) * i128::from(part), i128::from(whole)).unwrap_or(total)
}

/// Sales tax on `gross` cents in exact integer arithmetic: 7.5% less 11%
/// per Accounting level, rounded half to even.
pub fn sales_tax_cents(gross: i64, accounting_level: i64) -> i64 {
    let level = accounting_level.clamp(0, 5);
    cents_share(gross, 7_500 - 825 * level, 100_000)
}

/// Posted order prices keep four significant figures. The tick is the
/// smallest step at this price, in cents.
pub fn price_tick(cents: i64) -> i64 {
    let digits = cents.max(1).ilog10() + 1;
    10_i64.pow(digits.saturating_sub(4))
}

/// The highest valid price strictly below `best`, for undercutting an ask.
pub fn undercut(best: i64) -> Option<i64> {
    let below = best.checked_sub(1).filter(|p| *p > 0)?;
    Some(below - below % price_tick(below))
}

/// The lowest valid price at or above `cents`: where a sell order's
/// break-even can actually be placed.
pub fn tick_up(cents: i64) -> Option<i64> {
    outbid(cents.checked_sub(1)?)
}

/// The highest valid price at or below `cents`: where a buy order's
/// break-even can actually be placed.
pub fn tick_down(cents: i64) -> Option<i64> {
    undercut(cents.checked_add(1)?)
}

/// The lowest valid price strictly above `best`, for outbidding a bid.
pub fn outbid(best: i64) -> Option<i64> {
    let above = best.checked_add(1).filter(|p| *p > 0 && *p <= MAX_CENTS)?;
    let tick = price_tick(above);
    let rest = above % tick;
    if rest == 0 {
        Some(above)
    } else {
        above.checked_add(tick - rest)
    }
}

/// Per-unit margin result. All figures are per unit in ISK, raw
/// unrounded `f64`: rounding happens only when formatting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TradeMargin {
    pub buy_price: f64,
    pub sell_price: f64,
    pub broker_fee_buy: f64,
    pub broker_fee_sell: f64,
    pub broker_fee: f64,
    pub sales_tax: f64,
    pub buy_total: f64,
    pub sell_net: f64,
    pub profit: f64,
    pub margin_percent: f64,
}

impl TradeMargin {
    /// Flutter's `isProfitable`: strictly greater, so a profit of
    /// exactly zero is a LOSS.
    pub fn is_profitable(&self) -> bool {
        self.profit > 0.0
    }

    /// `broker_fee + sales_tax`. The sum is finite for every
    /// constructed value because [`calculate_margin`] requires
    /// that exact sum to be finite before building the struct.
    pub fn total_fees(&self) -> f64 {
        self.broker_fee + self.sales_tax
    }
}

/// Parse a per-unit price draft: trim, strip thousands-separator
/// commas (as Flutter does), parse as `f64`, accept only a
/// finite value above 0. Rejects `inf`, `-inf`, and `NaN` in any
/// case, only because the parser would otherwise accept them.
pub fn parse_trade_price(text: &str) -> Option<f64> {
    let cleaned = text.trim().replace(',', "");
    let value: f64 = cleaned.parse().ok()?;
    if value.is_finite() && value > 0.0 {
        Some(value)
    } else {
        None
    }
}

/// Parse a fee-percent draft: trim, remove one trailing `%` if
/// present (a typed-percent convenience for these text fields;
/// Flutter used sliders, which needed no suffix rule), strip
/// commas, parse as `f64`, accept only a finite value with
/// `0.0 <= value <= 100.0`.
pub fn parse_fee_percent(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    let without_suffix = trimmed.strip_suffix('%').unwrap_or(trimmed);
    let cleaned = without_suffix.replace(',', "");
    let value: f64 = cleaned.parse().ok()?;
    if value.is_finite() && (0.0..=100.0).contains(&value) {
        Some(value)
    } else {
        None
    }
}

fn valid_prices_and_percents(
    buy_price: f64,
    sell_price: f64,
    broker_fee_percent: f64,
    sales_tax_percent: f64,
) -> bool {
    buy_price.is_finite()
        && sell_price.is_finite()
        && buy_price > 0.0
        && sell_price > 0.0
        && broker_fee_percent.is_finite()
        && sales_tax_percent.is_finite()
        && (0.0..=100.0).contains(&broker_fee_percent)
        && (0.0..=100.0).contains(&sales_tax_percent)
}

/// Calculate the per-unit margin, or `None` when any price is
/// non-finite or at or below 0, any percent is non-finite or
/// outside 0 to 100, the percents sum to 100 or more (the fees
/// would take the entire sale), or any computed output is
/// non-finite (overflow from huge finite prices).
pub fn calculate_margin(
    buy_price: f64,
    sell_price: f64,
    broker_fee_percent: f64,
    sales_tax_percent: f64,
) -> Option<TradeMargin> {
    if !valid_prices_and_percents(buy_price, sell_price, broker_fee_percent, sales_tax_percent)
        || broker_fee_percent + sales_tax_percent >= 100.0
    {
        return None;
    }
    let broker_rate = broker_fee_percent / 100.0;
    let tax_rate = sales_tax_percent / 100.0;
    // A percent pair can pass the sum gate yet leave a sell
    // factor that rounds to 0.0; no sale survives, so no result.
    if 1.0 - broker_rate - tax_rate <= 0.0 {
        return None;
    }
    let broker_fee_buy = buy_price * broker_rate;
    let broker_fee_sell = sell_price * broker_rate;
    let buy_total = buy_price * (1.0 + broker_rate);
    let sell_net = sell_price * (1.0 - broker_rate - tax_rate);
    let profit = sell_net - buy_total;
    let margin_percent = (profit / buy_total) * 100.0;
    let broker_fee = broker_fee_buy + broker_fee_sell;
    let sales_tax = sell_price * tax_rate;
    if ![
        buy_total,
        sell_net,
        profit,
        margin_percent,
        broker_fee_buy,
        broker_fee_sell,
        broker_fee,
        sales_tax,
    ]
    .iter()
    .all(|v| v.is_finite())
    {
        return None;
    }
    if !(broker_fee + sales_tax).is_finite() {
        return None;
    }
    Some(TradeMargin {
        buy_price,
        sell_price,
        broker_fee_buy,
        broker_fee_sell,
        broker_fee,
        sales_tax,
        buy_total,
        sell_net,
        profit,
        margin_percent,
    })
}

/// The sell price at which `sell_net` equals `buy_total`:
/// `buy_total / (1 - broker_rate - tax_rate)`. Returns `None`
/// under the same price and percent rules (sell price plays no
/// part), including a denominator at or below 0 and a
/// non-finite result. Flutter returned `double.infinity` here;
/// the port renders nothing for `None`.
pub fn break_even_sell_price(
    buy_price: f64,
    broker_fee_percent: f64,
    sales_tax_percent: f64,
) -> Option<f64> {
    if !(buy_price.is_finite()
        && buy_price > 0.0
        && broker_fee_percent.is_finite()
        && sales_tax_percent.is_finite()
        && (0.0..=100.0).contains(&broker_fee_percent)
        && (0.0..=100.0).contains(&sales_tax_percent))
        || broker_fee_percent + sales_tax_percent >= 100.0
    {
        return None;
    }
    let denominator = 1.0 - broker_fee_percent / 100.0 - sales_tax_percent / 100.0;
    if denominator <= 0.0 {
        return None;
    }
    let buy_total = buy_price * (1.0 + broker_fee_percent / 100.0);
    let result = buy_total / denominator;
    if result.is_finite() {
        Some(result)
    } else {
        None
    }
}

/// The renderer's one call: parse all four drafts and return
/// `Some((margin, break_even))` only when all four parse and
/// [`calculate_margin`] succeeds. The break-even stays an
/// `Option` so the renderer omits that line if it is ever `None`.
pub fn trade_calculator_result(
    buy_text: &str,
    sell_text: &str,
    broker_fee_text: &str,
    sales_tax_text: &str,
) -> Option<(TradeMargin, Option<f64>)> {
    let buy_price = parse_trade_price(buy_text)?;
    let sell_price = parse_trade_price(sell_text)?;
    let broker_fee_percent = parse_fee_percent(broker_fee_text)?;
    let sales_tax_percent = parse_fee_percent(sales_tax_text)?;
    let margin = calculate_margin(buy_price, sell_price, broker_fee_percent, sales_tax_percent)?;
    let break_even = break_even_sell_price(buy_price, broker_fee_percent, sales_tax_percent);
    Some((margin, break_even))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOLERANCE: f64 = 1e-9;

    fn assert_approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < TOLERANCE,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn station_broker_fee_falls_by_broker_relations_level() {
        // 3% less 0.3 points per level: 3.0, 2.7, 2.4, 2.1, 1.8, 1.5.
        for (level, percent) in [3.0, 2.7, 2.4, 2.1, 1.8, 1.5].into_iter().enumerate() {
            assert!((station_broker_percent(level as i64) - percent).abs() < 1e-9);
        }
        assert!((station_broker_percent(9) - 1.5).abs() < 1e-9);
        assert!((station_broker_percent(-1) - 3.0).abs() < 1e-9);
    }

    #[test]
    fn profitable_case_at_custom_percents() {
        // buy_total = 100 * 1.01 = 101; sell_net = 120 * 0.97 = 116.4
        // profit = 116.4 - 101 = 15.4; margin = 15.4 / 101 * 100
        // broker = 100*0.01 + 120*0.01 = 2.2; tax = 120*0.02 = 2.4
        let margin = calculate_margin(100.0, 120.0, 1.0, 2.0).expect("valid inputs");
        assert_approx(margin.buy_total, 101.0);
        assert_approx(margin.sell_net, 116.4);
        assert_approx(margin.profit, 15.4);
        assert_approx(margin.margin_percent, 15.247524752475247);
        assert_approx(margin.broker_fee_buy, 1.0);
        assert_approx(margin.broker_fee_sell, 1.2);
        assert_approx(margin.broker_fee, 2.2);
        assert_approx(margin.sales_tax, 2.4);
        assert_approx(margin.total_fees(), 4.6);
        assert!(margin.is_profitable());
    }

    #[test]
    fn loss_case_at_equal_prices() {
        // buy_total = 101; sell_net = 97; profit = -4
        // margin = -4 / 101 * 100
        let margin = calculate_margin(100.0, 100.0, 1.0, 2.0).expect("valid inputs");
        assert_approx(margin.buy_total, 101.0);
        assert_approx(margin.sell_net, 97.0);
        assert_approx(margin.profit, -4.0);
        assert_approx(margin.margin_percent, -3.9603960396039604);
        assert!(!margin.is_profitable());
    }

    #[test]
    fn zero_fee_profit_and_zero_profit() {
        // buy_total = 100; sell_net = 110; profit = 10; margin = 10
        let margin = calculate_margin(100.0, 110.0, 0.0, 0.0).expect("valid inputs");
        assert_approx(margin.profit, 10.0);
        assert_approx(margin.margin_percent, 10.0);
        assert_approx(margin.broker_fee, 0.0);
        assert_approx(margin.sales_tax, 0.0);
        assert_approx(margin.total_fees(), 0.0);
        assert!(margin.is_profitable());
        // Zero profit is a LOSS: is_profitable is strictly greater.
        let zero = calculate_margin(100.0, 100.0, 0.0, 0.0).expect("valid inputs");
        assert_approx(zero.profit, 0.0);
        assert_approx(zero.margin_percent, 0.0);
        assert!(!zero.is_profitable());
    }

    #[test]
    fn custom_percents() {
        // buy_total = 1000 * 1.025 = 1025; sell_net = 1500 * 0.935 = 1402.5
        // profit = 377.5; margin = 377.5 / 1025 * 100
        // broker = 25 + 37.5 = 62.5; tax = 60; fees = 122.5
        let margin = calculate_margin(1000.0, 1500.0, 2.5, 4.0).expect("valid inputs");
        assert_approx(margin.buy_total, 1025.0);
        assert_approx(margin.sell_net, 1402.5);
        assert_approx(margin.profit, 377.5);
        assert_approx(margin.margin_percent, 36.82926829268293);
        assert_approx(margin.broker_fee_buy, 25.0);
        assert_approx(margin.broker_fee_sell, 37.5);
        assert_approx(margin.broker_fee, 62.5);
        assert_approx(margin.sales_tax, 60.0);
        assert_approx(margin.total_fees(), 122.5);
    }

    #[test]
    fn demo_price_cases() {
        // Tritanium, custom percents: buy_total = 5.555,
        // sell_net = 5.5775, profit = 0.0225, margin = 0.405040…
        let tritanium = calculate_margin(5.5, 5.75, 1.0, 2.0).expect("valid inputs");
        assert_approx(tritanium.buy_total, 5.555);
        assert_approx(tritanium.sell_net, 5.5775);
        assert_approx(tritanium.profit, 0.0225);
        assert_approx(tritanium.margin_percent, 0.4050405040504045);
        assert_approx(tritanium.broker_fee_buy, 0.055);
        assert_approx(tritanium.broker_fee_sell, 0.0575);
        assert_approx(tritanium.sales_tax, 0.115);
        assert_approx(tritanium.total_fees(), 0.2275);
        assert!(tritanium.is_profitable());
        // Pyerite, custom percents: buy_total = 7.979,
        // sell_net = 7.954, profit = -0.025, margin = -0.313322…
        let pyerite = calculate_margin(7.9, 8.2, 1.0, 2.0).expect("valid inputs");
        assert_approx(pyerite.buy_total, 7.979);
        assert_approx(pyerite.sell_net, 7.954);
        assert_approx(pyerite.profit, -0.025);
        assert_approx(pyerite.margin_percent, -0.3133224714876707);
        assert!(!pyerite.is_profitable());
    }

    #[test]
    fn break_even_values_and_inverse() {
        // break_even = 101 / 0.97, a buy-only input.
        let break_even = break_even_sell_price(100.0, 1.0, 2.0).expect("valid inputs");
        assert_approx(break_even, 104.12371134020619);
        // Feeding the break-even back as the sell price yields
        // profit within 1e-9 of 0.
        let roundtrip = calculate_margin(100.0, break_even, 1.0, 2.0).expect("valid inputs");
        assert!(roundtrip.profit.abs() < TOLERANCE);
        // Demo-price break-evens.
        assert_approx(
            break_even_sell_price(5.5, 1.0, 2.0).expect("valid inputs"),
            5.72680412371134,
        );
        assert_approx(
            break_even_sell_price(7.9, 1.0, 2.0).expect("valid inputs"),
            8.22577319587629,
        );
        assert_approx(
            break_even_sell_price(1000.0, 2.5, 4.0).expect("valid inputs"),
            1096.2566844919786,
        );
    }

    #[test]
    fn validation_matrix() {
        // Prices at or below 0, or non-finite: None from both.
        for price in [0.0, -5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(calculate_margin(price, 120.0, 1.0, 2.0), None);
            assert_eq!(calculate_margin(100.0, price, 1.0, 2.0), None);
            assert_eq!(break_even_sell_price(price, 1.0, 2.0), None);
        }
        // Percents outside 0 to 100, or non-finite: None from both.
        for percent in [-0.1, 100.1, f64::NAN, f64::INFINITY] {
            assert_eq!(calculate_margin(100.0, 120.0, percent, 2.0), None);
            assert_eq!(calculate_margin(100.0, 120.0, 1.0, percent), None);
            assert_eq!(break_even_sell_price(100.0, percent, 2.0), None);
            assert_eq!(break_even_sell_price(100.0, 1.0, percent), None);
        }
        // Percent exactly 100 parses, but any pair summing to
        // 100 or more is None from both.
        assert_eq!(parse_fee_percent("100"), Some(100.0));
        for (broker, tax) in [(60.0, 40.0), (100.0, 0.0), (60.0, 50.0)] {
            assert_eq!(calculate_margin(100.0, 120.0, broker, tax), None);
            assert_eq!(break_even_sell_price(100.0, broker, tax), None);
        }
        // Overflow from huge finite prices: 1.78e308 * 1.01
        // exceeds f64::MAX, so buy_total is non-finite.
        assert_eq!(calculate_margin(1.78e308, 1.78e308, 1.0, 2.0), None);
        assert_eq!(break_even_sell_price(1.78e308, 1.0, 2.0), None);
        // Percent pair whose sum passes the >= 100 gate while
        // the sell factor 1.0 - 0.0007 - 0.9992999999999999
        // rounds to exactly 0.0: no sale survives, so None.
        assert_eq!(
            calculate_margin(100.0, 120.0, 0.07, 99.92999999999999),
            None
        );
        assert_eq!(break_even_sell_price(100.0, 0.07, 99.92999999999999), None);
        // total_fees() is finite for every Some case above.
        for media in [
            calculate_margin(100.0, 120.0, 1.0, 2.0),
            calculate_margin(100.0, 100.0, 1.0, 2.0),
            calculate_margin(100.0, 110.0, 0.0, 0.0),
            calculate_margin(1000.0, 1500.0, 2.5, 4.0),
            calculate_margin(5.5, 5.75, 1.0, 2.0),
            calculate_margin(7.9, 8.2, 1.0, 2.0),
        ] {
            let margin = media.expect("valid inputs");
            assert!(margin.total_fees().is_finite());
        }
    }

    #[test]
    fn price_parser_cases() {
        assert_eq!(parse_trade_price("1,234.5"), Some(1234.5));
        assert_eq!(parse_trade_price(" 5.75 "), Some(5.75));
        for text in ["", "abc", "NaN", "inf", "-inf", "INF", "0", "-1"] {
            assert_eq!(parse_trade_price(text), None, "price text {text:?}");
        }
    }

    #[test]
    fn fee_parser_cases() {
        assert_eq!(parse_fee_percent("1.0"), Some(1.0));
        assert_eq!(parse_fee_percent("1.0%"), Some(1.0));
        assert_eq!(parse_fee_percent("0"), Some(0.0));
        assert_eq!(parse_fee_percent(" 100 "), Some(100.0));
        for text in ["-0.1", "100.1", "", "NaN", "inf"] {
            assert_eq!(parse_fee_percent(text), None, "percent text {text:?}");
        }
    }

    #[test]
    fn result_cases() {
        let (margin, break_even) =
            trade_calculator_result("100", "120", "1.0", "2.0").expect("valid drafts");
        assert_approx(margin.profit, 15.4);
        assert_eq!(break_even, break_even_sell_price(100.0, 1.0, 2.0));
        // Any one invalid draft gives None, one case per field.
        assert_eq!(trade_calculator_result("", "120", "1.0", "2.0"), None);
        assert_eq!(trade_calculator_result("100", "abc", "1.0", "2.0"), None);
        assert_eq!(trade_calculator_result("100", "120", "101", "2.0"), None);
        assert_eq!(trade_calculator_result("100", "120", "1.0", ""), None);
        // All parse but percents sum to 100: None.
        assert_eq!(trade_calculator_result("100", "120", "60", "40"), None);
    }

    #[test]
    fn plan_quote_basket_untrained_station_and_instant_sale() {
        let fees = SaleFees::default();
        let instant = fees.instant_proceeds(100_000.0).unwrap();
        assert_approx(instant.tax, 7_500.0);
        assert_eq!(
            (instant.broker, instant.scc, instant.relist),
            (0.0, 0.0, 0.0)
        );
        assert_approx(instant.net, 92_500.0);
        let listed = fees.proceeds(100_000.0).unwrap();
        assert_approx(listed.tax, instant.tax);
        assert_approx(listed.broker, 3_000.0);
        assert_eq!((listed.scc, listed.relist), (0.0, 0.0));
        assert_approx(listed.net, 89_500.0);
    }

    #[test]
    fn plan_quote_basket_structure_surcharge_and_skills() {
        // Viridian example, plus Accounting V and two relists with
        // Advanced Broker Relations V (20% of 10,500 each).
        let fees = SaleFees {
            accounting_level: 5,
            broker_percent: 10.0,
            scc_percent: 0.5,
            advanced_broker_relations: 5,
            relists: 2,
        };
        let sale = fees.proceeds(100_000.0).unwrap();
        assert_approx(sale.tax, 3_375.0);
        assert_approx(sale.broker, 10_000.0);
        assert_approx(sale.scc, 500.0);
        assert_approx(sale.relist, 4_200.0);
        assert_approx(sale.net, 81_925.0);
        assert_approx(fees.instant_proceeds(100_000.0).unwrap().net, 96_625.0);
    }

    #[test]
    fn plan_quote_basket_one_relist_reverses_margin() {
        let initial = SaleFees::default();
        let once = SaleFees {
            relists: 1,
            ..initial
        };
        let cost = 89_000.0;
        assert_approx(initial.proceeds(100_000.0).unwrap().net - cost, 500.0);
        assert_approx(once.proceeds(100_000.0).unwrap().net - cost, -1_000.0);
        for fees in [initial, once] {
            assert_eq!(fees.one_relist_erases_profit(100_000.0, cost), Some(true));
            assert_eq!(
                fees.one_relist_erases_profit(100_000.0, 88_000.0),
                Some(true)
            );
            assert_eq!(
                fees.one_relist_erases_profit(100_000.0, 87_999.0),
                Some(false)
            );
            assert_eq!(
                fees.one_relist_erases_profit(100_000.0, 89_500.0),
                Some(false)
            );
        }
    }

    #[test]
    fn plan_quote_basket_minimum_applies_once_per_order_and_modification() {
        let fees = SaleFees {
            relists: 2,
            ..SaleFees::default()
        };
        let sale = fees.proceeds(200.0).unwrap();
        assert_approx(sale.broker, 100.0);
        assert_approx(sale.relist, 200.0);
        assert_approx(sale.net, -115.0);
        assert_approx(fees.instant_proceeds(200.0).unwrap().net, 185.0);
    }

    #[test]
    fn plan_quote_basket_more_skill_never_reduces_net() {
        for gross in [100.0, 5_000.0, 1_000_000.0] {
            for level in 0..5 {
                let fees = SaleFees {
                    accounting_level: level,
                    advanced_broker_relations: level,
                    relists: 1,
                    ..SaleFees::default()
                };
                let accounting = SaleFees {
                    accounting_level: level + 1,
                    ..fees
                };
                let relisting = SaleFees {
                    advanced_broker_relations: level + 1,
                    ..fees
                };
                let baseline = fees.proceeds(gross).unwrap();
                assert!(accounting.proceeds(gross).unwrap().net > baseline.net);
                assert!(relisting.proceeds(gross).unwrap().net >= baseline.net);
                assert!(baseline.net < fees.instant_proceeds(gross).unwrap().net);
            }
        }
    }

    #[test]
    fn plan_quote_basket_rejects_invalid_fee_assumptions_and_overflow() {
        let fees = SaleFees::default();
        for invalid in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(fees.instant_proceeds(invalid).is_none());
            assert!(fees.proceeds(invalid).is_none());
            assert!(fees.one_relist_erases_profit(10_000.0, invalid).is_none());
            for posted in [
                SaleFees {
                    broker_percent: invalid,
                    ..fees
                },
                SaleFees {
                    scc_percent: invalid,
                    ..fees
                },
            ] {
                assert!(posted.proceeds(10_000.0).is_none());
                assert!(posted.one_relist_erases_profit(10_000.0, 1.0).is_none());
                assert!(posted.instant_proceeds(10_000.0).is_some());
            }
        }
        for level in [-1, 6] {
            let invalid = SaleFees {
                accounting_level: level,
                ..fees
            };
            assert!(invalid.instant_proceeds(10_000.0).is_none());
            assert!(invalid.proceeds(10_000.0).is_none());
            let invalid = SaleFees {
                advanced_broker_relations: level,
                ..fees
            };
            assert!(invalid.proceeds(10_000.0).is_none());
        }
        assert!(fees.proceeds(0.0).is_none());
        assert!(SaleFees {
            broker_percent: 0.0,
            ..fees
        }
        .proceeds(10_000.0)
        .is_none());
        assert!(SaleFees {
            scc_percent: 97.0,
            ..fees
        }
        .proceeds(10_000.0)
        .is_none());
        assert!(SaleFees {
            relists: u32::MAX,
            ..fees
        }
        .proceeds(f64::MAX)
        .is_none());
    }
}
