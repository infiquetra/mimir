//! The colony model and one event-stepped run over it.
//!
//! Goods move only along verified routes. Storage contents are the
//! observed snapshot; extractor yield after the snapshot is a model
//! (the yield curve the game client uses, with the default decay
//! and noise factors) and can be switched off to see what the
//! observed stock alone supports.

use super::{Intervention, Issue, IssueKind};
use crate::esi::models::{PlanetColonyDetail, PlanetPin};
use crate::names::planet_schematics::{
    colony_pin_role, commodity_volume_milli_m3, PlanetSchematic, PlanetSchematicsRef,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Default extractor decay and noise factors (dogma attributes
/// `ecuDecayFactor` and `ecuNoiseFactor`, read from ESI on
/// 2026-12-14).
const ECU_DECAY: f64 = 0.012;
const ECU_NOISE: f64 = 0.8;
/// The yield curve is sampled in fifteen-minute bars.
const ECU_BAR_SECS: f64 = 900.0;
/// A run stops after this many distinct event times. A colony of
/// thirty pins over a four-week span needs a few thousand.
const MAX_EVENT_TIMES: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Program {
    pub qty: i64,
    pub cycle: i64,
    pub install: i64,
    pub expiry: i64,
}

impl Program {
    /// Units extracted by cycle `index` (zero-based from install).
    pub(super) fn yield_at(&self, index: i64) -> i64 {
        let width = self.cycle as f64 / ECU_BAR_SECS;
        let t = (index as f64 + 0.5) * width;
        let qty = self.qty as f64;
        let decay = qty / (1.0 + t * ECU_DECAY);
        let phase = qty.powf(0.7);
        let wave =
            ((phase + t / 12.0).cos() + (phase / 2.0 + t / 5.0).cos() + (t / 2.0).cos()) / 3.0;
        let units = width * decay * (1.0 + ECU_NOISE * wave.max(0.0));
        if units.is_finite() && units > 0.0 {
            units.trunc() as i64
        } else {
            0
        }
    }

    /// End time of the first cycle that finishes after `at`, with
    /// its index, or `None` once the program has no cycle left.
    fn next_end(&self, at: i64) -> Option<(i64, i64)> {
        let done = if at >= self.install {
            (at - self.install) / self.cycle
        } else {
            0
        };
        self.end_of(done)
    }

    fn end_of(&self, index: i64) -> Option<(i64, i64)> {
        let end = self
            .install
            .checked_add(index.checked_add(1)?.checked_mul(self.cycle)?)?;
        (end <= self.expiry).then_some((end, index))
    }
}

#[derive(Debug)]
pub(super) enum Body<'a> {
    Extractor {
        product: i64,
        program: Option<Program>,
    },
    Factory {
        schematic: &'a PlanetSchematic,
        busy_until: Option<i64>,
        wired: bool,
    },
    Store {
        capacity: i64,
    },
    Inert,
}

#[derive(Debug)]
pub(super) struct Pin<'a> {
    pub id: i64,
    pub type_id: i64,
    pub body: Body<'a>,
    pub stock: BTreeMap<i64, i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Edge {
    pub from: usize,
    pub to: usize,
    pub commodity: i64,
}

#[derive(Debug)]
pub(super) struct Model<'a> {
    pub pins: Vec<Pin<'a>>,
    pub edges: Vec<Edge>,
    pub issues: Vec<Issue>,
    pub state_at: i64,
}

fn instant(value: Option<&str>) -> Option<i64> {
    crate::corporation::parse_esi_instant(value?)
}

fn body<'a>(
    pin: &PlanetPin,
    schematics: &'a PlanetSchematicsRef,
    state_at: i64,
    issues: &mut Vec<Issue>,
) -> Body<'a> {
    if let Some((details, product)) = pin.extractor_details.as_ref().and_then(|details| {
        let product = details.product_type_id.filter(|id| *id > 0)?;
        Some((details, product))
    }) {
        let program = (|| {
            let program = Program {
                qty: details.qty_per_cycle.filter(|v| *v > 0)?,
                cycle: details.cycle_time.filter(|v| *v > 0)?,
                install: instant(Some(&pin.install_time))?,
                expiry: instant(pin.expiry_time.as_deref())?,
            };
            (program.expiry > program.install).then_some(program)
        })();
        if program.is_none() {
            issues.push(Issue::new(
                IssueKind::ExtractorProgramUnknown,
                pin.type_id,
                product,
            ));
        }
        return Body::Extractor { product, program };
    }
    if let Some(id) = pin.schematic_id.filter(|id| *id > 0) {
        let Some(schematic) = schematics.schematic(id) else {
            issues.push(Issue::new(IssueKind::UnknownSchematic, pin.type_id, 0));
            return Body::Inert;
        };
        let busy_until = instant(pin.last_cycle_start.as_deref())
            .and_then(|start| start.checked_add(schematic.cycle_time))
            .filter(|end| *end > state_at);
        return Body::Factory {
            schematic,
            busy_until,
            wired: false,
        };
    }
    match colony_pin_role(pin.type_id).and_then(|role| role.storage_capacity_milli_m3()) {
        Some(capacity) => Body::Store { capacity },
        None => Body::Inert,
    }
}

