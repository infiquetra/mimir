//! How much of a paper profit really arrives.
//!
//! Buying at the best bid and selling at the best ask looks profitable on
//! thousands of items, and on most of them it is not: the order never
//! fills, or fills because the price is falling. Three small tables of
//! yes/no questions, one each for trading, building and hauling, turn what
//! the market shows this morning into the return similar options really earned
//! when every one of them was replayed on past days (January and March
//! 2025, Jita, real order books). They say nothing about where a price is
//! going; they only correct today's paper number.

use std::sync::OnceLock;

use serde_json::Value;

use super::Quote;

/// How many signs the tables may ask about.
const SIGNS: usize = 11;

/// What the tables look at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Signs([f64; SIGNS]);

impl Signs {
    /// `None` when the market shows too little to judge.
    pub fn read(quote: &Quote, margin: f64) -> Option<Self> {
        let list = quote.list_price()?;
        let bid = quote.bid_price().unwrap_or(0.0);
        if quote.usual <= 0.0 || quote.usual_low <= 0.0 || quote.usual_high <= 0.0 {
            return None;
        }
        let signs = [
            (quote.units_per_day * quote.usual + 1.0).ln(),
            (quote.units_per_day + 0.01).ln(),
            (margin + 0.01).max(1e-6).ln(),
            (quote.usual_high / quote.usual_low).ln(),
            (list / quote.usual).ln(),
            (quote.usual_low / quote.usual).ln(),
            f64::from(quote.asks.near),
            f64::from(quote.bids.near),
            quote.reaches_up_to(list),
            quote.reaches_down_to(bid),
            quote.recent().len() as f64,
        ];
        signs.iter().all(|v| v.is_finite()).then_some(Self(signs))
    }
}

/// One question tree, stored as `[sign, limit, below, above]` or a return.
#[derive(Clone, Debug)]
enum Tree {
    Answer(f64),
    Question(usize, f64, Box<Tree>, Box<Tree>),
}

impl Tree {
    /// Read by hand: serde's untagged enums cannot read decimal numbers when
    /// `serde_json` keeps them at full precision, as the app does.
    fn read(value: &Value) -> Option<Self> {
        let Some(parts) = value.as_array() else {
            return value.as_f64().map(Self::Answer);
        };
        let [sign, limit, below, above] = parts.as_slice() else {
            return None;
        };
        let sign = usize::try_from(sign.as_u64()?).ok()?;
        (sign < SIGNS).then_some(())?;
        Some(Self::Question(
            sign,
            limit.as_f64()?,
            Box::new(Self::read(below)?),
            Box::new(Self::read(above)?),
        ))
    }

    fn answer(&self, signs: &Signs) -> f64 {
        match self {
            Self::Answer(value) => *value,
            Self::Question(sign, limit, below, above) => {
                let value = signs.0.get(*sign).copied().unwrap_or(0.0);
                if value <= *limit { below } else { above }.answer(signs)
            }
        }
    }
}

/// The ways of making money that are judged apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Trade,
    Build,
    Haul,
}

#[derive(Clone, Debug, Default)]
pub struct Trust {
    trade: Vec<Tree>,
    build: Vec<Tree>,
    haul: Vec<Tree>,
}

impl Trust {
    pub fn parse(json: &str) -> Option<Self> {
        let file: Value = serde_json::from_str(json).ok()?;
        let table = |name: &str| -> Option<Vec<Tree>> {
            let trees = file.get(name)?.as_array()?;
            (!trees.is_empty()).then_some(())?;
            trees.iter().map(Tree::read).collect()
        };
        Some(Self {
            trade: table("trade")?,
            build: table("build")?,
            haul: table("haul")?,
        })
    }

    /// The tables shipped with the app.
    pub fn bundled() -> &'static Self {
        static TRUST: OnceLock<Trust> = OnceLock::new();
        TRUST.get_or_init(|| {
            Self::parse(include_str!("../../assets/plan/trust.json")).unwrap_or_else(|| {
                tracing::error!("[MARKET] daily plan tables are unreadable, no plan can be made");
                Self::default()
            })
        })
    }

    /// Expected return on the cost of one lot, job or load.
    pub fn earns(&self, way: Way, signs: &Signs) -> f64 {
        let table = match way {
            Way::Trade => &self.trade,
            Way::Build => &self.build,
            Way::Haul => &self.haul,
        };
        table.iter().map(|tree| tree.answer(signs)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_file_is_read_in_full() {
        let trust = Trust::parse(include_str!("../../assets/plan/trust.json")).unwrap();
        for table in [&trust.trade, &trust.build, &trust.haul] {
            assert_eq!(table.len(), 80);
        }
        assert_eq!(Trust::bundled().trade.len(), 80);
    }

    #[test]
    fn a_table_answers_its_questions_and_a_damaged_one_is_refused() {
        let file = |tree: &str| format!(r#"{{"trade":[{tree}],"build":[0.5],"haul":[-0.25]}}"#);
        let trust = Trust::parse(&file("[2, 0.5, 0.125, [0, 9, 1, -1.5]]")).unwrap();
        let mut signs = Signs([0.0; SIGNS]);
        assert_eq!(trust.earns(Way::Trade, &signs), 0.125);
        signs.0[2] = 1.0;
        assert_eq!(trust.earns(Way::Trade, &signs), 1.0);
        signs.0[0] = 10.0;
        assert_eq!(trust.earns(Way::Trade, &signs), -1.5);
        assert_eq!(trust.earns(Way::Build, &signs), 0.5);
        assert_eq!(trust.earns(Way::Haul, &signs), -0.25);
        for bad in ["[11, 0, 0, 0]", "[2, 0.5, 0.1]", "\"x\"", ""] {
            assert!(Trust::parse(&file(bad)).is_none(), "{bad}");
        }
    }
}
