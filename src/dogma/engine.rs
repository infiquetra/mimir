//! Attribute evaluation: every item of a fit, every modifier that reaches it,
//! and the game's fixed operator order with its stacking penalty.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use super::attr;
use super::catalogue::{Catalogue, Domain, Operator, Reach, TypeRow};
use super::effects;
use super::{Fit, State};

/// Index into [`Sheet::items`].
pub type ItemId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Ship,
    Character,
    Skill,
    /// Implants and boosters: located in the character.
    Implant,
    Mode,
    Module,
    Charge,
    Drone,
    Fighter,
}

#[derive(Debug, Clone)]
pub struct Item<'a> {
    pub row: &'a TypeRow,
    pub role: Role,
    pub state: State,
    /// Charge of a module, or module of a charge.
    pub other: Option<ItemId>,
    pub skill_level: f64,
    /// Values of a rolled module that replace the published ones.
    pub rolled: Vec<(i64, f64)>,
}

/// Where a modifier's operand comes from.
#[derive(Debug, Clone, Copy)]
pub enum Operand {
    Attribute(ItemId, i64),
    Constant(f64),
    /// Propulsion: percent speed gain from thrust over the ship's mass.
    Thrust(ItemId),
}

#[derive(Debug, Clone, Copy)]
pub struct Applied {
    pub operator: Operator,
    pub operand: Operand,
    /// Bonuses from hulls, charges, skills, implants and subsystems never
    /// suffer the stacking penalty.
    pub penalised: bool,
}

/// One fully wired fit. Values are computed on demand and remembered.
pub struct Sheet<'a> {
    pub catalogue: &'a Catalogue,
    pub items: Vec<Item<'a>>,
    pub modules: Vec<ItemId>,
    pub drones: Vec<ItemId>,
    pub fighters: Vec<ItemId>,
    /// Settled resonances of running reactive hardeners.
    pub adapted: HashMap<ItemId, [f64; 4]>,
    security_status: f64,
    modifiers: HashMap<(ItemId, i64), Vec<Applied>>,
    values: RefCell<HashMap<(ItemId, i64), Option<f64>>>,
    depth: Cell<u32>,
}

pub const SHIP: ItemId = 0;
pub const CHARACTER: ItemId = 1;

impl<'a> Sheet<'a> {
    /// `None` when the hull is not in the catalogue.
    pub fn new(fit: &Fit, catalogue: &'a Catalogue) -> Option<Self> {
        let ship = catalogue.type_row(fit.ship)?;
        let character = catalogue.type_row(attr::TYPE_CHARACTER)?;
        let mut sheet = Self {
            catalogue,
            items: Vec::with_capacity(catalogue.skills().len() + 64),
            modules: Vec::new(),
            drones: Vec::new(),
            fighters: Vec::new(),
            adapted: HashMap::new(),
            security_status: fit.security_status,
            modifiers: HashMap::new(),
            values: RefCell::new(HashMap::new()),
            depth: Cell::new(0),
        };
        sheet.push(ship, Role::Ship, State::Active);
        sheet.push(character, Role::Character, State::Active);
        if let Some(row) = fit.mode.and_then(|id| catalogue.type_row(id)) {
            sheet.push(row, Role::Mode, State::Active);
        }
        for module in &fit.modules {
            let Some(row) = catalogue.type_row(module.type_id) else {
                continue;
            };
            let id = sheet.push(row, Role::Module, module.state);
            sheet.items[id].rolled.clone_from(&module.rolled);
            sheet.modules.push(id);
            if let Some(charge) = module.charge.and_then(|c| catalogue.type_row(c)) {
                let charge = sheet.push(charge, Role::Charge, module.state);
                sheet.items[charge].other = Some(id);
                sheet.items[id].other = Some(charge);
            }
        }
        for drone in &fit.drones {
            if let Some(row) = catalogue.type_row(drone.type_id) {
                let id = sheet.push(row, Role::Drone, State::Active);
                sheet.drones.push(id);
            }
        }
        for fighter in &fit.fighters {
            if let Some(row) = catalogue.type_row(fighter.type_id) {
                let state = if fighter.active {
                    State::Active
                } else {
                    State::Online
                };
                let id = sheet.push(row, Role::Fighter, state);
                sheet.fighters.push(id);
            }
        }
        for id in fit.implants.iter().chain(&fit.boosters) {
            if let Some(row) = catalogue.type_row(*id) {
                sheet.push(row, Role::Implant, State::Active);
            }
        }
        for id in catalogue.skills() {
            let row = catalogue.type_row(*id).expect("skills come from the types");
            let item = sheet.push(row, Role::Skill, State::Active);
            sheet.items[item].skill_level = f64::from(fit.skills.level(*id));
        }
        sheet.wire();
        effects::wire(&mut sheet);
        Some(sheet)
    }

    fn push(&mut self, row: &'a TypeRow, role: Role, state: State) -> ItemId {
        self.items.push(Item {
            row,
            role,
            state,
            other: None,
            skill_level: 0.0,
            rolled: Vec::new(),
        });
        self.items.len() - 1
    }