impl<'a> Model<'a> {
    pub(super) fn build(
        detail: &PlanetColonyDetail,
        schematics: &'a PlanetSchematicsRef,
        state_at: i64,
    ) -> Self {
        let mut issues = Vec::new();
        let mut source: Vec<&PlanetPin> = detail.pins.iter().filter(|p| p.pin_id > 0).collect();
        source.sort_by_key(|p| p.pin_id);
        source.dedup_by_key(|p| p.pin_id);
        let mut pins: Vec<Pin<'a>> = source
            .iter()
            .map(|pin| {
                let body = body(pin, schematics, state_at, &mut issues);
                let mut stock = BTreeMap::new();
                for entry in &pin.contents {
                    let keep = match &body {
                        Body::Store { .. } => true,
                        Body::Factory { schematic, .. } => {
                            schematic.inputs.iter().any(|i| i.type_id == entry.type_id)
                        }
                        Body::Extractor { .. } | Body::Inert => false,
                    };
                    if keep && entry.type_id > 0 && entry.amount > 0 {
                        let held: &mut i64 = stock.entry(entry.type_id).or_default();
                        *held = held.saturating_add(entry.amount);
                    }
                }
                if let Body::Factory { schematic, .. } = &body {
                    // A factory holds at most one cycle of each input.
                    for input in &schematic.inputs {
                        if let Some(held) = stock.get_mut(&input.type_id) {
                            *held = (*held).min(input.quantity);
                        }
                    }
                }
                Pin {
                    id: pin.pin_id,
                    type_id: pin.type_id,
                    body,
                    stock,
                }
            })
            .collect();
        let index = |id: i64| pins.binary_search_by_key(&id, |p| p.id).ok();
        let links: HashSet<(i64, i64)> = detail
            .links
            .iter()
            .map(|l| {
                (
                    l.source_pin_id.min(l.destination_pin_id),
                    l.source_pin_id.max(l.destination_pin_id),
                )
            })
            .collect();
        let mut edges = BTreeSet::new();
        for route in &detail.routes {
            let ends = index(route.source_pin_id).zip(index(route.destination_pin_id));
            let commodity = route.content_type_id;
            let blame = ends.map_or(0, |(_, to)| pins[to].type_id);
            let hops = std::iter::once(route.source_pin_id)
                .chain(route.waypoints.iter().copied())
                .chain(std::iter::once(route.destination_pin_id))
                .collect::<Vec<_>>();
            let linked = hops
                .windows(2)
                .all(|hop| links.contains(&(hop[0].min(hop[1]), hop[0].max(hop[1]))));
            let Some((from, to)) = ends.filter(|_| commodity > 0 && linked) else {
                issues.push(Issue::new(
                    IssueKind::UnverifiedRoute,
                    blame,
                    commodity.max(0),
                ));
                continue;
            };
            let carries = match &pins[from].body {
                Body::Extractor { product, .. } => *product == commodity,
                Body::Factory { schematic, .. } => schematic.output.type_id == commodity,
                Body::Store { .. } => !matches!(pins[to].body, Body::Store { .. }),
                Body::Inert => false,
            };
            let accepts = match &pins[to].body {
                Body::Factory { schematic, .. } => {
                    schematic.inputs.iter().any(|i| i.type_id == commodity)
                }
                Body::Store { .. } => true,
                Body::Extractor { .. } | Body::Inert => false,
            };
            if carries && accepts {
                edges.insert(Edge {
                    from,
                    to,
                    commodity,
                });
            } else {
                issues.push(Issue::new(
                    IssueKind::UnsupportedRoute,
                    pins[to].type_id,
                    commodity,
                ));
            }
        }
        let edges: Vec<Edge> = edges.into_iter().collect();
        for (at, pin) in pins.iter_mut().enumerate() {
            let type_id = pin.type_id;
            let routed_out = edges.iter().any(|e| e.from == at);
            match &mut pin.body {
                Body::Factory {
                    schematic, wired, ..
                } => {
                    let mut complete = true;
                    for input in &schematic.inputs {
                        if !edges
                            .iter()
                            .any(|e| e.to == at && e.commodity == input.type_id)
                        {
                            issues.push(Issue::new(
                                IssueKind::NoInputRoute,
                                type_id,
                                input.type_id,
                            ));
                            complete = false;
                        }
                    }
                    if !routed_out {
                        issues.push(Issue::new(
                            IssueKind::NoOutputRoute,
                            type_id,
                            schematic.output.type_id,
                        ));
                        complete = false;
                    }
                    *wired = complete;
                }
                Body::Extractor {
                    product,
                    program: Some(_),
                } if !routed_out => {
                    issues.push(Issue::new(IssueKind::NoOutputRoute, type_id, *product));
                }
                _ => {}
            }
        }
        for pin in &pins {
            if matches!(pin.body, Body::Store { .. }) {
                for commodity in pin.stock.keys() {
                    if commodity_volume_milli_m3(*commodity).is_none() {
                        issues.push(Issue::new(
                            IssueKind::UnknownVolume,
                            pin.type_id,
                            *commodity,
                        ));
                    }
                }
            }
        }
        for edge in &edges {
            if matches!(pins[edge.to].body, Body::Store { .. })
                && commodity_volume_milli_m3(edge.commodity).is_none()
            {
                issues.push(Issue::new(
                    IssueKind::UnknownVolume,
                    pins[edge.to].type_id,
                    edge.commodity,
                ));
            }
        }
        issues.sort();
        issues.dedup();
        Self {
            pins,
            edges,
            issues,
            state_at,
        }
    }

