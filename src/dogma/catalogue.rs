//! Bundled Dogma rows from the official Static Data Export.
//!
//! `scripts/sde/generate_dogma_engine_sde.py` writes the file; every row is a
//! positional array in the order of the private `Raw*` tuples below.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

/// Attribute metadata the engine needs to combine modifiers.
#[derive(Debug, Clone, Copy)]
pub struct Attribute {
    pub default: f64,
    /// `false` means bonuses to this attribute suffer the stacking penalty.
    pub stackable: bool,
    pub high_is_good: bool,
    /// Another attribute of the same item that is this one's floor or ceiling.
    pub min_attribute: Option<i64>,
    pub max_attribute: Option<i64>,
}

/// Which items a modifier reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Item,
    Location,
    LocationGroup(i64),
    LocationSkill(i64),
    OwnerSkill(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    /// The item carrying the effect.
    Own,
    Ship,
    Character,
    /// The charge of a module, or the module of a charge.
    Other,
}

/// Dogma operators in the order the game applies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operator {
    PreAssign,
    PreMul,
    PreDiv,
    Add,
    Sub,
    PostMul,
    PostDiv,
    PostPercent,
    PostAssign,
}

impl Operator {
    fn from_code(code: i64) -> Option<Self> {
        Some(match code {
            -1 => Self::PreAssign,
            0 => Self::PreMul,
            1 => Self::PreDiv,
            2 => Self::Add,
            3 => Self::Sub,
            4 => Self::PostMul,
            5 => Self::PostDiv,
            6 => Self::PostPercent,
            7 => Self::PostAssign,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Modifier {
    pub reach: Reach,
    pub domain: Domain,
    pub operator: Operator,
    pub modified: i64,
    pub modifying: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Effect {
    pub category: i64,
    /// Booster side effects: they only happen by chance, so they start off.
    pub by_chance: bool,
    pub modifiers: Vec<Modifier>,
}

/// One "warfare buff" as published in `dbuffCollections`.
#[derive(Debug, Clone)]
pub struct Buff {
    pub lowest_wins: bool,
    pub operator: Operator,
    pub item: Vec<i64>,
    pub location: Vec<i64>,
    pub location_group: Vec<(i64, i64)>,
    pub location_skill: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, Default)]
pub struct TypeRow {
    pub type_id: i64,
    pub group_id: i64,
    pub category_id: i64,
    /// Sorted by attribute ID.
    pub attributes: Vec<(i64, f64)>,
    pub effects: Vec<i64>,
    pub required_skills: Vec<i64>,
}

impl TypeRow {
    pub fn attribute(&self, id: i64) -> Option<f64> {
        self.attributes
            .binary_search_by_key(&id, |a| a.0)
            .ok()
            .map(|i| self.attributes[i].1)
    }

    pub fn has_effect(&self, id: i64) -> bool {
        self.effects.contains(&id)
    }
}

#[derive(Debug, Default)]
pub struct Catalogue {
    pub build: i64,
    attributes: HashMap<i64, Attribute>,
    effects: HashMap<i64, Effect>,
    buffs: HashMap<i64, Buff>,
    types: HashMap<i64, TypeRow>,
    /// Every published skill, in type ID order.
    skills: Vec<i64>,
}

type RawAttribute = (i64, f64, u8, u8, i64, i64);
type RawEffect = (i64, i64, u8, Vec<(u8, u8, i64, i64, i64, i64)>);
type RawBuff = (
    i64,
    u8,
    i64,
    Vec<i64>,
    Vec<i64>,
    Vec<(i64, i64)>,
    Vec<(i64, i64)>,
);
type RawType = (i64, i64, i64, Vec<f64>, Vec<i64>);

#[derive(Deserialize)]
struct RawFile {
    build: i64,
    attributes: Vec<RawAttribute>,
    effects: Vec<RawEffect>,
    buffs: Vec<RawBuff>,
    types: Vec<RawType>,
}

const CATEGORY_SKILL: i64 = 16;
/// Required skill and required level.
const REQUIRED_SKILLS: [(i64, i64); 6] = [
    (182, 277),
    (183, 278),
    (184, 279),
    (1285, 1286),
    (1289, 1287),
    (1290, 1288),
];

impl Catalogue {
    /// The bundled catalogue, parsed once per process.
    pub fn bundled() -> &'static Self {
        static BUNDLED: OnceLock<Catalogue> = OnceLock::new();
        BUNDLED.get_or_init(|| {
            let catalogue = Self::from_json(include_str!("../../assets/sde/dogma_engine.json"))
                .expect("the bundled Dogma file is checked by a test");
            tracing::debug!(
                "[FITTING] ship engine data ready build={} types={}",
                catalogue.build,
                catalogue.types.len()
            );
            catalogue
        })
    }

    pub fn from_json(text: &str) -> serde_json::Result<Self> {
        let raw: RawFile = serde_json::from_str(text)?;
        let some = |id: i64| (id != 0).then_some(id);
        let attributes = raw
            .attributes
            .into_iter()
            .map(|(id, default, stackable, high, min, max)| {
                let row = Attribute {
                    default,
                    stackable: stackable != 0,
                    high_is_good: high != 0,
                    min_attribute: some(min),
                    max_attribute: some(max),
                };
                (id, row)
            })
            .collect();
        let effects = raw
            .effects
            .into_iter()
            .map(|(id, category, by_chance, rows)| {
                let modifiers = rows.into_iter().filter_map(modifier).collect();
                let effect = Effect {
                    category,
                    by_chance: by_chance != 0,
                    modifiers,
                };
                (id, effect)
            })
            .collect();
        let buffs = raw
            .buffs
            .into_iter()
            .filter_map(|(id, low, op, item, location, group, skill)| {
                let buff = Buff {
                    lowest_wins: low != 0,
                    operator: Operator::from_code(op)?,
                    item,
                    location,
                    location_group: group,
                    location_skill: skill,
                };
                Some((id, buff))
            })
            .collect();
        let types: HashMap<i64, TypeRow> = raw
            .types
            .into_iter()
            .map(|(type_id, group_id, category_id, flat, effects)| {
                let mut attributes: Vec<(i64, f64)> = flat
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| (p[0] as i64, p[1]))
                    .collect();
                attributes.sort_unstable_by_key(|a| a.0);
                let mut row = TypeRow {
                    type_id,
                    group_id,
                    category_id,
                    attributes,
                    effects,
                    required_skills: Vec::new(),
                };
                row.required_skills = REQUIRED_SKILLS
                    .iter()
                    // Level zero means the skill is not needed after all.
                    .filter(|(_, level)| row.attribute(*level) != Some(0.0))
                    .filter_map(|(skill, _)| row.attribute(*skill))
                    .map(|v| v as i64)
                    .filter(|v| *v > 0)
                    .collect();
                (type_id, row)
            })
            .collect();
        let mut skills: Vec<i64> = types
            .values()
            .filter(|t| t.category_id == CATEGORY_SKILL)
            .map(|t| t.type_id)
            .collect();
        skills.sort_unstable();
        Ok(Self {
            build: raw.build,
            attributes,
            effects,
            buffs,
            types,
            skills,
        })
    }

    pub fn attribute(&self, id: i64) -> Option<&Attribute> {
        self.attributes.get(&id)
    }

    pub fn effect(&self, id: i64) -> Option<&Effect> {
        self.effects.get(&id)
    }

    pub fn buff(&self, id: i64) -> Option<&Buff> {
        self.buffs.get(&id)
    }

    pub fn type_row(&self, id: i64) -> Option<&TypeRow> {
        self.types.get(&id)
    }

    pub fn skills(&self) -> &[i64] {
        &self.skills
    }
}

fn modifier(raw: (u8, u8, i64, i64, i64, i64)) -> Option<Modifier> {
    let (func, domain, operation, modified, modifying, filter) = raw;
    Some(Modifier {
        reach: match func {
            0 => Reach::Item,
            1 => Reach::Location,
            2 => Reach::LocationGroup(filter),
            3 => Reach::LocationSkill(filter),
            4 => Reach::OwnerSkill(filter),
            _ => return None,
        },
        domain: match domain {
            0 => Domain::Own,
            1 => Domain::Ship,
            2 => Domain::Character,
            3 => Domain::Other,
            _ => return None,
        },
        // Operation 9 only derives a skill's level from its points; the engine
        // is given levels directly.
        operator: Operator::from_code(operation)?,
        modified,
        modifying,
    })
}