    /// Wire every published modifier of every running effect.
    fn wire(&mut self) {
        let catalogue = self.catalogue;
        for source in 0..self.items.len() {
            let row = self.items[source].row;
            for effect_id in &row.effects {
                let Some(effect) = catalogue.effect(*effect_id) else {
                    continue;
                };
                if effect.by_chance
                    || *effect_id == effects::RETIRED_SMUGGLING_SET
                    || !(self.runs(source, effect.category)
                        || effects::OFFLINE_DRAWBACKS.contains(effect_id))
                {
                    continue;
                }
                for m in &effect.modifiers {
                    let applied = Applied {
                        operator: m.operator,
                        operand: Operand::Attribute(source, m.modifying),
                        penalised: self.source_is_penalised(source)
                            && !effects::never_penalised(*effect_id, m.modified),
                    };
                    self.apply(source, m.domain, m.reach, m.modified, applied);
                }
            }
        }
    }

    pub fn source_is_penalised(&self, source: ItemId) -> bool {
        !matches!(
            self.items[source].row.category_id,
            attr::CATEGORY_SHIP
                | attr::CATEGORY_CHARGE
                | attr::CATEGORY_SKILL
                | attr::CATEGORY_IMPLANT
                | attr::CATEGORY_SUBSYSTEM
        )
    }

    fn runs(&self, item: ItemId, effect_category: i64) -> bool {
        let Item { role, state, .. } = self.items[item];
        match effect_category {
            // An offline module does nothing but keep its drawbacks, and its
            // charge changes nothing.
            0 => state > State::Offline || !matches!(role, Role::Module | Role::Charge),
            4 => state >= State::Online,
            1..=3 => state >= State::Active,
            5 => state == State::Overloaded,
            _ => false,
        }
    }

    pub fn apply(
        &mut self,
        source: ItemId,
        domain: Domain,
        reach: Reach,
        attribute: i64,
        applied: Applied,
    ) {
        if reach == Reach::Item {
            let target = match domain {
                Domain::Own => Some(source),
                Domain::Ship => Some(SHIP),
                Domain::Character => Some(CHARACTER),
                Domain::Other => self.items[source].other,
            };
            if let Some(target) = target {
                self.push_modifier(target, attribute, applied);
            }
            return;
        }
        for target in 0..self.items.len() {
            let item = &self.items[target];
            let located = match (reach, domain) {
                // Owner modifiers follow the pilot out into space: drones,
                // fighters and missiles, not the modules that stay aboard.
                (Reach::OwnerSkill(_), _) => {
                    matches!(item.role, Role::Drone | Role::Fighter | Role::Charge)
                }
                (_, Domain::Ship) => {
                    matches!(item.role, Role::Module | Role::Charge | Role::Mode)
                }
                (_, Domain::Character) => matches!(item.role, Role::Implant | Role::Skill),
                (_, Domain::Other) => self.items[source].other == Some(target),
                (_, Domain::Own) => target == source,
            };
            let matches = match reach {
                Reach::LocationGroup(group) => item.row.group_id == group,
                Reach::LocationSkill(skill) | Reach::OwnerSkill(skill) => {
                    item.row.required_skills.contains(&skill)
                }
                Reach::Location | Reach::Item => true,
            };
            if located && matches {
                self.push_modifier(target, attribute, applied);
            }
        }
    }

    pub fn push_modifier(&mut self, target: ItemId, attribute: i64, applied: Applied) {
        self.modifiers
            .entry((target, attribute))
            .or_default()
            .push(applied);
    }

    /// Forget computed values after wiring more modifiers.
    pub fn reset(&mut self) {
        self.values.get_mut().clear();
    }

    /// The modified value, or the attribute's default when the item lacks it.
    pub fn value(&self, item: ItemId, attribute: i64) -> f64 {
        self.get(item, attribute).unwrap_or_else(|| {
            self.catalogue
                .attribute(attribute)
                .map_or(0.0, |a| a.default)
        })
    }

    /// The modified value, or `None` when the item neither has the attribute
    /// nor receives a modifier for it.
    pub fn get(&self, item: ItemId, attribute: i64) -> Option<f64> {
        if let Some(known) = self.values.borrow().get(&(item, attribute)) {
            return *known;
        }
        let base = self.base(item, attribute);
        // Published data has no long chains. A cycle would be a data error, so
        // it falls back to the unmodified value instead of recursing forever.
        if self.depth.get() > 32 {
            return base;
        }
        self.depth.set(self.depth.get() + 1);
        let value = self.compute(item, attribute, base);
        self.depth.set(self.depth.get() - 1);
        self.values.borrow_mut().insert((item, attribute), value);
        value
    }

    pub fn base(&self, item: ItemId, attribute: i64) -> Option<f64> {
        let item = &self.items[item];
        if attribute == attr::SKILL_LEVEL && item.role == Role::Skill {
            return Some(item.skill_level);
        }
        if attribute == attr::PILOT_SECURITY_STATUS && item.role == Role::Ship {
            return Some(self.security_status);
        }
        item.rolled
            .iter()
            .find(|r| r.0 == attribute)
            .map(|r| r.1)
            .or_else(|| item.row.attribute(attribute))
    }