    pub(super) fn index(&self, pin_id: i64) -> Option<usize> {
        self.pins.binary_search_by_key(&pin_id, |p| p.id).ok()
    }

    pub(super) fn wired_factory(&self, at: usize) -> Option<&'a PlanetSchematic> {
        match &self.pins[at].body {
            Body::Factory {
                schematic,
                wired: true,
                ..
            } => Some(schematic),
            _ => None,
        }
    }

    /// Wired factories in ascending pin order.
    pub(super) fn factories(&self) -> Vec<usize> {
        (0..self.pins.len())
            .filter(|&at| self.wired_factory(at).is_some())
            .collect()
    }

    pub(super) fn has_extraction(&self) -> bool {
        self.pins.iter().any(|pin| {
            matches!(
                pin.body,
                Body::Extractor {
                    program: Some(_),
                    ..
                }
            )
        })
    }

    /// Factories that draw one commodity from the same source as
    /// another factory. The game's order of service between them
    /// cannot be read from ESI.
    pub(super) fn contended(&self) -> Vec<usize> {
        let mut shared = BTreeSet::new();
        for a in &self.edges {
            if self.wired_factory(a.to).is_none() {
                continue;
            }
            if self.edges.iter().any(|b| {
                b.from == a.from
                    && b.commodity == a.commodity
                    && b.to != a.to
                    && self.wired_factory(b.to).is_some()
            }) {
                shared.insert(a.to);
            }
        }
        shared.into_iter().collect()
    }

    /// Wired factories upstream of `factory`, nearest first.
    pub(super) fn ancestors(&self, factory: usize) -> Vec<usize> {
        let mut seen = BTreeSet::from([factory]);
        let mut queue = std::collections::VecDeque::from([factory]);
        let mut found = Vec::new();
        while let Some(at) = queue.pop_front() {
            for edge in self.edges.iter().filter(|e| e.to == at) {
                if seen.insert(edge.from) {
                    if self.wired_factory(edge.from).is_some() {
                        found.push(edge.from);
                    }
                    queue.push_back(edge.from);
                }
            }
        }
        found
    }

    /// The first storage pin routed into `factory` for `commodity`.
    pub(super) fn store_feeding(&self, factory: usize, commodity: i64) -> Option<usize> {
        self.edges
            .iter()
            .find(|e| {
                e.to == factory
                    && e.commodity == commodity
                    && matches!(self.pins[e.from].body, Body::Store { .. })
            })
            .map(|e| e.from)
    }
}

/// First event per pin from one run: `(time, commodity)`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Outcome {
    pub starved: BTreeMap<usize, (i64, i64)>,
    pub overflow: BTreeMap<usize, (i64, i64)>,
    /// Cycles each factory started from the watch time until it
    /// first starved (or the horizon).
    pub cycles: BTreeMap<usize, u32>,
    /// Units actually moved by each intervention, in input order.
    pub moved: Vec<i64>,
}

