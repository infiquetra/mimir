//! Reads what today's plan needs, on the pilot's request only: every linked
//! pilot, then the market items that matter to them. Nothing is written,
//! and nothing is sent to the game.
use super::MimirApp;
use crate::{
    app::{
        basket::{executable_orders, Hub},
        daily_plan::{
            compose, item_read, wanted, History, ItemRead, Pending, PilotRead, Progress, Readings,
            Ready, Settings, USUAL_INDEX,
        },
    },
    demo::daily_plan::readings as demo_readings,
    error::AppResult,
    esi::{endpoints, models::MarketHistoryEntry, EsiClient},
    names::{industry_ref::IndustryRef, FittingTypes},
    starmap::UniverseGraph,
};
use chrono::{DateTime, NaiveDate, Utc};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::{
    sync::{oneshot::error::TryRecvError, Semaphore},
    time::Instant,
};

/// Market lookups in flight at once.
const LOOKUPS: usize = 8;
/// ESI allows about 300 history requests a minute, so they are spread out.
const HISTORY_PACE: Duration = Duration::from_millis(220);
const ORDERS_PACE: Duration = Duration::from_millis(50);
/// After this many failed lookups the market is left alone.
const GIVE_UP: usize = 25;

/// Lets one request start per `gap`, however many wait.
struct Pace {
    gap: Duration,
    next: tokio::sync::Mutex<Instant>,
}

impl Pace {
    fn new(gap: Duration) -> Arc<Self> {
        Arc::new(Self {
            gap,
            next: tokio::sync::Mutex::new(Instant::now()),
        })
    }

    async fn turn(&self) {
        let at = {
            let mut next = self.next.lock().await;
            let at = (*next).max(Instant::now());
            *next = at + self.gap;
            at
        };
        tokio::time::sleep_until(at).await;
    }
}

/// Trade history changes once a day, soon after 11:05 UTC.
fn history_day(now: DateTime<Utc>) -> NaiveDate {
    (now - chrono::Duration::minutes(11 * 60 + 15)).date_naive()
}

/// One item's history, asked for once a day.
async fn history_of(
    esi: &EsiClient,
    kept: &History,
    pace: &Pace,
    key: (i64, i64),
    day: NaiveDate,
) -> Option<Arc<Vec<MarketHistoryEntry>>> {
    if let Some((at, rows)) = kept.lock().ok()?.get(&key) {
        if *at == day {
            return Some(rows.clone());
        }
    }
    pace.turn().await;
    let rows = Arc::new(
        endpoints::get_market_history(esi, key.0, key.1)
            .await
            .ok()?,
    );
    kept.lock().ok()?.insert(key, (day, rows.clone()));
    Some(rows)
}

/// Gate jumps between two hubs, over public gates only.
fn jumps(graph: &UniverseGraph, from: Hub, to: Hub) -> Option<u32> {
    let index = |hub: Hub| graph.index_of(graph.resolve_system(hub.system)?);
    let (start, goal) = (index(from)?, index(to)?);
    let mut seen = HashSet::from([start]);
    let mut queue = VecDeque::from([(start, 0)]);
    while let Some((at, hops)) = queue.pop_front() {
        if at == goal {
            return Some(hops);
        }
        for &next in graph.gate_neighbors(at) {
            if seen.insert(next) {
                queue.push_back((next, hops + 1));
            }
        }
    }
    None
}

/// Keep what arrived; a refused part is reported to the pilot by the plan.
fn part<T>(result: AppResult<T>, what: &str) -> Option<T> {
    result
        .map_err(|_| tracing::warn!("[MARKET] daily plan could not read {what}"))
        .ok()
}

async fn read_pilot(esi: &EsiClient, id: i64, name: String) -> PilotRead {
    let (skills, cash, orders, blueprints, jobs, assets, bought) = tokio::join!(
        endpoints::get_skills(esi, id),
        endpoints::get_wallet_balance(esi, id),
        endpoints::get_character_orders(esi, id),
        endpoints::get_character_blueprints(esi, id),
        endpoints::get_character_industry_jobs(esi, id),
        endpoints::get_assets(esi, id),
        endpoints::get_wallet_transactions(esi, id),
    );
    PilotRead {
        id,
        name,
        skills: part(skills, "skills"),
        cash: part(cash, "a wallet"),
        orders: part(orders, "orders").map(|r| r.0),
        blueprints: part(blueprints, "blueprints").map(|r| r.0),
        jobs: part(jobs, "jobs").map(|r| r.0),
        assets: part(assets, "assets"),
        bought: part(bought, "transactions"),
    }
}

