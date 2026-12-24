//! Session-scoped, explicit Industry quotes. Market selection is never an input.
use super::state::AppState;
use crate::{
    esi::endpoints::basket::{Book, BookIssue, MAX_TYPES},
    industry_dag::make_vs_buy::{
        basket::{Destination, Requirements, Snapshot},
        NPC_FACILITY_TAX_RATE,
    },
    pantry::indexer::StockKey,
    trade_calculator::{station_broker_percent, SaleFees},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hub {
    pub destination: Destination,
    pub system: &'static str,
    pub name: &'static str,
}

// The five trade regions supported by Market. Identifiers stay internal.
pub const HUBS: [Hub; 5] = [
    Hub {
        destination: Destination {
            region: 10000002,
            station: 60003760,
        },
        system: "Jita",
        name: "Jita IV-4 · Caldari Navy Assembly Plant",
    },
    Hub {
        destination: Destination {
            region: 10000043,
            station: 60008494,
        },
        system: "Amarr",
        name: "Amarr VIII · Emperor Family Academy",
    },
    Hub {
        destination: Destination {
            region: 10000032,
            station: 60011866,
        },
        system: "Dodixie",
        name: "Dodixie IX-20 · Federation Navy Assembly Plant",
    },
    Hub {
        destination: Destination {
            region: 10000042,
            station: 60005686,
        },
        system: "Hek",
        name: "Hek VIII-12 · Boundless Creation Factory",
    },
    Hub {
        destination: Destination {
            region: 10000030,
            station: 60004588,
        },
        system: "Rens",
        name: "Rens VI-8 · Brutor Tribe Treasury",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub hub: Hub,
    pub product: i64,
    pub quantity: i64,
    pub release: String,
    pub types: BTreeSet<i64>,
}

#[derive(Debug)]
pub(crate) struct Pending {
    pub ticket: Arc<()>,
    pub task: tokio::task::JoinHandle<()>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug)]
pub struct BasketState {
    pub open: bool,
    pub hub: Hub,
    pub selection: Option<Selection>,
    pub snapshot: Option<Arc<Snapshot>>,
    pub requested: bool,
    pub(crate) pending: Option<Pending>,
    pub error: Option<&'static str>,
    pub drill: Option<i64>,
    pub use_stock: bool,
    pub override_skills: bool,
    pub fees: SaleFees,
    /// The pilot typed a broker rate, so skills no longer set it.
    pub broker_entered: bool,
    /// Facility tax on the job value, in percent.
    pub facility_percent: String,
    /// Structure bonus that reduces the index part of a job fee, in
    /// percent.
    pub structure_bonus_percent: String,
    pub assumptions_at: Option<i64>,
    pub pilot_data_at: Option<i64>,
}

impl Default for BasketState {
    fn default() -> Self {
        Self {
            hub: HUBS[0],
            open: false,
            selection: None,
            snapshot: None,
            requested: false,
            pending: None,
            error: None,
            drill: None,
            use_stock: false,
            override_skills: false,
            fees: SaleFees::default(),
            broker_entered: false,
            // Every listed hub is an NPC station.
            facility_percent: format!("{}", NPC_FACILITY_TAX_RATE * 100.0),
            structure_bonus_percent: "0".into(),
            assumptions_at: None,
            pilot_data_at: None,
        }
    }
}

impl BasketState {
    pub(super) fn reset_pilot(&mut self) {
        self.use_stock = false;
        self.override_skills = false;
        self.fees.accounting_level = 0;
        self.fees.advanced_broker_relations = 0;
        self.fees.broker_percent = station_broker_percent(0);
        self.broker_entered = false;
        self.pilot_data_at = None;
    }

    pub fn loading(&self) -> bool {
        self.pending.is_some() || self.requested
    }

    pub fn select(&mut self, selection: Selection) {
        if self.selection.as_ref() == Some(&selection) {
            return;
        }
        self.hub = selection.hub;
        self.cancel();
        self.selection = Some(selection);
    }

    pub fn cancel(&mut self) {
        self.pending = None;
        self.requested = false;
        self.snapshot = None;
        self.selection = None;
        self.drill = None;
        self.error = None;
    }

    pub fn refresh(&mut self) {
        let Some(selection) = &self.selection else {
            return;
        };
        if self.loading() {
            return;
        }
        if selection.types.is_empty() || selection.types.len() > MAX_TYPES {
            self.error = Some("Choose a smaller basket · maximum 32 types");
            return;
        }
        self.requested = true;
        self.error = None;
        tracing::debug!(
            types = selection.types.len(),
            "[INDUSTRY] quote basket requested"
        );
    }

    pub(crate) fn finish(&mut self, ticket: &Arc<()>, snapshot: Snapshot) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(ticket, &p.ticket))
        {
            return;
        }
        self.pending = None;
        if snapshot.destination == self.hub.destination {
            self.snapshot = Some(Arc::new(snapshot));
            tracing::debug!("[INDUSTRY] published station basket");
        }
    }

    pub(crate) fn seed_demo(&mut self, fixture: &crate::demo::data::DemoMarketData, now: i64) {
        if fixture.region_id != self.hub.destination.region {
            return;
        }
        let book = Book {
            orders: fixture.public_orders.clone(),
            observed_at: now,
            expires_at: now + 300,
            pages: 1,
            expected: 1,
            issue: fixture.public_orders_truncated.then_some(BookIssue::Limit),
        };
        self.snapshot = Some(Arc::new(Snapshot {
            destination: self.hub.destination,
            books: BTreeMap::from([(fixture.selected_type_id, book)]),
        }));
    }
}