pub(super) struct Plan<'p> {
    /// Factories in order of service, first served first.
    pub rank: &'p [usize],
    pub extraction: bool,
    pub watch_from: i64,
    pub horizon_end: i64,
    pub interventions: &'p [Intervention],
}

struct Run<'m, 'a, 'p> {
    model: &'m Model<'a>,
    plan: &'p Plan<'p>,
    stock: Vec<BTreeMap<i64, i64>>,
    busy: Vec<Option<i64>>,
    idle_since: Vec<Option<i64>>,
    next_cycle: Vec<Option<(i64, i64)>>,
    times: BTreeSet<i64>,
    out: Outcome,
}

fn used_volume(stock: &BTreeMap<i64, i64>) -> i64 {
    stock.iter().fold(0_i64, |sum, (commodity, units)| {
        sum.saturating_add(units.saturating_mul(commodity_volume_milli_m3(*commodity).unwrap_or(0)))
    })
}

impl Run<'_, '_, '_> {
    fn held(&self, at: usize, commodity: i64) -> i64 {
        self.stock[at].get(&commodity).copied().unwrap_or(0)
    }

    fn add(&mut self, at: usize, commodity: i64, units: i64) {
        if units > 0 {
            *self.stock[at].entry(commodity).or_default() += units;
        }
    }

    fn take(&mut self, at: usize, commodity: i64, units: i64) {
        if units <= 0 {
            return;
        }
        if let Some(held) = self.stock[at].get_mut(&commodity) {
            *held -= units.min(*held);
            if *held == 0 {
                self.stock[at].remove(&commodity);
            }
        }
    }

    /// Units of `commodity` that still fit in `at`.
    fn room(&self, at: usize, commodity: i64) -> i64 {
        match &self.model.pins[at].body {
            Body::Store { capacity } => match commodity_volume_milli_m3(commodity) {
                Some(volume) if volume > 0 => {
                    (capacity - used_volume(&self.stock[at])).max(0) / volume
                }
                _ => i64::MAX,
            },
            Body::Factory {
                schematic,
                wired: true,
                ..
            } => schematic
                .inputs
                .iter()
                .find(|i| i.type_id == commodity)
                .map_or(0, |i| (i.quantity - self.held(at, commodity)).max(0)),
            _ => 0,
        }
    }

    /// Send a finished cycle's product along the producer's routes:
    /// factories first in order of service, then storage. Whatever
    /// fits nowhere is lost.
    fn deliver(&mut self, from: usize, commodity: i64, units: i64, now: i64) {
        let mut left = units;
        let model = self.model;
        let routed = |to: usize| {
            model
                .edges
                .iter()
                .any(|e| e.from == from && e.to == to && e.commodity == commodity)
        };
        for &factory in self.plan.rank {
            if left > 0 && routed(factory) {
                let moved = left.min(self.room(factory, commodity));
                self.add(factory, commodity, moved);
                left -= moved;
            }
        }
        let mut full = None;
        for store in 0..model.pins.len() {
            if matches!(model.pins[store].body, Body::Store { .. }) && routed(store) {
                let moved = left.min(self.room(store, commodity));
                self.add(store, commodity, moved);
                left -= moved;
                if left > 0 {
                    full.get_or_insert(store);
                }
            }
        }
        if let Some(store) = full.filter(|_| left > 0 && now >= self.plan.watch_from) {
            self.out.overflow.entry(store).or_insert((now, commodity));
        }
    }

    /// Move stock from storage into factory input buffers and start
    /// every factory that holds a full set, until nothing changes.
    fn settle(&mut self, now: i64) {
        let model = self.model;
        loop {
            let mut changed = false;
            for &factory in self.plan.rank {
                let Some(schematic) = model.wired_factory(factory) else {
                    continue;
                };
                for input in &schematic.inputs {
                    for edge in model.edges.iter().filter(|e| {
                        e.to == factory
                            && e.commodity == input.type_id
                            && matches!(model.pins[e.from].body, Body::Store { .. })
                    }) {
                        let moved = self
                            .room(factory, input.type_id)
                            .min(self.held(edge.from, input.type_id));
                        if moved > 0 {
                            self.take(edge.from, input.type_id, moved);
                            self.add(factory, input.type_id, moved);
                            changed = true;
                        }
                    }
                }
            }
            for &factory in self.plan.rank {
                let Some(schematic) = model.wired_factory(factory) else {
                    continue;
                };
                if self.busy[factory].is_some()
                    || schematic
                        .inputs
                        .iter()
                        .any(|i| self.held(factory, i.type_id) < i.quantity)
                {
                    continue;
                }
                self.stock[factory].clear();
                let end = now.saturating_add(schematic.cycle_time);
                self.busy[factory] = Some(end);
                self.idle_since[factory] = None;
                self.times.insert(end);
                if now >= self.plan.watch_from && !self.out.starved.contains_key(&factory) {
                    *self.out.cycles.entry(factory).or_default() += 1;
                }
                changed = true;
            }
            if !changed {
                break;
            }
        }
    }

    fn step(&mut self, now: i64) {
        let model = self.model;
        for (slot, change) in self.plan.interventions.iter().enumerate() {
            if change.at.max(model.state_at) != now {
                continue;
            }
            let Some(at) = model
                .index(change.pin_id)
                .filter(|&at| matches!(model.pins[at].body, Body::Store { .. }))
            else {
                continue;
            };
            let moved = if change.units >= 0 {
                let moved = change.units.min(self.room(at, change.commodity));
                self.add(at, change.commodity, moved);
                moved
            } else {
                let moved = change
                    .units
                    .saturating_neg()
                    .min(self.held(at, change.commodity));
                self.take(at, change.commodity, moved);
                -moved
            };
            self.out.moved[slot] = moved;
        }
        for at in 0..model.pins.len() {
            let Body::Extractor {
                product,
                program: Some(program),
            } = &model.pins[at].body
            else {
                continue;
            };
            let Some((end, index)) = self.next_cycle[at].filter(|(end, _)| *end == now) else {
                continue;
            };
            debug_assert_eq!(end, now);
            if self.plan.extraction {
                self.deliver(at, *product, program.yield_at(index), now);
            }
            self.next_cycle[at] = program.end_of(index + 1);
            if let Some((next, _)) = self.next_cycle[at] {
                self.times.insert(next);
            }
        }
        for at in 0..model.pins.len() {
            if self.busy[at] != Some(now) {
                continue;
            }
            self.busy[at] = None;
            if let Some(schematic) = model.wired_factory(at) {
                self.deliver(at, schematic.output.type_id, schematic.output.quantity, now);
            }
        }
        self.settle(now);
        for &factory in self.plan.rank {
            let Some(schematic) = model.wired_factory(factory) else {
                continue;
            };
            if self.busy[factory].is_some() {
                continue;
            }
            let since = *self.idle_since[factory].get_or_insert(now);
            if now >= self.plan.watch_from {
                let missing = schematic
                    .inputs
                    .iter()
                    .find(|i| self.held(factory, i.type_id) < i.quantity)
                    .map_or(0, |i| i.type_id);
                self.out.starved.entry(factory).or_insert((since, missing));
            }
        }
    }
}