/// Everything a market walk shares between its lookups.
#[derive(Clone)]
struct Walk {
    esi: Arc<EsiClient>,
    graph: Option<Arc<UniverseGraph>>,
    /// The pilots' own orders, which are not competition.
    own: Arc<HashSet<i64>>,
    kept: History,
    orders_pace: Arc<Pace>,
    history_pace: Arc<Pace>,
    progress: Arc<Progress>,
    now: DateTime<Utc>,
}

impl Walk {
    async fn item(&self, hub: Hub, item: i64) -> Option<ItemRead> {
        let region = hub.destination.region;
        self.orders_pace.turn().await;
        let orders = endpoints::get_regional_orders(&self.esi, region, item)
            .await
            .ok()?
            .0;
        let day = history_day(self.now);
        let key = (region, item);
        let history = history_of(&self.esi, &self.kept, &self.history_pace, key, day).await?;
        let orders = executable_orders(&orders, hub, self.graph.as_deref());
        Some(item_read(
            &orders,
            &self.own,
            &history,
            self.now.date_naive(),
        ))
    }

    /// Orders and history of every item at one hub, and how many did not
    /// answer.
    async fn hub(&self, hub: Hub, items: &[i64]) -> (BTreeMap<i64, ItemRead>, usize) {
        let gate = Arc::new(Semaphore::new(LOOKUPS));
        let mut tasks = tokio::task::JoinSet::new();
        for &item in items {
            let (walk, gate) = (self.clone(), gate.clone());
            tasks.spawn(async move {
                let _slot = gate.acquire_owned().await.ok()?;
                let read = walk.item(hub, item).await;
                walk.progress.done.fetch_add(1, Ordering::Relaxed);
                Some((item, read?))
            });
        }
        let mut out = BTreeMap::new();
        let mut failed = 0;
        while let Some(landed) = tasks.join_next().await {
            match landed.ok().flatten() {
                Some((item, read)) => {
                    out.insert(item, read);
                }
                None => failed += 1,
            }
            if failed >= GIVE_UP {
                tracing::warn!("[MARKET] daily plan stopped asking a struggling market service");
                tasks.abort_all();
                break;
            }
        }
        let missing = items.len() - out.len();
        (out, missing)
    }
}

#[allow(clippy::too_many_arguments)]
async fn make(
    esi: Arc<EsiClient>,
    roster: Vec<(i64, String)>,
    settings: Settings,
    industry: Arc<IndustryRef>,
    types: Arc<FittingTypes>,
    graph: Option<Arc<UniverseGraph>>,
    now: DateTime<Utc>,
    kept: History,
    progress: Arc<Progress>,
) -> Result<Ready, &'static str> {
    let mut readings = Readings::default();
    for (id, name) in roster {
        readings.pilots.push(read_pilot(&esi, id, name).await);
    }
    let own: HashSet<i64> = readings
        .pilots
        .iter()
        .flat_map(|p| p.orders.iter().flatten())
        .map(|o| o.order_id)
        .collect();
    let items = wanted(
        &readings.pilots,
        &industry,
        settings.hub.destination.station,
    );
    let hubs = 1 + usize::from(settings.trip.is_some());
    progress.total.store(items.len() * hubs, Ordering::Relaxed);
    let walk = Walk {
        esi,
        graph,
        own: Arc::new(own),
        kept,
        orders_pace: Pace::new(ORDERS_PACE),
        history_pace: Pace::new(HISTORY_PACE),
        progress,
        now,
    };
    (readings.home, readings.missing) = walk.hub(settings.hub, &items).await;
    if let Some((hub, _)) = settings.trip {
        let (away, missing) = walk.hub(hub, &items).await;
        readings.away = away;
        readings.missing += missing;
    }
    // Choosing the mix takes a moment of plain computing.
    tokio::task::spawn_blocking(move || compose(&readings, &settings, &industry, &types, now))
        .await
        .unwrap_or(Err("The plan could not be made · try again"))
}