    fn operand(&self, operand: Operand) -> Option<f64> {
        match operand {
            Operand::Attribute(item, attribute) => self.get(item, attribute),
            Operand::Constant(value) => Some(value),
            Operand::Thrust(module) => {
                let mass = self.value(SHIP, attr::MASS);
                (mass > 0.0).then(|| {
                    self.value(module, attr::SPEED_FACTOR)
                        * self.value(module, attr::SPEED_BOOST_FACTOR)
                        / mass
                })
            }
        }
    }

    fn compute(&self, item: ItemId, attribute: i64, base: Option<f64>) -> Option<f64> {
        let modifiers = self.modifiers.get(&(item, attribute));
        let meta = self.catalogue.attribute(attribute);
        let (Some(meta), Some(modifiers)) = (meta, modifiers) else {
            return base.map(|v| self.finish(item, attribute, v));
        };
        let mut value = base.unwrap_or(meta.default);
        let mut rows: Vec<(Operator, bool, f64)> = modifiers
            .iter()
            .filter_map(|m| Some((m.operator, m.penalised, self.operand(m.operand)?)))
            .collect();
        rows.sort_by_key(|r| r.0);
        for group in rows.chunk_by(|a, b| a.0 == b.0) {
            match group[0].0 {
                Operator::PreAssign | Operator::PostAssign => {
                    let values = group.iter().map(|r| r.2);
                    value = if meta.high_is_good {
                        values.fold(f64::MIN, f64::max)
                    } else {
                        values.fold(f64::MAX, f64::min)
                    };
                }
                Operator::Add => value += group.iter().map(|r| r.2).sum::<f64>(),
                Operator::Sub => value -= group.iter().map(|r| r.2).sum::<f64>(),
                operator => value *= product(operator, meta.stackable, group),
            }
        }
        Some(self.finish(item, attribute, value))
    }

    /// A ceiling or floor from the item itself or the published default. A
    /// zero default means "no limit published", unless the attribute is the
    /// published constant zero.
    fn limit(&self, item: ItemId, attribute: i64) -> Option<f64> {
        self.get(item, attribute).or_else(|| {
            let default = self.catalogue.attribute(attribute)?.default;
            (default != 0.0 || attribute == attr::CONSTANT_ZERO).then_some(default)
        })
    }

    /// Published floors and ceilings, and the game's two-decimal fitting costs.
    fn finish(&self, item: ItemId, attribute: i64, mut value: f64) -> f64 {
        if let Some(meta) = self.catalogue.attribute(attribute) {
            if let Some(cap) = meta.max_attribute.and_then(|a| self.limit(item, a)) {
                value = value.min(cap);
            }
            if let Some(floor) = meta.min_attribute.and_then(|a| self.limit(item, a)) {
                value = value.max(floor);
            }
        }
        if matches!(
            attribute,
            attr::CPU | attr::POWER | attr::CPU_OUTPUT | attr::POWER_OUTPUT
        ) {
            value = round_decimals(value, 2);
        }
        value
    }
}

fn product(operator: Operator, stackable: bool, rows: &[(Operator, bool, f64)]) -> f64 {
    let mut total = 1.0;
    let (mut gains, mut losses) = (Vec::new(), Vec::new());
    for (_, penalised, operand) in rows {
        let factor = match operator {
            Operator::PreDiv | Operator::PostDiv if *operand == 0.0 => continue,
            Operator::PreDiv | Operator::PostDiv => 1.0 / operand,
            Operator::PostPercent => 1.0 + operand / 100.0,
            _ => *operand,
        };
        if stackable || !penalised {
            total *= factor;
        } else if factor > 1.0 {
            gains.push(factor);
        } else if factor < 1.0 {
            losses.push(factor);
        }
    }
    gains.sort_by(|a, b| b.total_cmp(a));
    losses.sort_by(f64::total_cmp);
    total * stacked(&gains) * stacked(&losses)
}

/// The published stacking penalty: the n-th strongest bonus counts for
/// `exp(-(n / 2.67)^2)` of its size, strongest first.
fn stacked(factors: &[f64]) -> f64 {
    factors
        .iter()
        .enumerate()
        .map(|(n, f)| 1.0 + (f - 1.0) * stacking_penalty(n))
        .product()
}

pub fn stacking_penalty(position: usize) -> f64 {
    let x = position as f64 / 2.67;
    (-x * x).exp()
}

/// Round to a number of decimals the way the stored number really falls:
/// 6.345 is held as 6.34499… and goes down, though `6.345 * 100` is 634.5.
pub(crate) fn round_decimals(value: f64, decimals: usize) -> f64 {
    let scale = 10f64.powi(decimals as i32);
    let scaled = value * scale;
    if (scaled.fract().abs() - 0.5).abs() < 1e-6 {
        return format!("{value:.decimals$}").parse().unwrap_or(value);
    }
    scaled.round() / scale
}