pub(super) fn run(model: &Model<'_>, plan: &Plan<'_>) -> Outcome {
    let pins = model.pins.len();
    let mut run = Run {
        model,
        plan,
        stock: model.pins.iter().map(|p| p.stock.clone()).collect(),
        busy: vec![None; pins],
        idle_since: vec![None; pins],
        next_cycle: vec![None; pins],
        times: BTreeSet::from([model.state_at]),
        out: Outcome {
            moved: vec![0; plan.interventions.len()],
            ..Default::default()
        },
    };
    for (at, pin) in model.pins.iter().enumerate() {
        match &pin.body {
            Body::Extractor {
                program: Some(program),
                ..
            } => {
                run.next_cycle[at] = program.next_end(model.state_at);
                if let Some((end, _)) = run.next_cycle[at] {
                    run.times.insert(end);
                }
            }
            Body::Factory {
                busy_until: Some(end),
                wired: true,
                ..
            } => {
                run.busy[at] = Some(*end);
                run.times.insert(*end);
            }
            _ => {}
        }
    }
    if plan.watch_from > model.state_at {
        run.times.insert(plan.watch_from);
    }
    for change in plan.interventions {
        run.times.insert(change.at.max(model.state_at));
    }
    let mut steps = 0_usize;
    while let Some(now) = run.times.pop_first() {
        if now > plan.horizon_end || steps >= MAX_EVENT_TIMES {
            break;
        }
        steps += 1;
        run.step(now);
    }
    for factory in model.factories() {
        run.out.cycles.entry(factory).or_default();
    }
    run.out
}