impl MimirApp {
    pub(super) fn drain_daily_plan(&mut self) {
        self.land_daily_plan();
        if !std::mem::take(&mut self.state.daily_plan.requested) || self.state.daily_plan.loading()
        {
            return;
        }
        let graph = self.state.gate_graph();
        let now = self.state.now_utc();
        let index = self
            .state
            .industry_sci_percent
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map_or(USUAL_INDEX, |v| v / 100.0);
        let p = &mut self.state.daily_plan;
        p.notice = None;
        let trip = p.trip.filter(|hub| *hub != p.hub).and_then(|hub| {
            graph
                .as_deref()
                .and_then(|g| jumps(g, p.hub, hub))
                .map(|jumps| (hub, jumps))
        });
        let settings = Settings {
            hub: p.hub,
            minutes: p.minutes,
            hold_m3: p.hold_m3,
            trip,
            job_index: index,
        };
        let (Some(industry), Some(types)) =
            (self.industry_data.clone(), self.fitting_types.clone())
        else {
            p.notice = Some("Local item data is still loading");
            return;
        };
        if self.state.demo {
            match compose(demo_readings(), &settings, &industry, &types, now) {
                Ok(ready) => p.ready = Some(ready),
                Err(why) => p.notice = Some(why),
            }
            return;
        }
        if self.state.offline {
            p.notice = Some("Reconnect to plan with today's prices");
            return;
        }
        let roster: Vec<(i64, String)> = self
            .state
            .characters
            .iter()
            .map(|c| (c.character_id, c.name.clone()))
            .collect();
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            p.notice = Some("Market service unavailable");
            return;
        };
        if roster.is_empty() {
            p.notice = Some("Add a character first");
            return;
        }
        let progress = Arc::new(Progress::default());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let work = make(
            backends.esi.clone(),
            roster,
            settings,
            industry,
            types,
            graph,
            now,
            p.history.clone(),
            progress.clone(),
        );
        let task = runtime.spawn(async move {
            let _ = tx.send(work.await);
        });
        p.pending = Some(Pending { rx, task, progress });
        tracing::debug!("[MARKET] daily plan requested");
    }

    fn land_daily_plan(&mut self) {
        let p = &mut self.state.daily_plan;
        let Some(pending) = &mut p.pending else {
            return;
        };
        match pending.rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Closed) => p.notice = Some("The plan could not be made · try again"),
            Ok(Ok(ready)) => p.ready = Some(ready),
            Ok(Err(why)) => p.notice = Some(why),
        }
        p.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::basket::HUBS;

    #[test]
    fn hub_distances_follow_the_gates() {
        let graph = UniverseGraph::shared_bundled().unwrap();
        assert_eq!(jumps(&graph, HUBS[0], HUBS[0]), Some(0));
        let there = jumps(&graph, HUBS[0], HUBS[2]).unwrap();
        assert_eq!(Some(there), jumps(&graph, HUBS[2], HUBS[0]));
        assert!((5..=20).contains(&there), "{there}");
    }

    #[test]
    fn history_belongs_to_the_day_after_its_update() {
        let at = |text: &str| history_day(text.parse().unwrap()).to_string();
        assert_eq!(at("2026-12-24T10:00:00Z"), "2026-12-23");
        assert_eq!(at("2026-12-24T12:00:00Z"), "2026-12-24");
    }

    #[test]
    fn requests_are_spread_out() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pace = Pace::new(Duration::from_millis(20));
            let start = Instant::now();
            tokio::join!(pace.turn(), pace.turn(), pace.turn());
            assert!(start.elapsed() >= Duration::from_millis(40));
        });
    }

    #[test]
    fn the_demo_plans_at_once_and_never_starts_a_lookup() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        app.industry_data = IndustryRef::shared_bundled();
        app.fitting_types = FittingTypes::shared_bundled();
        app.state.daily_plan.requested = true;
        app.drain_daily_plan();
        assert!(!app.state.daily_plan.loading());
        assert!(app.state.daily_plan.ready.is_some());
    }

    #[test]
    fn an_offline_app_says_so_and_asks_nothing() {
        let mut app = MimirApp::new(false, Default::default(), None, None);
        app.industry_data = IndustryRef::shared_bundled();
        app.fitting_types = FittingTypes::shared_bundled();
        app.state.offline = true;
        app.state.daily_plan.requested = true;
        app.drain_daily_plan();
        assert!(!app.state.daily_plan.loading());
        assert_eq!(
            app.state.daily_plan.notice,
            Some("Reconnect to plan with today's prices")
        );
    }
}
