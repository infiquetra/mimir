//! A roll replaces absolute Dogma values on one fitted instance. Attributes
//! that are not part of our measured subset never become invented bonuses.
use super::DogmaCatalogue;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const FIELDS: &[(i64, &str, &str)] = &[
    (50, "CPU", "tf"),
    (30, "Powergrid", "MW"),
    (6, "Activation cost", "GJ"),
    (20, "Speed factor", "%"),
    (54, "Range", "m"),
    (64, "Damage", "×"),
    (204, "ROF", "×"),
    (51, "Cycle time", "ms"),
    (84, "Repair amount", "HP"),
    (68, "Shield boost", "HP"),
    (73, "Duration", "ms"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Roll {
    pub(crate) attributes: BTreeMap<i64, f64>,
    pub public_item: bool,
}

impl Roll {
    pub fn value(&self, id: i64) -> Option<f64> {
        self.attributes.get(&id).copied()
    }

    pub fn parse(text: &str, module: i64, dogma: &DogmaCatalogue) -> Result<Self, &'static str> {
        if text.len() > 2048 {
            return Err("Paste at most 2 KiB of roll attributes");
        }
        let mut pairs = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some((label, raw)) = line.split_once(['=', ':', '\t']) else {
                return Err("Use one attribute = value per line");
            };
            let &(id, _, unit) = FIELDS
                .iter()
                .find(|(_, key, _)| key.eq_ignore_ascii_case(label.trim()))
                .ok_or("Unknown roll attribute")?;
            let raw = raw.trim();
            let value = raw
                .strip_suffix(unit)
                .unwrap_or(raw)
                .trim()
                .parse::<f64>()
                .map_err(|_| "Use numeric values in the indicated units")?;
            pairs.push((id, value));
        }
        Self::from_attributes(module, module, pairs, false, dogma)
    }

    pub fn from_attributes(
        module: i64,
        source: i64,
        pairs: impl IntoIterator<Item = (i64, f64)>,
        public_item: bool,
        dogma: &DogmaCatalogue,
    ) -> Result<Self, &'static str> {
        if source != module
            || !dogma
                .type_by_id(source)
                .is_some_and(|row| row.category_id == 7)
        {
            return Err("Select the original module used for this roll");
        }
        let mut attributes = BTreeMap::new();
        for (id, value) in pairs {
            if !FIELDS.iter().any(|&(attr, _, _)| attr == id)
                || dogma.attribute(source, id).is_none()
            {
                if public_item {
                    continue;
                }
                return Err("Attribute unavailable on this module");
            }
            let valid = match id {
                20 => (-100.0..=100.0).contains(&value),
                51 | 73 | 64 | 204 => value > 0.0,
                _ => value >= 0.0,
            };
            if !valid || !value.is_finite() || value > 1e9 || attributes.insert(id, value).is_some()
            {
                return Err("Invalid or repeated roll attribute");
            }
        }
        if attributes.is_empty() {
            return Err("No supported roll attributes");
        }
        Ok(Self {
            attributes,
            public_item,
        })
    }
}