impl AppState {
    pub fn basket_fees(&self) -> SaleFees {
        let mut fees = self.basket.fees;
        if !self.basket.override_skills {
            let level = |id| {
                self.skills
                    .as_ready()
                    .and_then(|data| data.skills.skills.iter().find(|s| s.skill_id == id))
                    .map_or(0, |s| i64::from(s.active_skill_level))
            };
            fees.accounting_level = level(16622);
            fees.advanced_broker_relations = level(16597);
            if !self.basket.broker_entered {
                // Hubs are NPC stations. Standings can lower this further.
                fees.broker_percent = station_broker_percent(level(3446));
            }
        }
        fees
    }

    /// Explicitly opting into stock uses only free units belonging to this pilot
    /// at the destination. Neither a stale ledger nor an unresolved container
    /// may silently reduce a shopping quantity.
    pub fn basket_stock(&self, needs: &Requirements, now: i64) -> Option<BTreeMap<i64, i64>> {
        let mut free = BTreeMap::new();
        if !self.basket.use_stock {
            return Some(free);
        }
        let owner = self.active_character_id?;
        let pantry = self.pantry.as_ready()?;
        let ledger = self.station_ledger.as_ref()?;
        if pantry.step_up_character_ids.contains(&owner)
            || !(0..86_400).contains(&now.saturating_sub(*pantry.observed.get(&owner)?))
        {
            return None;
        }
        let station = self.basket.hub.destination.station;
        for &kind in needs.purchases.keys() {
            if pantry.station_stock.uncertain.contains(&(owner, kind)) {
                return None;
            }
            let key = StockKey {
                kind,
                owner,
                station,
            };
            let units = pantry.station_stock.units.get(&key).copied().unwrap_or(0);
            let mut reserved = 0i64;
            let mut floor = 0;
            for row in ledger {
                reserved = reserved.checked_add(row.claims.get(&key).copied().unwrap_or(0))?;
                if row.plan.pilot == owner && row.plan.destination == station {
                    floor = floor.max(*row.plan.protected.get(&kind).unwrap_or(&0));
                }
            }
            let available = units.checked_sub(floor)?.max(0).checked_sub(reserved)?;
            if available < 0 {
                return None;
            }
            free.insert(kind, available);
        }
        Some(free)
    }
}

/// Bids may cover this station from elsewhere in the selected region.
/// Resolve jump ranges over public gates only. Never use private shortcuts.
pub fn executable_orders(
    orders: &[crate::esi::models::RegionalOrder],
    hub: Hub,
    graph: Option<&crate::starmap::UniverseGraph>,
) -> Vec<crate::esi::models::RegionalOrder> {
    let origin = graph.and_then(|g| g.resolve_system(hub.system));
    let mut distance = None;
    orders
        .iter()
        .filter_map(|order| {
            if order.location_id == hub.destination.station {
                return Some(order.clone());
            }
            if !order.is_buy_order {
                return None;
            }
            let reachable = match order.range.as_str() {
                "region" => true,
                "solarsystem" => origin == Some(order.system_id),
                range => {
                    let limit = range.parse::<u8>().ok().filter(|v| (1..=40).contains(v))?;
                    let g = graph?;
                    let source = g.index_of(origin?)?;
                    let target = g.index_of(order.system_id)?;
                    let distances = distance.get_or_insert_with(|| {
                        let mut d = vec![u8::MAX; g.nodes().len()];
                        d[source as usize] = 0;
                        let mut q = std::collections::VecDeque::from([source]);
                        while let Some(i) = q.pop_front() {
                            let hops = d[i as usize];
                            if hops >= 40 {
                                continue;
                            }
                            for &next in g.gate_neighbors(i) {
                                if d[next as usize] == u8::MAX {
                                    d[next as usize] = hops + 1;
                                    q.push_back(next);
                                }
                            }
                        }
                        d
                    });
                    distances[target as usize] <= limit
                }
            };
            reachable.then(|| {
                // A normalized execution copy, never persisted as an order location.
                let mut copy = order.clone();
                copy.location_id = hub.destination.station;
                copy
            })
        })
        .collect()
}
