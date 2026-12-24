//! egui application shell: character rail, view switcher, top bar,
//! keyboard-first navigation, and per-second repaints for countdowns.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::state::{
    ship_display_name, summary_location_name, AppState, AssetsData, AuthState, BlueprintsData,
    CharacterDetailData, CharacterOrdersData, CharacterSummary, ExplorationData,
    FittingWriteInFlight, FittingWriteKind, FittingWriteOutcome, FittingWriteRequest, FittingsData,
    IndustryData, IndustryJobsData, LoadState, MarketData, MarketSelection, MiningData,
    PlanetSelection, PlanetaryData, PortraitState, PublicOrdersData, SectionError, SectionResult,
    SelectedColonyDetail, SkillsData, StepUpRequest, View, WalletData, WaypointWriteInFlight,
    WaypointWriteOutcome, WaypointWriteRequest,
};
use crate::auth::callback_server::CallbackServer;
use crate::auth::jwt_verify::JwtVerifier;
use crate::auth::oauth;
use crate::auth::token_store::{StoredTokens, TokenStore};
use crate::config::EveConfig;
use crate::corporation::authority::{self as corp_authority, AccessDecision};
use crate::corporation::{
    reduce_wallet_balances, CorpCapability, CorpPanelState, CorpWorkspaceData, PanelPayload,
};
use crate::daemon::hotkey::{platform_backend, HotkeyAction, HotkeyChord, HotkeyRegistry};
#[cfg(test)]
use crate::daemon::{clipboard_text_hash, poll_clipboard_once, ClipboardGuard};
use crate::daemon::{ClipboardKind, LogEvent, LogWatcher, TriggerSource};
use crate::demo::data::DemoBundle;
use crate::esi::endpoints::{self, WriteFailureClass};
use crate::esi::models::{
    CharacterFitting, CharacterPublicInfo, CharacterSkills, LoyaltyPointItem, PlanetColony,
    PlanetColonyDetail, Skill, SkillQueueItem, UniverseName, WalletJournalItem,
    WalletTransactionItem,
};
use crate::names::exploration_ref::ExplorationRef;
use crate::names::fitting_types::FittingTypes;
use crate::names::industry_ref::IndustryRef;
use crate::names::planet_schematics::PlanetSchematicsRef;
use crate::names::resolver::{
    is_displayable_name, is_structure_id, resolve_names_resilient, structure_lookup_batch,
    NameResolver,
};
use crate::names::sde::Sde;
use crate::portraits::{
    ImageKind, PortraitError, PortraitService, LOGO_SIZE, PORTRAIT_SIZE, TYPE_ICON_SIZE,
};
use crate::sde::{
    ensure_embedded_baseline, http_sync::publish, read_snapshot, reference::ReferenceData,
    FetchOutcome, LocalSdeSnapshot, SdeSync, SyncOutcome,
};
use crate::skills::plans::{apply_demo_action, DemoApplyOutcome, SkillPlan, SkillPlanAction};
use crate::storage::db;
use crate::storage::repositories::{self, CharacterRow, TokenMetaRow};
use crate::ui;
use crate::ui::tokens::TOKENS;
use crate::EsiClient;

/// Live backends constructed in `src/main.rs` and handed to the shell.
/// Tokens live only inside `token_store`; nothing here logs token values.
pub struct Backends {
    pub esi: Arc<EsiClient>,
    pub token_store: Arc<TokenStore>,
    pub db: Arc<Mutex<rusqlite::Connection>>,
    pub jwt_verifier: Option<Arc<JwtVerifier>>,
    /// Portrait fetch/cache service: public image-service client,
    /// on-disk cache under the app cache directory, and the one
    /// semaphore bounding in-flight portraits. Construction performs
    /// no network or disk I/O.
    pub portraits: Arc<PortraitService>,
}

impl Backends {
    /// Open the persistent SQLite database, token store, JWT verifier,
    /// ESI client, and portrait service for live mode. Shared between
    /// startup and runtime transitions out of `--demo`.
    pub fn open_live() -> Option<Self> {
        match db::open_for_mode(false) {
            Ok(conn) => {
                tracing::info!(
                    "[DB] startup database open ok path={}",
                    db::db_path().display()
                );
                let token_store = Arc::new(
                    TokenStore::new(db::app_data_dir()).with_legacy_dir(db::legacy_app_data_dir()),
                );
                let jwt_verifier = match JwtVerifier::new() {
                    Ok(verifier) => Some(Arc::new(verifier)),
                    Err(e) => {
                        tracing::warn!("[AUTH] JWT verifier construction failed: {}", e);
                        None
                    }
                };
                let attach_verifier = |client: EsiClient| match &jwt_verifier {
                    Some(verifier) => client.with_jwt_verifier(verifier.clone()),
                    None => client,
                };
                let portraits = Arc::new(PortraitService::new(db::app_cache_dir()));
                let esi = match EsiClient::new() {
                    Ok(client) => client.with_token_store(token_store.clone()),
                    Err(e) => {
                        tracing::warn!("[ESI] client construction failed: {}", e);
                        EsiClient::default().with_token_store(token_store.clone())
                    }
                };
                Some(Self {
                    esi: Arc::new(attach_verifier(esi)),
                    token_store,
                    db: Arc::new(Mutex::new(conn)),
                    jwt_verifier,
                    portraits,
                })
            }
            Err(e) => {
                tracing::warn!("[DB] startup database open failed: {}", e);
                None
            }
        }
    }
}

#[derive(Clone)]
struct BackendSender {
    tx: Sender<BackendMsg>,
    ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl BackendSender {
    fn new(tx: Sender<BackendMsg>) -> Self {
        Self {
            tx,
            ctx: Arc::new(Mutex::new(None)),
        }
    }

    fn attach_ctx(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.ctx.lock() {
            *guard = Some(ctx);
        }
    }

    fn attach_ctx_if_unset(&self, ctx: &egui::Context) {
        if let Ok(mut guard) = self.ctx.lock() {
            if guard.is_none() {
                *guard = Some(ctx.clone());
            }
        }
    }

    fn request_repaint(&self) {
        if let Ok(guard) = self.ctx.lock() {
            if let Some(ctx) = guard.as_ref() {
                ctx.request_repaint();
            }
        }
    }

    fn send(&self, msg: BackendMsg) {
        if self.tx.send(msg).is_ok() {
            self.request_repaint();
        }
    }
}

mod activity_returns;
mod basket;
mod chain;
mod colony_forecast;
mod coverage;
mod daily_plan;
use crate::storage::coverage::Source;
mod doctrine_check;
mod fit_training;
mod hauling;
mod loss_replacement;
mod portable_archive;
mod profile_cloner;
mod scout;
mod session;
mod session_briefing;
mod slot_scheduler;
mod trade_reconciliation;
mod variants;
mod wealth;

enum BackendMsg {
    SessionChecked(Arc<()>, session::Evidence),
    /// One explicit session briefing request finished (#712).
    SessionBriefingFinished {
        generation: u64,
        digest_sha256: String,
        /// What the request learned about the keychain key, if it
        /// read one.
        key_found: Option<bool>,
        outcome: Result<
            crate::ai::session_briefing::Briefing,
            crate::ai::session_briefing::BriefingError,
        >,
    },
    ProfileCloner(Arc<()>, Box<super::profile_cloner::Report>),
    QueueRefused {
        pilot: i64,
        generation: u64,
        grant: i64,
    },
    BasketFetched {
        ticket: Arc<()>,
        snapshot: crate::industry_dag::make_vs_buy::basket::Snapshot,
    },
    LossQuotes {
        ticket: Arc<()>,
        snapshot: crate::industry_dag::make_vs_buy::basket::Snapshot,
    },
    SharedChain {
        ticket: Arc<()>,
        update: chain::Update,
    },
    RollLoaded {
        ticket: Arc<()>,
        item: Option<crate::esi::models::DynamicItem>,
    },
    TrainingCompared {
        ticket: Arc<()>,
        pilots: std::collections::BTreeMap<i64, super::fit_training::PilotSnapshot>,
    },
    Refreshed {
        generation: u64,
        character_id: i64,
        info: Box<CharacterPublicInfo>,
        queue: Vec<SkillQueueItem>,
        wallet: Box<WalletData>,
        detail: Box<CharacterDetailData>,
        blueprints: SectionResult<BlueprintsData>,
        planetary_colonies: SectionResult<Vec<PlanetColony>>,
        fittings_list: SectionResult<Vec<CharacterFitting>>,
    },
    RefreshFailed {
        generation: u64,
        character_id: i64,
        permission_denied: bool,
        message: String,
    },
    LoggedIn {
        row: CharacterRow,
    },
    StepUpLoggedIn {
        character_id: i64,
    },
    LoginFailed {
        message: String,
    },
    NamesResolved {
        names: Vec<UniverseName>,
        rejected: Vec<i64>,
    },
    StructuresResolved {
        character_id: i64,
        names: Vec<UniverseName>,
        denied: Vec<i64>,
    },
    MarketFetched {
        generation: u64,
        data: Box<MarketData>,
    },
    PlanetaryDetailFetched {
        generation: u64,
        selection: PlanetSelection,
        result: SectionResult<PlanetColonyDetail>,
    },
    MarketLookupDone {
        generation: u64,
        query: String,
        result: Result<Vec<UniverseName>, String>,
    },
    FittingWriteDone {
        character_id: i64,
        kind: FittingWriteKind,
        outcome: FittingWriteOutcome,
        generation: u64,
    },
    /// Guarded autopilot waypoint write finished (#645).
    WaypointWriteDone {
        character_id: i64,
        generation: u64,
        outcome: WaypointWriteOutcome,
        /// Resolved system name for the status line
        /// (never the raw id).
        system_name: String,
    },
    PortraitFetched {
        kind: ImageKind,
        id: i64,
        image: Result<Arc<image::DynamicImage>, PortraitError>,
    },
    SdeRestored(Box<ReferenceData>),
    PlanImpactSaved {
        character_id: i64,
        generation: u64,
        success: bool,
        production: bool,
    },
    SdeSynced {
        summary: Result<Box<SdeSyncSummary>, String>,
    },
    DecisionRead(Box<coverage::Outcome>),
    /// Exploration notebook/chain reload after a background
    /// write or load (#646 repair): edges and signatures for
    /// one character, applied only for the active character.
    ExplorationUpdated {
        character_id: i64,
        generation: u64,
        clipboard: bool,
        edges: Vec<crate::exploration::router::RouterEdge>,
        signatures: Vec<crate::exploration::notebook::TrackedSignature>,
        signatures_system_id: Option<i64>,
        status: String,
    },
    ScoutFetched {
        ticket: Arc<()>,
        result: Result<
            crate::exploration::evescout::EveScoutSnapshot,
            crate::exploration::evescout::live::FeedError,
        >,
    },
    /// Background route result (#646 repair).
    ExplorationRouteResult {
        pilot: Option<i64>,
        generation: u64,
        revision: u64,
        route: Option<crate::exploration::router::Route>,
    },
    MiningFetched {
        generation: u64,
        character_id: i64,
        result: SectionResult<Vec<crate::esi::models::CharacterMiningEntry>>,
    },
    /// One public campaigns snapshot round (#650):
    /// applies on success, records the error on failure
    /// (prior snapshot wins).
    CampaignsFetched {
        result: Result<crate::campaigns::CampaignSnapshot, String>,
    },
    /// One corporation workspace round (card #649). Identity is
    /// the stamped character plus `corporation_generation`; any
    /// mismatch drops the whole message, never a partial merge.
    CorpFetched {
        generation: u64,
        character_id: i64,
        data: Box<CorpWorkspaceData>,
    },
    /// One EVE log line from the log-worker thread (card #655).
    LogEvent(LogEvent),
    /// Public ESI system-kills snapshot for intel fusion
    /// (#647): universe kill counts only — the lookup
    /// never carries chat content. `generation` fences
    /// the landing; the `Expires` instant travels with
    /// the counts (#647 repair).
    IntelKillsFetched {
        generation: u64,
        result: Result<(Vec<crate::starmap::intel_fusion::SystemKills>, Option<i64>), String>,
    },
    /// Public hourly kills and jumps for the trip risk panel.
    /// The request carries no route and no pilot.
    TripActivityFetched {
        generation: u64,
        result: Result<(crate::starmap::trip_risk::Activity, Option<i64>), String>,
    },
    /// Human-readable daemon status label from the log-worker thread.
    DaemonStatus(String),
    /// Explicit-CTA AI coaching finished (#641). The
    /// request identity (`character_id`, `encounter_key`,
    /// `evidence_snapshot`) is captured at spawn time and
    /// carried back (#641 repair): landings are fenced by
    /// `generation` AND character, persisted against the
    /// carried identity, and only displayed when the
    /// carried encounter is still the selected one.
    AarAiFinished {
        generation: u64,
        character_id: i64,
        encounter_key: String,
        evidence_snapshot: String,
        key_revision: u64,
        key_found: Option<bool>,
        outcome: Result<crate::ai::CoachingOutcome, String>,
    },
    /// BYOK keyring write finished (#641): presence only,
    /// never the key value.
    AarKeyUpdated {
        present: bool,
        error: Option<String>,
    },
    /// Explicit-CTA AI Pantry advisor finished (#644). The
    /// request identity (`character_id`, snapshot SHA-256, and
    /// the Pantry content fingerprint) is captured at spawn
    /// time; landings are fenced by generation AND character
    /// AND both fingerprints before anything displays or
    /// persists (the #641 landing pattern).
    PantryAdvisorFinished {
        generation: u64,
        character_id: Option<i64>,
        snapshot_sha256: String,
        /// Live-input fingerprint captured at spawn
        /// (`AdvisorInputs::fingerprint`); the landing is
        /// fenced against the LIVE inputs, so changing
        /// product/quantity/stock/books mid-flight drops it.
        input_fingerprint: String,
        /// Pantry content fingerprint as an `Option` end
        /// to end: `None` (not loaded) must match `None`,
        /// never a `0` sentinel.
        pantry_fingerprint: Option<u64>,
        from_cache: bool,
        key_revision: u64,
        key_found: Option<bool>,
        outcome: Result<crate::pantry::ai_advisor::AdvisorReport, String>,
    },
}

struct SdeSyncSummary {
    installed: LocalSdeSnapshot,
    data: Option<Box<ReferenceData>>,
    updated: bool,
}

fn show_installed_sde(state: &mut AppState, snapshot: LocalSdeSnapshot) {
    state.sde_build_number = snapshot.build_number;
    state.sde_source = match (snapshot.build_number, snapshot.source.as_str()) {
        (0, _) => String::new(),
        (_, "CCP") => "Official CCP".into(),
        _ => "Custom mirror".into(),
    };
    state.sde_release = snapshot.release;
    state.sde_checked_at = snapshot.checked_at;
    state.sde_synced_tables = if snapshot.build_number > 0 && snapshot.versions.is_empty() {
        vec![
            "types".into(),
            "mapSolarSystems".into(),
            "mapStargates".into(),
        ]
    } else {
        snapshot.versions.into_keys().collect()
    };
    state.sde_updated_tables = snapshot.updated_tables;
}

/// A separate connection keeps decompression, validation and catalogue
/// construction off the UI thread and outside the shared database mutex.
async fn refresh_sde(
    path: PathBuf,
    base_url: String,
    restore: bool,
    tx: &BackendSender,
) -> crate::error::AppResult<Box<SdeSyncSummary>> {
    use crate::error::{AppError, AppResult};
    let worker_failed = |_| AppError::Message("[SDE] reference data worker failed".into());
    let (mut conn, snapshot, data) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let mut conn = db::connect(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        ensure_embedded_baseline(&mut conn)?;
        let snapshot = read_snapshot(&conn)?;
        let data = if restore && snapshot.build_number > 0 {
            Some(Box::new(ReferenceData::installed(&conn)?))
        } else {
            None
        };
        Ok((conn, snapshot, data))
    })
    .await
    .map_err(worker_failed)??;
    if let Some(data) = data {
        tx.send(BackendMsg::SdeRestored(data));
    }
    let fetched = SdeSync::new(base_url)?
        .fetch_if_allowed(&snapshot, false)
        .await;
    tokio::task::spawn_blocking(move || -> AppResult<_> {
        let result = match fetched {
            Ok(FetchOutcome::Ready(build)) => publish::commit(&mut conn, &snapshot, *build),
            Ok(FetchOutcome::NotModified { build_number }) => {
                Ok((SyncOutcome::NotModified { build_number }, None))
            }
            Ok(FetchOutcome::SkippedDemo) => unreachable!("demo cannot start the live worker"),
            Err(e) => Err(e),
        };
        if !matches!(result, Ok((SyncOutcome::Updated { .. }, _))) {
            publish::checked(&conn)?;
        }
        let (outcome, data) = result?;
        let installed = read_snapshot(&conn)?;
        let updated = matches!(outcome, SyncOutcome::Updated { .. });
        Ok(Box::new(SdeSyncSummary {
            installed,
            data,
            updated,
        }))
    })
    .await
    .map_err(worker_failed)?
}

/// An empty URL selects the official source. Demo mode is always offline.
fn should_spawn_sde_sync(demo: bool, _base_url: &str, in_flight: bool) -> bool {
    !demo && !in_flight
}

/// Disposition of one landed Combat AAR coaching result
/// (#641 repair). Pure fencing decision over the identity
/// captured at request time: demo, generation mismatch
/// (mode switch, character switch clear, newer request),
/// or character mismatch drops the landing untouched —
/// including `ai_in_flight`, which a newer request may
/// own. A result for a different encounter than the one
/// now selected persists against its own encounter but
/// never displays under the wrong fight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AarLanding {
    DropStale,
    PersistOnly,
    PersistAndShow,
}

fn aar_landing_disposition(
    demo: bool,
    landing_generation: u64,
    current_generation: u64,
    landing_character_id: i64,
    active_character_id: Option<i64>,
    landing_encounter_key: &str,
    selected_encounter_key: Option<&str>,
) -> AarLanding {
    if demo || landing_generation != current_generation {
        return AarLanding::DropStale;
    }
    if active_character_id != Some(landing_character_id) {
        return AarLanding::DropStale;
    }
    match selected_encounter_key {
        Some(selected) if selected == landing_encounter_key => AarLanding::PersistAndShow,
        _ => AarLanding::PersistOnly,
    }
}

/// Whether one landed AI Pantry advisor result may display
/// and persist (#644). Pure fencing decision: demo,
/// generation mismatch (character switch, removal, mode
/// switch, newer request), character mismatch,
/// snapshot-hash mismatch, a LIVE input-fingerprint
/// change (product, quantity, Pantry holdings, or market
/// books moved while the model answered), or a Pantry
/// fingerprint change drops the landing untouched —
/// including `in_flight`, which a newer request may own.
/// Pantry fingerprints compare as options end to end, so
/// an Industry request sent before Pantry loaded lands
/// cleanly instead of comparing `None` to a `0` sentinel.
#[allow(clippy::too_many_arguments)]
fn advisor_landing_accepted(
    demo: bool,
    landing_generation: u64,
    current_generation: u64,
    landing_character_id: Option<i64>,
    active_character_id: Option<i64>,
    landing_snapshot_sha256: &str,
    current_snapshot_sha256: Option<&str>,
    landing_input_fingerprint: &str,
    live_input_fingerprint: &str,
    landing_pantry_fingerprint: Option<u64>,
    current_pantry_fingerprint: Option<u64>,
) -> bool {
    !demo
        && landing_generation == current_generation
        && landing_character_id == active_character_id
        && current_snapshot_sha256 == Some(landing_snapshot_sha256)
        && landing_input_fingerprint == live_input_fingerprint
        && current_pantry_fingerprint == landing_pantry_fingerprint
}

/// Deterministic evidence summary for one coaching
/// request (#641 repair, P2-5): the exact text frozen
/// with the stored report. Solver facts only — totals,
/// typed damage split, correlation split, resist holes,
/// evidence score, per-actor damage — all computed
/// locally from the encounter and attached state. No
/// raw ids, no log bodies, no chat content.
fn aar_evidence_summary(
    encounter: &crate::combat_aar::Encounter,
    types: &crate::names::fitting_types::FittingTypes,
    killmail_attackers: &[crate::combat_aar::KillmailAttackerInput],
    pilot_defense: Option<&crate::combat_aar::DefenseProfile>,
    assessment: Option<&crate::combat_aar::EvidenceAssessment>,
    baseline_fit: Option<&crate::combat_aar::FitInventory>,
) -> String {
    use crate::combat_aar::DAMAGE_TYPE_LABELS;
    let actors: Vec<String> = encounter
        .incoming_actors()
        .iter()
        .map(|actor| {
            format!(
                "{} dealt {} incoming damage",
                actor.display_name,
                crate::combat_aar::format_tenths(actor.damage_tenths)
            )
        })
        .collect();
    let total_incoming = encounter.total_incoming_tenths();
    let (typed, untyped, unknown_weapons) = encounter.incoming_typed_totals(types);
    let typed_text = if total_incoming > 0 {
        let shares: Vec<String> = DAMAGE_TYPE_LABELS
            .iter()
            .zip(typed)
            .filter(|(_, amount)| *amount > 0)
            .map(|(label, amount)| {
                format!(
                    "{label} {}%",
                    (i128::from(amount) * 100) / i128::from(total_incoming)
                )
            })
            .collect();
        if shares.is_empty() {
            format!(
                "Typed incoming damage: none resolved ({} untyped; unresolved weapons: {})",
                crate::combat_aar::format_tenths(untyped),
                unknown_weapons.join(", ")
            )
        } else {
            format!(
                "Typed incoming damage: {}; untyped {}",
                shares.join(", "),
                crate::combat_aar::format_tenths(untyped)
            )
        }
    } else {
        "Typed incoming damage: no incoming damage".to_string()
    };
    let knowledge = crate::combat_aar::TypeKnowledge::from_fitting_types(types);
    let correlation = crate::combat_aar::correlate(encounter, killmail_attackers, &knowledge);
    let correlation_text = format!(
        "Correlation: correlated {}, unattributed {}, NPC {} (conserves: {})",
        crate::combat_aar::format_tenths(correlation.correlated_tenths),
        crate::combat_aar::format_tenths(correlation.unattributed_tenths),
        if correlation.npc_classification_available {
            crate::combat_aar::format_tenths(correlation.npc_tenths)
        } else {
            "split unavailable".to_string()
        },
        correlation.conserves()
    );
    let holes_text = match pilot_defense {
        Some(defense) => {
            let layer_hole = |label: &str, layer: &crate::combat_aar::DefenseLayer| {
                let (index, resist) = layer
                    .resists_percent
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(index, value)| (index, *value))
                    .unwrap_or((0, 0.0));
                format!("{label} lowest {} {resist:.0}%", DAMAGE_TYPE_LABELS[index])
            };
            format!(
                "Resist holes: {}; {}; {}",
                layer_hole("shield", &defense.shield),
                layer_hole("armor", &defense.armor),
                layer_hole("hull", &defense.hull)
            )
        }
        None => "Resist holes: pilot defense profile not attached".to_string(),
    };
    let evidence_text = match assessment {
        Some(assessment) => format!(
            "Evidence score: {}% {}",
            assessment.score_percent,
            assessment.band.label(assessment.capped)
        ),
        None => "Evidence score: not assessed yet".to_string(),
    };
    let baseline_text = match baseline_fit {
        Some(fit) => format!(
            "Baseline fit attached: {} on {} (full EFT below)",
            fit.fit_name, fit.hull_name
        ),
        None => "Baseline fit: not attached".to_string(),
    };
    let mut summary = format!(
        "Incoming {} / outgoing {} over {}s. {}. {}. {}. {}.",
        crate::combat_aar::format_tenths(total_incoming),
        crate::combat_aar::format_tenths(encounter.total_outgoing_tenths()),
        encounter.duration_seconds(),
        typed_text,
        correlation_text,
        holes_text,
        evidence_text,
    );
    if !actors.is_empty() {
        summary.push_str(&format!(" {}", actors.join("; ")));
    }
    summary.push_str(&format!("\n{baseline_text}"));
    summary
}

/// Whether the EVE log watcher may run: never in demo mode
/// (invariant 5, zero filesystem watching) and only when enabled.
fn should_run_log_watcher(demo: bool, logs_enabled: bool) -> bool {
    !demo && logs_enabled
}

/// What a pending corporation fetch request should do right
/// now (card #649, repair P2-1). `Defer` keeps the request
/// flag SET so the `CorpFetched` landing re-triggers the fetch
/// for the new context instead of dropping a character switch
/// that arrived mid-round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorpFetchGate {
    Spawn,
    Defer,
    Drop,
}

fn corp_fetch_gate(demo: bool, in_flight: bool, active_character_id: Option<i64>) -> CorpFetchGate {
    if demo || active_character_id.is_none() {
        CorpFetchGate::Drop
    } else if in_flight {
        CorpFetchGate::Defer
    } else {
        CorpFetchGate::Spawn
    }
}

/// Whether a corporation fetch may spawn (card #649): never in
/// demo mode (zero network and zero disk by construction),
/// never without an active character, never twice at once.
/// Kept as the boolean view of [`corp_fetch_gate`] for tests.
#[cfg(test)]
fn should_spawn_corp_fetch(demo: bool, in_flight: bool, active_character_id: Option<i64>) -> bool {
    corp_fetch_gate(demo, in_flight, active_character_id) == CorpFetchGate::Spawn
}

/// Fetch exactly one corporation panel as the ACTIVE character
/// (card #649). The match is exhaustive: every capability maps
/// to its own endpoint and payload, so a panel can never ride
/// another panel's scope. Wallet balances are reduced to exact
/// minor units here; an invalid balance set fails publication.
async fn fetch_corp_capability(
    esi: &EsiClient,
    character_id: i64,
    corporation_id: Option<i64>,
    capability: CorpCapability,
) -> crate::error::AppResult<PanelPayload> {
    tracing::debug!(
        "[CORP] fetching panel capability={} character_id={}",
        capability.storage_key(),
        character_id
    );
    let corp = corporation_id.unwrap_or(0);
    let payload = match capability {
        CorpCapability::OwnRoles => {
            PanelPayload::OwnRoles(endpoints::get_character_roles(esi, character_id).await?)
        }
        CorpCapability::OwnTitles => {
            PanelPayload::OwnTitles(endpoints::get_character_titles(esi, character_id).await?)
        }
        CorpCapability::Standings => {
            PanelPayload::Standings(endpoints::get_standings(esi, character_id).await?)
        }
        CorpCapability::Membership => PanelPayload::Membership(
            endpoints::get_corporation_members(esi, character_id, corp).await?,
        ),
        CorpCapability::Tracking => PanelPayload::Tracking(
            endpoints::get_corporation_member_tracking(esi, character_id, corp).await?,
        ),
        CorpCapability::CorpTitles => PanelPayload::CorpTitles(
            endpoints::get_corporation_titles(esi, character_id, corp).await?,
        ),
        CorpCapability::Divisions => PanelPayload::Divisions(
            endpoints::get_corporation_divisions(esi, character_id, corp).await?,
        ),
        CorpCapability::CorpAssets => PanelPayload::CorpAssets(
            endpoints::get_corporation_assets(esi, character_id, corp).await?,
        ),
        CorpCapability::CorpStructures => PanelPayload::CorpStructures(
            endpoints::get_corporation_structures(esi, character_id, corp).await?,
        ),
        CorpCapability::CorpWallets => {
            let raw = endpoints::get_corporation_wallets(esi, character_id, corp).await?;
            let reduced = reduce_wallet_balances(&raw).ok_or_else(|| {
                crate::error::AppError::Message(
                    "[CORP] corporation wallet balances failed exact validation".to_string(),
                )
            })?;
            PanelPayload::CorpWallets(reduced)
        }
    };
    Ok(payload)
}

/// Derive the `Gamelogs`/`Chatlogs` subdirectories from the
/// operator-configured EVE logs directory.
fn eve_log_subdirs(logs_dir: &str) -> (PathBuf, PathBuf) {
    let base = PathBuf::from(logs_dir.trim());
    (base.join("Gamelogs"), base.join("Chatlogs"))
}

/// Handle for the dedicated EVE log-worker thread (card #655).
/// The thread owns the `LogWatcher`/`LogTailer`, reads files off the
/// UI thread, and forwards lines as `BackendMsg::LogEvent` through
/// `BackendSender` (which repaints). Stopping sets the flag the
/// worker checks at least every 200 ms, then joins it: bounded.
struct LogWorker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    dir: String,
}

impl LogWorker {
    fn stop_and_join(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LogWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Dismiss the clipboard suggestion without importing anything; a
/// suggestion never overwrites an active fitting draft.
fn dismiss_clipboard_suggestion(state: &mut AppState) {
    if state.clipboard_suggestion.is_some() {
        tracing::debug!("[DAEMON] clipboard suggestion dismissed");
    }
    state.clipboard_suggestion = None;
    state.triage.message = None;
    state.triage.on_demand = false;
}

/// Fixed lookup outcome lines (design section 6.1): the submitted text
/// is never echoed inside either sentence, and lookup error detail
/// stays in a `[MARKET]` log line, never on screen.
const MARKET_LOOKUP_NOT_FOUND: &str =
    "No item with that exact name was found. Check the spelling, or pick an item you hold below.";
const MARKET_LOOKUP_FAILED: &str = "Item name lookup failed. Check the connection and try again.";

pub struct MimirApp {
    pub state: AppState,
    pub sde: Sde,
    pub fitting_types: Option<Arc<FittingTypes>>,
    /// Shared Dogma catalogue, warmed in the background at startup
    /// (#648 repair: OnceLock-cached, never parsed on the UI thread).
    pub dogma_catalogue: Option<Arc<crate::fitting::dogma_catalogue::DogmaCatalogue>>,
    /// True once the background warm-up landed `None`
    /// (bundled Dogma failed to load; the shared OnceLock
    /// caches that failure process-wide). Distinguishes a
    /// terminal load error from still-loading so views
    /// never show eternal loading (#640 repair).
    pub dogma_load_failed: bool,
    pub dogma_receiver: Option<
        std::sync::mpsc::Receiver<Option<Arc<crate::fitting::dogma_catalogue::DogmaCatalogue>>>,
    >,
    /// This frame's actual wgpu color + depth formats
    /// (#640, #645 repair P0-1): set from the eframe
    /// `Frame` in `ui()`; stays `None` in the headless
    /// kittest shell so GPU canvases take their CPU
    /// fallback there truthfully. The depth half is
    /// derived with `egui_wgpu::depth_format_from_bits`
    /// because egui-wgpu 0.37 exposes no depth accessor
    /// on `RenderState` (see `canvases::GpuFormats`).
    pub wgpu_formats: Option<crate::ui::canvases::GpuFormats>,
    pub industry_data: Option<Arc<IndustryRef>>,
    pub planet_schematics: Option<Arc<PlanetSchematicsRef>>,
    pub resolver: NameResolver,
    pub log_buffer: Arc<Mutex<Vec<String>>>,
    runtime: Option<tokio::runtime::Runtime>,
    /// Shared by explicit provider requests. Startup and rendering never read it.
    ai_secrets: Arc<dyn crate::ai::SecretStore>,
    /// A save or removal supersedes key observations from earlier requests.
    ai_key_revision: u64,
    basket_client: Option<crate::esi::endpoints::basket::BasketClient>,
    backends: Option<Backends>,
    demo_bundle: Option<DemoBundle>,
    last_active_id: Option<i64>,
    last_active_generation: u64,
    /// Demo flag as of the last drain: demo entry/exit can happen
    /// inside a view (`seed_demo_state`, the settings toggle), so
    /// the shell detects the transition here and reloads skill
    /// plans from the destination mode's source (design section
    /// 11.1 call point 3) even when the active id did not change.
    last_demo_mode: bool,
    /// Authoritative demo flag for eframe callbacks
    /// (#656 repair P1-3): NEVER parked into the
    /// pop-out bridge, unlike `state.demo`. Synced
    /// from `state.demo` on every mode switch (and at
    /// frame/park boundaries) so
    /// `persist_egui_memory` and the parked placeholder
    /// stay truthful while the real state is parked.
    demo_mode: bool,
    open_live_on_demo_exit: bool,
    refresh_generation: HashMap<i64, u64>,
    tx: BackendSender,
    rx: Receiver<BackendMsg>,
    demo_names_loaded: bool,
    persisted_startup_view: Option<String>,
    /// Dockable workspace trees (#652), one per
    /// `ui::tiles::Workspace`, lazily built from presets or
    /// restored layout JSON (live mode only).
    tiles_trees: [Option<egui_tiles::Tree<View>>; 4],
    /// Whether shortcut hints show the Mac command key instead of Ctrl.
    mac_key_hints: bool,
    active_workspace: ui::tiles::Workspace,
    demo_startup_workspace: Option<ui::tiles::Workspace>,
    persisted_tiles_layout: Option<String>,
    /// Debounce state for layout writes: when a change was
    /// first seen settled, and whether the pointer was down
    /// last frame (release-edge detection). No serialization
    /// or SQLite write ever happens mid-drag.
    tiles_persist_pending_since: Option<Instant>,
    tiles_last_pointer_down: bool,
    quick_sight: ui::quick_sight::QuickSight,
    quick_sight_index: Vec<ui::quick_sight::QuickSightItem>,
    persisted_sde_base_url: Option<String>,
    persisted_eve_logs_dir: Option<String>,
    persisted_daemon_logs_enabled: Option<String>,
    persisted_audio: crate::audio::AudioSettings,
    /// Live EVE log worker thread (card #655). `None` in demo mode,
    /// when log watching is disabled, or before the first start.
    /// Owns the watcher on its own thread; holds no DB lock.
    log_worker: Option<LogWorker>,
    /// EVE logs directory the worker was last committed to: the
    /// persisted (lost_focus/Enter) value, never the live keystrokes
    /// in the Settings text field.
    committed_eve_logs_dir: Option<String>,
    /// Lazily created OS clipboard handle: constructed only when
    /// the clipboard guard may poll (live + opt-in), never in demo.
    clipboard: Option<arboard::Clipboard>,
    hotkeys: Option<HotkeyRegistry>,
    bound_shortcut: Option<(super::triage::ClipboardShortcut, bool, bool)>,
    client_bindings: crate::multibox::Bindings,
    #[cfg(target_os = "macos")]
    client_deck: crate::multibox::Deck,
    #[cfg(target_os = "macos")]
    persisted_strip: Option<String>,
    last_clipboard_poll: Option<Instant>,
    /// Handle to an in-flight EVE SSO login or step-up callback task so demo
    /// entry can abort it promptly and release `127.0.0.1:54321`.
    auth_task: Option<tokio::task::JoinHandle<()>>,
    /// Corporation fetch single-flight guard (card #649). Set at
    /// spawn and cleared when the `CorpFetched` landing drains
    /// (applied or dropped), like the SDE sync flag.
    corp_fetch_in_flight: bool,
    campaigns_fetch_in_flight: bool,
    /// Uploaded portrait textures, one per character with a Ready
    /// portrait. A `TextureHandle` must outlive the frame that
    /// created it, so this cache lives on the app (the view layer)
    /// and is passed into the character views each frame.
    pub portrait_textures: ui::portraits::PortraitImageCache,
    /// Star Map universe graph + KD picker (#645), built
    /// once on first Star Map render (bundled extract
    /// with the SDE table overlay). Shared read-only.
    starmap_universe: Option<Arc<crate::starmap::UniverseGraph>>,
    starmap_picker: Option<Arc<crate::starmap::StarPicker>>,
    /// True once a universe load attempt failed (#645
    /// repair, P3): mirrors `dogma_load_failed` so a
    /// corrupt extract is attempted once per shell
    /// lifetime, never retried every frame.
    starmap_load_failed: bool,
    /// Intel chat parser (#647), built lazily on the first
    /// chat log event from the shared bundled universe and
    /// fitting-types catalogue. Parsing is in-memory only;
    /// the parser index holds names, never chat text.
    intel_parser: Option<crate::starmap::intel_fusion::IntelParser>,
    /// Kills fetch clock (#647 repair): shell-owned so
    /// character/mode switches can never reset the 60 s
    /// rate limit or orphan the single-flight flag.
    intel_kills_limit: crate::starmap::intel_fusion::KillsRateLimit,
    trip_activity_limit: crate::starmap::intel_fusion::KillsRateLimit,
    /// Deferred pop-out bridge (#656): the shared state
    /// parked for the `show_viewport_deferred` callbacks
    /// between root frames. One `AppState`, one portrait
    /// cache, one resolver - pop-outs never grow their
    /// own backends.
    popout_bridge: Arc<Mutex<PopoutBridge>>,
    persisted_viewport_popouts: Option<String>,
    viewport_persist_pending_since: Option<Instant>,
    /// macOS menu-bar tray (#656); a headless-safe
    /// no-op on every other run (see `app::tray`).
    tray: crate::app::tray::TrayHandle,
    hud_backend: Option<crate::hud::HudBackend>,
    persisted_hud: Option<String>,
    dock_in_tray: bool,
    quitting: bool,
}

/// State parked for the deferred pop-out callbacks
/// (#656). `show_viewport_deferred` callbacks are
/// `Fn + Send + Sync + 'static`, so they cannot borrow
/// `MimirApp`; instead the shell moves the one shared
/// `AppState` (plus the portrait cache, resolver, and
/// SDE the four views read) into this bridge at the end
/// of each root frame and reclaims it at the start of
/// the next. There is still exactly one of each - the
/// bridge is a parking spot, not a copy.
#[derive(Default)]
struct PopoutBridge {
    parked: Option<ParkedPopout>,
}

struct ParkedPopout {
    state: AppState,
    portraits: ui::portraits::PortraitImageCache,
    resolver: NameResolver,
    sde: Sde,
    fitting_types: Option<Arc<FittingTypes>>,
    dogma: Option<Arc<crate::fitting::dogma_catalogue::DogmaCatalogue>>,
    dogma_load_failed: bool,
    gpu_formats: Option<crate::ui::canvases::GpuFormats>,
    starmap: Option<(
        Arc<crate::starmap::UniverseGraph>,
        Arc<crate::starmap::StarPicker>,
    )>,
    starmap_load_failed: bool,
    location_link: crate::starmap::waypoint_guard::LocationLink,
}

#[derive(Default)]
struct KeyActions {
    switch_view: Option<View>,
    switch_workspace: Option<ui::tiles::Workspace>,
    toggle_quick_sight: bool,
    refresh: bool,
    focus_search: bool,
    cycle_character: isize,
}

/// Dashboard/Characters summary strings from a detail bundle (design
/// section 7): resolved names only via `resolver.cached()`, `None` when a
/// section failed or its name is unresolved yet — never the Unknown words
/// and never a raw numeric ID.
fn detail_summary_names(
    detail: &CharacterDetailData,
    resolver: &NameResolver,
) -> (Option<String>, Option<String>) {
    let location_name = match &detail.location {
        Ok(location) => summary_location_name(
            location
                .docked_location_id()
                .and_then(|id| resolver.cached(id)),
            resolver.cached(location.solar_system_id),
        ),
        Err(_) => None,
    };
    let ship_name = match &detail.ship {
        Ok(ship) => ship_display_name(&ship.ship_name, resolver.cached(ship.ship_type_id)),
        Err(_) => None,
    };
    (location_name, ship_name)
}

/// Design section 8.2 identity check: a market bundle applies only
/// when generation, selected type, region, and active character all
/// still match the stamped selection.
fn market_result_matches(state: &AppState, generation: u64, selection: &MarketSelection) -> bool {
    generation == state.market_generation
        && Some(selection.type_id) == state.market_selected_type_id
        && selection.region_id == state.market_region_id
        && selection.character_id == state.active_character_id
}

/// PI design section 7.3 identity check: a colony detail result
/// applies only when generation, selected planet, and active
/// character all still match the stamped selection, so a detail
/// fetched for a previous planet or character can never display.
fn planetary_result_matches(
    state: &AppState,
    generation: u64,
    selection: &PlanetSelection,
) -> bool {
    generation == state.planetary_generation
        && Some(selection.planet_id) == state.planetary_selected_planet_id
        && Some(selection.character_id) == state.active_character_id
}

/// Fittings design section 7.2 selection merge: a successful list
/// is the only evidence that may clear the selection — it is stale
/// only when it names a fitting and the fresh `Ok` list no longer
/// carries that `fitting_id`. A failed list proves nothing, so the
/// selection survives a section error untouched (planetary rule).
fn fittings_selection_is_stale(
    selected: Option<i64>,
    fittings_list: &SectionResult<Vec<CharacterFitting>>,
) -> bool {
    matches!((fittings_list, selected), (Ok(list), Some(id)) if !list.iter().any(|f| f.fitting_id == id))
}

/// Fittings design section 7.3 observed-reality arm: the fittings
/// section already returned a scope refusal this session while the
/// step-up request asks for the fittings scope, so stored token
/// metadata claiming the grant is stale and the already-granted
/// shortcut must not be taken (it would loop the panel's own
/// Re-authorize button without ever opening the browser).
fn fittings_stepup_observed(request_scopes: &[String], state: &AppState) -> bool {
    request_scopes
        .iter()
        .any(|scope| EveConfig::FITTINGS_SCOPES.contains(&scope.as_str()))
        && matches!(&state.fittings, LoadState::Ready(d) if d.needs_fittings_stepup())
}

/// Structure-names design section 5.4 observed-reality arm: a
/// name-resolution pass already found user-visible structure
/// locations lacking the structures scope while the step-up
/// request asks for that scope, so stored token metadata
/// claiming the grant is stale and the already-granted
/// shortcut must not be taken (it would loop the banner's own
/// Re-authorize button without ever opening the browser).
fn structures_stepup_observed(request_scopes: &[String], state: &AppState) -> bool {
    request_scopes
        .iter()
        .any(|scope| EveConfig::STRUCTURE_SCOPES.contains(&scope.as_str()))
        && state.structures_needs_reauthorize
}

/// Fittings-write design section 3.4 observed-reality arm: a
/// write already observed a live 401/403 this session (which
/// set the write flag at landing) while the step-up request
/// asks for the write scope, so stored token metadata
/// claiming the grant is stale and the already-granted
/// shortcut must not be taken.
/// Mining observed-reality arm (card #648): a mining fetch already
/// returned a scope refusal this session while the step-up asks for
/// the mining scope.
fn mining_stepup_observed(request_scopes: &[String], state: &AppState) -> bool {
    request_scopes
        .iter()
        .any(|scope| EveConfig::MINING_SCOPES.contains(&scope.as_str()))
        && (state.mining_needs_reauthorize
            || matches!(&state.mining, LoadState::Ready(d) if d.needs_mining_stepup()))
}

fn fittings_write_stepup_observed(request_scopes: &[String], state: &AppState) -> bool {
    request_scopes
        .iter()
        .any(|scope| EveConfig::FITTINGS_WRITE_SCOPES.contains(&scope.as_str()))
        && state.fittings_write_needs_reauthorize
}

/// Waypoint observed-reality arm (#645): a confirmed
/// waypoint send already refused for the missing write
/// scope this session while the step-up asks for it.
fn waypoint_stepup_observed(request_scopes: &[String], state: &AppState) -> bool {
    request_scopes
        .iter()
        .any(|scope| EveConfig::WAYPOINT_SCOPES.contains(&scope.as_str()))
        && state.starmap_waypoint_needs_reauthorize
}

/// Whether a confirmed waypoint send may start (#645
/// repair, P2-4). Pure so the guardrail ordering is
/// unit-testable without backends: demo refuses first,
/// then a send already in flight, then unwired
/// backends, then the stored-scope guard. Only
/// `Proceed` may touch HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaypointStart {
    Proceed,
    RefuseDemo,
    RefuseInFlight,
    RefuseNoBackends,
    RefuseScope,
}

fn waypoint_start_decision(
    demo: bool,
    in_flight: bool,
    backends_wired: bool,
    granted_scopes: &[String],
) -> WaypointStart {
    if demo {
        return WaypointStart::RefuseDemo;
    }
    if in_flight {
        return WaypointStart::RefuseInFlight;
    }
    if !backends_wired {
        return WaypointStart::RefuseNoBackends;
    }
    // The request exists only after the view's explicit
    // confirmation, so `confirmed` is the drained flag
    // itself; the guard still re-checks the grant as
    // the last word before HTTP.
    match crate::starmap::waypoint_guard::authorize_waypoint(true, granted_scopes, demo) {
        Ok(()) => WaypointStart::Proceed,
        Err(_) => WaypointStart::RefuseScope,
    }
}

/// Whether a landed waypoint result is stale: wrong
/// generation (a newer send or a character transition
/// superseded it) or a different character than the
/// active one. Stale results mutate nothing.
fn waypoint_result_stale(
    result_generation: u64,
    current_generation: u64,
    result_character_id: i64,
    active_character_id: Option<i64>,
) -> bool {
    result_generation != current_generation || active_character_id != Some(result_character_id)
}

/// Decide what applying one `FittingWriteDone` mutates, before
/// the landing handler mutates anything (write design section
/// 8). Always clears the flight; a character mismatch drops
/// the result whole (no status, no refresh); a matching
/// landing outside `Saved`/`Deleted`/`Unknown`/`AlreadyGone`
/// queues no refresh because the server state provably did
/// not change.
struct FittingWriteLanding {
    stale: bool,
    status: Option<String>,
    queue_refresh: bool,
    record_pending: Option<(i64, i64)>,
    set_reauthorize: bool,
}

/// Why a confirmed fitting write must not start (write design
/// section 7.2 refusal table). Pure so the refusal order — and
/// with it single-flight and zero-HTTP-before-scope — is
/// table-testable instead of inspection-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FittingWriteRefusal {
    Demo,
    AuthBusy,
    FlightActive,
    UnknownCharacter,
    NotActive,
    BackendsMissing,
    ScopeAbsent,
}

impl FittingWriteRefusal {
    /// The exact status line the refusal shows. These are the
    /// design's locked strings; the view never words them itself.
    fn status_message(&self) -> &'static str {
        match self {
            FittingWriteRefusal::Demo => {
                "Demo mode uses sample data. Saving or deleting fittings in EVE is disabled."
            }
            FittingWriteRefusal::AuthBusy => {
                "Finish sign-in in your browser before changing fittings in EVE."
            }
            FittingWriteRefusal::FlightActive => {
                "A fitting change is already in progress. Wait for it to finish."
            }
            FittingWriteRefusal::UnknownCharacter => {
                "That character is no longer in Vardis. Nothing was sent to EVE."
            }
            FittingWriteRefusal::NotActive => {
                "The active character changed. Nothing was sent to EVE."
            }
            FittingWriteRefusal::BackendsMissing => {
                "Fitting changes are unavailable: live backends not wired."
            }
            FittingWriteRefusal::ScopeAbsent => {
                "Saving and deleting fittings needs one more EVE permission. Re-authorize in the Fittings view."
            }
        }
    }
}

/// Inputs to the refusal decision, captured by the shell before
/// any spawn. `scope_granted` is only consulted after every
/// earlier refusal, so the shell may pass `false` for it whenever
/// the backends (and thus the token-metadata read) are absent.
#[derive(Debug, Clone, Copy)]
struct FittingWriteStart {
    demo: bool,
    auth_busy: bool,
    flight_active: bool,
    character_known: bool,
    is_active: bool,
    backends_wired: bool,
    scope_granted: bool,
}

/// Decide whether a confirmed write may start. Order is the
/// design refusal order: demo, sign-in busy, flight already
/// active, character gone, active character changed, no
/// backends, write scope absent. `None` means start exactly one
/// write. Every `Some` refusal is synchronous: no flight record,
/// no spawn, no HTTP.
fn decide_fitting_write_start(start: FittingWriteStart) -> Option<FittingWriteRefusal> {
    if start.demo {
        return Some(FittingWriteRefusal::Demo);
    }
    if start.auth_busy {
        return Some(FittingWriteRefusal::AuthBusy);
    }
    if start.flight_active {
        return Some(FittingWriteRefusal::FlightActive);
    }
    if !start.character_known {
        return Some(FittingWriteRefusal::UnknownCharacter);
    }
    if !start.is_active {
        return Some(FittingWriteRefusal::NotActive);
    }
    if !start.backends_wired {
        return Some(FittingWriteRefusal::BackendsMissing);
    }
    if !start.scope_granted {
        return Some(FittingWriteRefusal::ScopeAbsent);
    }
    None
}

/// Why portrait fetches must not start (portrait design section
/// 5). Pure so the refusal order — demo first (zero network calls,
/// placeholder states), then missing backends — is table-testable
/// instead of inspection-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortraitStartRefusal {
    Demo,
    BackendsMissing,
}

/// Decide whether drained portrait requests may spawn. `None` means
/// spawn one task per requested id. In demo mode the queue is
/// drained without spawning, so demo makes zero network calls; with
/// no live backends or runtime the requests become `Failed` so
/// views show the failure placeholder instead of spinning forever.
fn decide_portrait_start(demo: bool, backends_wired: bool) -> Option<PortraitStartRefusal> {
    if demo {
        return Some(PortraitStartRefusal::Demo);
    }
    if !backends_wired {
        return Some(PortraitStartRefusal::BackendsMissing);
    }
    None
}

/// Where skill-plan loads and actions go (skill-plans design
/// section 9). Demo is checked **first**, so the live-database arm
/// is unreachable in demo even when a database is open: demo plan
/// data can never reach the live database. Plans need only the
/// local database, never the network, so `backends_wired` here is
/// `backends.is_some()` — no runtime is involved at any point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillPlanRoute {
    DemoMemory,
    LiveDatabase,
    Unavailable,
}

fn decide_skill_plan_route(demo: bool, backends_wired: bool) -> SkillPlanRoute {
    if demo {
        return SkillPlanRoute::DemoMemory;
    }
    if backends_wired {
        SkillPlanRoute::LiveDatabase
    } else {
        SkillPlanRoute::Unavailable
    }
}

/// Outcome of applying one drained plan action, in the shared
/// vocabulary of storage and the demo applier (design section
/// 11.2 point 4): created id / applied / no longer there.
enum SkillPlanApplyOutcome {
    Created(i64),
    Applied,
    NotFound,
}

/// Repository `bool` in the shared outcome vocabulary: `false`
/// means the plan row was no longer there for that character.
fn bool_outcome(applied: bool) -> SkillPlanApplyOutcome {
    if applied {
        SkillPlanApplyOutcome::Applied
    } else {
        SkillPlanApplyOutcome::NotFound
    }
}

/// Section 8.7 success wording per action kind. No plan name or
/// description ever appears in a status string (section 10).
fn skill_plan_success_status(action: &SkillPlanAction) -> &'static str {
    match action {
        SkillPlanAction::Create { .. } => "Skill plan created.",
        SkillPlanAction::UpdateText { .. } => "Skill plan renamed.",
        SkillPlanAction::DeletePlan { .. } => "Skill plan deleted.",
        SkillPlanAction::ReplaceEntries { .. } => "Skill plan updated.",
    }
}

/// Return `true` when `(kind, id)` is still authorized by `image_id_known`.
/// Otherwise drop any stale `PortraitState::Loading` marker (preserving any
/// already-`Ready` image) so re-selecting the entity later can fetch again
/// instead of sticking on `Loading`.
fn clear_loading_if_unknown(state: &mut AppState, kind: ImageKind, id: i64) -> bool {
    if state.image_id_known(kind, id) {
        return true;
    }
    if matches!(
        state.portraits.get(&(kind, id)),
        Some(PortraitState::Loading)
    ) {
        tracing::debug!(
            "[PORTRAIT] clearing stale Loading state for unknown kind={} id={}",
            kind.as_str(),
            id
        );
        state.portraits.remove(&(kind, id));
    }
    false
}

/// Image landing (portrait design section 5): insert the result
/// under its own `(kind, id)` only when that entity is still known
/// per `AppState::image_id_known`, returning whether it applied.
/// The keyed insert is the whole correctness argument for
/// switched-away characters — a late result writes its own slot
/// and can never paint the active character's image, because the
/// kind is part of the key — while a result for an unknown or
/// no-longer-referenced id is dropped whole (the `Refreshed`
/// summary precedent).
fn apply_portrait_landing(
    state: &mut AppState,
    kind: ImageKind,
    id: i64,
    image: Result<Arc<image::DynamicImage>, PortraitError>,
) -> bool {
    if !clear_loading_if_unknown(state, kind, id) {
        return false;
    }
    match image {
        Ok(image) => {
            state
                .portraits
                .insert((kind, id), PortraitState::Ready(image));
        }
        Err(e) => {
            tracing::warn!(
                "[PORTRAIT] image fetch failed kind={} id={} error={}",
                kind.as_str(),
                id,
                e
            );
            // A slow failed fetch (e.g. from before a remove/re-add)
            // must not overwrite an image that already landed.
            if !matches!(
                state.portraits.get(&(kind, id)),
                Some(PortraitState::Ready(_))
            ) {
                state.portraits.insert((kind, id), PortraitState::Failed);
            }
        }
    }
    true
}

fn decide_fitting_write_landing(
    state: &AppState,
    character_id: i64,
    kind: FittingWriteKind,
    generation: u64,
    outcome: &FittingWriteOutcome,
) -> FittingWriteLanding {
    if Some(character_id) != state.active_character_id
        || generation != state.fittings_write_generation
    {
        return FittingWriteLanding {
            stale: true,
            status: None,
            queue_refresh: false,
            record_pending: None,
            set_reauthorize: false,
        };
    }
    match outcome {
        FittingWriteOutcome::Saved { fitting_id } => FittingWriteLanding {
            stale: false,
            status: Some("Saved the fitting to EVE. Refreshing your fitting list...".to_string()),
            queue_refresh: true,
            record_pending: Some((character_id, *fitting_id)),
            set_reauthorize: false,
        },
        FittingWriteOutcome::Deleted { .. } => FittingWriteLanding {
            stale: false,
            status: Some(
                "Deleted the fitting from EVE. Refreshing your fitting list...".to_string(),
            ),
            queue_refresh: true,
            record_pending: None,
            set_reauthorize: false,
        },
        FittingWriteOutcome::Failed {
            class,
            needs_reauthorize,
        } => FittingWriteLanding {
            stale: false,
            status: Some(fitting_write_status_message(
                kind,
                *class,
                *needs_reauthorize,
            )),
            queue_refresh: matches!(
                class,
                WriteFailureClass::Unknown | WriteFailureClass::AlreadyGone
            ),
            record_pending: None,
            set_reauthorize: *needs_reauthorize,
        },
    }
}

/// Fixed status wording for a failed write (write design
/// section 9.2). No fitting name, no numeric id, no server
/// error text ever appears here; the only number is the
/// rate-limit reset duration.
fn fitting_write_status_message(
    kind: FittingWriteKind,
    class: WriteFailureClass,
    needs_reauthorize: bool,
) -> String {
    if needs_reauthorize {
        return match kind {
            FittingWriteKind::Save => "EVE refused the save: this character has not granted fitting changes. Re-authorize in the Fittings view.".to_string(),
            FittingWriteKind::Delete => "EVE refused the delete: this character has not granted fitting changes. Re-authorize in the Fittings view.".to_string(),
        };
    }
    match class {
        WriteFailureClass::AlreadyGone => {
            "That fitting is already gone from EVE. Refreshing your fitting list...".to_string()
        }
        WriteFailureClass::RateLimited { reset_secs } => {
            // A missing reset header arrives as 0; never tell the
            // user to wait zero seconds.
            let wait = if reset_secs == 0 {
                "wait a few seconds".to_string()
            } else {
                format!("wait {reset_secs} seconds")
            };
            format!(
                "EVE is rate-limiting requests. Nothing was {}; {wait} and try again.",
                match kind {
                    FittingWriteKind::Save => "saved",
                    FittingWriteKind::Delete => "deleted",
                }
            )
        }
        WriteFailureClass::Unknown => match kind {
            FittingWriteKind::Save => "The save may or may not have reached EVE. Check the refreshed fitting list before saving again, so you do not create a duplicate.".to_string(),
            FittingWriteKind::Delete => "The delete may or may not have reached EVE. Check the refreshed fitting list; if the fitting is still there, you can delete it again.".to_string(),
        },
        WriteFailureClass::NotSent => {
            "Nothing was sent to EVE. Check the connection and try again.".to_string()
        }
        WriteFailureClass::Definitive => match kind {
            FittingWriteKind::Save => {
                "EVE refused the save and nothing was saved. See the log for details.".to_string()
            }
            FittingWriteKind::Delete => {
                "EVE refused the delete and nothing was deleted. See the log for details.".to_string()
            }
        },
    }
}

/// Write design section 8.1: apply a just-saved fitting id to
/// the selection when the first judged refresh names it. Only
/// an `Ok` list for the stamped character judges the pending
/// value; an `Err` list proves nothing (the pending value
/// survives), and a refresh for another character is ignored.
/// Returns the pending value to keep and the fitting id to
/// select.
fn apply_pending_fitting_selection(
    pending: Option<(i64, i64)>,
    applied_character_id: i64,
    fittings_list: &SectionResult<Vec<CharacterFitting>>,
) -> (Option<(i64, i64)>, Option<i64>) {
    let Some((character_id, fitting_id)) = pending else {
        return (None, None);
    };
    if character_id != applied_character_id {
        return (Some((character_id, fitting_id)), None);
    }
    let Ok(list) = fittings_list else {
        return (Some((character_id, fitting_id)), None);
    };
    if list.iter().any(|f| f.fitting_id == fitting_id) {
        (None, Some(fitting_id))
    } else {
        (None, None)
    }
}

/// Freshness check for item-name lookups: applies only when its dedicated
/// lookup generation is current and its text matches the (trimmed) search box.
fn market_lookup_is_current(state: &AppState, generation: u64, query: &str) -> bool {
    generation == state.market_lookup_generation && query == state.market_search.trim()
}

/// Rail key hint per view (exploration design section 6.2): indices
/// 0-8 keep digits 1-9, Settings (index 9) keeps 0, and the eleventh
/// view takes the mnemonic letter E. Deriving the digit from
/// `(idx + 1) % 10` would print "1" for Exploration, colliding with
/// Dashboard, so the hint comes from the view itself.
/// Single-key hint by `View::ALL` position: the first
/// eleven views keep keys 1-9, 0, E forever; views added
/// later (index >= 11) get no digit — they are reached
/// through workspaces and Quick-Sight (#652 extensible
/// navigation), never by stealing an existing key.
fn view_key_hint(view: View) -> &'static str {
    match view.index() {
        0 => "1",
        1 => "2",
        2 => "3",
        3 => "4",
        4 => "5",
        5 => "6",
        6 => "7",
        7 => "8",
        8 => "9",
        9 => "0",
        10 => "E",
        _ => "·",
    }
}

/// Restore a persisted `startup_view` label (design section 6.4): the
/// saved string is matched against `View::label()` values, so the
/// appended "Exploration" label can never reinterpret a label saved
/// before it existed; an unknown label falls back to Dashboard.
fn view_for_startup_label(saved: &str) -> View {
    View::ALL
        .iter()
        .find(|v| v.label() == saved)
        .copied()
        .unwrap_or(View::Dashboard)
}

/// One-time startup load of the bundled fitting-types catalogue
/// (fittings-import design section 10): success stores the validated
/// catalogue and logs its count once; any failure logs a `[FITTING]`
/// warning and stores `None`, so the import panel shows its fixed
/// catalogue-unavailable sentence instead of treating an empty
/// catalogue as valid (the Exploration rule, not the `Sde` fallback).
fn fitting_types_load(result: crate::error::AppResult<FittingTypes>) -> Option<Arc<FittingTypes>> {
    match result {
        Ok(catalogue) => {
            tracing::info!(
                "[FITTING] bundled fitting types loaded types={}",
                catalogue.type_count()
            );
            Some(Arc::new(catalogue))
        }
        Err(e) => {
            tracing::warn!("[FITTING] bundled fitting types failed to load: {}", e);
            None
        }
    }
}

// Industry and planet-schematics startup loading now lives in
// `IndustryRef::shared_bundled` / `PlanetSchematicsRef::shared_bundled`
// (#641 repair): same count-once success log and `None`-on-failure
// contract, parsed at most once per process instead of per app.

/// One-time startup load of the bundled Exploration reference
/// (design sections 5.2 and 9): success stores the validated
/// catalogue and logs its counts once; any failure becomes the
/// whole-view error state with the fixed section 8.4 sentence.
/// Unlike the Sde load there is no empty-default fallback: an empty
/// reference presented as valid data is exactly the failure this
/// slice forbids. Demo and live modes both take this path, so demo
/// routing stays zero-network and the catalogue is identical.
fn exploration_load_state(
    result: crate::error::AppResult<ExplorationRef>,
) -> LoadState<ExplorationData> {
    match result {
        Ok(reference) => {
            tracing::info!(
                "[EXPLORE] bundled exploration reference loaded sde_build={} types={} systems={} effects={} statics={}",
                reference.manifest.sde_build,
                reference.types.len(),
                reference.systems.len(),
                reference.effects.len(),
                reference.statics.len()
            );
            LoadState::Ready(ExplorationData {
                reference: Arc::new(reference),
            })
        }
        Err(e) => {
            tracing::warn!(
                "[EXPLORE] bundled exploration reference failed to load: {}",
                e
            );
            LoadState::Error(crate::ui::exploration::EXPLORATION_ERROR.to_string())
        }
    }
}

/// Fill skills/wallet/summary state from the last persisted refresh so a
/// live launch renders cached data before (or without) network access.
fn load_cached_state(
    conn: &rusqlite::Connection,
    sde: &Sde,
    state: &mut AppState,
    character_id: i64,
) {
    let queue_rows = repositories::list_skill_queue(conn, character_id).unwrap_or_default();
    if !state.demo {
        state.plan_impact = crate::sde::impact::load_report(conn, character_id).unwrap_or_default();
    }
    let skill_rows = repositories::list_character_skills(conn, character_id).unwrap_or_default();
    if !queue_rows.is_empty() || !skill_rows.is_empty() {
        tracing::info!(
            "[DB] cached skills loaded character_id={} skills={} queue={}",
            character_id,
            skill_rows.len(),
            queue_rows.len()
        );
        state.skills = LoadState::Ready(SkillsData {
            skills: CharacterSkills {
                skills: skill_rows
                    .iter()
                    .map(|r| Skill {
                        skill_id: r.skill_id,
                        active_skill_level: r.active_skill_level,
                        trained_skill_level: r.trained_skill_level,
                        skillpoints_in_skill: r.skillpoints_in_skill,
                    })
                    .collect(),
                total_sp: repositories::total_skillpoints(conn, character_id).unwrap_or_default(),
                unallocated_sp: None,
            },
            queue: queue_rows
                .iter()
                .map(|r| SkillQueueItem {
                    skill_id: r.skill_id,
                    finished_level: r.finished_level,
                    queue_position: r.queue_position,
                    start_date: r.start_date.clone(),
                    finish_date: r.finish_date.clone(),
                    ..Default::default()
                })
                .collect(),
        });
    }
    if let Ok(Some(balance)) = repositories::wallet_balance(conn, character_id) {
        tracing::info!("[DB] cached wallet loaded character_id={}", character_id);
        state.wallet = LoadState::Ready(WalletData {
            balance,
            journal: repositories::list_journal(conn, character_id)
                .unwrap_or_default()
                .iter()
                .map(|r| WalletJournalItem {
                    id: r.id,
                    amount: r.amount,
                    balance: r.balance,
                    date: r.date.clone(),
                    description: r.description.clone(),
                    ref_type: r.ref_type.clone(),
                    first_party_id: r.first_party_id,
                    second_party_id: r.second_party_id,
                    ..Default::default()
                })
                .collect(),
            transactions: repositories::list_transactions(conn, character_id)
                .unwrap_or_default()
                .iter()
                .map(|r| WalletTransactionItem {
                    transaction_id: r.transaction_id,
                    journal_ref_id: r.journal_ref_id,
                    date: r.date.clone(),
                    type_id: r.type_id,
                    quantity: r.quantity,
                    unit_price: r.unit_price,
                    is_buy: r.is_buy,
                    is_personal: r.is_personal,
                    client_id: r.client_id,
                    location_id: r.location_id,
                })
                .collect(),
            loyalty: repositories::list_loyalty(conn, character_id)
                .unwrap_or_default()
                .iter()
                .map(|r| LoyaltyPointItem {
                    corporation_id: r.corporation_id,
                    loyalty_points: r.loyalty_points,
                })
                .collect(),
        });
        let now = chrono::Utc::now();
        let mut sorted_queue: Vec<&repositories::SkillQueueRow> = queue_rows.iter().collect();
        sorted_queue.sort_by_key(|q| q.queue_position);
        let training = sorted_queue
            .iter()
            .copied()
            .find(|q| match q.finish_date.as_deref() {
                None => true,
                Some(raw) => ui::widgets::parse_esi_date(raw)
                    .map(|dt| dt > now)
                    .unwrap_or(false),
            })
            .or_else(|| sorted_queue.first().copied());
        // Preserve in-session resolved location/ship across character switches;
        // SQLite does not persist them and wiping them here would regress the
        // character back to "not loaded" if offline or while refresh runs.
        let (location_name, ship_name) = state
            .summaries
            .get(&character_id)
            .map(|existing| (existing.location_name.clone(), existing.ship_name.clone()))
            .unwrap_or((None, None));
        tracing::debug!(
            "[DB] cached summary loaded character_id={} preserved_location={} preserved_ship={}",
            character_id,
            location_name.is_some(),
            ship_name.is_some()
        );
        state.summaries.insert(
            character_id,
            CharacterSummary {
                balance: Some(balance),
                training_skill_name: training.map(|q| sde.skill_name(q.skill_id)),
                training_finish_date: training.and_then(|q| q.finish_date.clone()),
                queue_len: Some(queue_rows.len()),
                total_sp: Some(
                    repositories::total_skillpoints(conn, character_id).unwrap_or_default(),
                ),
                location_name,
                ship_name,
            },
        );
    }
    if let Some(row) = state
        .characters
        .iter()
        .find(|c| c.character_id == character_id)
        .cloned()
    {
        let info = CharacterPublicInfo {
            name: row.name,
            corporation_id: row.corporation_id,
            alliance_id: row.alliance_id,
            ..Default::default()
        };
        state.dashboard = LoadState::Ready(info.clone());
        state.character_detail = LoadState::Ready(info);
    }
    coverage::restore(conn, state, character_id);
}

impl MimirApp {
    /// The installed demo uses embedded data only. Construct the live service
    /// graph lazily if the pilot explicitly leaves demo in Settings.
    pub fn for_desktop(
        demo: bool,
        log_buffer: Arc<Mutex<Vec<String>>>,
        runtime: Option<tokio::runtime::Runtime>,
    ) -> Self {
        let backends = if demo {
            tracing::info!("[STARTUP] offline demo, skipping live storage and network clients");
            None
        } else {
            Backends::open_live()
        };
        let mut app = Self::new(demo, log_buffer, runtime, backends);
        app.open_live_on_demo_exit = demo;
        app.mac_key_hints = cfg!(target_os = "macos");
        app
    }

    pub fn new(
        demo: bool,
        log_buffer: Arc<Mutex<Vec<String>>>,
        runtime: Option<tokio::runtime::Runtime>,
        backends: Option<Backends>,
    ) -> Self {
        Self::with_ai_secrets(
            demo,
            log_buffer,
            runtime,
            backends,
            Arc::new(crate::ai::KeyringSecretStore),
        )
    }

    /// [`MimirApp::new`] with the AI key store supplied, so a test
    /// can count every read from the first line of startup on.
    pub(crate) fn with_ai_secrets(
        demo: bool,
        log_buffer: Arc<Mutex<Vec<String>>>,
        runtime: Option<tokio::runtime::Runtime>,
        backends: Option<Backends>,
        ai_secrets: Arc<dyn crate::ai::SecretStore>,
    ) -> Self {
        tracing::info!("[STARTUP] MimirApp::new demo={}", demo);
        let sde = Sde::load_bundled().unwrap_or_else(|e| {
            tracing::warn!("[SKILLS] bundled SDE failed to load: {}", e);
            Sde::default()
        });
        // Process-shared immutable catalogues (#641
        // repair): parsed once per process instead of per
        // app construction. The clipboard lazy retry
        // below still re-loads fresh when startup failed.
        let fitting_types = FittingTypes::shared_bundled();
        let industry_data = IndustryRef::shared_bundled();
        let planet_schematics = PlanetSchematicsRef::shared_bundled();
        let (raw_tx, rx) = std::sync::mpsc::channel();
        let tx = BackendSender::new(raw_tx);
        let open_live_on_demo_exit =
            demo && backends.as_ref().is_some_and(|b| b.jwt_verifier.is_none());
        let mut state = AppState::new(demo);
        // Bundled offline reference, loaded exactly once (design
        // section 9): identical in demo and live modes, never
        // refetched, and independent of characters and network.
        state.exploration = exploration_load_state(ExplorationRef::load_bundled());
        // Bundled skill catalogue ids as a fetch-authorization
        // source (skill-icons design section 4): installed once
        // with the SDE; an SDE that failed to load installs an
        // empty set and authorizes nothing.
        state.install_skill_catalogue_type_ids(&sde);
        let mut resolver = if demo {
            crate::demo::data::demo_resolver().unwrap_or_else(|e| {
                tracing::warn!("[DEMO] demo resolver failed: {}", e);
                NameResolver::new()
            })
        } else {
            NameResolver::new()
        };
        let mut demo_bundle = None;
        let mut persisted_startup_view: Option<String> = None;
        let mut tiles_trees: [Option<egui_tiles::Tree<View>>; 4] = [None, None, None, None];
        let mut active_workspace = ui::tiles::Workspace::default();
        let mut persisted_tiles_layout: Option<String> = None;
        let mut persisted_sde_base_url: Option<String> = None;
        let mut persisted_eve_logs_dir: Option<String> = None;
        let mut persisted_daemon_logs_enabled: Option<String> = None;
        let mut persisted_viewport_popouts: Option<String> = None;
        if let Some(b) = &backends {
            if let Ok(conn) = b.db.lock() {
                // Demo data stays in memory from the bundled fixtures; it is
                // never seeded into the live database, so invented characters
                // cannot leak into a later live launch.
                if demo {
                    tracing::info!(
                        "[DEMO] demo uses bundled in-memory data; live database untouched"
                    );
                }
                match resolver.hydrate_from_db(&conn) {
                    Ok(n) => tracing::info!("[ESI] hydrated {} cached universe names", n),
                    Err(e) => tracing::warn!("[ESI] name hydrate failed: {}", e),
                }
                if !demo {
                    // One-time cleanup for databases polluted by earlier demo
                    // seeding: drop rows whose id AND name match the bundle.
                    if let Ok(bundle) = crate::demo::data::load_demo_bundle() {
                        for demo_char in &bundle.characters {
                            if let Ok(Some(row)) =
                                repositories::get_character(&conn, demo_char.character_id)
                            {
                                if row.name == demo_char.name {
                                    tracing::warn!(
                                        "[DEMO] removing polluted demo character row {}",
                                        row.name
                                    );
                                    let _ = repositories::delete_character(
                                        &conn,
                                        demo_char.character_id,
                                    );
                                }
                            }
                        }
                    }
                    match repositories::list_characters(&conn) {
                        Ok(mut rows) => {
                            tracing::info!("[CHAR] loaded {} stored characters", rows.len());
                            let had_explicit_active = rows.iter().any(|r| r.is_active);
                            let active = rows
                                .iter()
                                .find(|r| r.is_active)
                                .or_else(|| rows.first())
                                .map(|r| r.character_id);
                            for c in &mut rows {
                                c.is_active = Some(c.character_id) == active;
                            }
                            if let Some(active_id) = active {
                                if !had_explicit_active {
                                    tracing::info!(
                                        "[CHAR] defaulting active pilot on live startup"
                                    );
                                    let _ = repositories::set_active_character(&conn, active_id);
                                }
                            }
                            state.active_character_id = active;
                            state.characters = rows;
                            state.load_station_stock(&conn);
                        }
                        Err(e) => tracing::warn!("[CHAR] list_characters failed: {}", e),
                    }
                    // Offline-first: render last persisted skills/wallet for
                    // the active character immediately; the startup refresh
                    // replaces them when the network answers.
                    if let Some(active_id) = state.active_character_id {
                        load_cached_state(&conn, &sde, &mut state, active_id);
                        for id in state
                            .characters
                            .iter()
                            .map(|c| c.character_id)
                            .filter(|id| *id != active_id)
                            .collect::<Vec<_>>()
                        {
                            coverage::restore(&conn, &mut state, id);
                        }
                    }
                }
                if let Ok(Some(saved)) = repositories::get_setting(&conn, "startup_view") {
                    persisted_startup_view = Some(saved.clone());
                    let view = view_for_startup_label(&saved);
                    tracing::info!("[STARTUP] applying saved startup view {}", saved);
                    state.startup_view = view;
                    state.view = view;
                }
                if !demo {
                    if let Ok(saved) = repositories::get_setting(&conn, crate::audio::SETTINGS_KEY)
                    {
                        state.audio.settings =
                            crate::audio::AudioSettings::restore(saved.as_deref());
                    }
                    if let Ok(saved) = repositories::get_setting(&conn, "sde_base_url") {
                        persisted_sde_base_url = saved.clone();
                        if let Some(saved) = saved {
                            tracing::info!("[SDE] applying saved SDE base URL from settings");
                            state.sde_base_url = saved;
                        }
                    }
                    if let Ok(saved) = repositories::get_setting(&conn, "eve_logs_dir") {
                        persisted_eve_logs_dir = saved.clone();
                        if let Some(saved) = saved {
                            tracing::info!("[DAEMON] applying saved EVE logs directory");
                            state.eve_logs_dir = saved;
                        }
                    }
                    if let Ok(saved) = repositories::get_setting(&conn, "daemon_logs_enabled") {
                        persisted_daemon_logs_enabled = saved.clone();
                        if let Some(saved) = saved {
                            tracing::info!("[DAEMON] applying saved log watcher preference");
                            state.daemon_logs_enabled = saved == "true";
                        }
                    }
                    if let Ok(Some(saved)) = repositories::get_setting(&conn, "tiles_layout") {
                        match ui::tiles::restore_layouts(&saved) {
                            Some((restored, active)) => {
                                tracing::info!("[UI] restored saved workspace layout");
                                tiles_trees = restored;
                                active_workspace = active;
                                persisted_tiles_layout = Some(saved);
                            }
                            None => {
                                tracing::warn!(
                                    "[UI] saved workspace layout unreadable; using presets"
                                );
                            }
                        }
                    }
                    if let Ok(Some(saved)) =
                        repositories::get_setting(&conn, crate::app::viewports::SETTINGS_KEY)
                    {
                        match crate::app::viewports::ViewportState::from_persisted_json(&saved) {
                            Some(restored) => {
                                tracing::info!(
                                    "[UI] restored saved pop-out windows detached={}",
                                    restored.detached_views().len()
                                );
                                state.viewports = restored;
                                persisted_viewport_popouts = Some(saved);
                            }
                            None => {
                                tracing::warn!(
                                    "[UI] saved pop-out state unreadable; starting docked"
                                );
                            }
                        }
                    }
                }
            }
            if !demo {
                if let Ok(mut conn) = b.db.lock() {
                    match ensure_embedded_baseline(&mut conn).and_then(|_| read_snapshot(&conn)) {
                        Ok(snapshot) => {
                            show_installed_sde(&mut state, snapshot);
                            state.sde_status = if state.characters.is_empty() {
                                "Local data loaded. Check for updates in Settings.".into()
                            } else {
                                "Local data loaded. Checking for updates.".into()
                            };
                        }
                        Err(_) => tracing::warn!("[SDE] could not load local reference data"),
                    }
                }
            }
            resolver.attach(b.esi.clone(), b.db.clone());
        }
        if demo {
            tracing::info!("[DEMO] seeding demo state");
            demo_bundle = crate::demo::data::seed_and_load(&mut state);
        } else {
            // Startup reads nothing from the keychain (#712 repair).
            // The keyring has no way to ask whether a key exists
            // without reading its value, so the key's status stays
            // unknown until the pilot saves or removes one, or an
            // explicit Generate reads it after its own checks pass.
            tracing::debug!("[AI] byok key status left unknown at startup");
        }
        // Parse the shared catalogue off-thread. Wake the shell when the
        // handle lands so views can read it without blocking startup.
        let (dogma_tx, dogma_receiver) = std::sync::mpsc::channel();
        let wake = tx.clone();
        std::thread::spawn(move || {
            // Parse the ship engine's data here, before a fitting asks for it.
            crate::dogma::Catalogue::bundled();
            if dogma_tx
                .send(crate::fitting::dogma_catalogue::shared_bundled_dogma())
                .is_ok()
            {
                wake.request_repaint();
            }
        });
        let last_active_id = state.active_character_id;
        let last_active_generation = state.active_character_generation;
        let mut app = Self {
            persisted_audio: state.audio.settings.clone(),
            state,
            sde,
            fitting_types,
            dogma_catalogue: None,
            dogma_load_failed: false,
            dogma_receiver: Some(dogma_receiver),
            wgpu_formats: None,
            industry_data,
            planet_schematics,
            resolver,
            log_buffer,
            runtime,
            ai_secrets,
            ai_key_revision: 0,
            basket_client: None,
            backends,
            demo_bundle,
            last_active_id,
            last_active_generation,
            last_demo_mode: demo,
            demo_mode: demo,
            open_live_on_demo_exit,
            refresh_generation: HashMap::new(),
            tx,
            rx,
            demo_names_loaded: false,
            persisted_startup_view,
            tiles_trees,
            mac_key_hints: true,
            active_workspace,
            demo_startup_workspace: None,
            persisted_tiles_layout,
            tiles_persist_pending_since: None,
            tiles_last_pointer_down: false,
            quick_sight: ui::quick_sight::QuickSight::default(),
            quick_sight_index: Vec::new(),
            persisted_sde_base_url,
            persisted_eve_logs_dir,
            persisted_daemon_logs_enabled,
            log_worker: None,
            committed_eve_logs_dir: None,
            clipboard: None,
            hotkeys: None,
            bound_shortcut: None,
            client_bindings: Default::default(),
            #[cfg(target_os = "macos")]
            client_deck: Default::default(),
            #[cfg(target_os = "macos")]
            persisted_strip: None,
            last_clipboard_poll: None,
            auth_task: None,
            corp_fetch_in_flight: false,
            campaigns_fetch_in_flight: false,
            portrait_textures: ui::portraits::PortraitImageCache::new(),
            starmap_universe: None,
            starmap_picker: None,
            starmap_load_failed: false,
            intel_parser: None,
            intel_kills_limit: crate::starmap::intel_fusion::KillsRateLimit::default(),
            trip_activity_limit: crate::starmap::intel_fusion::KillsRateLimit::default(),
            popout_bridge: Arc::new(Mutex::new(PopoutBridge::default())),
            persisted_viewport_popouts,
            viewport_persist_pending_since: None,
            tray: crate::app::tray::TrayHandle::new(),
            hud_backend: None,
            persisted_hud: None,
            dock_in_tray: false,
            quitting: false,
        };
        // The explicit startup view (saved preference or
        // --view applied later) decides the first workspace;
        // a restored layout keeps its trees either way.
        app.active_workspace = ui::tiles::Workspace::for_view(app.state.view);
        app.ensure_demo_names();
        // Skill plans are local data: present before first render,
        // offline included (design section 11.1 call point 1; the
        // live path already ran `load_cached_state` above and the
        // demo path already seeded its characters).
        app.load_skill_plans_into_state();
        if !demo && app.state.active_character_id.is_some() {
            app.state.request_refresh("startup");
        }
        // The empty dashboard offers a first offline task. Keep the update
        // check available in Settings without starting it before a pilot links.
        if !app.state.characters.is_empty()
            && app.backends.is_some()
            && app.runtime.is_some()
            && should_spawn_sde_sync(demo, &app.state.sde_base_url, app.state.sde_sync_in_flight)
        {
            tracing::info!("[SDE] startup sync queued");
            app.state.sde_sync_requested = true;
        }
        app
    }

    /// Attach the egui context so background workers can wake the UI thread
    /// as soon as async messages arrive.
    pub fn attach_egui_ctx(&self, ctx: egui::Context) {
        self.tx.attach_ctx(ctx);
    }

    /// Render one shell frame for the headless `egui_kittest`
    /// harness (`tests/ui_kittest/`); production frames go
    /// through `eframe::App::ui`, which needs a real `Frame`.
    pub fn show_shell_for_kittest(&mut self, ui: &mut egui::Ui) {
        tracing::debug!("[UI] kittest shell frame view={}", self.state.view.label());
        self.show_shell(ui);
    }

    /// Override the active view from CLI startup options (`--view`).
    pub fn apply_initial_view(&mut self, view: View) {
        tracing::info!(
            "[STARTUP] CLI --view override applied view={}",
            view.label()
        );
        if self.state.demo {
            let workspace = ui::tiles::Workspace::for_view(view);
            self.tiles_trees[workspace.index()] = Some(ui::tiles::demo_startup_tree(workspace));
            self.demo_startup_workspace = Some(workspace);
        }
        self.activate_view(view);
    }

    /// Tree for `workspace`, building its preset on first use.
    fn ensure_tree(&mut self, workspace: ui::tiles::Workspace) {
        let slot = &mut self.tiles_trees[workspace.index()];
        if slot.is_none() {
            *slot = Some(ui::tiles::default_tree(workspace));
        }
    }

    /// Switch the dock area to `workspace` and focus its
    /// first visible pane view (state.view follows).
    fn activate_workspace(&mut self, workspace: ui::tiles::Workspace) {
        self.active_workspace = workspace;
        self.ensure_tree(workspace);
        if let Some(tree) = self.tiles_trees[workspace.index()].as_ref() {
            for tile_id in tree.active_tiles() {
                if let Some(egui_tiles::Tile::Pane(view)) = tree.tiles.get(tile_id) {
                    let view = *view;
                    self.state.switch_view(view);
                    break;
                }
            }
        }
        tracing::debug!("[UI] workspace {}", workspace.label());
    }

    /// Focus `view`: switch to its preset workspace, make
    /// its pane the active tab, and record it as the
    /// current view. A restored layout missing the view
    /// resets that workspace to its preset (documented
    /// fallback; tabs are not closable in-session).
    pub fn activate_view(&mut self, view: View) {
        let workspace = ui::tiles::Workspace::for_view(view);
        self.active_workspace = workspace;
        self.ensure_tree(workspace);
        if let Some(tree) = self.tiles_trees[workspace.index()].as_mut() {
            if !ui::tiles::tree_contains(tree, view) {
                *tree = ui::tiles::default_tree(workspace);
            }
            tree.make_active(|_, tile| matches!(tile, egui_tiles::Tile::Pane(p) if *p == view));
        }
        self.state.switch_view(view);
    }

    /// Rebuild the Quick-Sight index from live state and
    /// bundled catalogues (names only; ids stay internal).
    fn rebuild_quick_sight_index(&mut self) {
        let characters: Vec<(i64, String)> = self
            .state
            .characters
            .iter()
            .map(|c| (c.character_id, c.name.clone()))
            .collect();
        let skill_names: Vec<String> = self.sde.types.iter().map(|t| t.type_name.clone()).collect();
        let ship_names: Vec<String> = self
            .fitting_types
            .as_deref()
            .map(|catalogue| {
                catalogue
                    .types
                    .iter()
                    .filter(|t| t.category_id == 6)
                    .map(|t| t.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let fitting_names: Vec<String> = match &self.state.fittings {
            crate::app::state::LoadState::Ready(data) => match &data.fittings {
                Ok(fittings) => fittings.iter().map(|f| f.name.clone()).collect(),
                Err(_) => Vec::new(),
            },
            _ => Vec::new(),
        };
        self.quick_sight_index =
            ui::quick_sight::build_index(&characters, &skill_names, &ship_names, &fitting_names);
    }

    fn apply_quick_sight_action(&mut self, action: ui::quick_sight::QuickSightAction) {
        use ui::quick_sight::QuickSightAction;
        match action {
            QuickSightAction::SwitchView(view) => self.activate_view(view),
            QuickSightAction::Session => {
                self.state.session.open();
                self.activate_view(View::Dashboard);
            }
            QuickSightAction::SwitchWorkspace(workspace) => self.activate_workspace(workspace),
            QuickSightAction::SelectCharacter(character_id) => {
                tracing::debug!("[UI] Quick-Sight character selected");
                self.state.set_active_character(character_id);
            }
        }
    }

    /// Persist workspace layouts when they changed (live
    /// mode only; demo never reads or writes layout state).
    /// Debounced: while the pointer is down (divider/tab
    /// drag) nothing is serialized or written; the write
    /// lands on pointer release or after 1s settled, and
    /// the frame loop repaints to revisit a pending write.
    fn persist_tiles_layout_if_changed(&mut self, pointer_down: bool) {
        let just_released = self.tiles_last_pointer_down && !pointer_down;
        self.tiles_last_pointer_down = pointer_down;
        if !ui::tiles::should_persist_layout(self.state.demo) || self.last_demo_mode {
            self.tiles_persist_pending_since = None;
            return;
        }
        if pointer_down {
            return;
        }
        let Some(json) = ui::tiles::serialize_layouts(&self.tiles_trees, self.active_workspace)
        else {
            return;
        };
        if self.persisted_tiles_layout.as_deref() == Some(json.as_str()) {
            self.tiles_persist_pending_since = None;
            return;
        }
        let pending_age = self
            .tiles_persist_pending_since
            .get_or_insert_with(Instant::now)
            .elapsed();
        if !ui::tiles::layout_write_due(false, just_released, Some(pending_age)) {
            return;
        }
        if let Some(backends) = self.backends.as_ref() {
            if let Ok(conn) = backends.db.lock() {
                if repositories::set_setting(&conn, "tiles_layout", &json).is_ok() {
                    tracing::debug!("[UI] persisted workspace layout");
                    self.persisted_tiles_layout = Some(json);
                    self.tiles_persist_pending_since = None;
                }
            }
        }
    }

    /// Persist pop-out detach flags + geometry when
    /// they changed (live mode only, debounced like the
    /// tiles layout: a pop-out drag reports a new outer
    /// rect every frame, so the write settles for a
    /// second before touching SQLite).
    fn persist_viewport_popouts_if_changed(&mut self) {
        let Some(json) = self.state.viewports.persisted_json_for(self.state.demo) else {
            self.viewport_persist_pending_since = None;
            return;
        };
        if self.last_demo_mode {
            self.viewport_persist_pending_since = None;
            return;
        }
        if self.persisted_viewport_popouts.as_deref() == Some(json.as_str()) {
            self.viewport_persist_pending_since = None;
            return;
        }
        let pending_age = self
            .viewport_persist_pending_since
            .get_or_insert_with(Instant::now)
            .elapsed();
        if !ui::tiles::layout_write_due(false, false, Some(pending_age)) {
            return;
        }
        if let Some(backends) = self.backends.as_ref() {
            if let Ok(conn) = backends.db.lock() {
                if repositories::set_setting(&conn, crate::app::viewports::SETTINGS_KEY, &json)
                    .is_ok()
                {
                    tracing::debug!("[UI] persisted pop-out windows");
                    self.persisted_viewport_popouts = Some(json);
                    self.viewport_persist_pending_since = None;
                }
            }
        }
    }

    /// Land the background catalogue before any docked or detached view renders.
    fn poll_dogma_catalogue(&mut self) -> bool {
        let Some(landed) = self
            .dogma_receiver
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
        else {
            return false;
        };
        tracing::debug!(
            "[UI] shared Dogma catalogue landed ready={}",
            landed.is_some()
        );
        self.dogma_receiver = None;
        self.dogma_load_failed = landed.is_none();
        self.dogma_catalogue = landed;
        true
    }

    /// Move the shared state back out of the bridge
    /// after the deferred pop-out passes. First thing
    /// every root frame, before anything reads state.
    fn reclaim_popout_state(&mut self) {
        let parked = {
            let mut bridge = self
                .popout_bridge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            bridge.parked.take()
        };
        if let Some(parked) = parked {
            tracing::debug!("[UI] pop-out shared state reclaimed by root frame");
            self.state = parked.state;
            self.portrait_textures = parked.portraits;
            self.resolver = parked.resolver;
            self.sde = parked.sde;
        }
    }

    /// Show every detached workspace in its own deferred
    /// viewport (#656), inside the root frame. Polls
    /// each pop-out's close request (close-to-redock,
    /// backup to the child-pass check in
    /// [`render_popout`]) and live rects (outer
    /// position + inner size, recorded for persistence
    /// only - builders stay frozen at creation), then
    /// parks the one shared state for the callbacks.
    /// Rendering calls the existing per-view `show`
    /// functions through [`render_popout`]; nothing here
    /// opens a second DB connection or ESI client.
    fn show_popout_viewports(&mut self, ctx: &egui::Context) {
        if self.state.viewports.detached_views().is_empty() {
            return;
        }
        // Close-to-redock + geometry capture from each
        // pop-out viewport's own input (per-window).
        let detached: Vec<View> = self.state.viewports.detached_views().to_vec();
        for view in detached {
            let id = crate::app::viewports::viewport_id(view);
            let (close_requested, outer_rect, inner_rect) = ctx.input_for(id, |input| {
                (
                    input.viewport().close_requested(),
                    input.viewport().outer_rect,
                    input.viewport().inner_rect,
                )
            });
            // Persistence source only: outer POSITION +
            // inner SIZE (never the outer size, whose
            // title-bar height must not feed back into
            // `with_inner_size`).
            if let Some(live) =
                crate::app::viewports::ViewportGeometry::from_live_rects(outer_rect, inner_rect)
            {
                self.state.viewports.record_geometry(view, live);
            }
            if close_requested && self.state.viewports.redock(view) {
                tracing::info!("[UI] pop-out window closed to redock view={}", view.label());
                ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Close);
            }
        }
        if self.state.viewports.detached_views().is_empty() {
            return;
        }
        // Prepare shared inputs the parked render needs.
        if self.state.viewports.is_detached(View::StarMap) && !self.starmap_load_failed {
            self.ensure_starmap_universe();
        }
        let location_link = match self.state.active_character_id {
            Some(character_id) => crate::starmap::waypoint_guard::location_link(
                &self.active_token_scopes(character_id),
                self.state.demo,
            ),
            None => crate::starmap::waypoint_guard::location_link(&[], self.state.demo),
        };
        let monitor = crate::app::viewports::MonitorBounds::from_monitor_size(
            ctx.input(|input| input.viewport().monitor_size),
        );
        // Stable builders: the first call per detach
        // freezes clamped creation geometry; later
        // frames rebuild the identical builder, so
        // patch() stays silent and the OS owns the
        // live window (second monitors included).
        let detached_now: Vec<View> = self.state.viewports.detached_views().to_vec();
        let mut builders: Vec<(View, egui::ViewportBuilder)> =
            Vec::with_capacity(detached_now.len());
        for view in detached_now {
            let builder = self.state.viewports.builder_for(view, monitor);
            builders.push((view, builder));
        }
        let embedded = ctx.embed_viewports();
        // Park the one shared state for the callbacks.
        // Placeholders left behind are reclaimed before
        // anything else reads them (end of this call
        // when embedded, start of next frame deferred) -
        // EXCEPT eframe callbacks (`persist_egui_memory`
        // via autosave/exit), which run while parked.
        // Sync the never-parked `demo_mode` first and
        // build the placeholder in the same mode, so a
        // demo session can never look live to eframe
        // (#656 repair P1-3).
        self.demo_mode = self.state.demo;
        let parked = ParkedPopout {
            state: std::mem::replace(&mut self.state, AppState::new(self.demo_mode)),
            portraits: std::mem::replace(
                &mut self.portrait_textures,
                ui::portraits::PortraitImageCache::new(),
            ),
            resolver: std::mem::replace(&mut self.resolver, NameResolver::new()),
            sde: std::mem::take(&mut self.sde),
            fitting_types: self.fitting_types.clone(),
            dogma: self.dogma_catalogue.clone(),
            dogma_load_failed: self.dogma_load_failed,
            gpu_formats: self.wgpu_formats,
            starmap: match (&self.starmap_universe, &self.starmap_picker) {
                (Some(graph), Some(picker)) => Some((graph.clone(), picker.clone())),
                _ => None,
            },
            starmap_load_failed: self.starmap_load_failed,
            location_link,
        };
        {
            let mut bridge = self
                .popout_bridge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            bridge.parked = Some(parked);
        }
        for (view, builder) in builders {
            let bridge = self.popout_bridge.clone();
            ctx.show_viewport_deferred(
                crate::app::viewports::viewport_id(view),
                builder,
                move |ui, _class| {
                    let mut bridge = bridge
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match bridge.parked.as_mut() {
                        Some(parked) => render_popout(ui, view, parked),
                        None => {
                            ui.label("Pop-out is waiting for the main window frame.");
                        }
                    }
                },
            );
        }
        if embedded {
            // The callbacks already ran inside
            // `show_viewport_deferred`; take state back
            // before the rest of this frame reads it.
            self.reclaim_popout_state();
        } else {
            // Keep root frames coming so close requests
            // redock promptly even while the main
            // window sits idle behind the pop-outs.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    /// Runtime "Try demo" entry points only seed `AppState`; load the full
    /// bundle lazily so demo character switching works on that path too.
    fn ensure_demo_bundle(&mut self) {
        if self.state.demo && self.demo_bundle.is_none() {
            match crate::demo::data::load_demo_bundle() {
                Ok(bundle) => {
                    tracing::info!("[DEMO] demo bundle lazy-loaded for runtime demo entry");
                    self.demo_bundle = Some(bundle);
                }
                Err(e) => tracing::warn!("[DEMO] bundle load failed: {}", e),
            }
        }
    }

    fn is_ship_internal_flag(flag: &str) -> bool {
        flag.starts_with("HiSlot")
            || flag.starts_with("MedSlot")
            || flag.starts_with("LoSlot")
            || flag.starts_with("RigSlot")
            || flag.starts_with("SubSystemSlot")
            || flag.starts_with("ServiceSlot")
            || flag.starts_with("FighterTube")
            || flag.starts_with("Specialized")
            || matches!(
                flag,
                "DroneBay"
                    | "FighterBay"
                    | "Cargo"
                    | "FleetHangar"
                    | "ShipHangar"
                    | "FrigateEscapeBay"
                    | "QuafeBay"
                    | "CorpseBay"
                    | "BoosterBay"
                    | "Implant"
            )
    }

    /// Collect public universe IDs and player-structure location IDs visible
    /// in loaded state, skipping asset/blueprint container `item_id` references.
    fn collect_live_name_ids(
        state: &AppState,
        planet_schematics: Option<&PlanetSchematicsRef>,
    ) -> (Vec<i64>, Vec<i64>) {
        let mut ids: Vec<i64> = Vec::new();
        let mut structure_ids: Vec<i64> = Vec::new();
        for c in &state.characters {
            ids.push(c.corporation_id);
            ids.extend(c.alliance_id);
        }
        if let LoadState::Ready(info) = &state.character_detail {
            ids.push(info.corporation_id);
            ids.extend(info.alliance_id);
        }
        if let LoadState::Ready(wallet) = &state.wallet {
            for entry in &wallet.journal {
                ids.extend(entry.first_party_id);
                ids.extend(entry.second_party_id);
                ids.extend(entry.tax_receiver_id);
            }
            for tx in &wallet.transactions {
                ids.push(tx.type_id);
                ids.push(tx.client_id);
                if is_structure_id(tx.location_id) {
                    structure_ids.push(tx.location_id);
                } else {
                    ids.push(tx.location_id);
                }
            }
            for lp in &wallet.loyalty {
                ids.push(lp.corporation_id);
            }
        }
        let mut asset_item_ids: HashSet<i64> = HashSet::new();
        if let LoadState::Ready(assets) = &state.assets {
            asset_item_ids.extend(assets.items.iter().map(|item| item.item_id));
        }
        if let LoadState::Ready(bundle) = &state.industry {
            if let Ok(blueprints_data) = &bundle.blueprints {
                asset_item_ids.extend(blueprints_data.blueprints.iter().map(|bp| bp.item_id));
            }
        }
        if let LoadState::Ready(bundle) = &state.character_details {
            if let Ok(ship) = &bundle.ship {
                if ship.ship_item_id > 0 {
                    asset_item_ids.insert(ship.ship_item_id);
                }
            }
        }
        if let LoadState::Ready(assets) = &state.assets {
            for item in &assets.items {
                ids.push(item.type_id);
                // Live ESI puts docked Upwell structure assets under
                // `location_type == "item"` with `location_flag == "Hangar"` /
                // `"Deliveries"` / etc., so only skip container item IDs or
                // ship-internal fitted/cargo flags.
                if asset_item_ids.contains(&item.location_id)
                    || (item.location_type == "item"
                        && Self::is_ship_internal_flag(&item.location_flag))
                {
                    continue;
                }
                if is_structure_id(item.location_id) {
                    structure_ids.push(item.location_id);
                } else {
                    ids.push(item.location_id);
                }
            }
        }
        if let LoadState::Ready(bundle) = &state.character_details {
            if let Ok(implants) = &bundle.implants {
                ids.extend(implants.iter().copied());
            }
            if let Ok(clones) = &bundle.clones {
                for clone in &clones.jump_clones {
                    if is_structure_id(clone.location_id) {
                        structure_ids.push(clone.location_id);
                    } else {
                        ids.push(clone.location_id);
                    }
                    ids.extend(clone.implants.iter().copied());
                }
                if let Some(home) = &clones.home_location {
                    if is_structure_id(home.location_id) {
                        structure_ids.push(home.location_id);
                    } else {
                        ids.push(home.location_id);
                    }
                }
            }
            if let Ok(standings) = &bundle.standings {
                for standing in standings {
                    ids.push(standing.from_id);
                }
            }
            if let Ok(location) = &bundle.location {
                ids.push(location.solar_system_id);
                if let Some(docked_id) = location.docked_location_id() {
                    if is_structure_id(docked_id) {
                        structure_ids.push(docked_id);
                    } else {
                        ids.push(docked_id);
                    }
                }
            }
            if let Ok(ship) = &bundle.ship {
                ids.push(ship.ship_type_id);
            }
        }
        if let Some(type_id) = state.market_selected_type_id {
            ids.push(type_id);
        }
        if let LoadState::Ready(bundle) = &state.market {
            if let Ok(public) = &bundle.public_orders {
                let summary = ui::market::summarize_orders(&public.orders);
                for order in summary.top_sells.iter().chain(summary.top_buys.iter()) {
                    if is_structure_id(order.location_id) {
                        structure_ids.push(order.location_id);
                    } else {
                        ids.push(order.location_id);
                    }
                }
            }
            if let Ok(own) = &bundle.character_orders {
                for order in &own.orders {
                    ids.push(order.type_id);
                    if is_structure_id(order.location_id) {
                        structure_ids.push(order.location_id);
                    } else {
                        ids.push(order.location_id);
                    }
                }
            }
        }
        if let LoadState::Ready(bundle) = &state.industry {
            if let Ok(jobs_data) = &bundle.jobs {
                for job in &jobs_data.jobs {
                    ids.push(job.blueprint_type_id);
                    ids.extend(job.product_type_id);
                    if is_structure_id(job.facility_id) {
                        structure_ids.push(job.facility_id);
                    } else {
                        ids.push(job.facility_id);
                    }
                }
            }
            if let Ok(blueprints_data) = &bundle.blueprints {
                for blueprint in &blueprints_data.blueprints {
                    ids.push(blueprint.type_id);
                    if asset_item_ids.contains(&blueprint.location_id)
                        || Self::is_ship_internal_flag(&blueprint.location_flag)
                    {
                        continue;
                    }
                    if is_structure_id(blueprint.location_id) {
                        structure_ids.push(blueprint.location_id);
                    } else {
                        ids.push(blueprint.location_id);
                    }
                }
            }
        }
        if let LoadState::Ready(bundle) = &state.planetary {
            if let Ok(colonies) = &bundle.colonies {
                for colony in colonies {
                    if is_structure_id(colony.solar_system_id) {
                        structure_ids.push(colony.solar_system_id);
                    } else {
                        ids.push(colony.solar_system_id);
                    }
                }
            }
            if let Some(detail) = &bundle.detail {
                if let Ok(detail) = &detail.result {
                    for pin in &detail.pins {
                        ids.push(pin.type_id);
                        if let Some(extractor) = &pin.extractor_details {
                            ids.extend(extractor.product_type_id);
                        }
                        for content in &pin.contents {
                            ids.push(content.type_id);
                        }
                        if let (Some(schematic_id), Some(schematics)) =
                            (pin.schematic_id, planet_schematics)
                        {
                            if let Some(schematic) = schematics.schematic(schematic_id) {
                                ids.push(schematic.output.type_id);
                                ids.extend(schematic.inputs.iter().map(|input| input.type_id));
                            }
                        }
                    }
                }
            }
        }
        if let LoadState::Ready(bundle) = &state.fittings {
            if let Ok(fittings) = &bundle.fittings {
                for fitting in fittings {
                    ids.push(fitting.ship_type_id);
                    for item in &fitting.items {
                        ids.push(item.type_id);
                    }
                }
            }
        }
        (ids, structure_ids)
    }

    /// Resolve names for IDs visible in live state (corporations, wallet
    /// counterparties, items, stations) so views show names, not unknowns.
    /// Structure-class IDs are routed to the bounded authenticated pass
    /// below: `/universe/names/` cannot resolve them.
    fn schedule_name_resolution(&mut self) {
        if self.state.demo {
            return;
        }
        let (ids, structure_ids) =
            Self::collect_live_name_ids(&self.state, self.planet_schematics.as_deref());
        let missing = self.resolver.missing(&ids);
        // Structure-class IDs take the bounded authenticated pass
        // below; the batch only ever sees non-structure ids.
        let structure_batch = structure_lookup_batch(&self.resolver.missing(&structure_ids));
        if missing.is_empty() && structure_batch.is_empty() {
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            return;
        };
        if !missing.is_empty() {
            let esi = backends.esi.clone();
            let tx = self.tx.clone();
            tracing::info!("[ESI] resolving {} missing universe names", missing.len());
            runtime.spawn(async move {
                let (names, rejected, _fatal) = resolve_names_resilient(&esi, &missing).await;
                if !names.is_empty() || !rejected.is_empty() {
                    tx.send(BackendMsg::NamesResolved { names, rejected });
                }
            });
        }
        if structure_batch.is_empty() {
            return;
        }
        // Bounded authenticated structure pass (design sections 5.2,
        // 7, 10.2), independent of the batch spawn above: sequential
        // per-ID GETs under the active character's token, capped per
        // pass, with the structures scope pre-checked from stored
        // token metadata before any request.
        if let Some(character_id) = self.state.active_character_id {
            // No active character means no token: skip without
            // touching the flag (design section 4.2). When one is
            // active, grant metadata decides whether any request is
            // made at all (design section 5.2).
            let granted: Vec<String> = match backends.db.lock() {
                Ok(conn) => match repositories::get_token_meta(&conn, character_id) {
                    Ok(Some(meta)) => oauth::split_scopes(&meta.scopes),
                    Ok(None) => {
                        tracing::debug!(
                            "[ESI] structure pre-check no token_meta row; treating granted scopes as empty character_id={}",
                            character_id
                        );
                        Vec::new()
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[ESI] structure pre-check token_meta read failed character_id={} error={}",
                            character_id,
                            e
                        );
                        Vec::new()
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        "[ESI] structure pre-check token_meta lock failed character_id={} error={}",
                        character_id,
                        e
                    );
                    Vec::new()
                }
            };
            let requested: Vec<String> = EveConfig::STRUCTURE_SCOPES
                .iter()
                .map(|scope| scope.to_string())
                .collect();
            if !oauth::missing_scopes(&granted, &requested).is_empty() {
                // Scope absent: zero requests, every id stays
                // unpinned, and the Assets banner offers the step-up.
                self.state.structures_needs_reauthorize = true;
                tracing::info!(
                    "[ESI] structure name lookup skipped: structures scope not granted character_id={} pending={}",
                    character_id,
                    structure_batch.len()
                );
            } else {
                // Scope present: the pass proves the grant and the
                // banner clears; bounded lookups run below.
                self.state.structures_needs_reauthorize = false;
                let esi = backends.esi.clone();
                let tx = self.tx.clone();
                tracing::info!(
                    "[ESI] resolving {} structure names character_id={}",
                    structure_batch.len(),
                    character_id
                );
                runtime.spawn(async move {
                    let mut names: Vec<UniverseName> = Vec::new();
                    let mut denied: Vec<i64> = Vec::new();
                    for structure_id in structure_batch {
                        match endpoints::get_structure_for_character(
                            &esi,
                            structure_id,
                            character_id,
                        )
                        .await
                        {
                            Ok(info) if is_displayable_name(&info.name) => {
                                names.push(UniverseName {
                                    id: structure_id,
                                    name: info.name,
                                    category: "structure".to_string(),
                                });
                            }
                            Ok(_) => {
                                // ESI answered with no displayable name;
                                // pin the id (design section 6.3).
                                denied.push(structure_id);
                            }
                            Err(e)
                                if matches!(
                                    &e,
                                    crate::error::AppError::Esi(
                                        crate::error::EsiError::Reauthorize
                                            | crate::error::EsiError::NotFound(_)
                                    )
                                ) =>
                            {
                                // 403 in a scope-present pass is an ACL
                                // denial for this character, and 404 is a
                                // destroyed structure or a parent item id
                                // above the structure threshold: pin the
                                // id and continue so one dead id never
                                // head-of-line blocks larger ids.
                                denied.push(structure_id);
                            }
                            Err(e) => {
                                // 401 and transport-class failures abort
                                // the rest of the pass, leaving the
                                // remainder unpinned for the next
                                // scheduled pass.
                                tracing::warn!("[ESI] structure name lookup aborted: {}", e);
                                break;
                            }
                        }
                    }
                    if !names.is_empty() || !denied.is_empty() {
                        tx.send(BackendMsg::StructuresResolved {
                            character_id,
                            names,
                            denied,
                        });
                    }
                });
            }
        }
    }

    /// Landing tail shared by the batch and structure name passes
    /// (design section 10.3): ingest the landed names, upgrade the
    /// active character's summary strings, and persist the rows.
    /// Never creates a summary entry that does not already exist.
    fn apply_landed_names(&mut self, names: &[UniverseName]) {
        self.resolver.extend_from_universe_names(names);
        // Summary strings were frozen at Refreshed time; upgrade
        // the active character's location/ship now that names
        // landed (design section 6.5). Only the active bundle
        // is in memory; never create a summary entry here.
        if let Some(active_id) = self.state.active_character_id {
            if let LoadState::Ready(bundle) = &self.state.character_details {
                let (location_name, ship_name) = detail_summary_names(bundle, &self.resolver);
                if let Some(summary) = self.state.summaries.get_mut(&active_id) {
                    summary.location_name = location_name;
                    summary.ship_name = ship_name;
                    tracing::debug!(
                        "[ESI] recomputed location/ship summary after name resolution character_id={}",
                        active_id
                    );
                }
            }
        }
        if let Some(b) = &self.backends {
            let rows: Vec<repositories::UniverseNameRow> = names
                .iter()
                .filter(|n| is_displayable_name(&n.name))
                .map(|n| repositories::UniverseNameRow {
                    id: n.id,
                    name: n.name.clone(),
                    category: n.category.clone(),
                })
                .collect();
            if !rows.is_empty() {
                if let Ok(conn) = b.db.lock() {
                    let _ = repositories::upsert_universe_names(&conn, &rows);
                }
            }
        }
    }

    /// Drain queued backend landings and view-raised
    /// requests. Returns whether any background
    /// message landed this drain, so the shell can
    /// wake deferred pop-out windows that would
    /// otherwise keep showing pre-landing state
    /// (#656 repair P2-4).
    fn drain_requests(&mut self) -> bool {
        self.ensure_demo_bundle();
        let mut background_landed = false;
        while let Ok(msg) = self.rx.try_recv() {
            background_landed = true;
            match msg {
                BackendMsg::Refreshed {
                    generation,
                    character_id,
                    info,
                    queue,
                    wallet,
                    detail,
                    blueprints,
                    planetary_colonies,
                    fittings_list,
                } => {
                    if self.state.demo
                        || self.refresh_generation.get(&character_id).copied() != Some(generation)
                    {
                        tracing::warn!(
                            "[ESI] ignoring stale refresh result character_id={} generation={}",
                            character_id,
                            generation
                        );
                        continue;
                    }
                    tracing::info!("[ESI] refresh complete character_id={}", character_id);
                    // Trading rows are stored only here, once the refresh is
                    // accepted for this live session: a refresh landing after
                    // a switch to demo writes nothing (#691 repair).
                    let mut wallet = wallet;
                    self.accept_trade_wallet(character_id, &mut wallet);
                    // Update the roster row's public corp/alliance first so
                    // Dashboard, Characters, and schedule_name_resolution see
                    // real IDs immediately (not just after an app restart).
                    let was_in_roster = if let Some(existing) = self
                        .state
                        .characters
                        .iter_mut()
                        .find(|c| c.character_id == character_id)
                    {
                        if !info.name.is_empty() {
                            existing.name = info.name.clone();
                        }
                        existing.corporation_id = info.corporation_id;
                        existing.alliance_id = info.alliance_id;
                        tracing::debug!(
                            "[CHAR] updated roster affiliation has_alliance={}",
                            info.alliance_id.is_some()
                        );
                        true
                    } else {
                        false
                    };
                    // A refresh landing after its character was removed
                    // must not resurrect that character's summary (the
                    // dashboard combined total sums every summary value).
                    // Summaries for still-present inactive characters are
                    // keyed and safe to keep.
                    let permitted = !super::coverage::denied(
                        self.state.coverage_status(character_id, Source::Skills),
                    );
                    if was_in_roster {
                        let training = crate::ui::skills::active_or_first_queue_item(
                            if permitted { &queue } else { &[] },
                            chrono::Utc::now(),
                        );
                        let (location_name, ship_name) =
                            detail_summary_names(&detail, &self.resolver);
                        self.state.summaries.insert(
                            character_id,
                            CharacterSummary {
                                balance: Some(wallet.balance),
                                training_skill_name: training
                                    .map(|t| self.sde.skill_name(t.skill_id)),
                                training_finish_date: training.and_then(|t| t.finish_date.clone()),
                                queue_len: permitted.then_some(queue.len()),
                                total_sp: self
                                    .state
                                    .summaries
                                    .get(&character_id)
                                    .and_then(|s| s.total_sp),
                                location_name,
                                ship_name,
                            },
                        );
                    } else {
                        tracing::warn!("[CHAR] ignoring summary for removed pilot");
                    }
                    if self.state.active_character_id != Some(character_id) {
                        // Refresh started for a character the user switched
                        // away from: the keyed summary above is safe, but
                        // per-view states belong to the active character.
                        tracing::warn!(
                            "[ESI] ignoring per-view refresh for inactive character_id={}",
                            character_id
                        );
                        if was_in_roster {
                            self.schedule_name_resolution();
                        }
                    } else {
                        self.state.dashboard = LoadState::Ready((*info).clone());
                        self.state.character_detail = LoadState::Ready(*info);
                        if permitted {
                            if let LoadState::Ready(data) = &mut self.state.skills {
                                data.queue = queue;
                            } else {
                                self.state.coverage.queue = Some(queue);
                            }
                        }
                        self.state.basket.pilot_data_at = Some(self.state.now_utc().timestamp());
                        self.state.wallet = LoadState::Ready(*wallet);
                        self.state.observe_fix(detail.location.as_ref().ok());
                        self.state.character_details = LoadState::Ready(*detail);
                        if let LoadState::Ready(data) = &mut self.state.industry {
                            data.blueprints = blueprints;
                        } else {
                            self.state.industry = LoadState::Ready(IndustryData {
                                jobs: Err(SectionError {
                                    message: "Checking industry jobs…".into(),
                                    needs_reauthorize: false,
                                }),
                                blueprints,
                            });
                        }
                        // Planetary merge (PI design section 7.2): the
                        // selection survives unless a successful list
                        // proves its planet is gone (a failed list
                        // proves nothing); a stamped detail is kept
                        // only for this character and a surviving
                        // selection; a surviving selection re-queues
                        // its one identity-guarded detail fetch.
                        let mut selection_survives =
                            self.state.planetary_selected_planet_id.is_some();
                        if let (Ok(colonies), Some(selected)) =
                            (&planetary_colonies, self.state.planetary_selected_planet_id)
                        {
                            if !colonies.iter().any(|c| c.planet_id == selected) {
                                tracing::debug!(
                                    "[PI] clearing selection no longer in refreshed colonies character_id={}",
                                    character_id
                                );
                                self.state.planetary_selected_planet_id = None;
                                self.state.planetary_generation =
                                    self.state.planetary_generation.wrapping_add(1);
                                selection_survives = false;
                            }
                        }
                        let preserved_detail = if selection_survives {
                            self.state
                                .planetary
                                .as_ready()
                                .and_then(|bundle| bundle.detail.clone())
                                .filter(|d| {
                                    d.selection.character_id == character_id
                                        && Some(d.selection.planet_id)
                                            == self.state.planetary_selected_planet_id
                                })
                        } else {
                            None
                        };
                        self.state.planetary = LoadState::Ready(PlanetaryData {
                            colonies: planetary_colonies,
                            detail: preserved_detail,
                        });
                        if selection_survives {
                            self.state.planetary_detail_fetch_requested = true;
                        }
                        // Fittings merge (fittings design section 7.2):
                        // the selection survives unless a successful
                        // list proves its fitting is gone (a failed
                        // list proves nothing). No detail is preserved
                        // and no follow-up fetch is queued — selecting
                        // a fitting never fetches (the list carries
                        // its items).
                        if fittings_selection_is_stale(
                            self.state.fittings_selected_fitting_id,
                            &fittings_list,
                        ) {
                            tracing::debug!(
                                "[FITTING] clearing selection no longer in refreshed fittings character_id={}",
                                character_id
                            );
                            self.state.fittings_selected_fitting_id = None;
                        }
                        // A just-saved fitting is selected only if
                        // this first judged refresh names it (write
                        // design section 8.1). A failed list leaves
                        // the pending value unjudged.
                        let (pending, select) = apply_pending_fitting_selection(
                            self.state.fittings_pending_selection,
                            character_id,
                            &fittings_list,
                        );
                        self.state.fittings_pending_selection = pending;
                        if let Some(fitting_id) = select {
                            tracing::debug!(
                                "[FITTING] selecting just-saved fitting character_id={}",
                                character_id
                            );
                            self.state.fittings_selected_fitting_id = Some(fitting_id);
                        }
                        if let Ok(fits) = &fittings_list {
                            self.save_plan_inputs(Some(fits.clone()), None);
                        }
                        self.state.fittings = LoadState::Ready(FittingsData {
                            fittings: fittings_list,
                        });
                        self.state.offline = false;
                        self.state.status_message = "Refresh complete.".to_string();
                        // Corporation panels re-verify with every
                        // applied refresh (card #649): only panels
                        // whose scope this character granted fetch,
                        // the rest render step-up states with zero
                        // network calls.
                        self.state.corporation_fetch_requested = true;
                        self.schedule_name_resolution();
                    }
                }
                BackendMsg::CorpFetched {
                    generation,
                    character_id,
                    data,
                } => {
                    self.corp_fetch_in_flight = false;
                    if self.state.demo {
                        tracing::warn!("[CORP] dropping live corporation result in demo mode");
                    } else if generation != self.state.corporation_generation
                        || self.state.active_character_id != Some(character_id)
                    {
                        tracing::warn!(
                            "[CORP] dropping corporation result for a superseded context character_id={}",
                            character_id
                        );
                    } else {
                        tracing::info!(
                            "[CORP] corporation workspace applied character_id={} panels={}",
                            character_id,
                            data.panels.len()
                        );
                        self.state.corporation = LoadState::Ready(*data);
                        self.schedule_name_resolution();
                    }
                    // Repair P2-1: a request deferred while this
                    // round was in flight (e.g. a character
                    // switch mid-fetch) re-triggers now for the
                    // current context instead of stranding the
                    // view on Loading. In demo mode the gate
                    // drops the flag without spawning.
                    if self.state.corporation_fetch_requested {
                        self.start_corporation_fetch();
                    }
                }
                BackendMsg::CampaignsFetched { result } => {
                    self.campaigns_fetch_in_flight = false;
                    if self.state.demo {
                        tracing::warn!("[CAMPAIGNS] dropping live result in demo");
                    } else {
                        match result {
                            Ok(snap) => self.state.campaigns.on_success(snap),
                            Err(e) => self
                                .state
                                .campaigns
                                .on_error(e, self.state.now_utc().timestamp()),
                        }
                    }
                }
                BackendMsg::NamesResolved { names, rejected } => {
                    if self.state.demo {
                        tracing::warn!("[ESI] dropping live resolved names in demo mode");
                        continue;
                    }
                    if !rejected.is_empty() {
                        tracing::info!(
                            "[ESI] marking {} unresolvable universe ids",
                            rejected.len()
                        );
                        self.resolver.mark_unresolved(&rejected);
                    }
                    tracing::info!("[ESI] resolved {} universe names", names.len());
                    self.apply_landed_names(&names);
                }
                BackendMsg::StructuresResolved {
                    character_id,
                    names,
                    denied,
                } => {
                    if self.state.demo {
                        tracing::warn!(
                            "[ESI] dropping live structure names in demo mode character_id={}",
                            character_id
                        );
                        continue;
                    }
                    // Identity guard (design section 10.3): a late
                    // result for a switched-away character drops
                    // whole — neither the cache nor the pin set may
                    // learn under another character's token.
                    if Some(character_id) != self.state.active_character_id {
                        tracing::warn!(
                            "[ESI] dropping structure names for inactive character_id={}",
                            character_id
                        );
                    } else {
                        tracing::info!(
                            "[ESI] resolved {} structure names ({} denied) character_id={}",
                            names.len(),
                            denied.len(),
                            character_id
                        );
                        self.resolver.mark_unresolved(&denied);
                        self.apply_landed_names(&names);
                    }
                }
                BackendMsg::RefreshFailed {
                    generation,
                    character_id,
                    permission_denied,
                    message,
                } => {
                    if self.state.demo
                        || self.refresh_generation.get(&character_id).copied() != Some(generation)
                    {
                        tracing::warn!(
                            "[ESI] ignoring stale refresh failure character_id={} generation={}",
                            character_id,
                            generation
                        );
                        continue;
                    }
                    if self.state.active_character_id != Some(character_id) {
                        // A failure landing after a character switch must
                        // not overwrite the new active character's states,
                        // offline flag, or status with the old one's error.
                        tracing::warn!(
                            "[ESI] ignoring refresh failure for inactive character_id={}",
                            character_id
                        );
                    } else {
                        tracing::warn!("[ESI] refresh failed: {}", message);
                        // A pilot can grant only the session planner's read scopes.
                        // A wallet refusal says nothing about connectivity.
                        if !permission_denied {
                            self.state.offline = true;
                        }
                        self.state.status_message = format!("Refresh failed: {message}");
                        if !self.state.wallet.is_ready() {
                            self.state.wallet = LoadState::Error(message.clone());
                        }
                        if !self.state.character_details.is_ready() {
                            self.state.character_details = LoadState::Error(message.clone());
                        }
                        if !self.state.industry.is_ready() {
                            // Industry's whole-view error panel renders this
                            // string verbatim, and refresh error text can
                            // carry server-controlled body text (including
                            // numeric IDs): fixed wording here, full
                            // detail stays in the [ESI] warn above.
                            self.state.industry =
                                LoadState::Error("character refresh request failed".to_string());
                        }
                        if !self.state.planetary.is_ready() {
                            // Same fixed wording for the Planets
                            // whole-view panel (PI design section 7.4);
                            // the raw refresh message is never installed
                            // into planetary state.
                            self.state.planetary =
                                LoadState::Error("character refresh request failed".to_string());
                        }
                        if !self.state.fittings.is_ready() {
                            // Same fixed wording for the Fittings
                            // whole-view panel (fittings design
                            // section 7.4); the raw refresh message is
                            // never installed into fittings state.
                            self.state.fittings =
                                LoadState::Error("character refresh request failed".to_string());
                        }
                    }
                }
                BackendMsg::LoggedIn { row } => {
                    self.auth_task = None;
                    if self.state.demo {
                        tracing::warn!(
                            "[AUTH] ignoring live login completion in demo mode character_id={}",
                            row.character_id
                        );
                        self.state.auth = AuthState::Idle;
                        continue;
                    }
                    tracing::info!("[AUTH] login complete character_id={}", row.character_id);
                    self.state.auth = AuthState::Success;
                    // Explicit reauthorization advances the
                    // corporation grant generation (spec section
                    // 5.2), exactly like the step-up landing: a
                    // successful sign-in again is the recovery
                    // for Denied and AuthorizationExpired panels,
                    // because revocations are generation-scoped
                    // and the advance purges earlier-generation
                    // rows in the same transaction (card #649
                    // repair). Short lock, never across await.
                    if let Some(backends) = self.backends.as_ref() {
                        if let Ok(conn) = backends.db.lock() {
                            let _ = repositories::advance_corp_grant_generation(
                                &conn,
                                row.character_id,
                            );
                        }
                    }
                    let id = row.character_id;
                    // An unsigned first visit can stay completely offline. Run
                    // the ordinary startup sync after the first explicit login.
                    let unsigned = self.state.characters.is_empty();
                    let recipe = (unsigned && self.state.session.open)
                        .then(|| self.state.session.goal.clone());
                    if unsigned
                        && should_spawn_sde_sync(
                            false,
                            &self.state.sde_base_url,
                            self.state.sde_sync_in_flight,
                        )
                    {
                        self.state.sde_sync_requested = true;
                    }
                    if let Some(existing) = self
                        .state
                        .characters
                        .iter_mut()
                        .find(|c| c.character_id == id)
                    {
                        if !row.name.is_empty() && row.name != "Unknown Item" {
                            existing.name = row.name;
                        }
                        if row.corporation_id > 0 {
                            existing.corporation_id = row.corporation_id;
                        }
                        if row.alliance_id.is_some() {
                            existing.alliance_id = row.alliance_id;
                        }
                    } else {
                        self.state.characters.push(row);
                    }
                    self.state.set_active_character(id);
                    self.renew_coverage(id);
                    if let Some(goal) = recipe {
                        self.state.session.open();
                        self.state.session.goal.hull = goal.hull;
                        self.state.session.goal.parts = goal.parts;
                    }
                    // request_refresh overwrites status_message, so the
                    // signed-in wording must be applied after it.
                    self.state.request_refresh("post-login");
                    self.state.status_message = "Signed in. Refreshing...".to_string();
                }
                BackendMsg::StepUpLoggedIn { character_id } => {
                    self.auth_task = None;
                    if self.state.demo {
                        tracing::warn!(
                            "[AUTH] ignoring live step-up completion in demo mode character_id={}",
                            character_id
                        );
                        self.state.auth = AuthState::Idle;
                        continue;
                    }
                    tracing::info!("[AUTH] step-up complete character_id={}", character_id);
                    self.state.auth = AuthState::Success;
                    // Explicit reauthorization advances the
                    // corporation grant generation (card #649):
                    // rows validated under the prior grant stop
                    // being readable until each panel re-verifies.
                    // A scope-set change already advanced it in
                    // set_token_meta, so such a step-up advances
                    // twice; only monotonicity matters to the
                    // fence, and an equal-set step-up advances
                    // here alone. Short lock, never across await.
                    if let Some(backends) = self.backends.as_ref() {
                        if let Ok(conn) = backends.db.lock() {
                            let _ =
                                repositories::advance_corp_grant_generation(&conn, character_id);
                        }
                    }
                    let targeted = self
                        .state
                        .coverage
                        .recovering
                        .take()
                        .filter(|(owner, _)| *owner == character_id);
                    self.renew_coverage(character_id);
                    if let Some((id, source)) = targeted {
                        self.schedule_read(id, source);
                        self.state.status_message =
                            "Permission granted. Checking this source.".into();
                        continue;
                    }
                    if self.state.active_character_id == Some(character_id) {
                        self.state.corporation = LoadState::Loading;
                        self.state.corporation_generation =
                            self.state.corporation_generation.wrapping_add(1);
                        self.state.corporation_fetch_requested = true;
                    }
                    // Re-arm pinned structure ids regardless of active character:
                    // the next refresh for that character re-offers them under the
                    // newly granted scopes.
                    self.resolver.forget_unresolved_structures();
                    if self.state.active_character_id == Some(character_id) {
                        // Do NOT clear assets_needs_reauthorize here: login
                        // success alone does not prove the grant loads data.
                        // The Refreshed Ok(assets) arm clears it once a
                        // refresh actually succeeds; a failed refresh leaves
                        // the Re-authorize panel in place.
                        // request_refresh sets its own generic status, so the
                        // specific step-up status must be set after it.
                        self.state.request_refresh("post-stepup");
                        // Design section 8.5: refill the market bundle
                        // under the newly granted scopes; clear nothing
                        // here — the re-authorize panel clears only when
                        // a later fetch returns character-orders Ok.
                        if self.state.market_selected_type_id.is_some() {
                            tracing::debug!("[MARKET] market refetch queued after step-up");
                            self.state.market_generation =
                                self.state.market_generation.wrapping_add(1);
                            self.state.market_fetch_requested = true;
                        }
                        // PI design section 7.5: post-stepup refresh
                        // refills the colonies list; queue the gated
                        // detail refetch too. Clear nothing — the panel
                        // clears only when a later fetch returns Ok.
                        if self.state.planetary_selected_planet_id.is_some() {
                            tracing::debug!("[PI] colony detail refetch queued after step-up");
                            self.state.planetary_generation =
                                self.state.planetary_generation.wrapping_add(1);
                            self.state.planetary_detail_fetch_requested = true;
                        }
                        // Fittings design section 7.3: no fittings
                        // flag here — the post-stepup main refresh
                        // above already refills the fittings list,
                        // and the panel clears only when a later
                        // refresh returns it Ok.
                        // Write design section 3.2: a step-up that
                        // just completed for the active character
                        // clears the write flag (it never resumes a
                        // write — consent is re-given by hand).
                        self.state.fittings_write_needs_reauthorize = false;
                        // Mining (card #648): queue the gated ledger fetch
                        // only when mining was the observed step-up need.
                        if self.state.mining_needs_reauthorize {
                            tracing::debug!("[MINING] mining fetch queued after step-up");
                            self.state.mining_fetch_requested = true;
                        }
                        self.state.status_message = "Permission granted. Refreshing...".to_string();
                    } else {
                        self.state.status_message = "Permission granted.".to_string();
                        tracing::warn!(
                            "[AUTH] step-up finished for non-active character_id={}",
                            character_id
                        );
                    }
                }
                BackendMsg::MiningFetched {
                    generation,
                    character_id,
                    result,
                } => {
                    if self.state.demo {
                        tracing::warn!("[MINING] dropping live mining result in demo mode");
                        continue;
                    }
                    if generation != self.state.mining_generation
                        || self.state.active_character_id != Some(character_id)
                    {
                        tracing::warn!(
                            "[MINING] dropping stale mining result character_id={}",
                            character_id
                        );
                        continue;
                    }
                    match result {
                        Ok(entries) => {
                            tracing::info!(
                                "[MINING] mining ledger applied character_id={} rows={}",
                                character_id,
                                entries.len()
                            );
                            self.state.mining_needs_reauthorize = false;
                            self.state.mining = LoadState::Ready(MiningData {
                                entries,
                                needs_reauthorize: false,
                            });
                        }
                        Err(e) => {
                            tracing::warn!(
                                "[MINING] mining ledger failed needs_reauthorize={}",
                                e.needs_reauthorize
                            );
                            self.state.mining_needs_reauthorize = e.needs_reauthorize;
                            self.state.mining = if e.needs_reauthorize {
                                LoadState::Ready(MiningData {
                                    entries: Vec::new(),
                                    needs_reauthorize: true,
                                })
                            } else {
                                LoadState::Error(e.message)
                            };
                        }
                    }
                }
                BackendMsg::MarketFetched {
                    generation,
                    mut data,
                } => {
                    if self.state.demo {
                        tracing::warn!("[MARKET] dropping live market result in demo mode");
                        continue;
                    }
                    // Design section 8.2: apply only on a full identity
                    // match — generation, selected type, region, and
                    // active character. Any mismatch is a stale result
                    // for a superseded selection: drop it, never apply
                    // or partially merge it.
                    if market_result_matches(&self.state, generation, &data.selection) {
                        tracing::info!("[MARKET] market bundle applied");
                        if data.selection.character_id.is_some() && self.backends.is_some() {
                            if let Some(current) = self
                                .state
                                .market
                                .as_ready()
                                .filter(|m| m.selection == data.selection)
                            {
                                data.public_orders = current.public_orders.clone();
                            }
                        } else {
                            self.state.shopping.record_book(&data, self.state.now_utc());
                        }
                        let now = self.state.now_utc().timestamp();
                        self.state.wealth.saw_orders(&data, now);
                        self.state.market = LoadState::Ready(*data);
                        self.schedule_name_resolution();
                    } else {
                        tracing::warn!(
                            "[MARKET] dropping market result for a superseded selection"
                        );
                    }
                }
                BackendMsg::PlanetaryDetailFetched {
                    generation,
                    selection,
                    result,
                } => {
                    if self.state.demo {
                        tracing::warn!("[PI] dropping live colony detail result in demo mode");
                        continue;
                    }
                    // PI design section 7.3: the Err travels inside
                    // the message, so a stale failure drops by the
                    // same identity check as a stale success.
                    self.apply_planetary_detail_result(generation, selection, result);
                }
                BackendMsg::MarketLookupDone {
                    generation,
                    query,
                    result,
                } => {
                    if self.state.demo {
                        tracing::warn!("[MARKET] dropping live item-name lookup in demo mode");
                        continue;
                    }
                    // Design section 8.3: a lookup whose generation was
                    // superseded, or whose text the user already edited
                    // away from, is stale even if it arrived intact.
                    if !market_lookup_is_current(&self.state, generation, &query) {
                        tracing::warn!("[MARKET] dropping stale item-name lookup result");
                    } else {
                        match result {
                            Ok(candidates) => self.apply_market_lookup_candidates(candidates),
                            Err(e) => {
                                // Error detail is log-only; the view gets
                                // the fixed worded failure line.
                                tracing::warn!("[MARKET] item-name lookup failed: {}", e);
                                self.state.market_lookup_message =
                                    Some(MARKET_LOOKUP_FAILED.to_string());
                            }
                        }
                    }
                }
                BackendMsg::FittingWriteDone {
                    character_id,
                    kind,
                    outcome,
                    generation,
                } => {
                    // Only the matching flight generation may release the
                    // single-flight lock: an older write landing late after a
                    // mode switch must never unblock or release a newer flight.
                    if self
                        .state
                        .fittings_write_in_flight
                        .as_ref()
                        .is_some_and(|flight| flight.generation == generation)
                    {
                        self.state.fittings_write_in_flight = None;
                    }
                    if self.state.demo {
                        tracing::warn!(
                            "[FITTING] dropping live fitting write result in demo mode character_id={} kind={} generation={}",
                            character_id,
                            kind.label(),
                            generation
                        );
                        continue;
                    }
                    let landing = decide_fitting_write_landing(
                        &self.state,
                        character_id,
                        kind,
                        generation,
                        &outcome,
                    );
                    if landing.stale {
                        // The user switched character, toggled modes, or removed
                        // the writer mid-flight: drop the result whole and claim
                        // nothing (the StructuresResolved precedent). The write
                        // may well have succeeded in EVE for the original
                        // character; switching back and refreshing shows truth.
                        tracing::info!(
                            "[FITTING] stale write result dropped character_id={} kind={} generation={}",
                            character_id,
                            kind.label(),
                            generation
                        );
                    } else {
                        if matches!(
                            outcome,
                            FittingWriteOutcome::Saved { .. } | FittingWriteOutcome::Deleted { .. }
                        ) {
                            self.state.fittings_write_needs_reauthorize = false;
                        }
                        if landing.set_reauthorize {
                            self.state.fittings_write_needs_reauthorize = true;
                        }
                        if let Some(pending) = landing.record_pending {
                            self.state.fittings_pending_selection = Some(pending);
                        }
                        if let Some(status) = landing.status {
                            self.state.status_message = status;
                        }
                        if landing.queue_refresh {
                            self.state.refresh_requested = true;
                        }
                        tracing::info!(
                            "[FITTING] fitting write landed character_id={} kind={} generation={} outcome={:?}",
                            character_id,
                            kind.label(),
                            generation,
                            outcome
                        );
                    }
                }
                BackendMsg::WaypointWriteDone {
                    character_id,
                    generation,
                    outcome,
                    system_name,
                } => {
                    if self
                        .state
                        .starmap_waypoint_in_flight
                        .as_ref()
                        .is_some_and(|flight| flight.generation == generation)
                    {
                        self.state.starmap_waypoint_in_flight = None;
                    }
                    if self.state.demo {
                        tracing::warn!(
                            "[STARMAP] dropping live waypoint result in demo mode character_id={}",
                            character_id
                        );
                        continue;
                    }
                    let stale = waypoint_result_stale(
                        generation,
                        self.state.starmap_waypoint_generation,
                        character_id,
                        self.state.active_character_id,
                    );
                    if stale {
                        tracing::info!(
                            "[STARMAP] stale waypoint result dropped character_id={} generation={}",
                            character_id,
                            generation
                        );
                        continue;
                    }
                    match outcome {
                        WaypointWriteOutcome::Sent => {
                            self.state.starmap_waypoint_needs_reauthorize = false;
                            tracing::info!(
                                "[STARMAP] waypoint sent character_id={} target={}",
                                character_id,
                                system_name
                            );
                            self.state.status_message =
                                format!("Autopilot waypoint sent: {system_name}.");
                        }
                        WaypointWriteOutcome::NeedsReauthorize => {
                            self.state.starmap_waypoint_needs_reauthorize = true;
                            self.state.status_message =
                                crate::starmap::waypoint_guard::WaypointError::ScopeNotGranted
                                    .label()
                                    .to_string();
                        }
                        WaypointWriteOutcome::Failed => {
                            self.state.status_message = format!(
                                "Waypoint to {system_name} could not be sent; nothing was changed. Try again."
                            );
                        }
                    }
                }
                BackendMsg::LoginFailed { message } => {
                    self.state.coverage.recovering = None;
                    self.auth_task = None;
                    if self.state.demo {
                        tracing::warn!("[AUTH] ignoring live login failure in demo mode");
                        self.state.auth = AuthState::Idle;
                        continue;
                    }
                    tracing::warn!("[AUTH] login failed: {}", message);
                    self.state.auth = AuthState::Error;
                    self.state.status_message = format!("Sign-in failed: {message}");
                }
                BackendMsg::PortraitFetched { kind, id, image } => {
                    if self.state.demo {
                        tracing::warn!(
                            "[PORTRAIT] dropping live image fetch in demo mode kind={} id={}",
                            kind.as_str(),
                            id
                        );
                        continue;
                    }
                    if apply_portrait_landing(&mut self.state, kind, id, image) {
                        tracing::info!("[PORTRAIT] image landed kind={} id={}", kind.as_str(), id);
                    } else {
                        tracing::warn!(
                            "[PORTRAIT] dropping image for unreferenced kind={} id={}",
                            kind.as_str(),
                            id
                        );
                    }
                }
                BackendMsg::BasketFetched { ticket, snapshot } => {
                    if !self.state.demo {
                        self.state.basket.finish(&ticket, snapshot);
                    }
                }
                BackendMsg::LossQuotes { ticket, snapshot } => {
                    if !self.state.demo {
                        self.state.loss.finish_quotes(&ticket, snapshot);
                    }
                }
                BackendMsg::DecisionRead(outcome) => self.land_read(*outcome),
                BackendMsg::RollLoaded { ticket, item } => {
                    if !self.state.demo {
                        self.state.variants.finish_lookup(
                            &ticket,
                            item,
                            self.dogma_catalogue.as_deref(),
                        );
                    }
                }
                BackendMsg::SessionChecked(ticket, evidence) => self.land_session(ticket, evidence),
                BackendMsg::SessionBriefingFinished {
                    generation,
                    digest_sha256,
                    key_found,
                    outcome,
                } => self.land_session_briefing(generation, digest_sha256, key_found, outcome),
                BackendMsg::ProfileCloner(ticket, report) => {
                    self.land_profile_cloner(&ticket, *report);
                }
                BackendMsg::QueueRefused {
                    pilot,
                    generation,
                    grant,
                } => {
                    if !self.state.demo
                        && self.refresh_generation.get(&pilot) == Some(&generation)
                        && self.backends.as_ref().is_some_and(|b| {
                            b.db.lock().is_ok_and(|conn| {
                                repositories::corp_grant_generation(&conn, pilot).ok()
                                    == Some(grant)
                            })
                        })
                    {
                        self.state
                            .session
                            .revoke_queue(pilot, self.state.active_character_id);
                        self.state.session.queue_denied.insert(pilot);
                        self.reload_session_ledger();
                    }
                }
                BackendMsg::TrainingCompared { ticket, mut pilots } => {
                    for (id, pilot) in &mut pilots {
                        if self.state.source_current(*id, Source::Skills) {
                            pilot.skills = self.state.coverage.skills.get(id).cloned();
                        }
                    }
                    if let Some(review) = self
                        .state
                        .fit_training
                        .as_mut()
                        .filter(|r| Arc::ptr_eq(&r.ticket, &ticket) && !self.state.demo)
                    {
                        tracing::debug!("[SKILLS] compared linked pilots count={}", pilots.len());
                        review.pilots = pilots;
                        review.loading = false;
                    }
                }
                BackendMsg::PlanImpactSaved {
                    character_id,
                    generation,
                    success,
                    production,
                } => {
                    if !self.state.demo
                        && self.state.active_character_id == Some(character_id)
                        && generation == self.state.active_character_generation
                    {
                        self.reload_plan_impact();
                        if !success {
                            tracing::warn!("[SDE] could not save plan inputs");
                            self.state.impact_notice = Some("Could not save plans for review");
                        } else if production {
                            self.state.impact_notice = Some("Plan saved · Review on Dashboard");
                        }
                    }
                }
                BackendMsg::SdeRestored(data) => {
                    if !self.state.demo {
                        self.install_reference(*data);
                    }
                }
                BackendMsg::SdeSynced { summary } => {
                    self.state.sde_sync_in_flight = false;
                    if self.state.demo {
                        continue;
                    }
                    match summary {
                        Ok(summary) => {
                            if let Some(data) = summary.data {
                                self.install_reference(*data);
                            }
                            show_installed_sde(&mut self.state, summary.installed);
                            self.reload_plan_impact();
                            self.state.sde_status = if summary.updated {
                                "Sync complete".into()
                            } else {
                                self.state.sde_updated_tables.clear();
                                "Up to date".into()
                            };
                        }
                        Err(message) => {
                            tracing::warn!("[SDE] sync failed: {message}");
                            self.state.sde_checked_at = Some(crate::config::now_unix());
                            self.state.sde_updated_tables.clear();
                            self.state.sde_status =
                                format!("SDE sync failed: {message}. Kept the installed data.");
                        }
                    }
                }
                BackendMsg::ExplorationUpdated {
                    character_id,
                    generation,
                    clipboard,
                    edges,
                    signatures,
                    signatures_system_id,
                    status,
                } => {
                    if self.state.demo
                        || self.state.active_character_id != Some(character_id)
                        || self.state.active_character_generation != generation
                    {
                        tracing::debug!("[EXPLORE] dropping stale notebook update");
                        continue;
                    }
                    if clipboard
                        && matches!(
                            self.state.clipboard_suggestion,
                            Some(ClipboardKind::ProbeScan(_))
                        )
                    {
                        self.state.triage.message = Some(status.clone());
                    }
                    tracing::info!(
                        "[EXPLORE] exploration updated edges={} signatures={}",
                        edges.len(),
                        signatures.len()
                    );
                    if self.state.exploration_chain_edges != edges {
                        self.state.recheck_public_route();
                    }
                    self.state.exploration_chain_edges = edges;
                    if signatures_system_id.is_some() {
                        self.state.exploration_signatures = signatures;
                        self.state.exploration_signatures_system_id = signatures_system_id;
                    }
                    self.state.exploration_loaded_for = Some(character_id);
                    self.state.exploration_status = Some(status);
                }
                BackendMsg::ScoutFetched { ticket, result } => self.finish_scout(ticket, result),
                BackendMsg::SharedChain { ticket, update } => self.finish_chain(ticket, update),
                BackendMsg::ExplorationRouteResult {
                    pilot,
                    generation,
                    revision,
                    route,
                } => {
                    if self.state.demo
                        || self.state.active_character_id != pilot
                        || self.state.active_character_generation != generation
                        || self.state.route_revision != revision
                    {
                        tracing::debug!("[EXPLORE] dropping stale route");
                        continue;
                    }
                    self.finish_gate_route(route);
                }
                BackendMsg::LogEvent(event) => {
                    if self.state.demo {
                        tracing::debug!("[DAEMON] dropping log event in demo mode");
                        continue;
                    }
                    tracing::debug!("[DAEMON] log event drained kind={:?}", event.kind);
                    // Intel fusion (#647): chat lines parse in
                    // memory into derived records; the event's
                    // raw body/speaker never enter intel state.
                    self.ingest_intel_event(&event);
                    self.state.push_log_event(event);
                }
                BackendMsg::IntelKillsFetched { generation, result } => {
                    // Only the live fetch may clear the
                    // single-flight flag (#647 repair): a
                    // stale landing must not un-wedge a
                    // newer request.
                    if !self.intel_kills_limit.is_current(generation) {
                        tracing::debug!("[INTEL] dropping stale kills landing");
                        continue;
                    }
                    if let Ok((_, expires_unix)) = &result {
                        self.intel_kills_limit.expires_unix = *expires_unix;
                    }
                    self.state.intel_kills_in_flight = false;
                    if self.state.demo {
                        continue;
                    }
                    match result {
                        Ok((kills, _expires)) => {
                            let landed_at = self.state.now_utc().timestamp();
                            match self
                                .starmap_universe
                                .clone()
                                .or_else(crate::starmap::UniverseGraph::shared_bundled)
                            {
                                Some(graph) => {
                                    self.state.intel.apply_kills(&kills, &graph, landed_at)
                                }
                                None => tracing::warn!(
                                    "[INTEL] kills snapshot dropped: universe unavailable"
                                ),
                            }
                            self.state.intel.kills_status =
                                "Kills enrichment current (public ESI, hourly).".to_string();
                        }
                        Err(message) => {
                            tracing::warn!("[INTEL] kills lookup failed: {message}");
                            self.state.intel.kills_status =
                                "Kills lookup failed; chat intel continues.".to_string();
                        }
                    }
                }
                BackendMsg::TripActivityFetched { generation, result } => {
                    if !self.trip_activity_limit.is_current(generation) {
                        tracing::debug!("[STARMAP] dropping stale trip risk counts");
                        continue;
                    }
                    if let Ok((_, expires_unix)) = &result {
                        self.trip_activity_limit.expires_unix = *expires_unix;
                    }
                    if self.state.demo {
                        self.state.trip_risk.in_flight = false;
                        continue;
                    }
                    self.state
                        .trip_risk
                        .land(result.map(|(activity, _)| activity));
                }
                BackendMsg::DaemonStatus(label) => {
                    if self.state.demo {
                        continue;
                    }
                    tracing::debug!("[DAEMON] daemon status update");
                    self.state.daemon_status = label;
                }
                BackendMsg::AarAiFinished {
                    generation,
                    character_id,
                    encounter_key,
                    evidence_snapshot,
                    key_revision,
                    key_found,
                    outcome,
                } => {
                    let selected_key = self
                        .state
                        .combat_aar
                        .encounters
                        .get(self.state.combat_aar.selected_encounter)
                        .map(|encounter| encounter.stable_key());
                    let disposition = aar_landing_disposition(
                        self.state.demo,
                        generation,
                        self.state.combat_aar.ai_generation,
                        character_id,
                        self.state.active_character_id,
                        &encounter_key,
                        selected_key.as_deref(),
                    );
                    if disposition == AarLanding::DropStale {
                        tracing::debug!("[AI] dropping stale coaching landing");
                        continue;
                    }
                    self.state.combat_aar.ai_in_flight = false;
                    self.record_provider_key_status(key_revision, key_found);
                    match outcome {
                        Ok(outcome) => {
                            tracing::info!(
                                "[AI] coaching landed candidates={} rejections={}",
                                outcome.candidates.len(),
                                outcome.rejections.len()
                            );
                            self.persist_aar_outcome(
                                &outcome,
                                character_id,
                                &encounter_key,
                                &evidence_snapshot,
                            );
                            if disposition == AarLanding::PersistAndShow {
                                self.state.combat_aar.ai_encounter_key = Some(encounter_key);
                                self.state.combat_aar.ai_summary = Some(outcome.summary);
                                self.state.combat_aar.ai_candidates = outcome.candidates;
                                self.state.combat_aar.ai_rejections = outcome.rejections;
                                self.state.combat_aar.ai_error = None;
                            } else {
                                self.state.status_message =
                                    "Coaching finished for a different encounter and was saved to that encounter's report."
                                        .to_string();
                            }
                        }
                        Err(message) => {
                            tracing::warn!("[AI] coaching failed: {}", message);
                            if disposition == AarLanding::PersistAndShow {
                                self.state.combat_aar.ai_error = Some(message);
                            } else {
                                self.state.status_message =
                                    "Coaching for a different encounter did not complete."
                                        .to_string();
                            }
                        }
                    }
                }
                BackendMsg::AarKeyUpdated { present, error } => {
                    if self.state.demo {
                        continue;
                    }
                    self.ai_key_revision = self.ai_key_revision.wrapping_add(1);
                    self.state.combat_aar.ai_key_present = present;
                    self.state.combat_aar.ai_key_checked = true;
                    if let Some(message) = error {
                        self.state.combat_aar.ai_error = Some(message);
                    }
                    tracing::debug!("[AI] key presence updated present={}", present);
                }
                BackendMsg::PantryAdvisorFinished {
                    generation,
                    character_id,
                    snapshot_sha256,
                    input_fingerprint,
                    pantry_fingerprint,
                    from_cache,
                    key_revision,
                    key_found,
                    outcome,
                } => {
                    let live_inputs = self.state.advisor_inputs();
                    let accepted = advisor_landing_accepted(
                        self.state.demo,
                        generation,
                        self.state.pantry_advisor.generation,
                        character_id,
                        self.state.active_character_id,
                        &snapshot_sha256,
                        self.state.pantry_advisor.snapshot_sha256.as_deref(),
                        &input_fingerprint,
                        &live_inputs.fingerprint(),
                        pantry_fingerprint,
                        live_inputs.pantry_fingerprint,
                    );
                    if !accepted {
                        tracing::debug!("[AI] dropping stale advisor landing");
                        // Same generation + character but the
                        // stock moved mid-flight: this request
                        // still owns `in_flight`, so release it
                        // with an honest retry message instead
                        // of wedging the Generate button.
                        if !self.state.demo
                            && generation == self.state.pantry_advisor.generation
                            && character_id == self.state.active_character_id
                            && self.state.pantry_advisor.in_flight
                        {
                            self.state.pantry_advisor.in_flight = false;
                            self.state.pantry_advisor.error = Some(
                                "Pantry stock changed while the advisor was generating; press Generate again for the current snapshot."
                                    .to_string(),
                            );
                        }
                        continue;
                    }
                    self.state.pantry_advisor.in_flight = false;
                    self.record_provider_key_status(key_revision, key_found);
                    match outcome {
                        Ok(report) => {
                            tracing::info!(
                                "[AI] advisor landed actions={} from_cache={}",
                                report.actions.len(),
                                from_cache
                            );
                            if !from_cache {
                                self.persist_advisor_report(&report);
                            }
                            self.state.pantry_advisor.report = Some(report);
                            self.state.pantry_advisor.input_fingerprint = Some(input_fingerprint);
                            self.state.pantry_advisor.from_cache = from_cache;
                            self.state.pantry_advisor.error = None;
                            self.state.pantry_advisor.highlighted_type_ids.clear();
                        }
                        Err(message) => {
                            tracing::warn!("[AI] advisor failed: {}", message);
                            self.state.pantry_advisor.error = Some(message);
                        }
                    }
                }
            }
        }
        // Drain logout/delete FIRST so any active-character promotion runs
        // through the mode/active-character transition logic below in the
        // same frame rather than stranding views on Loading.
        if let Some(id) = self.state.logout_requested_id.take() {
            // UI disables these buttons while busy; this drain guard is
            // the backstop so no path can delete tokens mid-callback.
            if self.state.auth.is_busy() {
                tracing::warn!(
                    "[AUTH] ignoring logout while sign-in in progress character_id={}",
                    id
                );
                self.state.status_message =
                    "Finish sign-in in your browser before logging out or deleting characters."
                        .to_string();
            } else {
                self.logout(id);
            }
        }
        if let Some(id) = self.state.delete_requested_id.take() {
            if self.state.auth.is_busy() {
                tracing::warn!(
                    "[AUTH] ignoring delete while sign-in in progress character_id={}",
                    id
                );
                self.state.status_message =
                    "Finish sign-in in your browser before logging out or deleting characters."
                        .to_string();
            } else {
                self.delete_character(id);
            }
        }
        // Demo entry/exit runs BEFORE `active_id_changed` so exiting demo
        // syncs `last_active_id` and never leaks a bogus character-switch
        // refresh or stale market fetch into live mode.
        let mut demo_mode_changed = false;
        if self.state.demo != self.last_demo_mode {
            self.state.session = Default::default();
            demo_mode_changed = true;
            self.clear_map_caches();
            // Atomic mode transition: cached ESI bodies never cross it.
            if let Some(b) = &self.backends {
                b.esi.clear_etag_cache();
            }
            if let Some(handle) = self.auth_task.take() {
                tracing::info!("[AUTH] aborting in-flight sign-in task on demo mode change");
                handle.abort();
                self.state.auth = AuthState::Idle;
            }
            let exiting_demo = self.last_demo_mode && !self.state.demo;
            // Drop the old native frame as well as the model. A demo drag
            // must never be sampled as the first live placement.
            self.hud_backend = None;
            self.persisted_hud = None;
            self.state.hud = Default::default();
            self.state.audio = Default::default();
            self.persisted_audio = Default::default();
            self.state.multibox = Default::default();
            if self.state.demo {
                self.state.multibox.seed_demo();
            }
            #[cfg(target_os = "macos")]
            {
                self.client_deck = Default::default();
                self.persisted_strip = None;
            }
            self.last_demo_mode = self.state.demo;
            self.demo_mode = self.state.demo;
            if exiting_demo {
                self.state.clear_for_demo_exit();
                // Discard the startup-only arrangement even if live storage
                // is unavailable and cannot restore the saved layouts below.
                if let Some(workspace) = self.demo_startup_workspace.take() {
                    self.tiles_trees[workspace.index()] = None;
                    if ui::tiles::Workspace::for_view(self.state.view) == workspace {
                        self.activate_view(self.state.view);
                    }
                    tracing::debug!("[UI] reset demo startup workspace {}", workspace.label());
                }
                if self.open_live_on_demo_exit {
                    self.backends = Backends::open_live();
                    self.open_live_on_demo_exit = false;
                }
                self.resolver = NameResolver::new();
                self.demo_names_loaded = false;
                if let Some(b) = &self.backends {
                    b.esi.clear_etag_cache();
                    self.resolver.attach(b.esi.clone(), b.db.clone());
                    if let Ok(conn) = b.db.lock() {
                        match self.resolver.hydrate_from_db(&conn) {
                            Ok(n) => tracing::info!(
                                "[ESI] hydrated {} cached universe names on demo exit",
                                n
                            ),
                            Err(e) => {
                                tracing::warn!("[ESI] name hydrate on demo exit failed: {}", e);
                            }
                        }
                        match repositories::get_setting(&conn, "startup_view") {
                            Ok(Some(saved)) => {
                                self.persisted_startup_view = Some(saved.clone());
                                self.state.startup_view = view_for_startup_label(&saved);
                            }
                            Ok(None) => {
                                self.persisted_startup_view =
                                    Some(View::Dashboard.label().to_string());
                                self.state.startup_view = View::Dashboard;
                            }
                            Err(_) => {}
                        }
                        if let Ok(saved) = repositories::get_setting(&conn, "sde_base_url") {
                            self.persisted_sde_base_url = saved.clone();
                            self.state.sde_base_url = saved.unwrap_or_default();
                        }
                        if let Ok(saved) =
                            repositories::get_setting(&conn, crate::audio::SETTINGS_KEY)
                        {
                            self.state.audio.settings =
                                crate::audio::AudioSettings::restore(saved.as_deref());
                            self.persisted_audio = self.state.audio.settings.clone();
                        }
                        if let Ok(saved) = repositories::get_setting(&conn, "eve_logs_dir") {
                            self.persisted_eve_logs_dir = saved.clone();
                            if let Some(saved) = saved {
                                self.state.eve_logs_dir = saved;
                            }
                        }
                        if let Ok(saved) = repositories::get_setting(&conn, "daemon_logs_enabled") {
                            self.persisted_daemon_logs_enabled = saved.clone();
                            if let Some(saved) = saved {
                                self.state.daemon_logs_enabled = saved == "true";
                            }
                        }
                        // Demo-time layout drags never bleed
                        // into live state: restore the
                        // persisted live layout (or presets)
                        // wholesale on demo exit.
                        match repositories::get_setting(&conn, "tiles_layout") {
                            Ok(Some(saved)) => match ui::tiles::restore_layouts(&saved) {
                                Some((restored, active)) => {
                                    self.tiles_trees = restored;
                                    self.active_workspace = active;
                                    self.persisted_tiles_layout = Some(saved);
                                }
                                None => {
                                    self.tiles_trees = [None, None, None, None];
                                    self.persisted_tiles_layout = None;
                                }
                            },
                            _ => {
                                self.tiles_trees = [None, None, None, None];
                                self.persisted_tiles_layout = None;
                            }
                        }
                        self.tiles_persist_pending_since = None;
                        // Same wholesale restore for pop-outs
                        // (#656): demo-time detach/geometry
                        // churn never bleeds into live state.
                        match repositories::get_setting(&conn, crate::app::viewports::SETTINGS_KEY)
                        {
                            Ok(Some(saved)) => {
                                match crate::app::viewports::ViewportState::from_persisted_json(
                                    &saved,
                                ) {
                                    Some(restored) => {
                                        self.state.viewports = restored;
                                        self.persisted_viewport_popouts = Some(saved);
                                    }
                                    None => {
                                        self.state.viewports =
                                            crate::app::viewports::ViewportState::default();
                                        self.persisted_viewport_popouts = None;
                                    }
                                }
                            }
                            _ => {
                                self.state.viewports =
                                    crate::app::viewports::ViewportState::default();
                                self.persisted_viewport_popouts = None;
                            }
                        }
                        self.viewport_persist_pending_since = None;
                        self.active_workspace = ui::tiles::Workspace::for_view(self.state.view);
                        if let Ok(snapshot) = read_snapshot(&conn) {
                            show_installed_sde(&mut self.state, snapshot);
                        }
                        match repositories::list_characters(&conn) {
                            Ok(rows) => {
                                tracing::info!(
                                    "[CHAR] reloaded {} stored characters after demo exit",
                                    rows.len()
                                );
                                let active = rows
                                    .iter()
                                    .find(|r| r.is_active)
                                    .or_else(|| rows.first())
                                    .map(|r| r.character_id);
                                self.state.characters = rows;
                                self.state.active_character_id = active;
                                self.state.load_station_stock(&conn);
                                for c in &mut self.state.characters {
                                    c.is_active = Some(c.character_id) == active;
                                }
                                if let Some(active_id) = active {
                                    self.state.sde_sync_requested = should_spawn_sde_sync(
                                        self.state.demo,
                                        &self.state.sde_base_url,
                                        self.state.sde_sync_in_flight,
                                    );
                                    load_cached_state(&conn, &self.sde, &mut self.state, active_id);
                                    for id in self
                                        .state
                                        .characters
                                        .iter()
                                        .map(|c| c.character_id)
                                        .filter(|id| *id != active_id)
                                        .collect::<Vec<_>>()
                                    {
                                        coverage::restore(&conn, &mut self.state, id);
                                    }
                                    self.state.request_refresh("demo-exit");
                                }
                            }
                            Err(e) => {
                                tracing::warn!("[CHAR] list_characters on demo exit failed: {}", e);
                            }
                        }
                    }
                }
                self.last_active_id = self.state.active_character_id;
                self.last_active_generation = self.state.active_character_generation;
                self.load_skill_plans_into_state();
            } else {
                self.resolver = NameResolver::new();
                self.demo_names_loaded = false;
                self.ensure_demo_names();
                self.load_skill_plans_into_state();
            }
        }
        // Demo character switching swaps per-view data from the cached bundle.
        if self.state.active_character_id != self.last_active_id
            || self.state.active_character_generation != self.last_active_generation
        {
            self.last_active_id = self.state.active_character_id;
            self.last_active_generation = self.state.active_character_generation;
            if self.state.demo {
                if let (Some(bundle), Some(id)) =
                    (self.demo_bundle.clone(), self.state.active_character_id)
                {
                    crate::demo::data::apply_character(&mut self.state, &bundle, id);
                }
                self.load_skill_plans_into_state();
            } else {
                self.resolver.forget_unresolved_structures();
                if let Some(id) = self.state.active_character_id {
                    if let Some(backends) = self.backends.as_ref() {
                        if let Ok(conn) = backends.db.lock() {
                            let _ = repositories::set_active_character(&conn, id);
                            load_cached_state(&conn, &self.sde, &mut self.state, id);
                        }
                    }
                    if !self.state.refresh_requested {
                        self.state.request_refresh("character-switch");
                    }
                    if self.state.market_selected_type_id.is_some() {
                        tracing::debug!("[MARKET] market refetch queued after character switch");
                        self.state.market_fetch_requested = true;
                    }
                }
                self.load_skill_plans_into_state();
            }
        } else if demo_mode_changed && self.state.demo {
            self.load_skill_plans_into_state();
        }
        if self.state.refresh_requested || self.state.retry_requested {
            self.state.refresh_requested = false;
            self.state.retry_requested = false;
            self.start_refresh();
        }
        // Market drains (design sections 8.2/8.3): lookup before fetch
        // so a lookup that picks a type starts its fetch this frame.
        if let Some(query) = self.state.market_lookup_requested.take() {
            self.start_market_lookup(query);
        }
        if self.state.market_fetch_requested {
            self.start_market_fetch();
        }
        if self.state.planetary_detail_fetch_requested {
            self.start_planetary_detail_fetch();
        }
        if self.state.mining_fetch_requested {
            self.start_mining_fetch();
        }
        if self.state.login_requested {
            self.state.login_requested = false;
            self.start_login();
        }
        if let Some(request) = self.state.stepup_requested.take() {
            self.start_stepup_login(request);
        }
        if let Some(request) = self.state.fittings_write_requested.take() {
            self.start_fitting_write(request);
        }
        if let Some(request) = self.state.starmap_waypoint_requested.take() {
            self.start_waypoint_write(request);
        }
        if let Some(action) = self.state.skill_plan_action.take() {
            self.drain_skill_plan_action(action);
        }
        self.drain_coverage();
        self.drain_session();
        self.drain_fit_training();
        self.drain_doctrine_check();
        self.drain_hauling();
        self.drain_loss_replacement();
        self.drain_colony_forecast();
        self.drain_slot_scheduler();
        self.drain_basket();
        self.drain_daily_plan();
        self.drain_variants();
        self.drain_wealth();
        self.drain_trade();
        self.drain_activity();
        self.drain_profile_cloner();
        self.drain_portable_archive();
        if !self.state.portrait_requests.is_empty() {
            self.start_portrait_fetches();
        }
        if self.state.sde_sync_requested {
            self.try_spawn_sde_sync();
        }
        if let Some(build) = self.state.impact_save.take() {
            self.save_plan_inputs(None, Some(build));
        }
        self.tick_scout();
        self.tick_chain();
        self.drain_exploration_requests();
        self.drain_aar_ai_requests();
        if let Some(action) = self.state.station.action.take() {
            // Never acquire even a live database handle for a demo action.
            let conn = if self.state.demo {
                None
            } else {
                self.backends.as_ref().and_then(|b| b.db.try_lock().ok())
            };
            self.state
                .apply_station_action(action, &self.resolver, conn.as_deref());
            if !self.state.session.saved.is_empty() {
                self.state.session.action = Some(super::session::Action::List);
            }
            self.tx.request_repaint();
        }
        self.drain_pantry_advisor_requests();
        if self.state.corporation_fetch_requested {
            self.start_corporation_fetch();
        }
        self.maybe_spawn_campaigns_fetch();
        self.sync_daemon_state();
        // Keep the never-parked eframe flag current
        // even for transitions settled inside this
        // drain (#656 repair P1-3).
        self.demo_mode = self.state.demo;
        background_landed
    }

    /// Drain Combat AAR AI requests (#641): keyring writes on
    /// the blocking pool, coaching on the async runtime. Demo
    /// mode never spawns either (zero disk, zero network);
    /// the view's buttons are disabled there and this drain
    /// is the backstop. Key material moves out of state and
    /// is cleared in this same frame; it is never logged.
    fn drain_aar_ai_requests(&mut self) {
        use crate::ai::SecretStore as _;
        if self.state.combat_aar.ai_key_save_requested {
            self.state.combat_aar.ai_key_save_requested = false;
            let draft = std::mem::take(&mut self.state.combat_aar.ai_key_draft);
            if self.state.demo {
                tracing::debug!("[AI] key save dropped in demo mode");
            } else if let Some(runtime) = self.runtime.as_ref() {
                let tx = self.tx.clone();
                let store = self.ai_secrets.clone();
                runtime.spawn_blocking(move || {
                    let error = store.set_key(&draft).err();
                    tx.send(BackendMsg::AarKeyUpdated {
                        present: store.has_key(),
                        error,
                    });
                });
            }
        }
        if self.state.combat_aar.ai_key_delete_requested {
            self.state.combat_aar.ai_key_delete_requested = false;
            self.state.combat_aar.ai_key_draft.clear();
            if self.state.demo {
                tracing::debug!("[AI] key delete dropped in demo mode");
            } else if let Some(runtime) = self.runtime.as_ref() {
                let tx = self.tx.clone();
                let store = self.ai_secrets.clone();
                runtime.spawn_blocking(move || {
                    let error = store.delete_key().err();
                    tx.send(BackendMsg::AarKeyUpdated {
                        present: store.has_key(),
                        error,
                    });
                });
            }
        }
        if !self.state.combat_aar.ai_generate_requested {
            return;
        }
        self.state.combat_aar.ai_generate_requested = false;
        if self.state.demo {
            self.state.combat_aar.ai_error =
                Some("Demo mode: AI coaching is offline and nothing was sent.".to_string());
            tracing::debug!("[AI] coaching dropped in demo mode");
            return;
        }
        if self.state.combat_aar.ai_in_flight {
            tracing::debug!("[AI] coaching already in flight; extra request dropped");
            return;
        }
        let (Some(runtime), Some(types)) = (self.runtime.as_ref(), self.fitting_types.clone())
        else {
            self.state.combat_aar.ai_error =
                Some("AI coaching is unavailable in this session.".to_string());
            return;
        };
        let Some(encounter) = self
            .state
            .combat_aar
            .encounters
            .get(self.state.combat_aar.selected_encounter)
            .cloned()
        else {
            self.state.combat_aar.ai_error =
                Some("Select an encounter before generating coaching.".to_string());
            return;
        };
        let Some(character_id) = self.state.active_character_id else {
            self.state.combat_aar.ai_error =
                Some("Select a character before generating coaching.".to_string());
            return;
        };
        let config = crate::ai::AiConfig {
            mode: self.state.combat_aar.ai_mode,
            base_url: self.state.combat_aar.ai_base_url.trim().to_string(),
            model: self.state.combat_aar.ai_model.trim().to_string(),
            timeout_seconds: 60,
        };
        // Capture the request identity NOW (#641 repair):
        // character, encounter key, and the exact evidence
        // summary travel with the result, so a landing can
        // never persist or display under a later selection.
        let encounter_key = encounter.stable_key();
        let assessment = self
            .state
            .combat_aar
            .analysis_cache
            .as_ref()
            .filter(|cache| {
                cache.key.encounters_key == self.state.combat_aar.cache_key
                    && cache.key.selected_encounter == self.state.combat_aar.selected_encounter
            })
            .map(|cache| &cache.assessment);
        let evidence_snapshot = aar_evidence_summary(
            &encounter,
            types.as_ref(),
            &self.state.combat_aar.killmail_attackers,
            self.state.combat_aar.pilot_defense.as_ref(),
            assessment,
            self.state.combat_aar.baseline_fit.as_ref(),
        );
        let baseline_eft = self
            .state
            .combat_aar
            .baseline_fit
            .as_ref()
            .map(|fit| fit.to_eft());
        tracing::debug!(
            "[AI] coaching evidence built baseline_attached={} evidence_bytes={}",
            baseline_eft.is_some(),
            evidence_snapshot.len()
        );
        let request = crate::ai::CoachingRequest {
            encounter_label: encounter
                .started_at
                .clone()
                .unwrap_or_else(|| "Untimed encounter".to_string()),
            evidence_summary: evidence_snapshot.clone(),
            baseline_eft,
        };
        self.state.combat_aar.ai_in_flight = true;
        self.state.combat_aar.ai_generation = self.state.combat_aar.ai_generation.wrapping_add(1);
        let generation = self.state.combat_aar.ai_generation;
        let tx = self.tx.clone();
        tracing::info!("[AI] coaching spawned from explicit action");
        let secrets = self.ai_secrets.clone();
        let key_revision = self.ai_key_revision;
        runtime.spawn(async move {
            let transport = crate::ai::ReqwestTransport;
            let outcome = crate::ai::generate_coaching(
                &config,
                &transport,
                &secrets,
                types.as_ref(),
                &request,
            )
            .await;
            tx.send(BackendMsg::AarAiFinished {
                generation,
                character_id,
                encounter_key,
                evidence_snapshot,
                key_revision,
                key_found: crate::ai::byok_key_found(config.mode, &outcome),
                outcome: outcome.map_err(|error| error.to_string()),
            });
        });
    }

    /// Only accepted live results can tell the other views what the request read.
    fn record_provider_key_status(&mut self, key_revision: u64, key_found: Option<bool>) {
        if key_revision != self.ai_key_revision {
            tracing::debug!("[AI] keeping the newer keychain update");
            return;
        }
        if let Some(present) = key_found {
            self.state.combat_aar.ai_key_present = present;
            self.state.combat_aar.ai_key_checked = true;
            tracing::debug!("[AI] provider request checked the keychain present={present}");
        }
    }

    /// Persist one landed coaching generation off the UI
    /// thread (#641 repair): one transaction freezes the
    /// EXACT evidence summary the model was sent alongside
    /// its report text and replaces the candidate set
    /// (pruning stale rows), keyed by the character and
    /// encounter captured at REQUEST time — never the
    /// current UI selection. Demo never reaches here
    /// (landings drop in demo).
    fn persist_aar_outcome(
        &self,
        outcome: &crate::ai::CoachingOutcome,
        character_id: i64,
        encounter_key: &str,
        evidence_snapshot: &str,
    ) {
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            return;
        };
        let encounter_key = encounter_key.to_string();
        let evidence_json = serde_json::json!({
            "encounter": encounter_key,
            "evidenceSummary": evidence_snapshot,
            "generatedAtUnix": self.state.now_utc().timestamp(),
        })
        .to_string();
        let report_json = serde_json::json!({ "summary": outcome.summary }).to_string();
        let candidates: Vec<(String, String)> = outcome
            .candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                (
                    format!("candidate-{index}"),
                    serde_json::json!({
                        "name": candidate.name,
                        "rationale": candidate.rationale,
                        "warnings": candidate.warnings,
                        "hull": candidate.inventory.hull_name,
                    })
                    .to_string(),
                )
            })
            .collect();
        let created_at = self.state.now_utc().timestamp();
        let db = backends.db.clone();
        runtime.spawn_blocking(move || {
            let Ok(conn) = db.lock() else {
                tracing::warn!("[AAR] report persist skipped: db lock poisoned");
                return;
            };
            match crate::storage::repositories::save_aar_report_with_candidates(
                &conn,
                character_id,
                &encounter_key,
                &evidence_json,
                &report_json,
                &candidates,
                created_at,
            ) {
                Ok(_report_id) => {
                    tracing::info!("[AAR] report persisted candidates={}", candidates.len());
                }
                Err(error) => {
                    tracing::warn!("[AAR] report persist failed: {}", error);
                }
            }
        });
    }

    /// Build the deterministic advisor snapshot (#644) from
    /// the shipped solvers: the Industry production-chain DAG
    /// when a product is selected (demand/supply from
    /// `industry_dag`, batch values from `make_vs_buy` over
    /// the loaded market books, coverage from the Pantry
    /// snapshot), otherwise the Pantry-only aggregate. Names
    /// resolve catalogue-first like the Sankey host, falling
    /// back to `NameResolver` ("Unknown Item", never an id).
    fn build_advisor_snapshot(&self) -> crate::pantry::ai_advisor::PantryDagSnapshot {
        use crate::pantry::ai_advisor::PantryDagSnapshot;
        let name_for = |type_id: i64| -> String {
            if let Some(types) = self.fitting_types.as_deref() {
                if let Some(row) = types.lookup_by_id(type_id) {
                    let trimmed = row.name.trim();
                    if !trimmed.is_empty() && trimmed.parse::<i64>().is_err() {
                        return trimmed.to_string();
                    }
                }
            }
            self.resolver.name(type_id)
        };
        let pantry_totals =
            self.state.pantry.as_ready().map(|snapshot| {
                crate::pantry::indexer::aggregate_available_by_type(&snapshot.items)
            });
        if let (Some(industry_data), Some(selected)) = (
            self.industry_data.as_deref(),
            self.state.industry_chain_selected_type_id,
        ) {
            let quantity = self
                .state
                .industry_chain_quantity
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|value| *value >= 1)
                .unwrap_or(1);
            if let Some(tree) =
                crate::production_chain::build_chain(industry_data, selected, quantity)
            {
                if let Some(graph) = crate::industry_dag::graph_from_chain(&tree) {
                    let books = self.state.market.as_ready().and_then(|bundle| {
                        match &bundle.public_orders {
                            Ok(data) => {
                                Some(crate::industry_dag::make_vs_buy::OrderBooks::from_orders(
                                    &data.orders,
                                ))
                            }
                            Err(_) => None,
                        }
                    });
                    let snapshot = PantryDagSnapshot::from_dag(
                        &graph,
                        pantry_totals.as_ref(),
                        books.as_ref(),
                        &name_for,
                        Some(name_for(selected)),
                    );
                    tracing::debug!(
                        "[AI] advisor snapshot built from dag entries={}",
                        snapshot.entries.len()
                    );
                    return snapshot;
                }
            }
        }
        let items: &[crate::pantry::indexer::PantryItem] = self
            .state
            .pantry
            .as_ready()
            .map(|snapshot| snapshot.items.as_slice())
            .unwrap_or(&[]);
        PantryDagSnapshot::from_pantry_items(items, &name_for)
    }

    /// Drain the explicit AI Pantry advisor Generate action
    /// (#644). Demo answers in memory from the deterministic
    /// snapshot (zero network, zero DB). Live checks the
    /// SQLite snapshot cache first — the read and its
    /// revalidation run on the blocking pool inside the
    /// spawned task (never a UI-thread lock) — and only a
    /// cache miss (or Regenerate) reaches `generate_advice`.
    /// The spawn stamps the LIVE input fingerprint so a
    /// product/quantity/stock/books change mid-flight
    /// drops the landing as stale.
    fn drain_pantry_advisor_requests(&mut self) {
        use crate::pantry::ai_advisor as advisor;
        if self.state.pantry_advisor.configure_requested {
            self.state.pantry_advisor.configure_requested = false;
            tracing::info!("[AI] advisor configure drained; activating Settings view");
            self.activate_view(View::Settings);
        }
        if self.state.pantry_advisor.show_industry_requested {
            self.state.pantry_advisor.show_industry_requested = false;
            tracing::info!("[AI] advisor highlight drained; activating Industry view");
            self.activate_view(View::Industry);
        }
        let regenerate = std::mem::take(&mut self.state.pantry_advisor.regenerate_requested);
        let generate = std::mem::take(&mut self.state.pantry_advisor.generate_requested);
        if !generate && !regenerate {
            return;
        }
        if !self.state.characters.is_empty()
            && (!self.state.assets_exact() || !self.state.selected_book_current())
        {
            self.state.clear_pantry_advisor_state();
            return;
        }
        if self.state.pantry_advisor.in_flight {
            tracing::debug!("[AI] advisor already in flight; extra request dropped");
            return;
        }
        let snapshot = self.build_advisor_snapshot();
        let inputs = self.state.advisor_inputs();
        let input_fingerprint = inputs.fingerprint();
        if self.state.demo {
            let report = advisor::demo_report(&snapshot);
            tracing::info!(
                "[AI] demo advisor answered offline actions={}",
                report.actions.len()
            );
            self.state.pantry_advisor.snapshot_sha256 = Some(report.snapshot_sha256.clone());
            self.state.pantry_advisor.input_fingerprint = Some(input_fingerprint);
            self.state.pantry_advisor.report = Some(report);
            self.state.pantry_advisor.from_cache = false;
            self.state.pantry_advisor.error = None;
            self.state.pantry_advisor.highlighted_type_ids.clear();
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            self.state.pantry_advisor.error =
                Some("AI advisor is unavailable in this session.".to_string());
            return;
        };
        let config = crate::ai::AiConfig {
            mode: self.state.combat_aar.ai_mode,
            base_url: self.state.combat_aar.ai_base_url.trim().to_string(),
            model: self.state.combat_aar.ai_model.trim().to_string(),
            timeout_seconds: crate::ai::AiConfig::default().timeout_seconds,
        };
        let snapshot_sha256 = snapshot.cache_key(&config.model);
        let character_id = self.state.active_character_id;
        let pantry_fingerprint = inputs.pantry_fingerprint;
        let db = self.backends.as_ref().map(|backends| backends.db.clone());
        self.state.pantry_advisor.in_flight = true;
        self.state.pantry_advisor.snapshot_sha256 = Some(snapshot_sha256.clone());
        self.state.pantry_advisor.generation = self.state.pantry_advisor.generation.wrapping_add(1);
        let generation = self.state.pantry_advisor.generation;
        let tx = self.tx.clone();
        tracing::info!(
            "[AI] advisor spawned from explicit action regenerate={}",
            regenerate
        );
        let secrets = self.ai_secrets.clone();
        let key_revision = self.ai_key_revision;
        runtime.spawn(async move {
            // Cache first (unless Regenerate): the read and
            // the guard revalidation run on the blocking
            // pool; a hit lands through the same fenced
            // message as a fresh answer.
            if !regenerate {
                if let Some(db) = db.clone() {
                    let cache_snapshot = snapshot.clone();
                    let cache_key = snapshot_sha256.clone();
                    let hit = tokio::task::spawn_blocking(move || {
                        let conn = db.lock().ok()?;
                        let row =
                            crate::storage::repositories::get_ai_pantry_report(&conn, &cache_key)
                                .ok()
                                .flatten()?;
                        let payload = row.payload_json.as_deref()?;
                        Self::revalidate_cached_advisor(payload, &cache_snapshot)
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(report) = hit {
                        tracing::info!("[AI] advisor cache hit actions={}", report.actions.len());
                        tx.send(BackendMsg::PantryAdvisorFinished {
                            generation,
                            character_id,
                            snapshot_sha256,
                            input_fingerprint,
                            pantry_fingerprint,
                            from_cache: true,
                            key_revision,
                            key_found: None,
                            outcome: Ok(report),
                        });
                        return;
                    }
                }
            }
            let transport = crate::ai::ReqwestTransport;
            let outcome = advisor::generate_advice(&config, &transport, &secrets, &snapshot).await;
            tx.send(BackendMsg::PantryAdvisorFinished {
                generation,
                character_id,
                snapshot_sha256,
                input_fingerprint,
                pantry_fingerprint,
                from_cache: false,
                key_revision,
                key_found: crate::ai::byok_key_found(config.mode, &outcome),
                outcome: outcome.map_err(|error| error.to_string()),
            });
        });
    }

    /// Re-run the hallucination guard over one cached payload
    /// against the current snapshot: only a report whose
    /// every figure still matches may display from cache.
    fn revalidate_cached_advisor(
        payload_json: &str,
        snapshot: &crate::pantry::ai_advisor::PantryDagSnapshot,
    ) -> Option<crate::pantry::ai_advisor::AdvisorReport> {
        use crate::pantry::ai_advisor as advisor;
        let cached: advisor::AdvisorReport = serde_json::from_str(payload_json).ok()?;
        if cached.snapshot_sha256 != snapshot.cache_key(&cached.model_id) {
            return None;
        }
        let raw = advisor::RawAdvisorReport {
            summary: cached.summary,
            actions: cached
                .actions
                .iter()
                .map(|action| advisor::RawAdvisorAction {
                    action: action.kind.label().to_ascii_lowercase(),
                    item_name: action.item_name.clone(),
                    type_id: Some(action.type_id),
                    quantity: action.quantity,
                    isk_value: action.isk_value,
                    rationale: action.rationale.clone(),
                    bottleneck_names: action
                        .bottleneck_type_ids
                        .iter()
                        .filter_map(|type_id| {
                            snapshot
                                .entry(*type_id)
                                .map(|entry| entry.item_name.clone())
                        })
                        .collect(),
                })
                .collect(),
        };
        advisor::hallucination_guard::validate_report(&raw, snapshot, &cached.model_id).ok()
    }

    /// Persist one landed advisor report off the UI thread
    /// (#644): keyed by its snapshot SHA-256 so an identical
    /// solver snapshot replays without a model call. Demo
    /// never reaches here (landings drop in demo).
    fn persist_advisor_report(&self, report: &crate::pantry::ai_advisor::AdvisorReport) {
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            return;
        };
        let Ok(payload_json) = serde_json::to_string(report) else {
            tracing::warn!("[AI] advisor persist skipped: report did not serialize");
            return;
        };
        let snapshot_sha256 = report.snapshot_sha256.clone();
        let model_id = report.model_id.clone();
        let created_at = self.state.now_utc().timestamp();
        let db = backends.db.clone();
        runtime.spawn_blocking(move || {
            let Ok(conn) = db.lock() else {
                tracing::warn!("[AI] advisor persist skipped: db lock poisoned");
                return;
            };
            match crate::storage::repositories::save_ai_pantry_report(
                &conn,
                &snapshot_sha256,
                &model_id,
                created_at,
                &payload_json,
            ) {
                Ok(()) => tracing::info!("[AI] advisor report persisted to snapshot cache"),
                Err(error) => tracing::warn!("[AI] advisor persist failed: {}", error),
            }
        });
    }

    /// A route is public by default. Only notebook operations need a pilot
    /// and persistent storage. Route work never opens another database.
    fn drain_exploration_requests(&mut self) {
        self.try_spawn_trip_activity();
        if let Some(request) = self.state.exploration_route_request.take() {
            self.start_gate_route(request);
        }
        let has_work = self.state.exploration_load_requested
            || self.state.exploration_pending_import.is_some()
            || self.state.triage.pending_scan.is_some()
            || self.state.exploration_confirm_request.is_some();
        if !has_work {
            return;
        }
        if self.state.demo {
            self.state.exploration_load_requested = false;
            self.state.exploration_pending_import = None;
            self.state.triage.pending_scan = None;
            self.state.exploration_confirm_request = None;
            return;
        }
        let Some(character_id) = self.state.active_character_id else {
            self.state.exploration_load_requested = false;
            self.state.exploration_pending_import = None;
            self.state.triage.pending_scan = None;
            self.state.exploration_confirm_request = None;
            self.state.exploration_status =
                Some("Select a character to track signatures".to_string());
            return;
        };
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            self.state.exploration_load_requested = false;
            self.state.exploration_pending_import = None;
            self.state.triage.pending_scan = None;
            self.state.exploration_confirm_request = None;
            self.state.exploration_status =
                Some("Exploration storage unavailable (no backend)".to_string());
            return;
        };
        let generation = self.state.active_character_generation;
        let db = backends.db.clone();
        let tx = self.tx.clone();
        let now = self.state.now_utc().timestamp();
        if self.state.exploration_load_requested {
            self.state.exploration_load_requested = false;
            let db = db.clone();
            let tx = tx.clone();
            tracing::debug!("[EXPLORE] background chain load spawned");
            runtime.spawn_blocking(move || {
                let result = (|| -> Result<_, String> {
                    let conn = db.lock().map_err(|e| e.to_string())?;
                    let edges =
                        crate::exploration::notebook::traversable_edges(&conn, character_id, now)
                            .map_err(|e| e.to_string())?;
                    Ok(edges)
                })();
                let (edges, status) = match result {
                    Ok(edges) => (edges, "Connections loaded".to_string()),
                    Err(message) => (Vec::new(), message),
                };
                tx.send(BackendMsg::ExplorationUpdated {
                    character_id,
                    generation,
                    clipboard: false,
                    edges,
                    signatures: Vec::new(),
                    signatures_system_id: None,
                    status,
                });
            });
            return;
        }
        let clipboard = self.state.triage.pending_scan.is_some();
        if let Some((system_id, rows)) = self
            .state
            .triage
            .pending_scan
            .take()
            .or_else(|| self.state.exploration_pending_import.take())
        {
            let db = backends.db.clone();
            let tx = self.tx.clone();
            tracing::debug!("[EXPLORE] background scan import spawned");
            runtime.spawn_blocking(move || {
                let result = (|| -> Result<_, String> {
                    let conn = db.lock().map_err(|e| e.to_string())?;
                    let import = if clipboard {
                        crate::exploration::notebook::import_clipboard_scan
                    } else {
                        crate::exploration::notebook::import_scan
                    };
                    import(&conn, character_id, system_id, &rows, now)
                        .map_err(|e| e.to_string())?;
                    let signatures = crate::exploration::notebook::list_signatures(
                        &conn,
                        character_id,
                        system_id,
                    )
                    .map_err(|e| e.to_string())?;
                    let edges =
                        crate::exploration::notebook::traversable_edges(&conn, character_id, now)
                            .map_err(|e| e.to_string())?;
                    Ok((signatures, edges))
                })();
                let (signatures, edges, status) = match result {
                    Ok((signatures, edges)) => (signatures, edges, "Scan imported".to_string()),
                    Err(_) if clipboard => {
                        (Vec::new(), Vec::new(), "Notebook sync failed".to_string())
                    }
                    Err(message) => (Vec::new(), Vec::new(), message),
                };
                tx.send(BackendMsg::ExplorationUpdated {
                    character_id,
                    generation,
                    clipboard,
                    edges,
                    signatures,
                    signatures_system_id: Some(system_id),
                    status,
                });
            });
            return;
        }
        if let Some(request) = self.state.exploration_confirm_request.take() {
            let db = backends.db.clone();
            let tx = self.tx.clone();
            tracing::debug!("[EXPLORE] background confirm spawned");
            runtime.spawn_blocking(move || {
                let result = (|| -> Result<_, String> {
                    let conn = db.lock().map_err(|e| e.to_string())?;
                    crate::exploration::notebook::confirm_connection(
                        &conn,
                        &crate::exploration::notebook::ConfirmConnection {
                            character_id,
                            from_system_id: request.from_system_id,
                            signature_id: request.signature_id.clone(),
                            to_system_id: request.to_system_id,
                            wormhole_code: request.wormhole_code.clone(),
                            max_jump_mass_kg: request.max_jump_mass_kg,
                            expires_at: request.expires_at,
                            now,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                    let signatures = crate::exploration::notebook::list_signatures(
                        &conn,
                        character_id,
                        request.from_system_id,
                    )
                    .map_err(|e| e.to_string())?;
                    let edges =
                        crate::exploration::notebook::traversable_edges(&conn, character_id, now)
                            .map_err(|e| e.to_string())?;
                    Ok((signatures, edges))
                })();
                let (signatures, edges, status) = match result {
                    Ok((signatures, edges)) => {
                        (signatures, edges, "Connection confirmed".to_string())
                    }
                    Err(message) => (Vec::new(), Vec::new(), message),
                };
                tx.send(BackendMsg::ExplorationUpdated {
                    character_id,
                    generation,
                    clipboard: false,
                    edges,
                    signatures,
                    signatures_system_id: Some(request.from_system_id),
                    status,
                });
            });
        }
    }

    fn start_gate_route(&mut self, request: crate::app::state::ExplorationRouteRequest) {
        use crate::exploration::{notebook, router};
        self.state.invalidate_gate_route();
        self.state.scout.last_route = Some(request);
        let Some(graph) = self.state.gate_graph() else {
            self.state.exploration_route_message = Some("Gate data unavailable".into());
            return;
        };
        let pilot = self.state.active_character_id;
        let generation = self.state.active_character_generation;
        let revision = self.state.route_revision;
        let now = self.state.now_utc().timestamp();
        let reference = self
            .state
            .exploration
            .as_ready()
            .map(|d| Arc::clone(&d.reference));
        let threats = self.state.intel.threat_map(now);
        let avoid = self.state.intel.avoid_threatened;
        let mut extra = self.state.public_edges(now);
        let shared = self.state.shared_snapshot(now).cloned();
        let notebook = if self.state.demo {
            extra.extend_from_slice(&self.state.exploration_chain_edges);
            None
        } else {
            pilot.zip(self.backends.as_ref().map(|b| b.db.clone()))
        };
        let compute = move || {
            let nodes = router::system_nodes(&graph, reference.as_deref());
            let mut edges = router::stargate_edges(&graph);
            let gates = edges.len();
            edges.extend(extra);
            let mut notebook_checked = true;
            if let Some((id, db)) = notebook {
                // Recheck verification/expiry on each request. Never attach
                // private edges to the shared, immutable universe.
                if let Some(local) = db
                    .lock()
                    .ok()
                    .and_then(|conn| notebook::traversable_edges(&conn, id, now).ok())
                {
                    edges.extend(local);
                } else {
                    notebook_checked = false;
                    tracing::debug!("[EXPLORE] notebook unavailable, using public connections");
                }
            }
            let ordinary = edges.len();
            if let Some(shared) = shared.filter(|_| notebook_checked) {
                for report in &shared.reports {
                    if let Ok(pair) = report.eligible(&graph, &edges[gates..ordinary], now) {
                        edges.extend_from_slice(pair);
                    }
                }
            }
            let find = |links: &[router::RouterEdge]| {
                router::find_route_with_threats(
                    &nodes,
                    links,
                    request.origin_id,
                    request.destination_id,
                    request.mode,
                    request.ship,
                    now,
                    &threats,
                    avoid,
                )
            };
            let mut route = find(&edges)?;
            if route
                .steps
                .iter()
                .any(|step| step.via == Some(router::RouteVia::SharedWormhole))
            {
                route.without_shared = find(&edges[..ordinary]).map(|baseline| baseline.system_ids);
            }
            if !route.public_keys.is_empty() {
                route.gate_jumps = find(&edges[..gates]).map(|ordinary| ordinary.jumps());
            }
            Some(route)
        };
        if let Some(runtime) = self.runtime.as_ref().filter(|_| !self.state.demo) {
            self.state.exploration_route_message = Some("Finding route…".into());
            let tx = self.tx.clone();
            runtime.spawn_blocking(move || {
                tx.send(BackendMsg::ExplorationRouteResult {
                    pilot,
                    generation,
                    revision,
                    route: compute(),
                });
            });
        } else {
            self.finish_gate_route(compute());
        }
    }

    fn finish_gate_route(&mut self, route: Option<crate::exploration::router::Route>) {
        tracing::debug!("[EXPLORE] route complete found={}", route.is_some());
        self.state.exploration_route_message = route
            .is_none()
            .then(|| "No path through known connections with these filters".into());
        self.state.exploration_route_result = route;
    }

    fn reload_plan_impact(&mut self) {
        if self.state.demo {
            return;
        }
        if let (Some(b), Some(id)) = (&self.backends, self.state.active_character_id) {
            if let Ok(conn) = b.db.lock() {
                self.state.plan_impact =
                    crate::sde::impact::load_report(&conn, id).unwrap_or_default();
            }
        }
    }

    fn save_plan_inputs(
        &self,
        fits: Option<Vec<crate::esi::models::CharacterFitting>>,
        build: Option<crate::sde::impact::Production>,
    ) {
        if self.state.demo {
            return;
        }
        let (Some(b), Some(runtime), Some(character_id)) = (
            &self.backends,
            &self.runtime,
            self.state.active_character_id,
        ) else {
            return;
        };
        let Some(path) =
            b.db.lock()
                .ok()
                .and_then(|c| c.path().filter(|p| !p.is_empty()).map(PathBuf::from))
        else {
            return;
        };
        let tx = self.tx.clone();
        let generation = self.state.active_character_generation;
        let production = build.is_some();
        runtime.spawn_blocking(move || {
            let saved = db::connect(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(crate::error::AppError::from)
                .and_then(|mut conn| {
                    conn.pragma_update(None, "foreign_keys", "ON")?;
                    crate::sde::impact::refresh(&mut conn, character_id, fits, build)
                });
            tx.send(BackendMsg::PlanImpactSaved {
                character_id,
                generation,
                production,
                success: saved.is_ok(),
            });
        });
    }

    fn install_reference(&mut self, data: ReferenceData) {
        self.state.fit_training = None;
        // The comparison keeps its frozen inputs. Both sides will replay
        // against the installed rules and disclose a revision change.
        if let Some(editor) = &mut self.state.variants.editor {
            editor.pending = None;
        }
        tracing::debug!("[SDE] installing a consistent reference snapshot");
        self.state.shopping.invalidate();
        self.state.clipboard_suggestion = None;
        self.state.clipboard_last_hash = 0;
        self.resolver.install_static(data.items, data.locations);
        self.sde = data.skills;
        self.fitting_types = Some(data.fittings);
        self.industry_data = data.industry;
        self.planet_schematics = data.planets;
        // A late bundled warm-up must never displace a synced catalogue.
        self.dogma_receiver = None;
        self.dogma_load_failed = data.dogma.is_none();
        self.dogma_catalogue = data.dogma;
        if let Some(graph) = data.universe {
            self.state.synced_universe = Some(graph);
            self.clear_map_caches();
        }
    }

    fn clear_map_caches(&mut self) {
        self.state.invalidate_map_geometry();
        self.starmap_universe = None;
        self.starmap_picker = None;
        self.starmap_load_failed = false;
        self.intel_parser = None;
    }

    /// In demo mode the worker is never constructed and no URL is requested.
    fn try_spawn_sde_sync(&mut self) {
        self.state.sde_sync_requested = false;
        if self.state.demo {
            tracing::info!("[SDE] sync spawn skipped: demo mode");
            self.state.sde_status =
                "Demo mode: SDE sync disabled (embedded baseline only, no network).".to_string();
            return;
        }
        if self.state.sde_sync_in_flight {
            tracing::debug!("[SDE] sync spawn skipped: already in flight");
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            tracing::warn!("[SDE] sync skipped: no backend/runtime");
            self.state.sde_status =
                "SDE sync unavailable (no backend); embedded baseline only.".to_string();
            return;
        };
        let Some(path) = backends
            .db
            .lock()
            .ok()
            .and_then(|c| c.path().filter(|p| !p.is_empty()).map(PathBuf::from))
        else {
            self.state.sde_status = "SDE sync requires live storage.".into();
            return;
        };
        let base_url = self.state.sde_base_url.trim().to_owned();
        let tx = self.tx.clone();
        let restore = !self.resolver.has_static_data();
        self.state.sde_sync_in_flight = true;
        self.state.sde_status = "Checking for updates".into();
        tracing::debug!("[SDE] background sync spawned");
        runtime.spawn(async move {
            let summary =
                refresh_sde(path, base_url, restore, &tx)
                    .await
                    .map_err(|err| match err {
                        crate::error::AppError::Message(text) => {
                            text.strip_prefix("[SDE] ").unwrap_or(&text).to_owned()
                        }
                        crate::error::AppError::Io(_) => {
                            "Storage unavailable or download incomplete".to_owned()
                        }
                        crate::error::AppError::Db(_) => "Database update failed".to_owned(),
                        _ => "Invalid reference data".to_owned(),
                    });
            tx.send(BackendMsg::SdeSynced { summary });
        });
    }

    fn persist_sde_base_url_if_changed(&mut self) {
        // Only on an explicit edit-finished signal (lost focus / Enter /
        // Sync now); typing alone never takes the DB lock.
        if !self.state.sde_base_url_persist_requested {
            return;
        }
        self.state.sde_base_url_persist_requested = false;
        if !self.state.demo
            && !self.last_demo_mode
            && self.persisted_sde_base_url.as_deref() != Some(self.state.sde_base_url.as_str())
        {
            // Removing the override restores the official source.
            if let Some(backends) = self.backends.as_ref() {
                if let Ok(conn) = backends.db.lock() {
                    let value = self.state.sde_base_url.trim();
                    let result = if value.is_empty() {
                        repositories::delete_setting(&conn, "sde_base_url")
                    } else {
                        repositories::set_setting(&conn, "sde_base_url", value)
                    };
                    if result.is_ok() {
                        tracing::debug!("[SDE] persisted SDE base URL setting");
                        self.persisted_sde_base_url = Some(self.state.sde_base_url.clone());
                    }
                }
            }
        }
    }

    fn persist_eve_logs_dir_if_changed(&mut self) {
        if !self.state.eve_logs_dir_persist_requested {
            return;
        }
        self.state.eve_logs_dir_persist_requested = false;
        if self.state.demo || self.last_demo_mode {
            return;
        }
        // Clearing the field restores the platform default and deletes
        // the saved value, mirroring the SDE base-URL pattern.
        if self.state.eve_logs_dir.trim().is_empty() {
            self.state.eve_logs_dir = crate::daemon::default_eve_logs_dir()
                .to_string_lossy()
                .into_owned();
        }
        if self.persisted_eve_logs_dir.as_deref() == Some(self.state.eve_logs_dir.as_str()) {
            return;
        }
        if let Some(backends) = self.backends.as_ref() {
            if let Ok(conn) = backends.db.lock() {
                let default = crate::daemon::default_eve_logs_dir()
                    .to_string_lossy()
                    .into_owned();
                let result = if self.state.eve_logs_dir == default {
                    repositories::delete_setting(&conn, "eve_logs_dir")
                } else {
                    repositories::set_setting(&conn, "eve_logs_dir", self.state.eve_logs_dir.trim())
                };
                if result.is_ok() {
                    tracing::debug!("[DAEMON] persisted EVE logs directory setting");
                    self.persisted_eve_logs_dir = Some(self.state.eve_logs_dir.clone());
                }
            }
        }
    }

    fn persist_daemon_logs_enabled_if_changed(&mut self) {
        if !self.state.daemon_logs_enabled_persist_requested {
            return;
        }
        self.state.daemon_logs_enabled_persist_requested = false;
        if self.state.demo || self.last_demo_mode {
            return;
        }
        let value = if self.state.daemon_logs_enabled {
            "true"
        } else {
            "false"
        };
        if self.persisted_daemon_logs_enabled.as_deref() == Some(value) {
            return;
        }
        if let Some(backends) = self.backends.as_ref() {
            if let Ok(conn) = backends.db.lock() {
                if repositories::set_setting(&conn, "daemon_logs_enabled", value).is_ok() {
                    tracing::debug!("[DAEMON] persisted log watcher preference");
                    self.persisted_daemon_logs_enabled = Some(value.to_string());
                }
            }
        }
    }

    /// Spawn the log-worker thread for `dir` (committed value only).
    fn spawn_log_worker(&mut self, dir: &str) {
        let (gamelogs, chatlogs) = eve_log_subdirs(dir);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = stop.clone();
        let tx = self.tx.clone();
        tracing::info!("[DAEMON] log watcher starting");
        let handle = std::thread::Builder::new()
            .name("vardis-log-watcher".to_string())
            .spawn(move || {
                let mut watcher = LogWatcher::start(&gamelogs, &chatlogs);
                tx.send(BackendMsg::DaemonStatus(
                    watcher.status().label().to_string(),
                ));
                let mut last_status = watcher.status().clone();
                let mut last_fallback = Instant::now();
                while !worker_stop.load(std::sync::atomic::Ordering::SeqCst) {
                    // Wait on notify (200 ms slices so the stop flag
                    // bounds join time); read only affected files.
                    let events = watcher.poll_notified(Duration::from_millis(200));
                    for event in events {
                        tx.send(BackendMsg::LogEvent(event));
                    }
                    if watcher.status() != &last_status {
                        last_status = watcher.status().clone();
                        tx.send(BackendMsg::DaemonStatus(
                            watcher.status().label().to_string(),
                        ));
                    }
                    // Slow fallback rescan on the worker only (covers
                    // missed notifications and folders appearing
                    // later); quiet/missing folders send nothing and
                    // never wake the UI.
                    if last_fallback.elapsed() >= Duration::from_secs(2) {
                        last_fallback = Instant::now();
                        let events = watcher.poll_once();
                        for event in events {
                            tx.send(BackendMsg::LogEvent(event));
                        }
                        if watcher.status() != &last_status {
                            last_status = watcher.status().clone();
                            tx.send(BackendMsg::DaemonStatus(
                                watcher.status().label().to_string(),
                            ));
                        }
                    }
                }
                tracing::info!("[DAEMON] log watcher thread stopped");
            })
            .ok();
        self.log_worker = Some(LogWorker {
            stop,
            handle,
            dir: dir.to_string(),
        });
    }

    fn stop_log_worker(&mut self) {
        if let Some(mut worker) = self.log_worker.take() {
            worker.stop_and_join();
        }
    }

    /// Fuse one drained log event into intel state (#647).
    /// ChatLog chat lines parse in memory against the
    /// bundled universe/hull indexes; only the derived
    /// record is kept. A fresh hostile record may spawn
    /// the rate-limited public kills lookup.
    fn ingest_intel_event(&mut self, event: &LogEvent) {
        use crate::starmap::intel_fusion::IntelParser;
        if self.intel_parser.is_none() {
            let built = match (
                self.starmap_universe
                    .clone()
                    .or_else(crate::starmap::UniverseGraph::shared_bundled),
                self.fitting_types.as_deref(),
            ) {
                (Some(graph), Some(types)) => Some(IntelParser::new(&graph, types)),
                _ => {
                    tracing::debug!("[INTEL] parser unavailable: catalogues not loaded yet");
                    None
                }
            };
            self.intel_parser = built;
        }
        let Some(parser) = self.intel_parser.as_ref() else {
            return;
        };
        let received = self.state.now_utc().timestamp();
        let Some(report) = parser.parse_event(event, received) else {
            return;
        };
        let hostile = !report.clear;
        if self.state.audible_event(event) {
            if let Some(graph) = self.state.gate_graph() {
                if let Some(origin) = crate::hud::model::pilot_origin(&self.state, &graph) {
                    self.state
                        .audio
                        .intel(&graph, origin, &report, Instant::now());
                }
            }
        }
        self.state.intel.ingest(report);
        if hostile {
            self.try_spawn_intel_kills();
        }
    }

    /// Spawn the public ESI system-kills lookup (#647)
    /// when the rate limiter allows: live mode only,
    /// single flight, >= 60 s between fetches, polite
    /// `Vardis/<version>` agent. The request URL carries
    /// no system id and no chat content. Failures land in
    /// `kills_status` and never disturb chat intel.
    fn try_spawn_intel_kills(&mut self) {
        use crate::starmap::intel_fusion::{fetch_system_kills, ReqwestKillsTransport};
        let now = self.state.now_utc().timestamp();
        // Shell-owned clock (#647 repair): character and
        // mode switches never touch it, so the 60 s floor
        // and the Expires gate hold across switches.
        if !self
            .intel_kills_limit
            .may_fetch(self.state.demo, self.state.intel_kills_in_flight, now)
        {
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        self.state.intel_kills_in_flight = true;
        let generation = self.intel_kills_limit.begin_fetch(now);
        let tx = self.tx.clone();
        tracing::info!("[INTEL] system kills lookup spawned");
        runtime.spawn(async move {
            let result = fetch_system_kills(&ReqwestKillsTransport).await;
            tx.send(BackendMsg::IntelKillsFetched { generation, result });
        });
    }

    /// Fetch the public hourly counts while the trip risk panel is
    /// open. Same limits as the intel lookup: live mode only, one
    /// at a time, and never before the last answer expires.
    fn try_spawn_trip_activity(&mut self) {
        use crate::starmap::intel_fusion::ReqwestKillsTransport;
        if !std::mem::take(&mut self.state.trip_risk.wanted) {
            return;
        }
        let now = self.state.now_utc().timestamp();
        if !self
            .trip_activity_limit
            .may_fetch(self.state.demo, self.state.trip_risk.in_flight, now)
        {
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        self.state.trip_risk.in_flight = true;
        let generation = self.trip_activity_limit.begin_fetch(now);
        let tx = self.tx.clone();
        tracing::info!("[STARMAP] trip risk counts requested");
        runtime.spawn(async move {
            let result = crate::app::trip_risk::fetch_activity(&ReqwestKillsTransport, now).await;
            tx.send(BackendMsg::TripActivityFetched { generation, result });
        });
    }

    /// Reconcile the log-worker thread and clipboard poller for this
    /// frame. No file I/O and no DB lock in the daemon path on the UI
    /// thread: the worker owns the watcher, the UI only spawns/stops
    /// it and drains `BackendMsg::LogEvent`. Demo mode is a hard off:
    /// worker stopped and joined, handle dropped, suggestion cleared.
    fn sync_daemon_state(&mut self) {
        if self.state.demo {
            self.hotkeys = None;
            self.bound_shortcut = None;
            self.state.triage = Default::default();
            if self.log_worker.is_some() {
                tracing::info!("[DAEMON] log watcher stopped: demo mode");
                self.stop_log_worker();
            }
            self.clipboard = None;
            self.state.clipboard_suggestion = None;
            self.state.daemon_status =
                "Demo mode: log watcher and clipboard monitoring off.".to_string();
            return;
        }
        if !self.state.clipboard_opt_in {
            self.clipboard = None;
            if !self.state.triage.on_demand {
                self.state.clipboard_suggestion = None;
            }
        }
        // Committed directory: updated only on the Settings
        // edit-finished signal (lost_focus/Enter, persisted like the
        // SDE base URL), never per keystroke.
        if self.state.eve_logs_dir_persist_requested {
            let committed = self.state.eve_logs_dir.trim().to_string();
            let committed = if committed.is_empty() {
                crate::daemon::default_eve_logs_dir()
                    .to_string_lossy()
                    .into_owned()
            } else {
                committed
            };
            tracing::debug!("[DAEMON] committed EVE logs directory changed");
            self.committed_eve_logs_dir = Some(committed);
        } else if self.committed_eve_logs_dir.is_none() {
            self.committed_eve_logs_dir = Some(self.state.eve_logs_dir.trim().to_string());
        }
        let committed_dir = self.committed_eve_logs_dir.clone().unwrap_or_default();
        if should_run_log_watcher(false, self.state.daemon_logs_enabled)
            && !committed_dir.is_empty()
        {
            let need_start = match &self.log_worker {
                None => true,
                Some(worker) => worker.dir != committed_dir,
            };
            if need_start {
                self.stop_log_worker();
                self.spawn_log_worker(&committed_dir);
            }
        } else if self.log_worker.is_some() {
            tracing::info!("[DAEMON] log watcher stopped: disabled in Settings");
            self.stop_log_worker();
            self.state.daemon_status = "Log watcher off.".to_string();
        }
        self.state.scope_local_pilots();
        let mut invoked = false;
        if let Some(keys) = &mut self.hotkeys {
            for action in keys.poll_pressed() {
                match action {
                    HotkeyAction::ClipboardTriage => invoked = true,
                    HotkeyAction::ToggleHudLayout => self.state.hud.toggle_layout_mode(),
                    HotkeyAction::PanicMute => self.state.audio.panic_mute(),
                    HotkeyAction::ActivateClients(pids) => {
                        if let [pid] = pids.as_slice() {
                            crate::multibox::activate(&self.state.multibox, *pid);
                        }
                    }
                    HotkeyAction::CycleClient { previous } => {
                        crate::multibox::cycle(&self.state.multibox, previous)
                    }
                }
            }
        }
        let due = self.state.clipboard_opt_in
            && self
                .last_clipboard_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
        if invoked || due {
            self.last_clipboard_poll = Some(Instant::now());
            let source = if invoked {
                TriggerSource::OnDemandHotkey
            } else {
                TriggerSource::PassivePoll
            };
            if self.fitting_types.is_none() {
                tracing::debug!("[DAEMON] loading bundled fitting types for clipboard");
                self.fitting_types = fitting_types_load(FittingTypes::load_bundled());
            }
            if let Some(types) = self.fitting_types.as_deref() {
                let handle = &mut self.clipboard;
                self.state
                    .triage_clipboard(source, &self.resolver, types, || {
                        if handle.is_none() {
                            *handle = arboard::Clipboard::new().ok();
                        }
                        handle.as_mut()?.get_text().ok()
                    });
            }
            if !self.state.clipboard_opt_in {
                self.clipboard = None;
            }
        }
    }

    fn sync_shortcuts(&mut self) {
        let selection = (
            self.state.clipboard_shortcut,
            self.state.hud.enable_layout_shortcut,
            self.state.audio.settings.enabled,
        );
        let clients = crate::multibox::Bindings::for_dock(&self.state.multibox, self.state.demo);
        if self.bound_shortcut == Some(selection) && clients == self.client_bindings {
            return;
        }
        self.client_bindings = clients;
        // Replacing the native registry drains its event queue. Honor a
        // pending mute without replaying shortcuts for the old client list.
        if let Some(mut keys) = self.hotkeys.take() {
            if !self.state.demo && keys.poll_pressed().contains(&HotkeyAction::PanicMute) {
                self.state.audio.panic_mute();
            }
        }
        self.bound_shortcut = Some(selection);
        self.state.shortcut_unavailable = false;
        self.state.hud.layout_shortcut_unavailable = false;
        self.state.audio.shortcut_unavailable = false;
        self.state.multibox.shortcuts_unavailable = false;
        if !cfg!(target_os = "macos") || self.state.demo || super::tray::runtime_headless() {
            return;
        }
        let (clipboard, layout, audio) = (selection.0.chord(), selection.1, selection.2);
        if clipboard.is_none()
            && !layout
            && !audio
            && self.client_bindings.actions().next().is_none()
        {
            return;
        }
        // Keep independently registered actions available if one conflicts.
        let mut keys = platform_backend(false).ok().map(HotkeyRegistry::new);
        let mut bind = |chord, action| keys.as_mut().is_some_and(|k| k.bind(chord, action).is_ok());
        let clip_bound = clipboard.is_some_and(|c| bind(c, HotkeyAction::ClipboardTriage));
        let hud_bound = layout && bind(HotkeyChord::hud_layout(), HotkeyAction::ToggleHudLayout);
        let mute_bound = audio && bind(HotkeyChord::panic_mute(), HotkeyAction::PanicMute);
        self.state.audio.shortcut_unavailable = audio && !mute_bound;
        let mut client_bound = false;
        for (chord, action) in self.client_bindings.actions() {
            if bind(chord, action) {
                client_bound = true;
            } else {
                self.state.multibox.shortcuts_unavailable = true;
            }
        }
        self.state.shortcut_unavailable = clipboard.is_some() && !clip_bound;
        self.state.hud.layout_shortcut_unavailable = layout && !hud_bound;
        if self.state.shortcut_unavailable
            || self.state.hud.layout_shortcut_unavailable
            || self.state.audio.shortcut_unavailable
            || self.state.multibox.shortcuts_unavailable
        {
            tracing::warn!("[DAEMON] one or more global shortcuts unavailable");
        }
        if clip_bound || hud_bound || mute_bound || client_bound {
            self.hotkeys = keys;
        }
    }

    /// Load the active character's skill plans into state
    /// (skill-plans design section 11.1). One helper, four call
    /// points: startup, the `last_active_id` change block, demo
    /// entry/exit, and after every drained plan action. Plans are
    /// never part of the refresh persist block and no ESI landing
    /// writes them: what this loads is storage-confirmed truth
    /// (live) or the demo applier's vec (demo), nothing else.
    fn load_skill_plans_into_state(&mut self) {
        let Some(active_id) = self.state.active_character_id else {
            self.state.skill_plans = LoadState::Empty;
            self.state.skill_plans_owner = None;
            return;
        };
        match decide_skill_plan_route(self.state.demo, self.backends.is_some()) {
            SkillPlanRoute::DemoMemory => {
                let plans = self
                    .state
                    .demo_skill_plans
                    .get(&active_id)
                    .cloned()
                    .unwrap_or_default();
                self.set_loaded_skill_plans(active_id, plans);
            }
            SkillPlanRoute::LiveDatabase => {
                let result = match self.backends.as_ref().map(|b| b.db.lock()) {
                    Some(Ok(conn)) => {
                        repositories::list_skill_plans(&conn, active_id).map_err(|e| e.to_string())
                    }
                    _ => Err("database lock unavailable".to_string()),
                };
                match result {
                    Ok(plans) => self.set_loaded_skill_plans(active_id, plans),
                    Err(error) => {
                        // The error is an AppError display string,
                        // never user text (design section 10). The
                        // view renders its own fixed words for this
                        // key; it never sees the storage error.
                        tracing::warn!("[PLANS] plans load failed error={}", error);
                        self.state.skill_plans =
                            LoadState::Error("skill_plans_unavailable".to_string());
                        self.state.skill_plans_owner = Some(active_id);
                    }
                }
            }
            SkillPlanRoute::Unavailable => {
                // Backend-less shell (tests): emptiness, not error,
                // is that mode's honest state (section 11.1).
                tracing::debug!("[PLANS] plans load skipped reason=unavailable");
                self.state.skill_plans = LoadState::Empty;
                self.state.skill_plans_owner = Some(active_id);
            }
        }
    }

    /// Install a freshly loaded plan list: owner stamped, a
    /// selection the list no longer contains dropped, counts
    /// logged (counts only, never a pilot number).
    fn set_loaded_skill_plans(&mut self, active_id: i64, plans: Vec<SkillPlan>) {
        let entries: usize = plans.iter().map(|p| p.entries.len()).sum();
        tracing::info!(
            "[PLANS] plans loaded plans={} entries={}",
            plans.len(),
            entries
        );
        if let Some(selected) = self.state.selected_skill_plan_id {
            if !plans.iter().any(|p| p.plan_id == selected) {
                self.state.selected_skill_plan_id = None;
            }
        }
        self.state.skill_plans = LoadState::Ready(plans);
        self.state.skill_plans_owner = Some(active_id);
    }

    /// Drain one stamped skill-plan action (design section 11.2):
    /// identity guard, route, apply synchronously (one live
    /// `db.lock()`, or the connection-free demo applier), then
    /// reload so state always shows confirmed data. A failure
    /// leaves `skill_plans` exactly as it was — no reload — so the
    /// screen keeps showing the last confirmed truth, and the
    /// failure reaches the user through the status line, never
    /// only the log.
    fn drain_skill_plan_action(&mut self, action: SkillPlanAction) {
        let (character_id, stamped_plan_id) = match &action {
            SkillPlanAction::Create { character_id, .. } => (*character_id, 0),
            SkillPlanAction::UpdateText {
                character_id,
                plan_id,
                ..
            }
            | SkillPlanAction::DeletePlan {
                character_id,
                plan_id,
            }
            | SkillPlanAction::ReplaceEntries {
                character_id,
                plan_id,
                ..
            } => (*character_id, *plan_id),
        };
        // 1. Identity guard: the user who clicked must still be
        // looking at that character (the fittings landing rule at
        // local scale). No status change on a drop.
        let is_active = self.state.active_character_id == Some(character_id);
        let is_known = self
            .state
            .characters
            .iter()
            .any(|c| c.character_id == character_id);
        if !is_active || !is_known {
            tracing::warn!(
                "[PLANS] action dropped character_id={} reason=not_active",
                character_id
            );
            return;
        }
        // 2+3. Route and apply. No async, no spawn.
        let route = decide_skill_plan_route(self.state.demo, self.backends.is_some());
        let now = chrono::Utc::now().to_rfc3339();
        let (route_label, outcome) = match route {
            SkillPlanRoute::Unavailable => {
                tracing::warn!(
                    "[PLANS] action dropped character_id={} reason=unavailable",
                    character_id
                );
                self.state.status_message =
                    "Skill plan could not be saved. Nothing was changed.".to_string();
                return;
            }
            SkillPlanRoute::DemoMemory => {
                let mut plans = self
                    .state
                    .demo_skill_plans
                    .get(&character_id)
                    .cloned()
                    .unwrap_or_default();
                let outcome =
                    apply_demo_action(&mut plans, &mut self.state.demo_next_plan_id, &action, &now);
                match outcome {
                    DemoApplyOutcome::Created(plan_id) => {
                        self.state.demo_skill_plans.insert(character_id, plans);
                        ("demo", SkillPlanApplyOutcome::Created(plan_id))
                    }
                    DemoApplyOutcome::Applied => {
                        self.state.demo_skill_plans.insert(character_id, plans);
                        ("demo", SkillPlanApplyOutcome::Applied)
                    }
                    DemoApplyOutcome::NotFound => ("demo", SkillPlanApplyOutcome::NotFound),
                    DemoApplyOutcome::Invalid(_) => {
                        // The view validates before stamping, so this
                        // is defense in depth; the carried editor
                        // string is never logged (section 10).
                        tracing::warn!(
                            "[PLANS] action dropped character_id={} reason=invalid",
                            character_id
                        );
                        self.state.status_message =
                            "Skill plan could not be saved. Nothing was changed.".to_string();
                        return;
                    }
                }
            }
            SkillPlanRoute::LiveDatabase => {
                // The lock guard drops at the end of this block, so
                // the reload below can lock again.
                let result: Result<SkillPlanApplyOutcome, String> = {
                    match self.backends.as_ref().map(|b| b.db.lock()) {
                        Some(Ok(conn)) => match &action {
                            SkillPlanAction::Create {
                                name, description, ..
                            } => repositories::create_skill_plan(
                                &conn,
                                character_id,
                                name,
                                description,
                                &now,
                            )
                            .map(SkillPlanApplyOutcome::Created)
                            .map_err(|e| e.to_string()),
                            SkillPlanAction::UpdateText {
                                plan_id,
                                name,
                                description,
                                ..
                            } => repositories::update_skill_plan_text(
                                &conn,
                                character_id,
                                *plan_id,
                                name,
                                description,
                                &now,
                            )
                            .map(bool_outcome)
                            .map_err(|e| e.to_string()),
                            SkillPlanAction::DeletePlan { plan_id, .. } => {
                                repositories::delete_skill_plan(&conn, character_id, *plan_id)
                                    .map(bool_outcome)
                                    .map_err(|e| e.to_string())
                            }
                            SkillPlanAction::ReplaceEntries {
                                plan_id, entries, ..
                            } => repositories::replace_skill_plan_entries(
                                &conn,
                                character_id,
                                *plan_id,
                                entries,
                                &now,
                            )
                            .map(bool_outcome)
                            .map_err(|e| e.to_string()),
                        },
                        _ => Err("database lock unavailable".to_string()),
                    }
                };
                match result {
                    Ok(outcome) => ("live", outcome),
                    Err(error) => {
                        tracing::warn!(
                            "[PLANS] action failed character_id={} error={}",
                            character_id,
                            error
                        );
                        self.state.status_message =
                            "Skill plan could not be saved. Nothing was changed.".to_string();
                        return;
                    }
                }
            }
        };
        // 4. Reload and report.
        match outcome {
            SkillPlanApplyOutcome::Created(plan_id) => {
                self.load_skill_plans_into_state();
                // Only storage (or the demo counter) knows the new
                // id, so selection is set here (section 8.3).
                self.state.selected_skill_plan_id = Some(plan_id);
                self.state.skill_plan_picker_open = false;
                self.state.status_message = skill_plan_success_status(&action).to_string();
                tracing::info!(
                    "[PLANS] action applied route={} character_id={} plan_id={} plans={}",
                    route_label,
                    character_id,
                    plan_id,
                    self.loaded_skill_plan_count()
                );
            }
            SkillPlanApplyOutcome::Applied => {
                self.load_skill_plans_into_state();
                self.state.status_message = skill_plan_success_status(&action).to_string();
                tracing::info!(
                    "[PLANS] action applied route={} character_id={} plan_id={} plans={}",
                    route_label,
                    character_id,
                    stamped_plan_id,
                    self.loaded_skill_plan_count()
                );
            }
            SkillPlanApplyOutcome::NotFound => {
                // State disagreed with storage; storage wins.
                tracing::warn!(
                    "[PLANS] action dropped character_id={} reason=not_found",
                    character_id
                );
                self.state.status_message =
                    "That skill plan is no longer there. Nothing was changed.".to_string();
                self.load_skill_plans_into_state();
            }
        }
    }

    fn loaded_skill_plan_count(&self) -> usize {
        self.state
            .skill_plans
            .as_ready()
            .map(|plans| plans.len())
            .unwrap_or(0)
    }

    /// Shared lookup outcome (design sections 6.1/8.3): one candidate
    /// selects immediately, several become clickable candidates, none
    /// shows the fixed not-found line. Never writes `state.market`.
    fn apply_market_lookup_candidates(&mut self, candidates: Vec<UniverseName>) {
        match candidates.as_slice() {
            [] => {
                tracing::debug!("[MARKET] item-name lookup found no match");
                self.state.market_candidates.clear();
                self.state.market_lookup_message = Some(MARKET_LOOKUP_NOT_FOUND.to_string());
            }
            [only] => {
                let (id, name) = (only.id, only.name.clone());
                tracing::debug!("[MARKET] item-name lookup selected one match");
                self.state.set_market_selection(id, name);
            }
            _ => {
                tracing::debug!(
                    "[MARKET] item-name lookup offered {} candidates",
                    candidates.len()
                );
                self.state.market_candidates = candidates;
                self.state.market_lookup_message = None;
            }
        }
    }

    /// Drain queued image requests (portrait design section 5): one
    /// spawned task per requested `(kind, id)`, each keyed end to
    /// end, bounded app-wide by the service semaphore. Demo mode
    /// never spawns (zero network calls); missing backends or
    /// runtime mark the requests `Failed` so views render the
    /// failure placeholder, not a spinner.
    fn start_portrait_fetches(&mut self) {
        let requests = self.state.take_portrait_requests();
        if requests.is_empty() {
            return;
        }
        let backends_wired = self.backends.is_some() && self.runtime.is_some();
        match decide_portrait_start(self.state.demo, backends_wired) {
            Some(PortraitStartRefusal::Demo) => {
                tracing::debug!(
                    "[PORTRAIT] portrait fetches suppressed in demo mode count={}",
                    requests.len()
                );
            }
            Some(PortraitStartRefusal::BackendsMissing) => {
                tracing::warn!("[PORTRAIT] portrait fetches unavailable: live backends not wired");
                for (kind, id) in requests {
                    if clear_loading_if_unknown(&mut self.state, kind, id) {
                        self.state
                            .portraits
                            .insert((kind, id), PortraitState::Failed);
                    }
                }
            }
            None => {
                let service = self
                    .backends
                    .as_ref()
                    .expect("decide_portrait_start checked wiring")
                    .portraits
                    .clone();
                let runtime = self
                    .runtime
                    .as_ref()
                    .expect("decide_portrait_start checked wiring");
                for (kind, id) in requests {
                    // Re-check at drain time: a queued entity can stop being
                    // known before spawn (for example a character removal whose
                    // retain snapshot ran before resetting `character_details`,
                    // or a market selection change earlier in the same frame).
                    // Skip the fetch and clear any stale `Loading` state.
                    if !clear_loading_if_unknown(&mut self.state, kind, id) {
                        tracing::debug!(
                            "[PORTRAIT] image fetch skipped, no longer known kind={} id={}",
                            kind.as_str(),
                            id
                        );
                        continue;
                    }
                    tracing::info!(
                        "[PORTRAIT] image fetch started kind={} id={}",
                        kind.as_str(),
                        id
                    );
                    let service = service.clone();
                    let tx = self.tx.clone();
                    runtime.spawn(async move {
                        let size = match kind {
                            ImageKind::Character => PORTRAIT_SIZE,
                            ImageKind::Corporation | ImageKind::Alliance | ImageKind::Faction => {
                                LOGO_SIZE
                            }
                            ImageKind::Type => TYPE_ICON_SIZE,
                        };
                        let image = service.image(kind, id, size).await;
                        tx.send(BackendMsg::PortraitFetched { kind, id, image });
                    });
                }
            }
        }
    }

    /// On-demand mining ledger fetch (card #648): demo never spawns,
    /// no database lock is held across the await.
    fn start_mining_fetch(&mut self) {
        self.state.mining_fetch_requested = false;
        if self.state.demo {
            tracing::info!("[MINING] mining fetch skipped: demo mode (no network)");
            self.state.mining = LoadState::Empty;
            return;
        }
        let Some(character_id) = self.state.active_character_id else {
            tracing::debug!("[MINING] mining fetch skipped: no active character");
            self.state.mining = LoadState::Empty;
            return;
        };
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            tracing::warn!("[MINING] mining fetch skipped: live backends not wired");
            self.state.mining =
                LoadState::Error("Mining data unavailable: live backends not wired.".to_string());
            return;
        };
        self.state.mining_generation = self.state.mining_generation.wrapping_add(1);
        let generation = self.state.mining_generation;
        self.state.mining = LoadState::Loading;
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        tracing::info!(
            "[MINING] mining fetch started character_id={}",
            character_id
        );
        runtime.spawn(async move {
            let result = match endpoints::get_character_mining(&esi, character_id).await {
                Ok(entries) => Ok(entries),
                Err(e) => {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(
                        "[MINING] mining section failed needs_reauthorize={} error={}",
                        needs_reauthorize,
                        e
                    );
                    Err(SectionError {
                        message: "mining ledger request failed".to_string(),
                        needs_reauthorize,
                    })
                }
            };
            tx.send(BackendMsg::MiningFetched {
                generation,
                character_id,
                result,
            });
        });
    }

    /// On-demand market fetch (design section 8.2): its own path,
    /// separate from `start_refresh`, keyed by the stamped selection
    /// identity plus generation. In-memory only — no repository call.
    fn start_market_fetch(&mut self) {
        self.state.market_fetch_requested = false;
        if self.state.demo {
            if let (Some(bundle), Some(id)) =
                (self.demo_bundle.clone(), self.state.active_character_id)
            {
                tracing::debug!("[MARKET] demo market fetch re-applies fixture character");
                crate::demo::data::apply_character(&mut self.state, &bundle, id);
            } else {
                tracing::debug!(
                    "[MARKET] demo market fetch settled empty: no active demo character"
                );
                self.state.market = LoadState::Empty;
            }
            return;
        }
        let Some(type_id) = self.state.market_selected_type_id else {
            tracing::debug!("[MARKET] market fetch skipped: no item selected");
            return;
        };
        let selection = MarketSelection {
            type_id,
            type_name: self
                .state
                .market_selected_type_name
                .clone()
                .unwrap_or_else(|| "Unknown Item".to_string()),
            region_id: self.state.market_region_id,
            character_id: self.state.active_character_id,
        };
        if let Some(owner) = selection.character_id {
            let source = Source::Market {
                region: selection.region_id,
                type_id,
            };
            if self.state.coverage.pending(owner, source) {
                return;
            }
            self.schedule_read(owner, source);
        }
        self.state.market_generation = self.state.market_generation.wrapping_add(1);
        let generation = self.state.market_generation;
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            tracing::warn!("[MARKET] market fetch skipped: live backends not wired");
            self.state.market =
                LoadState::Error("Market data unavailable: live backends not wired.".to_string());
            return;
        };
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        tracing::info!("[MARKET] market fetch started item={}", selection.type_name);
        runtime.spawn(async move {
            // Three tolerant fetches (never `?`): each section degrades
            // alone. Public sections force needs_reauthorize=false —
            // they need no character and no scope; only the character
            // walk carries the real typed scope outcome.
            let (public_result, history_result, character_result) = tokio::join!(
                async {
                    if selection.character_id.is_some(){None}
                    else{Some(endpoints::get_regional_orders(&esi,selection.region_id,selection.type_id).await)}
                },
                endpoints::get_market_history(&esi, selection.region_id, selection.type_id),
                async {
                    match selection.character_id {
                        Some(id) => Some(endpoints::get_character_orders(&esi, id).await),
                        None => None,
                    }
                }
            );
            // SectionError messages render verbatim in the Market view,
            // so they are fixed wording here; full error detail stays in
            // the [MARKET] warn logs above (remote text can embed IDs).
            let public_orders = match public_result {
                Some(Ok((orders,truncated)))=>Ok(PublicOrdersData{orders,truncated}),
                _=>Err(SectionError{message:"No verified order book.".into(),needs_reauthorize:false}),
            };
            let history = match history_result {
                Ok(entries) => Ok(entries),
                Err(e) => {
                    tracing::warn!("[MARKET] market section failed section=history error={}", e);
                    Err(SectionError {
                        message: "price history request failed".to_string(),
                        needs_reauthorize: false,
                    })
                }
            };
            let character_orders = match character_result {
                None => Ok(CharacterOrdersData::default()),
                Some(Ok((orders, truncated))) => {
                    Ok(CharacterOrdersData { orders, truncated })
                }
                Some(Err(e)) => {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(
                        "[MARKET] market section failed section=character_orders needs_reauthorize={} error={}",
                        needs_reauthorize,
                        e
                    );
                    Err(SectionError {
                        message: "character orders request failed".to_string(),
                        needs_reauthorize,
                    })
                }
            };
            let data = MarketData {
                selection,
                public_orders,
                history,
                character_orders,
            };
            tracing::info!(
                "[MARKET] market fetch ready public_orders={} public_truncated={} history_days={} character_orders={} character_truncated={}",
                data.public_orders.as_ref().map_or(0, |d| d.orders.len()),
                data.public_orders
                    .as_ref()
                    .is_ok_and(|d| d.truncated),
                data.history.as_ref().map_or(0, Vec::len),
                data.character_orders.as_ref().map_or(0, |d| d.orders.len()),
                data.character_orders
                    .as_ref()
                    .is_ok_and(|d| d.truncated)
            );
            tx.send(BackendMsg::MarketFetched {
                generation,
                data: Box::new(data),
            });
        });
    }

    /// Install one colony detail result only on a full identity
    /// match (PI design section 7.3). A matching result that lands
    /// while the bundle is not Ready (a refresh error raced it)
    /// drops the same way; the next refresh re-queues per 7.2.
    fn apply_planetary_detail_result(
        &mut self,
        generation: u64,
        selection: PlanetSelection,
        result: SectionResult<PlanetColonyDetail>,
    ) {
        if !planetary_result_matches(&self.state, generation, &selection) {
            tracing::warn!("[PI] dropping colony detail result for a superseded selection");
            return;
        }
        self.note_colony_observed(selection, result.is_ok());
        match &result {
            Ok(detail) => tracing::info!(
                "[PI] colony detail applied character_id={} pins={} links={} routes={}",
                selection.character_id,
                detail.pins.len(),
                detail.links.len(),
                detail.routes.len()
            ),
            Err(e) => tracing::info!(
                "[PI] colony detail error applied character_id={} needs_reauthorize={}",
                selection.character_id,
                e.needs_reauthorize
            ),
        }
        match &mut self.state.planetary {
            LoadState::Ready(bundle) => {
                bundle.detail = Some(SelectedColonyDetail { selection, result });
            }
            _ => {
                tracing::warn!("[PI] dropping colony detail result for a superseded selection");
                return;
            }
        }
        self.schedule_name_resolution();
    }

    /// On-demand colony detail fetch (PI design section 7.3): its
    /// own spawn on selection change, keyed by character + planet +
    /// generation. In-memory only — no repository call. Demo answers
    /// from the bundle's per-colony details with zero network and
    /// never changes the demo selection itself.
    fn start_planetary_detail_fetch(&mut self) {
        self.state.planetary_detail_fetch_requested = false;
        let (Some(character_id), Some(planet_id)) = (
            self.state.active_character_id,
            self.state.planetary_selected_planet_id,
        ) else {
            tracing::debug!("[PI] colony detail fetch skipped: no character or colony selected");
            return;
        };
        let selection = PlanetSelection {
            character_id,
            planet_id,
        };
        self.state.planetary_generation = self.state.planetary_generation.wrapping_add(1);
        let generation = self.state.planetary_generation;
        if self.state.demo {
            let detail = self
                .demo_bundle
                .as_ref()
                .and_then(|bundle| bundle.character_data(character_id))
                .and_then(|per| per.planets.as_ref())
                .and_then(|planets| planets.details.get(&planet_id))
                .cloned();
            tracing::debug!(
                "[PI] demo colony detail answered from bundle hit={}",
                detail.is_some()
            );
            let result = detail.ok_or_else(|| SectionError {
                message: "colony detail request failed".to_string(),
                needs_reauthorize: false,
            });
            self.apply_planetary_detail_result(generation, selection, result);
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            // A detail failure must never blank the colonies list:
            // install the stamped fixed Err through the same match
            // check instead of a whole-view LoadState::Error.
            tracing::warn!("[PI] colony detail fetch skipped: live backends not wired");
            self.apply_planetary_detail_result(
                generation,
                selection,
                Err(SectionError {
                    message: "colony detail request failed".to_string(),
                    needs_reauthorize: false,
                }),
            );
            return;
        };
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        tracing::info!(
            "[PI] colony detail fetch started character_id={} planet_id={}",
            character_id,
            planet_id
        );
        runtime.spawn(async move {
            // The fixed wording is the only detail failure string
            // that can reach the screen; the full error stays in
            // this [PI] warn line.
            let result = endpoints::get_character_planet(&esi, character_id, planet_id)
                .await
                .map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!("[PI] planetary section failed character_id={} section=colony detail needs_reauthorize={} error={}", character_id, needs_reauthorize, e);
                    SectionError {
                        message: "colony detail request failed".to_string(),
                        needs_reauthorize,
                    }
                });
            tx.send(BackendMsg::PlanetaryDetailFetched {
                generation,
                selection,
                result,
            });
        });
    }

    /// Exact-name item lookup (design section 8.3). Demo answers
    /// synchronously from quick-pick labels with zero network; live
    /// reuses the existing public `resolve_ids` (no new POST site),
    /// filtered to inventory types.
    fn start_market_lookup(&mut self, query: String) {
        if self.state.demo {
            let candidates: Vec<UniverseName> =
                ui::market::quick_pick_types(&self.state, &self.resolver)
                    .into_iter()
                    .filter(|(_, label)| label.to_lowercase() == query.trim().to_lowercase())
                    .map(|(id, name)| UniverseName {
                        id,
                        name,
                        category: "inventory_type".to_string(),
                    })
                    .collect();
            tracing::debug!(
                "[DEMO] demo item-name lookup matched {} bundled types",
                candidates.len()
            );
            self.apply_market_lookup_candidates(candidates);
            return;
        }
        let generation = self.state.market_lookup_generation;
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            tracing::warn!("[MARKET] item-name lookup skipped: live backends not wired");
            self.state.market_lookup_message = Some(MARKET_LOOKUP_FAILED.to_string());
            return;
        };
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        tracing::debug!("[MARKET] item-name lookup started");
        runtime.spawn(async move {
            let result = endpoints::resolve_ids(&esi, std::slice::from_ref(&query))
                .await
                .map(|names| {
                    let mut types: Vec<UniverseName> = names
                        .into_iter()
                        .filter(|n| n.category == "inventory_type" && n.id > 0)
                        .collect();
                    types.sort_by(|a, b| {
                        a.name
                            .to_lowercase()
                            .cmp(&b.name.to_lowercase())
                            .then_with(|| a.name.cmp(&b.name))
                            .then(a.id.cmp(&b.id))
                    });
                    types
                })
                .map_err(|e| e.to_string());
            tx.send(BackendMsg::MarketLookupDone {
                generation,
                query,
                result,
            });
        });
    }

    /// Spawn the public campaigns fetch (#650) when
    /// due: live mode only, single flight, first load or
    /// stale refresh under the failure backoff. The
    /// three public GETs carry no character data; any
    /// failure keeps the prior snapshot rendering.
    fn maybe_spawn_campaigns_fetch(&mut self) {
        // First load, or refresh once stale — always
        // under the failure backoff, so a persistent
        // 5xx/420 can never turn this drain into a retry
        // loop; the prior snapshot keeps rendering.
        let now = self.state.now_utc().timestamp();
        if self.state.demo
            || (self.state.characters.is_empty()
                && (self.state.view == View::Dashboard || self.state.session.open))
            || self.campaigns_fetch_in_flight
            || !crate::campaigns::campaigns_fetch_due(
                self.state
                    .campaigns
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.fetched_at_unix),
                self.state.campaigns.failed_at_unix,
                now,
            )
        {
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            return;
        };
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        self.campaigns_fetch_in_flight = true;
        tracing::info!("[CAMPAIGNS] fetch started");
        runtime.spawn(async move {
            let result = async {
                let fw_systems = crate::esi::endpoints::get_fw_systems(&esi)
                    .await
                    .map_err(|e| e.to_string())?;
                let fw_stats = crate::esi::endpoints::get_fw_stats(&esi)
                    .await
                    .map_err(|e| e.to_string())?;
                let sov_campaigns = crate::esi::endpoints::get_sov_campaigns(&esi)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(crate::campaigns::CampaignSnapshot {
                    fw_systems,
                    fw_stats,
                    sov_campaigns,
                    fetched_at_unix: chrono::Utc::now().timestamp(),
                })
            }
            .await;
            tx.send(BackendMsg::CampaignsFetched { result });
        });
    }
    /// Spawn one corporation workspace round (card #649).
    /// Step A snapshots the authority fence under a short lock,
    /// Step B fetches ONLY fetch-eligible panels lock-free (an
    /// ungranted panel issues zero network calls), and each
    /// result lands through a fresh short lock: publish on
    /// success, immediate revoke+purge on a 403, fenced cache
    /// fallback on any other failure. The DB mutex is never
    /// held across an await.
    fn start_corporation_fetch(&mut self) {
        match corp_fetch_gate(
            self.state.demo,
            self.corp_fetch_in_flight,
            self.state.active_character_id,
        ) {
            CorpFetchGate::Defer => {
                // Repair P2-1: keep the request flag SET while a
                // round is in flight; the CorpFetched landing
                // re-triggers this fetch for whatever context is
                // current then (e.g. after a character switch).
                tracing::debug!("[CORP] corporation fetch deferred (round in flight)");
                return;
            }
            CorpFetchGate::Drop => {
                self.state.corporation_fetch_requested = false;
                self.state.corp_access_check_requested.clear();
                tracing::debug!("[CORP] corporation fetch skipped (gate closed)");
                return;
            }
            CorpFetchGate::Spawn => {}
        }
        self.state.corporation_fetch_requested = false;
        let (Some(backends), Some(runtime), Some(character_id)) = (
            self.backends.as_ref(),
            self.runtime.as_ref(),
            self.state.active_character_id,
        ) else {
            tracing::warn!("[CORP] corporation fetch skipped: no backend/character");
            return;
        };
        let corporation_id = self
            .state
            .active_character()
            .map(|character| character.corporation_id)
            .filter(|id| *id > 0);
        let generation = self.state.corporation_generation;
        // All lease/clock math in the round uses the state's
        // clock (demo-anchor deterministic; live = wall UTC).
        let now = self.state.now_utc().timestamp();
        // Explicit Check access probes ride this round: a
        // Denied capability listed here is probed once even
        // though ordinary fetches never retry a denial.
        let access_checks: HashSet<CorpCapability> =
            self.state.corp_access_check_requested.drain(..).collect();
        let esi = backends.esi.clone();
        let db = backends.db.clone();
        let tx = self.tx.clone();
        self.corp_fetch_in_flight = true;
        tracing::info!(
            "[CORP] corporation fetch started character_id={} generation={}",
            character_id,
            generation
        );
        runtime.spawn(async move {
            // Step A: short lock — authority snapshot, then drop.
            let snapshot = {
                let conn = match db.lock() {
                    Ok(conn) => conn,
                    Err(_) => {
                        tracing::warn!("[CORP] database lock poisoned before snapshot");
                        tx.send(BackendMsg::CorpFetched {
                            generation,
                            character_id,
                            data: Box::new(CorpWorkspaceData {
                                character_id,
                                panels: CorpCapability::ALL
                                    .into_iter()
                                    .map(|capability| CorpPanelState {
                                        capability,
                                        access: AccessDecision::LeaseExpired,
                                        payload: None,
                                        fetched_at: 0,
                                        from_cache: false,
                                        error: Some("Local database unavailable.".to_string()),
                                    })
                                    .collect(),
                                skyhooks: Vec::new(),
                            }),
                        });
                        return;
                    }
                };
                corp_authority::load_snapshot(&conn, character_id, corporation_id).unwrap_or_else(
                    |_| corp_authority::AuthoritySnapshot {
                        character_id,
                        grant_generation: 0,
                        granted_scopes: HashSet::new(),
                        corporation_id,
                        revoked: HashSet::new(),
                    },
                )
            };
            let mut panels: Vec<CorpPanelState> = Vec::with_capacity(10);
            for capability in CorpCapability::ALL {
                // Fenced cache row for the decision and fallback.
                let cached_row = {
                    let conn = db.lock().ok();
                    conn.as_ref().and_then(|conn| {
                        repositories::get_corp_cache(
                            conn,
                            snapshot.character_id,
                            snapshot.grant_generation,
                            capability.storage_key(),
                        )
                        .ok()
                        .flatten()
                    })
                };
                let decision = corp_authority::evaluate_access(
                    &snapshot,
                    capability,
                    cached_row.as_ref(),
                    now,
                );
                // An explicit Check access probe (once-per-hour
                // guard lives in the view/state) may revalidate
                // a Denied capability once; every other locked
                // panel still issues NO request.
                let is_access_probe =
                    decision == AccessDecision::Denied && access_checks.contains(&capability);
                if !decision.may_fetch() && !is_access_probe {
                    // Locked panels render their own empty state
                    // and issue NO request (zero alt-token use).
                    panels.push(CorpPanelState::locked(capability, decision));
                    continue;
                }
                if is_access_probe {
                    tracing::info!(
                        "[CORP] check-access probe capability={}",
                        capability.storage_key()
                    );
                }
                // Step B: lock-free fetch for this one panel.
                match fetch_corp_capability(&esi, character_id, corporation_id, capability).await {
                    Ok(payload) => {
                        // Step C: short-lock publish. A failed
                        // write is a failed refresh, not a lease.
                        // A successful Check access probe clears
                        // the recorded denial in the same lock.
                        let published = {
                            let conn = db.lock().ok();
                            conn.as_ref()
                                .and_then(|conn| {
                                    let published = corp_authority::publish_payload(
                                        conn, &snapshot, &payload, now,
                                    )
                                    .ok()?;
                                    if published && is_access_probe {
                                        let _ = corp_authority::clear_denial(
                                            conn, &snapshot, capability,
                                        );
                                    }
                                    Some(published)
                                })
                                .unwrap_or(false)
                        };
                        if published {
                            panels.push(CorpPanelState {
                                capability,
                                access: AccessDecision::Allowed {
                                    lease_expires_at: corp_authority::lease_expires_at(now),
                                },
                                payload: Some(payload),
                                fetched_at: now,
                                from_cache: false,
                                error: None,
                            });
                        } else {
                            panels.push(CorpPanelState {
                                capability,
                                access: decision,
                                payload: None,
                                fetched_at: 0,
                                from_cache: false,
                                error: Some(
                                    "Local storage write failed; data not retained.".to_string(),
                                ),
                            });
                        }
                    }
                    Err(error) if corp_authority::is_refresh_rejected(&error) => {
                        // Authentication lapse (spec section 5.3
                        // 401 rule): hide the rows, purge NOTHING,
                        // record NO revocation. Only a fresh
                        // sign-in recovers the panel.
                        tracing::warn!(
                            "[CORP] authorization expired capability={}",
                            capability.storage_key()
                        );
                        panels.push(CorpPanelState::locked(
                            capability,
                            AccessDecision::AuthorizationExpired,
                        ));
                    }
                    Err(error) if corp_authority::is_capability_denial(&error) => {
                        // Immediate revocation for this exact
                        // (capability, generation); no retry loop.
                        tracing::warn!(
                            "[CORP] capability denied capability={}",
                            capability.storage_key()
                        );
                        let conn = db.lock().ok();
                        if let Some(conn) = conn.as_ref() {
                            let _ = corp_authority::record_denial(conn, &snapshot, capability, now);
                        }
                        panels.push(CorpPanelState::locked(capability, AccessDecision::Denied));
                    }
                    Err(error) => {
                        tracing::warn!(
                            "[CORP] corporation panel fetch failed capability={} error={}",
                            capability.storage_key(),
                            error
                        );
                        // Offline fallback: the fenced cache is
                        // served only inside its lease.
                        let cached = {
                            let conn = db.lock().ok();
                            conn.as_ref().and_then(|conn| {
                                corp_authority::read_cached_payload(
                                    conn, &snapshot, capability, now,
                                )
                                .ok()
                                .flatten()
                            })
                        };
                        match cached {
                            Some((payload, fetched_at, validated_at)) => {
                                panels.push(CorpPanelState {
                                    capability,
                                    access: AccessDecision::Allowed {
                                        lease_expires_at: corp_authority::lease_expires_at(
                                            validated_at,
                                        ),
                                    },
                                    payload: Some(payload),
                                    fetched_at,
                                    from_cache: true,
                                    error: Some(format!(
                                        "Refresh failed; showing stored data. ({error})"
                                    )),
                                });
                            }
                            None => {
                                panels.push(CorpPanelState {
                                    capability,
                                    access: AccessDecision::LeaseExpired,
                                    payload: None,
                                    fetched_at: 0,
                                    from_cache: false,
                                    error: Some(error.to_string()),
                                });
                            }
                        }
                    }
                }
            }
            tx.send(BackendMsg::CorpFetched {
                generation,
                character_id,
                data: Box::new(CorpWorkspaceData {
                    character_id,
                    panels,
                    // No live sovereignty source yet: Skyhook
                    // observations arrive only with one (demo
                    // seeds its own); never fabricate them from
                    // the structures list.
                    skyhooks: Vec::new(),
                }),
            });
        });
    }

    fn start_refresh(&mut self) {
        if self.state.demo {
            if let (Some(bundle), Some(id)) =
                (self.demo_bundle.clone(), self.state.active_character_id)
            {
                crate::demo::data::apply_character(&mut self.state, &bundle, id);
            }
            return;
        }
        if let Some(owner) = self.state.active_character_id {
            for source in [Source::Skills, Source::Assets, Source::Jobs] {
                self.schedule_read(owner, source);
            }
        }
        let (Some(backends), Some(runtime), Some(id)) = (
            self.backends.as_ref(),
            self.runtime.as_ref(),
            self.state.active_character_id,
        ) else {
            tracing::warn!("[ESI] refresh skipped: no backend/character");
            return;
        };
        let generation = {
            let entry = self.refresh_generation.entry(id).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let esi = backends.esi.clone();
        let db = backends.db.clone();
        let tx = self.tx.clone();
        let Some(grant) = db
            .lock()
            .ok()
            .and_then(|conn| repositories::corp_grant_generation(&conn, id).ok())
        else {
            tracing::warn!("[ESI] unable to check refresh permissions");
            return;
        };
        tracing::info!("[ESI] character refresh started");
        runtime.spawn(async move {
            let result = async {
                let info = endpoints::get_character(&esi, id).await?;
                let queue = endpoints::get_skill_queue(&esi, id).await.inspect_err(|err| {
                    // Queue access is distinct from read_skills. On explicit
                    // refusal remove the cached deadlines even if the rest of
                    // this refresh never completes.
                    if session::denied(err) {
                        if let Ok(conn) = db.lock() {
                            match super::deadlines::queue_refused(&conn, id, grant) {
                                Ok(false) => return,
                                Err(_) => tracing::warn!("[UI] could not clear refused queue"),
                                Ok(true) => {}
                            }
                        }
                        tx.send(BackendMsg::QueueRefused { pilot: id, generation, grant });
                    }
                })?;
                let wallet = WalletData {
                    balance: endpoints::get_wallet_balance(&esi, id).await?,
                    journal: endpoints::get_wallet_journal(&esi, id).await?,
                    transactions: endpoints::get_wallet_transactions(&esi, id).await?,
                    loyalty: endpoints::get_loyalty_points(&esi, id)
                        .await
                        .unwrap_or_default(),
                };
                // Character details are seven tolerant sub-fetches (never
                // `?`): a section failure degrades only that section and
                // never fails the character/skills/wallet/assets refresh.
                // SectionError messages render verbatim in section
                // panels. Log only the section and permission status.
                let attributes = endpoints::get_attributes(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] attributes request failed");
                    SectionError {
                        message: "attributes request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let implants = endpoints::get_implants(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] implants request failed");
                    SectionError {
                        message: "implants request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let clones = endpoints::get_clones(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] clones request failed");
                    SectionError {
                        message: "clones request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let standings = endpoints::get_standings(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] standings request failed");
                    SectionError {
                        message: "standings request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let location = endpoints::get_location(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] location request failed");
                    SectionError {
                        message: "location request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let ship = endpoints::get_ship(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] ship request failed");
                    SectionError {
                        message: "ship request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let online = endpoints::get_online(&esi, id).await.map_err(|e| {
                    let needs_reauthorize = endpoints::needs_reauthorize(&e);
                    tracing::warn!(needs_reauthorize, "[CHAR] online request failed");
                    SectionError {
                        message: "online status request failed".to_string(),
                        needs_reauthorize,
                    }
                });
                let detail = CharacterDetailData {
                    attributes,
                    implants,
                    clones,
                    standings,
                    location,
                    ship,
                    online,
                };
                tracing::info!(
                    "[CHAR] character details ready implants={} clones={} standings={}",
                    detail.implants.as_ref().map_or(0, Vec::len),
                    detail
                        .clones
                        .as_ref()
                        .map_or(0, |c| c.jump_clones.len()),
                    detail.standings.as_ref().map_or(0, Vec::len)
                );
                let blueprints = endpoints::get_character_blueprints(&esi, id)
                    .await
                    .map(|(blueprints, truncated)| BlueprintsData {
                        blueprints,
                        truncated,
                    })
                    .map_err(|e| {
                        let needs_reauthorize = endpoints::needs_reauthorize(&e);
                        tracing::warn!("[INDUSTRY] industry section failed character_id={} section=blueprints needs_reauthorize={} error={}", id, needs_reauthorize, e);
                        SectionError {
                            message: "blueprints request failed".to_string(),
                            needs_reauthorize,
                        }
                    });
                // PI design section 7.2): fixed wording on screen,
                // full error detail in the [PI] warn only. Colony
                // detail is never fetched here (no N+1 walk).
                let planetary_colonies = endpoints::get_character_planets(&esi, id)
                    .await
                    .map_err(|e| {
                        let needs_reauthorize = endpoints::needs_reauthorize(&e);
                        tracing::warn!("[PI] planetary section failed character_id={} section=colonies needs_reauthorize={} error={}", id, needs_reauthorize, e);
                        SectionError {
                            message: "colonies request failed".to_string(),
                            needs_reauthorize,
                        }
                    });
                if let Ok(colonies) = &planetary_colonies {
                    tracing::info!(
                        "[PI] colonies ready character_id={} colonies={}",
                        id,
                        colonies.len()
                    );
                }
                // Saved fittings are one tolerant sub-fetch (never
                // `?`, fittings design section 7.2): fixed wording
                // on screen, full error detail in the [FITTING]
                // warn only. In-memory only — nothing about
                // fittings is persisted in the persist block below.
                let fittings_list = endpoints::get_character_fittings(&esi, id)
                    .await
                    .map_err(|e| {
                        let needs_reauthorize = endpoints::needs_reauthorize(&e);
                        tracing::warn!("[FITTING] fittings section failed character_id={} section=fittings needs_reauthorize={} error={}", id, needs_reauthorize, e);
                        SectionError {
                            message: "fittings request failed".to_string(),
                            needs_reauthorize,
                        }
                    });
                if let Ok(fittings) = &fittings_list {
                    tracing::info!(
                        "[FITTING] fittings ready character_id={} fittings={} items={}",
                        id,
                        fittings.len(),
                        fittings
                            .iter()
                            .fold(0usize, |total, f| total.saturating_add(f.items.len()))
                    );
                }
                Ok::<_, crate::AppError>((
                    info,
                    queue,
                    wallet,
                    detail,
                    blueprints,
                    planetary_colonies,
                    fittings_list,
                ))
            }
            .await;
            match result {
                Ok((
                    info,
                    queue,
                    wallet,
                    detail,
                    blueprints,
                    planetary_colonies,
                    fittings_list,
                )) => {
                    // Persist the full refresh so the next launch renders
                    // cached skills/wallet offline (load_cached_state), unless
                    // the character was deleted while the refresh was in flight.
                    if let Ok(conn) = db.lock() {
                        if repositories::corp_grant_generation(&conn, id).ok() != Some(grant) {
                            tracing::debug!("[ESI] discarded refresh after access changed");
                            return;
                        }
                        let existing_active = match repositories::get_character(&conn, id) {
                            Ok(Some(row)) => Some(row.is_active),
                            Ok(None) => None,
                            Err(e) => {
                                tracing::warn!(
                                    "[DB] failed checking character existence before refresh persist character_id={} error={}",
                                    id,
                                    e
                                );
                                None
                            }
                        };
                        if let Some(is_active) = existing_active {
                            let _ = repositories::upsert_character(
                                &conn,
                                &CharacterRow {
                                    character_id: id,
                                    name: info.name.clone(),
                                    corporation_id: info.corporation_id,
                                    alliance_id: info.alliance_id,
                                    is_active,
                                },
                            );
                            let queue_rows: Vec<repositories::SkillQueueRow> = queue
                                .iter()
                                .map(|q| repositories::SkillQueueRow {
                                    character_id: id,
                                    queue_position: q.queue_position,
                                    skill_id: q.skill_id,
                                    finished_level: q.finished_level,
                                    start_date: q.start_date.clone(),
                                    finish_date: q.finish_date.clone(),
                                })
                                .collect();
                            if coverage::allow_queue(&conn,id){
                                let _=repositories::replace_skill_queue(&conn,id,&queue_rows);
                            }
                            let _ = repositories::set_wallet_balance(
                                &conn,
                                &repositories::WalletBalanceRow {
                                    character_id: id,
                                    balance: wallet.balance,
                                },
                            );
                            let journal_rows: Vec<repositories::WalletJournalRow> = wallet
                                .journal
                                .iter()
                                .map(|j| repositories::WalletJournalRow {
                                    id: j.id,
                                    character_id: id,
                                    amount: j.amount,
                                    balance: j.balance,
                                    date: j.date.clone(),
                                    description: j.description.clone(),
                                    ref_type: j.ref_type.clone(),
                                    first_party_id: j.first_party_id,
                                    second_party_id: j.second_party_id,
                                })
                                .collect();
                            let _ = repositories::upsert_journal(&conn, &journal_rows);
                            let transaction_rows: Vec<repositories::WalletTransactionRow> = wallet
                                .transactions
                                .iter()
                                .map(|t| repositories::WalletTransactionRow {
                                    transaction_id: t.transaction_id,
                                    character_id: id,
                                    journal_ref_id: t.journal_ref_id,
                                    date: t.date.clone(),
                                    type_id: t.type_id,
                                    quantity: t.quantity,
                                    unit_price: t.unit_price,
                                    is_buy: t.is_buy,
                                    is_personal: t.is_personal,
                                    client_id: t.client_id,
                                    location_id: t.location_id,
                                })
                                .collect();
                            let _ = repositories::upsert_transactions(&conn, &transaction_rows);
                            let loyalty_rows: Vec<repositories::LoyaltyRow> = wallet
                                .loyalty
                                .iter()
                                .map(|l| repositories::LoyaltyRow {
                                    character_id: id,
                                    corporation_id: l.corporation_id,
                                    loyalty_points: l.loyalty_points,
                                })
                                .collect();
                            let _ = repositories::replace_loyalty(&conn, id, &loyalty_rows);
                            tracing::info!(
                                "[DB] refresh persisted character_id={} queue={} journal={}",
                                id,
                                queue_rows.len(),
                                journal_rows.len()
                            );
                        } else {
                            tracing::info!(
                                "[DB] skipping refresh persistence for removed character_id={}",
                                id
                            );
                        }
                    }
                    tx.send(BackendMsg::Refreshed {
                        generation,
                        character_id: id,
                        info: Box::new(info),
                        queue,
                        wallet: Box::new(wallet),
                        detail: Box::new(detail),
                        blueprints,
                        planetary_colonies,
                        fittings_list,
                    });
                }
                Err(error) => {
                    tx.send(BackendMsg::RefreshFailed {
                        generation,
                        character_id: id,
                        permission_denied: session::denied(&error),
                        message: "Some character information is unavailable.".into(),
                    });
                }
            }
        });
    }

    fn start_login(&mut self) {
        self.login_with_scopes(None);
    }

    fn login_with_scopes(&mut self, scopes: Option<&str>) {
        if self.state.demo {
            // Demo mode is fully local: no browser flow and zero
            // verification (JWKS) network calls.
            tracing::warn!("[AUTH] sign-in ignored in demo mode");
            self.state.status_message =
                "Demo mode uses sample data; EVE sign-in is disabled.".to_string();
            return;
        }
        if self.state.auth.is_busy() {
            tracing::warn!("[AUTH] sign-in ignored; sign-in already in progress");
            self.state.status_message =
                "Sign-in already in progress; finish it in your browser first.".to_string();
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            self.state.status_message = "Sign-in unavailable: live backends not wired.".to_string();
            return;
        };
        // Fail before the browser, not after the callback: never let the
        // user complete an EVE consent flow whose token could not be
        // verified for a local wiring reason known beforehand.
        let Some(jwt_verifier) = backends.jwt_verifier.clone() else {
            tracing::warn!("[AUTH] sign-in blocked: token verification not wired");
            self.state.status_message =
                "Sign-in unavailable: token verification not wired.".to_string();
            return;
        };
        let request = match scopes.map_or_else(
            oauth::create_authorization_request,
            oauth::create_authorization_request_with_scopes,
        ) {
            Ok(r) => r,
            Err(e) => {
                self.state.auth = AuthState::Error;
                self.state.status_message = format!("Sign-in failed: {e}");
                return;
            }
        };
        let callback_server = CallbackServer::new();
        if let Err(e) = callback_server.start_sync(runtime.handle()) {
            self.state.auth = AuthState::Error;
            self.state.status_message = format!("Could not start sign-in callback listener: {e}");
            return;
        }
        tracing::info!("[AUTH] opening browser for EVE SSO (url not logged with state)");
        if let Err(e) = open::that(request.authorize_url.as_str()) {
            self.state.auth = AuthState::Error;
            self.state.status_message = format!("Could not open browser: {e}");
            return;
        }
        self.state.auth = AuthState::AwaitingCallback;
        let token_store = backends.token_store.clone();
        let db = backends.db.clone();
        let tx = self.tx.clone();
        self.auth_task = Some(runtime.spawn(async move {
            let outcome = async {
                let params = callback_server.wait_for_callback().await?;
                let code = params.into_result(&request.state)?;
                let tokens = oauth::exchange_code(&code, &request.pkce.verifier).await?;
                // Verify the signature before any claims field is read:
                // a rejection aborts via LoginFailed with nothing saved.
                let claims = jwt_verifier.verify(&tokens.access_token).await?;
                let character_id = claims
                    .character_id()
                    .ok_or(crate::AuthError::MalformedToken)?;
                let stored = StoredTokens::from_token_response(character_id, &tokens, &claims);
                token_store.save(&stored)?;
                let mut row = CharacterRow {
                    character_id,
                    name: if claims.name.is_empty() {
                        "Unknown Item".to_string()
                    } else {
                        claims.name.clone()
                    },
                    corporation_id: 0,
                    alliance_id: None,
                    is_active: true,
                };
                if let Ok(conn) = db.lock() {
                    if let Ok(Some(existing)) = repositories::get_character(&conn, character_id) {
                        row.corporation_id = existing.corporation_id;
                        row.alliance_id = existing.alliance_id;
                    }
                    let _ = repositories::set_token_meta(
                        &conn,
                        &TokenMetaRow {
                            character_id,
                            scopes: claims.scp.join(" "),
                            expires_at: claims.exp,
                        },
                    );
                    let _ = repositories::upsert_character(&conn, &row);
                    let _ = repositories::set_active_character(&conn, character_id);
                }
                Ok::<_, crate::AppError>(row)
            }
            .await;
            match outcome {
                Ok(row) => {
                    tx.send(BackendMsg::LoggedIn { row });
                }
                Err(e) => {
                    tx.send(BackendMsg::LoginFailed {
                        message: e.to_string(),
                    });
                }
            }
        }));
    }

    fn start_stepup_login(&mut self, request: StepUpRequest) {
        if self.state.demo {
            tracing::warn!(
                "[AUTH] step-up ignored in demo mode character_id={}",
                request.character_id
            );
            self.state.status_message =
                "Demo mode uses sample data; EVE sign-in is disabled.".to_string();
            return;
        }
        if self.state.auth.is_busy() {
            tracing::warn!(
                "[AUTH] step-up ignored; sign-in already in progress character_id={}",
                request.character_id
            );
            self.state.status_message =
                "Sign-in already in progress; finish it in your browser first.".to_string();
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            self.state.status_message =
                "Step-up sign-in unavailable: live backends not wired.".to_string();
            return;
        };
        if !self
            .state
            .characters
            .iter()
            .any(|c| c.character_id == request.character_id)
        {
            tracing::warn!(
                "[AUTH] step-up skipped for unknown character_id={}",
                request.character_id
            );
            self.state.status_message =
                "Step-up sign-in skipped: that character is no longer in Vardis.".to_string();
            return;
        }
        let granted: Vec<String> = match backends.db.lock() {
            Ok(conn) => match repositories::get_token_meta(&conn, request.character_id) {
                Ok(Some(meta)) => oauth::split_scopes(&meta.scopes),
                Ok(None) => {
                    tracing::debug!(
                        "[AUTH] step-up no token_meta row; treating granted scopes as empty character_id={}",
                        request.character_id
                    );
                    Vec::new()
                }
                Err(e) => {
                    tracing::warn!(
                        "[AUTH] step-up token_meta read failed character_id={} error={}",
                        request.character_id,
                        e
                    );
                    Vec::new()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "[AUTH] step-up token_meta lock failed character_id={} error={}",
                    request.character_id,
                    e
                );
                Vec::new()
            }
        };
        let missing = oauth::missing_scopes(&granted, &request.scopes);
        tracing::info!(
            "[AUTH] step-up pre-check character_id={} granted={} requested={} missing={}",
            request.character_id,
            granted.len(),
            request.scopes.join(" "),
            missing.len()
        );
        // Observed reality outranks stored metadata: if a section for
        // one of the requested scope groups already returned 403 this
        // session, token_meta claiming the grant is stale, and taking
        // the shortcut would loop the panel forever without ever
        // opening the browser the user just asked for.
        let observed_reauthorize = {
            let overlaps = |set: &[&str]| {
                request
                    .scopes
                    .iter()
                    .any(|scope| set.contains(&scope.as_str()))
            };
            (self
                .state
                .session
                .queue_denied
                .contains(&request.character_id)
                && overlaps(&[super::session::QUEUE_SCOPE]))
                || self
                    .state
                    .coverage
                    .recovering
                    .is_some_and(|(owner, _)| owner == request.character_id)
                || (overlaps(EveConfig::ASSETS_SCOPES) && self.state.assets_needs_reauthorize)
                || (overlaps(EveConfig::CHARACTER_DETAIL_SCOPES)
                    && matches!(&self.state.character_details, LoadState::Ready(d) if d.needs_detail_stepup()))
                || (overlaps(EveConfig::INDUSTRY_SCOPES)
                    && matches!(&self.state.industry, LoadState::Ready(d) if d.needs_industry_stepup()))
                || (overlaps(EveConfig::PLANETS_SCOPES)
                    && matches!(&self.state.planetary, LoadState::Ready(d) if d.needs_planetary_stepup()))
                || fittings_stepup_observed(&request.scopes, &self.state)
                || mining_stepup_observed(&request.scopes, &self.state)
                || fittings_write_stepup_observed(&request.scopes, &self.state)
                || waypoint_stepup_observed(&request.scopes, &self.state)
                || structures_stepup_observed(&request.scopes, &self.state)
                || (overlaps(EveConfig::MARKET_SCOPES)
                    && matches!(&self.state.market, LoadState::Ready(d) if matches!(&d.character_orders, Err(e) if e.needs_reauthorize)))
        };
        if missing.is_empty() && !observed_reauthorize {
            tracing::info!(
                "[AUTH] step-up skipped; scopes already granted character_id={}",
                request.character_id
            );
            // request_refresh sets its own generic status, so the specific
            // already-granted status must be set after it.
            self.state.request_refresh("stepup-already-granted");
            // The main refresh never touches market state, so queue the
            // market refetch too (mirror StepUpLoggedIn) or the Market
            // re-authorize panel can never clear via its own button when
            // token metadata already claims the scope.
            if self.state.market_selected_type_id.is_some() {
                tracing::debug!("[MARKET] market refetch queued after already-granted step-up");
                self.state.market_fetch_requested = true;
            }
            // PI design section 7.5: the shortcut must queue the
            // same refetch the Planets panel gates — the refresh
            // above covers the list, this queues the gated
            // planetary_detail_fetch_requested detail refetch.
            if self.state.planetary_selected_planet_id.is_some() {
                tracing::debug!("[PI] colony detail refetch queued after already-granted step-up");
                self.state.planetary_detail_fetch_requested = true;
            }
            if request
                .scopes
                .iter()
                .any(|s| EveConfig::MINING_SCOPES.contains(&s.as_str()))
            {
                tracing::debug!("[MINING] mining refetch queued after already-granted step-up");
                self.state.mining_fetch_requested = true;
            }
            // Fittings design section 7.3: no fittings flag here
            // either — the already-granted main refresh above
            // already refills the fittings list the panel gates.
            self.state.status_message =
                "That permission is already granted. Refreshing...".to_string();
            return;
        }
        // Fail before the browser (after the already-granted shortcut
        // above, which needs no step-up tail): never let the user
        // complete an EVE consent flow whose token could not be
        // verified for a local wiring reason known beforehand.
        let Some(jwt_verifier) = backends.jwt_verifier.clone() else {
            tracing::warn!(
                "[AUTH] step-up blocked: token verification not wired character_id={}",
                request.character_id
            );
            self.state.status_message =
                "Step-up sign-in unavailable: token verification not wired.".to_string();
            return;
        };
        let union = oauth::union_scopes(&granted, &request.scopes);
        let scopes_string = oauth::join_scopes(&union);
        tracing::debug!(
            "[AUTH] step-up scope union scopes={} count={}",
            union.join(" "),
            union.len()
        );
        let auth_request = match oauth::create_authorization_request_with_scopes(&scopes_string) {
            Ok(r) => r,
            Err(e) => {
                self.state.auth = AuthState::Error;
                self.state.status_message = format!("Step-up sign-in failed: {e}");
                return;
            }
        };
        let callback_server = CallbackServer::new();
        if let Err(e) = callback_server.start_sync(runtime.handle()) {
            self.state.auth = AuthState::Error;
            self.state.status_message = format!("Could not start sign-in callback listener: {e}");
            return;
        }
        tracing::info!("[AUTH] opening browser for EVE SSO step-up (url not logged with state)");
        if let Err(e) = open::that(auth_request.authorize_url.as_str()) {
            self.state.auth = AuthState::Error;
            self.state.status_message = format!("Could not open browser: {e}");
            return;
        }
        self.state.auth = AuthState::AwaitingCallback;
        let token_store = backends.token_store.clone();
        let db = backends.db.clone();
        let tx = self.tx.clone();
        let expected_character_id = request.character_id;
        // The callback must prove the returned token retains every
        // previously granted scope plus the requested ones, not just
        // the newly requested delta.
        let expected_scopes = union;
        self.auth_task = Some(runtime.spawn(async move {
            let outcome = async {
                let params = callback_server.wait_for_callback().await?;
                let code = params.into_result(&auth_request.state)?;
                let tokens = oauth::exchange_code(&code, &auth_request.pkce.verifier).await?;
                // Verify the signature before the character/scope checks:
                // a rejection aborts via LoginFailed with nothing saved.
                // Those checks keep their logic, now on verified claims.
                let claims = jwt_verifier.verify(&tokens.access_token).await?;
                let character_id =
                    oauth::validate_expected_character(&claims, expected_character_id)?;
                let still_missing = oauth::missing_scopes(&claims.scp, &expected_scopes);
                if !still_missing.is_empty() {
                    tracing::warn!(
                        "[AUTH] step-up returned without granted or requested scopes character_id={} missing={}",
                        character_id,
                        still_missing.join(" ")
                    );
                    return Err(crate::AppError::from(crate::AuthError::Message(
                        "EVE did not grant the requested scope(s); nothing was saved"
                            .to_string(),
                    )));
                }
                // The character may have been removed during the browser
                // wait (UI and drain guards block the known paths; this
                // save-time re-check is the backstop so deleted characters
                // never regain stored tokens).
                {
                    let conn = db.lock().map_err(|_| {
                        crate::AppError::from(crate::AuthError::Message(
                            "could not verify the character still exists; nothing was saved"
                                .to_string(),
                        ))
                    })?;
                    if repositories::get_character(&conn, character_id)?.is_none() {
                        tracing::warn!(
                            "[AUTH] discarding step-up tokens for removed character_id={} (nothing saved)",
                            character_id
                        );
                        return Err(crate::AppError::from(crate::AuthError::Message(
                            "that character was removed during sign-in; nothing was saved"
                                .to_string(),
                        )));
                    }
                }
                let stored = StoredTokens::from_token_response(character_id, &tokens, &claims);
                token_store.save(&stored)?;
                if let Ok(conn) = db.lock() {
                    let _ = repositories::set_token_meta(
                        &conn,
                        &TokenMetaRow {
                            character_id,
                            scopes: claims.scp.join(" "),
                            expires_at: claims.exp,
                        },
                    );
                }
                Ok::<_, crate::AppError>(character_id)
            }
            .await;
            match outcome {
                Ok(character_id) => {
                    tx.send(BackendMsg::StepUpLoggedIn { character_id });
                }
                Err(e) => {
                    tx.send(BackendMsg::LoginFailed {
                        message: e.to_string(),
                    });
                }
            }
        }));
    }

    /// Start one confirmed fitting write (write design
    /// section 7.2). Refusals are synchronous and never set
    /// the flight or spawn; the scope-absent case (section
    /// 3.3) is detected from token metadata before any HTTP
    /// request is made. On spawn, exactly one endpoint call
    /// runs and exactly one `FittingWriteDone` is sent on
    /// every path. No write is ever retried automatically.
    fn start_fitting_write(&mut self, request: FittingWriteRequest) {
        let (character_id, kind) = match &request {
            FittingWriteRequest::Save { character_id, .. } => {
                (*character_id, FittingWriteKind::Save)
            }
            FittingWriteRequest::Delete { character_id, .. } => {
                (*character_id, FittingWriteKind::Delete)
            }
        };
        let kind_label = kind.label();
        // Pre-scope refusals via the pure decision helper (demo is
        // the shell backstop, not the only defense; section 10).
        // scope_granted=true is a placeholder here: the helper
        // consults it only after every refusal decided in this
        // first call, and the token-metadata read below remains
        // the only scope evidence before any HTTP.
        let pre_scope = FittingWriteStart {
            demo: self.state.demo,
            auth_busy: self.state.auth.is_busy(),
            flight_active: self.state.fittings_write_in_flight.is_some(),
            character_known: self
                .state
                .characters
                .iter()
                .any(|c| c.character_id == character_id),
            is_active: self.state.active_character_id == Some(character_id),
            backends_wired: self.backends.is_some() && self.runtime.is_some(),
            scope_granted: true,
        };
        if let Some(refusal) = decide_fitting_write_start(pre_scope) {
            tracing::warn!(
                "[FITTING] fitting write refused character_id={} kind={} refusal={:?}",
                character_id,
                kind_label,
                refusal
            );
            self.state.status_message = refusal.status_message().to_string();
            return;
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            // Unreachable: the decision above already refused when
            // either handle is missing. Kept as a typed unwrap of
            // the two handles, never a panic path.
            tracing::warn!(
                "[FITTING] fitting write refused; backends not wired character_id={} kind={}",
                character_id,
                kind_label
            );
            self.state.status_message = FittingWriteRefusal::BackendsMissing
                .status_message()
                .to_string();
            return;
        };
        // Scope pre-check (section 3.3): stored token metadata
        // is read the same way the step-up flow reads it; a
        // missing row or read error is treated as absent, and
        // absence sends nothing.
        let granted: Vec<String> = match backends.db.lock() {
            Ok(conn) => match repositories::get_token_meta(&conn, character_id) {
                Ok(Some(meta)) => oauth::split_scopes(&meta.scopes),
                Ok(None) => Vec::new(),
                Err(e) => {
                    tracing::warn!(
                        "[FITTING] fitting write token_meta read failed character_id={} error={}",
                        character_id,
                        e
                    );
                    Vec::new()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "[FITTING] fitting write token_meta lock failed character_id={} error={}",
                    character_id,
                    e
                );
                Vec::new()
            }
        };
        let wanted: Vec<String> = EveConfig::FITTINGS_WRITE_SCOPES
            .iter()
            .map(|s| s.to_string())
            .collect();
        let scope_granted = oauth::missing_scopes(&granted, &wanted).is_empty();
        if let Some(refusal) = decide_fitting_write_start(FittingWriteStart {
            scope_granted,
            ..pre_scope
        }) {
            tracing::info!(
                "[FITTING] fitting write refused; write scope absent character_id={} kind={} refusal={:?}",
                character_id,
                kind_label,
                refusal
            );
            self.state.fittings_write_needs_reauthorize = true;
            self.state.status_message = refusal.status_message().to_string();
            return;
        }
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        self.state.fittings_write_generation = self.state.fittings_write_generation.wrapping_add(1);
        let generation = self.state.fittings_write_generation;
        match request {
            FittingWriteRequest::Save {
                character_id,
                request,
            } => {
                tracing::info!(
                    "[FITTING] write started character_id={} kind=save generation={} items={}",
                    character_id,
                    generation,
                    request.items.len()
                );
                self.state.fittings_write_in_flight = Some(FittingWriteInFlight {
                    character_id,
                    kind: FittingWriteKind::Save,
                    fitting_id: None,
                    generation,
                });
                runtime.spawn(async move {
                    let outcome =
                        match endpoints::save_character_fitting(&esi, character_id, &request).await
                        {
                            Ok(response) => FittingWriteOutcome::Saved {
                                fitting_id: response.fitting_id,
                            },
                            Err(e) => {
                                let (class, needs_reauthorize) =
                                    endpoints::classify_write_error(&e, false);
                                tracing::warn!(
                                    "[FITTING] save failed character_id={} error={}",
                                    character_id,
                                    e
                                );
                                FittingWriteOutcome::Failed {
                                    class,
                                    needs_reauthorize,
                                }
                            }
                        };
                    tx.send(BackendMsg::FittingWriteDone {
                        character_id,
                        kind: FittingWriteKind::Save,
                        outcome,
                        generation,
                    });
                });
            }
            FittingWriteRequest::Delete {
                character_id,
                fitting_id,
            } => {
                tracing::info!(
                    "[FITTING] write started character_id={} kind=delete generation={}",
                    character_id,
                    generation
                );
                self.state.fittings_write_in_flight = Some(FittingWriteInFlight {
                    character_id,
                    kind: FittingWriteKind::Delete,
                    fitting_id: Some(fitting_id),
                    generation,
                });
                runtime.spawn(async move {
                    let outcome =
                        match endpoints::delete_character_fitting(&esi, character_id, fitting_id)
                            .await
                        {
                            Ok(()) => FittingWriteOutcome::Deleted { fitting_id },
                            Err(e) => {
                                let (class, needs_reauthorize) =
                                    endpoints::classify_write_error(&e, true);
                                tracing::warn!(
                                    "[FITTING] delete failed character_id={} error={}",
                                    character_id,
                                    e
                                );
                                FittingWriteOutcome::Failed {
                                    class,
                                    needs_reauthorize,
                                }
                            }
                        };
                    tx.send(BackendMsg::FittingWriteDone {
                        character_id,
                        kind: FittingWriteKind::Delete,
                        outcome,
                        generation,
                    });
                });
            }
        }
    }

    fn logout(&mut self, character_id: i64) {
        tracing::info!("[AUTH] signing out");
        self.refresh_generation.remove(&character_id);
        self.state.coverage.forget(character_id);
        self.purge_wealth_owner(character_id);
        if let Some(backends) = self.backends.as_ref() {
            backends.esi.clear_etag_cache();
        }
        if !self.state.demo {
            if let Some(backends) = self.backends.as_ref() {
                if let Some(runtime) = self.runtime.as_ref() {
                    if let Ok(Some(tokens)) = backends.token_store.load(character_id) {
                        let refresh = tokens.refresh.as_str().to_string();
                        runtime.spawn(async move {
                            let _ = oauth::revoke_token(&refresh).await;
                        });
                    }
                }
                let _ = backends.token_store.delete(character_id);
                if let Ok(conn) = backends.db.lock() {
                    if repositories::delete_character(&conn, character_id).is_err() {
                        tracing::warn!("[DB] pilot removal did not commit");
                    }
                }
            }
        }
        self.state.remove_character(character_id);
        self.reload_session_ledger();
        self.tx.request_repaint();
    }

    fn delete_character(&mut self, character_id: i64) {
        tracing::info!("[CHAR] removing pilot");
        self.refresh_generation.remove(&character_id);
        self.state.coverage.forget(character_id);
        self.purge_wealth_owner(character_id);
        if let Some(backends) = self.backends.as_ref() {
            backends.esi.clear_etag_cache();
        }
        if !self.state.demo {
            if let Some(backends) = self.backends.as_ref() {
                let _ = backends.token_store.delete(character_id);
                if let Ok(conn) = backends.db.lock() {
                    if repositories::delete_character(&conn, character_id).is_err() {
                        tracing::warn!("[DB] pilot removal did not commit");
                    }
                }
            }
        }
        self.state.remove_character(character_id);
        self.reload_session_ledger();
        self.tx.request_repaint();
    }

    /// Demo rows reference invented universe ids; load their pre-resolved
    /// names so demo cells show names, never raw IDs.
    fn ensure_demo_names(&mut self) {
        if !self.state.demo || self.demo_names_loaded {
            return;
        }
        match crate::demo::data::load_demo_names() {
            Ok(names) => {
                tracing::info!("[DEMO] loaded {} demo universe names", names.len());
                for name in names {
                    self.resolver.insert(name.id, name.name);
                }
            }
            Err(e) => {
                tracing::warn!("[DEMO] demo names failed to load: {}", e);
            }
        }
        self.demo_names_loaded = true;
    }

    fn collect_keys(&self, ctx: &egui::Context) -> KeyActions {
        let typing = self.state.text_input_focused || ctx.egui_wants_keyboard_input();
        ctx.input(|i| {
            let mut actions = KeyActions::default();
            let command_r =
                i.key_pressed(egui::Key::R) && (i.modifiers.command || i.modifiers.ctrl);
            if command_r || i.key_pressed(egui::Key::F5) {
                actions.refresh = true;
            }
            // Quick-Sight toggle (Cmd/Ctrl+K): closes even
            // while its own field has focus; opens only
            // under the typing guard like every shortcut.
            let command_k =
                i.key_pressed(egui::Key::K) && (i.modifiers.command || i.modifiers.ctrl);
            if command_k && (self.quick_sight.open || !typing) {
                actions.toggle_quick_sight = true;
            }
            if typing || self.quick_sight.open {
                return actions;
            }
            // Cmd/Ctrl+1..4 switch dockable workspaces.
            if i.modifiers.command || i.modifiers.ctrl {
                for (idx, key) in [
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Num4,
                ]
                .iter()
                .enumerate()
                {
                    if i.key_pressed(*key) {
                        actions.switch_workspace = ui::tiles::Workspace::from_index(idx);
                    }
                }
            }
            for (idx, key) in [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
                egui::Key::Num6,
                egui::Key::Num7,
                egui::Key::Num8,
                egui::Key::Num9,
            ]
            .iter()
            .enumerate()
            {
                if i.key_pressed(*key) && !i.modifiers.command && !i.modifiers.ctrl {
                    actions.switch_view = View::from_index(idx);
                }
            }
            // Tenth view (Settings, index 9) takes Num0 so keys
            // 1-9 keep their muscle memory (fittings design 9.4).
            if i.key_pressed(egui::Key::Num0) && !i.modifiers.command && !i.modifiers.ctrl {
                actions.switch_view = View::from_index(9);
            }
            // Eleventh view (Exploration, index 10): every digit is
            // taken, so it takes the mnemonic letter E under the same
            // typing/modifier guards (exploration design section 6.2).
            if i.key_pressed(egui::Key::E) && !i.modifiers.command && !i.modifiers.ctrl {
                actions.switch_view = Some(View::Exploration);
            }
            if i.key_pressed(egui::Key::PageDown) {
                actions.cycle_character = 1;
            }
            if i.key_pressed(egui::Key::PageUp) {
                actions.cycle_character = -1;
            }
            for event in &i.events {
                if let egui::Event::Text(text) = event {
                    if text == "/" {
                        actions.focus_search = true;
                    }
                }
            }
            actions
        })
    }

    fn apply_keys(&mut self, actions: KeyActions) {
        if actions.toggle_quick_sight {
            self.toggle_quick_sight();
        }
        if let Some(workspace) = actions.switch_workspace {
            self.activate_workspace(workspace);
        }
        if let Some(view) = actions.switch_view {
            tracing::debug!("[UI] keyboard switch to {}", view.label());
            self.activate_view(view);
        }
        if actions.refresh {
            self.state.request_refresh("keyboard");
        }
        if actions.cycle_character != 0 {
            self.state.cycle_character(actions.cycle_character);
        }
        if actions.focus_search {
            tracing::debug!("[UI] keyboard focus-search requested");
            self.state.focus_search = true;
        }
    }

    fn toggle_quick_sight(&mut self) {
        self.quick_sight.toggle();
        if self.quick_sight.open {
            self.rebuild_quick_sight_index();
        }
        tracing::debug!("[UI] Quick-Sight toggled open={}", self.quick_sight.open);
    }

    fn needs_tick(&self) -> bool {
        if !self.state.demo && self.state.session.open && !self.state.session.goal.pilots.is_empty()
        {
            return true;
        }
        if !self.state.demo && self.state.basket.snapshot.is_some() {
            return true;
        }
        if !self.state.demo
            && (self.state.clipboard_opt_in
                || self.state.scout.enabled
                || self.state.chain.pending.is_some())
        {
            return true;
        }
        if self.state.auth.is_busy() {
            return true;
        }
        if let LoadState::Ready(data) = &self.state.skills {
            if queue_has_unfinished_skill(&data.queue, chrono::Utc::now()) {
                return true;
            }
        }
        if let LoadState::Ready(bundle) = &self.state.industry {
            if let Ok(jobs_data) = &bundle.jobs {
                if jobs_data
                    .jobs
                    .iter()
                    .any(|job| ui::industry::is_in_progress_status(&job.status))
                {
                    return true;
                }
            }
        }
        if let LoadState::Ready(bundle) = &self.state.planetary {
            if let Some(detail) = &bundle.detail {
                if Some(detail.selection.character_id) == self.state.active_character_id
                    && Some(detail.selection.planet_id) == self.state.planetary_selected_planet_id
                {
                    if let Ok(colony) = &detail.result {
                        return ui::planets::has_active_extractor(&colony.pins, chrono::Utc::now());
                    }
                }
            }
        }
        false
    }

    fn has_pending_work(&self) -> bool {
        !self.state.portrait_requests.is_empty()
            || self.state.session.action.is_some()
            || self.state.coverage.action.is_some()
            || self.state.refresh_requested
            || self.state.retry_requested
            || self.state.login_requested
            || self.state.stepup_requested.is_some()
            || self.state.logout_requested_id.is_some()
            || self.state.delete_requested_id.is_some()
            || self.state.market_fetch_requested
            || self.state.market_lookup_requested.is_some()
            || self.state.planetary_detail_fetch_requested
            || self.state.mining_fetch_requested
            || self.state.fittings_write_requested.is_some()
            || self.state.variants.action.is_some()
            || self.state.sde_sync_requested
            || self.state.exploration_route_request.is_some()
            || self.state.impact_save.is_some()
            || self.state.skill_plan_action.is_some()
            || self.state.doctrine.action.is_some()
            || !self.state.loss.actions.is_empty()
            || self.state.loss.requested
            || (self.state.hauling.ticking()
                && (self.state.view == View::StarMap || self.state.hauling.action.is_some()))
            || self
                .state
                .fit_training
                .as_ref()
                .is_some_and(|r| r.requested || r.save)
            || self.state.demo != self.last_demo_mode
            || self.state.active_character_id != self.last_active_id
            || self.state.active_character_generation != self.last_active_generation
    }

    fn persist_startup_view_if_changed(&mut self) {
        // Check both `state.demo` and `last_demo_mode` so unchecking Demo mode
        // mid-frame never flushes a demo-mode `startup_view` into live `vardis.db`
        // before `drain_requests()` reloads the live setting on the next frame.
        if !self.state.demo
            && !self.last_demo_mode
            && self.persisted_startup_view.as_deref() != Some(self.state.startup_view.label())
        {
            if let Some(backends) = self.backends.as_ref() {
                if let Ok(conn) = backends.db.lock() {
                    if repositories::set_setting(
                        &conn,
                        "startup_view",
                        self.state.startup_view.label(),
                    )
                    .is_ok()
                    {
                        let label = self.state.startup_view.label().to_string();
                        tracing::debug!("[UI] persisted startup_view={}", label);
                        self.persisted_startup_view = Some(label);
                    }
                }
            }
        }
    }
}

fn queue_has_unfinished_skill(
    queue: &[crate::esi::models::SkillQueueItem],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    queue.iter().any(|item| {
        item.finish_date
            .as_deref()
            .and_then(|d| ui::widgets::seconds_until(d, now))
            .is_some_and(|secs| secs > 0)
    })
}

fn chrome_hairline() -> egui::Stroke {
    egui::Stroke::new(1.0, TOKENS.stroke_hairline)
}

fn chrome_heading(ui: &mut egui::Ui, title: &str) {
    ui.label(
        egui::RichText::new(title)
            .size(TOKENS.typography.small)
            .strong()
            .color(TOKENS.brass_sight),
    );
}

fn paint_chrome_text(ui: &egui::Ui, text: &str, rect: egui::Rect, size: f32, ink: egui::Color32) {
    let galley = egui::WidgetText::from(egui::RichText::new(text).color(ink)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        rect.width().max(0.0),
        egui::FontId::proportional(size),
    );
    ui.painter().galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
        galley,
        ink,
    );
}

fn compact_rail_balance(balance: f64) -> String {
    let magnitude = balance.abs();
    if magnitude >= 1_000_000_000.0 {
        format!("{:.1}B", balance / 1_000_000_000.0)
    } else if magnitude >= 1_000_000.0 {
        format!("{:.1}M", balance / 1_000_000.0)
    } else if magnitude >= 1_000.0 {
        format!("{:.1}K", balance / 1_000.0)
    } else {
        crate::ui::widgets::format_isk(balance)
    }
}

/// A shortcut as it is written on the player's own keyboard.
fn command_hint(mac: bool, key: &str) -> String {
    format!("{}{key}", if mac { "⌘" } else { "Ctrl+" })
}

fn paint_shortcut(ui: &egui::Ui, shortcut: &str, inset: egui::Rect) -> f32 {
    let command_key = shortcut.strip_prefix('⌘');
    let painter = ui.painter();
    let key = painter.layout_no_wrap(
        command_key.unwrap_or(shortcut).to_owned(),
        egui::FontId::monospace(TOKENS.typography.small),
        TOKENS.brass_sight,
    );
    let command_width = if command_key.is_some() { 13.0 } else { 0.0 };
    let key_rect = egui::Align2::RIGHT_CENTER
        .align_size_within_rect(key.size() + egui::vec2(8.0 + command_width, 2.0), inset);
    painter.rect_stroke(key_rect, 4.0, chrome_hairline(), egui::StrokeKind::Inside);
    if command_key.is_some() {
        // The bundled fonts lack the Command glyph. Draw the loops and
        // connecting strokes so the same shortcut renders on every host.
        let center = egui::pos2(key_rect.left() + 9.5, key_rect.center().y);
        let ink = egui::Stroke::new(1.0, TOKENS.brass_sight);
        for offset in [-1.8, 1.8] {
            painter.hline(center.x - 3.3..=center.x + 3.3, center.y + offset, ink);
            painter.vline(center.x + offset, center.y - 3.3..=center.y + 3.3, ink);
            for other in [-3.3, 3.3] {
                painter.circle_stroke(center + egui::vec2(offset.signum() * 3.3, other), 1.5, ink);
            }
        }
    }
    painter.galley(
        egui::pos2(
            key_rect.left() + 4.0 + command_width,
            key_rect.center().y - key.size().y / 2.0,
        ),
        key,
        TOKENS.brass_sight,
    );
    key_rect.width() + 6.0
}

fn chrome_row(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    label: &str,
    shortcut: &str,
    selected: Option<bool>,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| match selected {
        Some(selected) => egui::WidgetInfo::selected(
            egui::accesskit::Role::Button,
            ui.is_enabled(),
            selected,
            label,
        ),
        None => egui::WidgetInfo::labeled(egui::accesskit::Role::Button, ui.is_enabled(), label),
    });
    if !shortcut.is_empty() {
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_keyboard_shortcut(shortcut.replace('⌘', "Command+"));
        });
    }

    let (fill, border, ink) = if selected == Some(true) {
        (
            TOKENS.bg_brass_tint,
            egui::Stroke::new(1.0, TOKENS.brass_sight),
            TOKENS.brass_sight,
        )
    } else if response.hovered() || response.has_focus() {
        (TOKENS.bg_hover, chrome_hairline(), TOKENS.text_primary)
    } else if selected.is_none() {
        (TOKENS.bg_abyss, chrome_hairline(), TOKENS.text_muted)
    } else {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            TOKENS.text_muted,
        )
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        TOKENS.radius_control,
        fill,
        border,
        egui::StrokeKind::Inside,
    );

    let inset = rect.shrink2(egui::vec2(8.0, 0.0));
    let shortcut_width = if shortcut.is_empty() {
        0.0
    } else {
        paint_shortcut(ui, shortcut, inset)
    };
    let font_size = if selected.is_some() {
        TOKENS.typography.body
    } else {
        TOKENS.typography.small
    };
    paint_chrome_text(
        ui,
        label,
        inset.with_max_x(inset.right() - shortcut_width),
        font_size,
        ink,
    );
    response
}

fn pilot_card(
    ui: &mut egui::Ui,
    name: &str,
    summary: Option<&crate::app::state::CharacterSummary>,
    selected: bool,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 46.0), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::accesskit::Role::Button,
            ui.is_enabled(),
            selected,
            name,
        )
    });
    let painter = ui.painter();
    let (fill, border, avatar_ink) = if selected {
        (
            TOKENS.bg_brass_tint,
            egui::Stroke::new(1.0, TOKENS.brass_sight),
            TOKENS.brass_sight,
        )
    } else if response.hovered() || response.has_focus() {
        (TOKENS.bg_hover, chrome_hairline(), TOKENS.cyan_telemetry)
    } else {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            TOKENS.cyan_telemetry,
        )
    };
    painter.rect(
        rect,
        TOKENS.radius_card,
        fill,
        border,
        egui::StrokeKind::Inside,
    );
    let center = egui::pos2(rect.left() + 22.0, rect.center().y);
    painter.circle(
        center,
        14.0,
        TOKENS.bg_panel,
        egui::Stroke::new(1.0, avatar_ink),
    );
    let initials: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        initials,
        egui::FontId::proportional(TOKENS.typography.small),
        avatar_ink,
    );

    let left = rect.left() + 44.0;
    let right = rect.right() - 16.0;
    let balance = summary
        .and_then(|summary| summary.balance)
        .filter(|value| value.is_finite());
    let ship = summary
        .and_then(|summary| summary.ship_name.as_deref())
        .unwrap_or("Ship unknown");
    // detail_summary_names formats custom ship names as "name (hull)".
    // The rail has room for the hull; the tooltip retains the full name.
    let hull = ship
        .strip_suffix(')')
        .and_then(|name| name.rsplit_once(" ("))
        .map_or(ship, |(_, hull)| hull);
    let mut ship_right = right;
    if let Some(balance) = balance {
        let balance = painter.text(
            egui::pos2(right, rect.center().y + 9.0),
            egui::Align2::RIGHT_CENTER,
            compact_rail_balance(balance),
            egui::FontId::monospace(TOKENS.typography.small),
            TOKENS.brass_sight,
        );
        ship_right = balance.left() - 6.0;
    }
    for (text, right, y, size, ink) in [
        (
            name,
            right,
            -8.0,
            TOKENS.typography.body,
            TOKENS.text_primary,
        ),
        (
            hull,
            ship_right,
            9.0,
            TOKENS.typography.small,
            TOKENS.text_muted,
        ),
    ] {
        paint_chrome_text(
            ui,
            text,
            egui::Rect::from_min_max(
                egui::pos2(left, rect.center().y + y),
                egui::pos2(right.max(left), rect.center().y + y),
            ),
            size,
            ink,
        );
    }
    let detail = match balance {
        Some(balance) => format!("{ship} · {}", ui::widgets::format_isk(balance)),
        None => ship.to_owned(),
    };
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_description(&detail);
    });
    response.on_hover_text(format!("{name} · {detail}"))
}

impl MimirApp {
    fn show_instrument_bar(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let (_, rect) = ui.allocate_space(egui::vec2(width, 28.0));
        let drag_response = ui.interact(
            rect,
            ui.scope_id().with("top_bar_window_drag"),
            egui::Sense::CLICK | egui::Sense::DRAG,
        );
        if drag_response.drag_started() {
            tracing::debug!("[UI] top bar drag started; requesting window drag");
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if drag_response.double_clicked() {
            let maximized = ui.ctx().input(|i| i.viewport().maximized).unwrap_or(false);
            tracing::debug!(
                "[UI] top bar double-click toggling maximized={}",
                !maximized
            );
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        }
        let mut brand = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("instrument_brand")
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        // The frame already reserves 12 points at either edge.
        brand.add_space((ui::theme::traffic_light_inset() - 12.0).max(0.0));
        chrome_heading(&mut brand, "VARDIS");
        if self.state.demo {
            ui::widgets::badge(&mut brand, "DEMO", TOKENS.warning_bg, TOKENS.warning);
        }
        if self.state.offline {
            ui::widgets::badge(&mut brand, "OFFLINE", TOKENS.negative_bg, TOKENS.negative);
        }

        let mut telemetry = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("instrument_telemetry")
                .max_rect(rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        let refresh = if self.state.refresh_requested {
            "Refresh pending"
        } else {
            "Refresh"
        };
        if telemetry
            .button(egui::RichText::new(refresh).size(TOKENS.typography.small))
            .on_hover_text("Refresh (Ctrl+R)")
            .clicked()
        {
            self.state.request_refresh("top-bar button");
        }
        if width >= 600.0 {
            let logs = if self.state.daemon_status == "Watching EVE logs" {
                "Logs live"
            } else if self.state.demo || !self.state.daemon_logs_enabled {
                "Logs off"
            } else {
                "Logs idle"
            };
            if telemetry
                .button(egui::RichText::new(logs).size(TOKENS.typography.small))
                .on_hover_text(&self.state.daemon_status)
                .clicked()
            {
                tracing::debug!("[UI] log watcher status opened Settings");
                self.activate_view(View::Settings);
            }
        }
        if width >= 900.0 {
            let sde = if self.state.sde_build_number > 0 {
                format!("SDE {}", self.state.sde_build_number)
            } else {
                "SDE bundled".to_owned()
            };
            ui::widgets::badge(&mut telemetry, &sde, TOKENS.bg_panel, TOKENS.text_muted);
            if !self.state.demo {
                let ai_route = match self.state.combat_aar.ai_mode {
                    crate::ai::AiMode::Local => "AI local",
                    crate::ai::AiMode::Byok => "AI keychain",
                };
                ui::widgets::badge(&mut telemetry, ai_route, TOKENS.bg_panel, TOKENS.text_muted);
            }
            let status = &self.state.status_message;
            if !status.is_empty() && !(self.state.demo && status.starts_with("Demo mode:")) {
                telemetry
                    .add_sized(
                        [120.0, 24.0],
                        egui::Label::new(
                            egui::RichText::new(status)
                                .size(TOKENS.typography.small)
                                .color(TOKENS.text_muted),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(status);
            }
        }
        let left = brand.min_rect().right() + 12.0;
        let right = telemetry.min_rect().left() - 12.0;
        let center_x = rect.center().x;
        let centered_width = 2.0 * (center_x - left).min(right - center_x);
        let (center_x, width) = if centered_width >= 160.0 {
            (center_x, centered_width.min(340.0))
        } else {
            ((left + right) / 2.0, (right - left).min(340.0))
        };
        if width >= 80.0 {
            let search_rect = egui::Rect::from_center_size(
                egui::pos2(center_x, rect.center().y),
                egui::vec2(width, rect.height()),
            );
            let mut search = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("instrument_search")
                    .max_rect(search_rect),
            );
            let label = if width >= 260.0 {
                "Sight ship, solar system, blueprint…"
            } else {
                "Quick-Sight"
            };
            if chrome_row(
                &mut search,
                search_rect.size(),
                label,
                &command_hint(self.mac_key_hints, "K"),
                None,
            )
            .on_hover_text(if self.mac_key_hints {
                "Open Quick-Sight (Cmd+K)"
            } else {
                "Open Quick-Sight (Ctrl+K)"
            })
            .clicked()
            {
                self.toggle_quick_sight();
            }
        }
        let content = ui.max_rect();
        ui.painter().hline(
            (content.left() - 12.0)..=(content.right() + 12.0),
            rect.bottom() + 6.5,
            chrome_hairline(),
        );
    }

    fn show_navigation_rail(&mut self, ui: &mut egui::Ui) {
        let rail = ui.max_rect();
        let (body, footer) = rail.split_top_bottom_at_y(rail.bottom() - 30.0);
        egui::ScrollArea::vertical()
            .id_salt("navigation_rail_scroll")
            .max_height((body.height() - ui.spacing().item_spacing.y).max(0.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                chrome_heading(ui, "Pilots");
                if self.state.characters.is_empty() {
                    ui.label(egui::RichText::new("No pilots linked").color(TOKENS.text_muted));
                    if ui.button("Add character (EVE SSO)").clicked() {
                        tracing::info!("[AUTH] add-character requested from rail");
                        self.state.login_requested = true;
                        self.activate_view(View::Characters);
                    }
                    let idle = !self.state.auth.is_busy() && !self.state.profile_cloner.working();
                    if ui
                        .add_enabled(idle, egui::Button::new("Try demo"))
                        .clicked()
                    {
                        tracing::info!("[DEMO] demo requested from rail");
                        self.state.set_demo_mode(true);
                    }
                }
                let mut pilot = None;
                for character in &self.state.characters {
                    let id = character.character_id;
                    let selected = self.state.active_character_id == Some(id);
                    if pilot_card(ui, &character.name, self.state.summaries.get(&id), selected)
                        .clicked()
                    {
                        pilot = Some(id);
                    }
                }
                if let Some(id) = pilot {
                    tracing::debug!("[UI] pilot selected from navigation rail");
                    self.state.set_active_character(id);
                }
                ui.add_space(8.0);
                chrome_heading(ui, "Workspaces");
                for workspace in ui::tiles::Workspace::ALL {
                    if chrome_row(
                        ui,
                        egui::vec2(ui.available_width(), 29.0),
                        workspace.label(),
                        &command_hint(self.mac_key_hints, &(workspace.index() + 1).to_string()),
                        Some(self.active_workspace == workspace),
                    )
                    .clicked()
                    {
                        self.activate_workspace(workspace);
                    }
                }
                ui.add_space(4.0);
                egui::CollapsingHeader::new("All views")
                    .default_open(false)
                    .show(ui, |ui| {
                        for view in View::ALL {
                            let key = view_key_hint(view);
                            if chrome_row(
                                ui,
                                egui::vec2(ui.available_width(), 28.0),
                                view.label(),
                                if key == "·" { "" } else { key },
                                Some(self.state.view == view),
                            )
                            .clicked()
                            {
                                self.activate_view(view);
                            }
                        }
                    });
            });

        let mut footer_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("navigation_rail_footer")
                .max_rect(footer),
        );
        egui::Frame::new()
            .fill(TOKENS.bg_abyss)
            .stroke(chrome_hairline())
            .corner_radius(TOKENS.radius_control)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(&mut footer_ui, |ui| {
                ui.set_min_height(ui.available_height());
                ui.set_min_width(ui.available_width());
                chrome_heading(ui, "Zero Raw IDs · Honest Math");
            });
        ui.painter().vline(
            rail.right() + 9.5,
            (rail.top() - 10.0)..=(rail.bottom() + 10.0),
            chrome_hairline(),
        );
    }

    /// Whole-shell frame body; extracted so headless tests can drive it
    /// without constructing an `eframe::Frame` (its fields are crate-private).
    fn show_shell(&mut self, ui: &mut egui::Ui) {
        self.begin_frame(ui.ctx());
        self.paint_shell(ui);
    }

    /// eframe can call only App::logic while the dock is hidden. Keep
    /// message handling, tray recovery and HUD updates independent of paint.
    fn begin_frame(&mut self, ctx: &egui::Context) {
        self.tx.attach_ctx_if_unset(ctx);
        // Deferred pop-outs (#656) rendered against the
        // parked shared state after the last root frame;
        // reclaim it before anything reads state.
        self.reclaim_popout_state();
        self.demo_mode = self.state.demo;
        let catalogue_landed = self.poll_dogma_catalogue();
        let background_landed = self.drain_requests() || catalogue_landed;
        self.state.update_deadlines(
            self.backends.as_ref().map(|b| &b.db),
            background_landed,
            ctx,
        );
        // After the reminder ledger has caught up with whatever just
        // landed (#712 repair): a pending Generate click is judged
        // against clocks that are still authorized, never against
        // ones a revocation in this same frame is about to withdraw.
        self.drain_session_briefing();
        self.demo_mode = self.state.demo;
        // Deferred pop-outs repaint only on their own
        // events: wake each detached window explicitly
        // when a background landing just updated the
        // shared state (#656 repair P2-4).
        let repaint_ids = crate::app::viewports::repaint_viewport_ids(
            self.state.viewports.detached_views(),
            background_landed,
        );
        if !repaint_ids.is_empty() {
            tracing::debug!(
                "[UI] waking pop-outs after background landing count={}",
                repaint_ids.len()
            );
            for id in repaint_ids {
                ctx.request_repaint_of(id);
            }
        }
        // Persist startup-view choice only when it actually changed since
        // the last write (settings view edits it); no per-frame DB reads.
        self.persist_startup_view_if_changed();
        self.persist_sde_base_url_if_changed();
        self.persist_eve_logs_dir_if_changed();
        self.persist_daemon_logs_enabled_if_changed();
        self.update_flight_controls(ctx);
        self.tray.update(&self.state);
        self.update_audio(ctx);
        if self.needs_tick() || self.state.hud.visible {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if self.tray.is_active()
            || (!self.state.demo && (self.state.clipboard_opt_in || self.hotkeys.is_some()))
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn update_audio(&mut self, ctx: &egui::Context) {
        let demo = self.state.demo || self.last_demo_mode;
        if let Some(delay) = self.state.audio.tick(demo || self.quitting, Instant::now()) {
            ctx.request_repaint_after(delay);
        }
        let settings = &self.state.audio.settings;
        if demo || settings == &self.persisted_audio {
            return;
        }
        if let (Some(backends), Ok(json)) = (&self.backends, serde_json::to_string(settings)) {
            if let Ok(conn) = backends.db.lock() {
                if repositories::set_setting(&conn, crate::audio::SETTINGS_KEY, &json).is_ok() {
                    tracing::debug!("[DAEMON] saved tactical audio preferences");
                    self.persisted_audio = settings.clone();
                }
            }
        }
    }

    fn update_flight_controls(&mut self, ctx: &egui::Context) {
        use super::tray::TrayAction;
        use crate::hud::model::HudPreset;
        use egui::ViewportCommand;
        for action in self.tray.poll_actions() {
            tracing::debug!("[UI] tray action {action:?}");
            match action {
                TrayAction::Show => {
                    self.dock_in_tray = false;
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                TrayAction::ToggleHud => self.state.hud.toggle_visible(),
                TrayAction::ToggleMultibox => {
                    self.state.multibox.visible = !self.state.multibox.visible
                }
                TrayAction::ToggleLayout => self.state.hud.toggle_layout_mode(),
                TrayAction::ToggleAudioMute => self.state.audio.toggle_mute(),
                TrayAction::NextStrip => {
                    self.state.hud.preset = match self.state.hud.preset {
                        HudPreset::IntelProximity => HudPreset::SessionTimers,
                        HudPreset::SessionTimers => HudPreset::ClipboardToast,
                        HudPreset::ClipboardToast => HudPreset::IntelProximity,
                    };
                }
                TrayAction::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
        let now = self.state.now_utc();
        self.state.hud.expire_clipboard_toast(now);
        if let Some(backend) = &mut self.hud_backend {
            if self.state.hud.visible {
                if let Some(deadline) = self.state.hud.active_toast_deadline(now) {
                    if let Ok(delay) = (deadline - now).to_std() {
                        ctx.request_repaint_after(delay);
                    }
                }
                let data =
                    self.state
                        .hud_presentation(now, &self.sde, self.starmap_universe.as_deref());
                backend.update(&mut self.state.hud, data);
                if self.state.hud.visible {
                    self.persist_hud_if_changed();
                }
            } else {
                backend.hide();
            }
        }
        if !self.quitting
            && (self.state.hud.visible || self.state.multibox.visible)
            && self.tray.may_hide()
            && ctx.input(|i| i.viewport().close_requested())
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.dock_in_tray = true;
            tracing::debug!("[UI] dock hidden behind tray with a flight overlay active");
        }
    }

    #[cfg(target_os = "macos")]
    fn sync_multibox(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        use crate::multibox::dock_strip::SETTINGS_KEY;
        if super::tray::runtime_headless() {
            return;
        }
        let demo = self.state.demo || self.last_demo_mode;
        if !demo && self.persisted_strip.is_none() {
            if let Some(backends) = &self.backends {
                if let Ok(conn) = backends.db.lock() {
                    match repositories::get_setting(&conn, SETTINGS_KEY) {
                        Ok(saved) => {
                            if let Some(json) = saved.as_deref() {
                                self.state.multibox.restore_settings(json, false);
                            }
                            // Missing or invalid settings alone do not justify a write.
                            self.persisted_strip = self.state.multibox.encode_settings(false);
                        }
                        Err(_) => tracing::warn!("[UI] could not read preview settings"),
                    }
                }
            }
        }
        self.client_deck
            .tick(&mut self.state, frame.wgpu_render_state(), ctx);
        if let (Some(last), Some(next), Some(backends)) = (
            &self.persisted_strip,
            self.state.multibox.encode_settings(demo),
            &self.backends,
        ) {
            if *last != next {
                if let Ok(conn) = backends.db.lock() {
                    match repositories::set_setting(&conn, SETTINGS_KEY, &next) {
                        Ok(()) => self.persisted_strip = Some(next),
                        Err(_) => tracing::warn!("[UI] could not save preview settings"),
                    }
                }
            }
        }
    }

    fn start_hud_backend(&mut self) {
        if self.hud_backend.is_some() {
            return;
        }
        let backend = crate::hud::HudBackend::new();
        if !self.state.demo && !self.last_demo_mode {
            if let (Some(areas), Some(backends)) = (backend.monitors(), &self.backends) {
                if let Ok(conn) = backends.db.lock() {
                    match repositories::get_setting(&conn, crate::hud::SETTINGS_KEY) {
                        Ok(saved) => {
                            self.state
                                .hud
                                .restore_json_on_monitors(saved.as_deref(), &areas);
                            self.persisted_hud = saved;
                        }
                        Err(_) => tracing::warn!("[UI] could not restore HUD position"),
                    }
                }
            }
        }
        self.hud_backend = Some(backend);
    }

    fn persist_hud_if_changed(&mut self) {
        let Some(json) = self
            .state
            .hud
            .persisted_json_for(self.state.demo || self.last_demo_mode)
        else {
            return;
        };
        if self.persisted_hud.as_ref() == Some(&json) {
            return;
        }
        if let Some(backends) = &self.backends {
            if let Ok(conn) = backends.db.lock() {
                match repositories::set_setting(&conn, crate::hud::SETTINGS_KEY, &json) {
                    Ok(_) => {
                        self.persisted_hud = Some(json);
                        tracing::debug!("[UI] saved HUD placement");
                    }
                    Err(_) => tracing::warn!("[UI] could not save HUD placement"),
                }
            }
        }
    }

    fn paint_shell(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if !ctx.input(|i| {
            super::viewports::paint_root(
                i.viewport(),
                self.dock_in_tray,
                self.state.hud.visible || self.state.multibox.visible,
            )
        }) {
            // A detached child still needs its callback and shared state.
            self.show_popout_viewports(&ctx);
            return;
        }
        let actions = self.collect_keys(&ctx);
        self.apply_keys(actions);
        // Reset after key handling; views re-set it while rendering so the
        // next frame knows whether a text box owns the keyboard.
        self.state.text_input_focused = false;
        self.ensure_demo_names();

        // Mirror the captured tracing output for the settings log view.
        if let Ok(buf) = self.log_buffer.lock() {
            self.state.log_lines.clone_from(&buf);
        }

        let bar_frame = egui::Frame::new()
            .fill(TOKENS.bg_deck)
            .inner_margin(egui::Margin::symmetric(12, 7));

        egui::Panel::top("top_bar")
            .frame(bar_frame)
            .show_separator_line(false)
            .show(ui, |ui| self.show_instrument_bar(ui));

        if let Some(suggestion) = self.state.clipboard_suggestion.as_ref() {
            let text = match suggestion {
                ClipboardKind::EftFit { ship } => {
                    format!("Clipboard: EFT fit recognized - {ship}.")
                }
                ClipboardKind::ShipDna { ship } => {
                    format!("Clipboard: ship DNA fit recognized - {ship}.")
                }
                ClipboardKind::SurveyScan { rows } => {
                    format!("Clipboard: survey scan recognized ({rows} rows).")
                }
                ClipboardKind::DirectionalScan(scan) => {
                    let mass = scan.estimated_mass_kg.map_or_else(
                        || "Mass unknown".to_string(),
                        |m| format!("{:.1} kt", m / 1_000_000.0),
                    );
                    let mut classes = std::collections::BTreeMap::new();
                    for hull in &scan.hulls {
                        *classes.entry(format!("{:?}", hull.class)).or_insert(0) +=
                            hull.on_grid + hull.off_grid;
                    }
                    let breakdown = classes
                        .iter()
                        .map(|(kind, n)| format!("{n} {kind}"))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    format!("Directional scan · {} on grid · {} off grid · {} other · {mass} · {breakdown}",scan.on_grid,scan.off_grid,scan.other_contacts)
                }
                ClipboardKind::LocalPilots(delta) => format!(
                    "Local · {} pilots · +{} new / -{} left",
                    delta.pilots, delta.joined, delta.left
                ),
                ClipboardKind::ProbeScan(scan) => {
                    format!("Probe scanner · {} signatures", scan.rows().len())
                }
                ClipboardKind::Inventory(items) => format!("Inventory · Items {}", items.len()),
                ClipboardKind::Ignored => String::new(),
            };
            if !text.is_empty() {
                egui::Panel::top("clipboard_suggestion")
                    .frame(bar_frame)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(text);
                            if let Some(message) = &self.state.triage.message {
                                ui.label(message);
                            } else {
                                ui.label("Suggestion only - nothing was imported.");
                            }
                            if let (Some(ClipboardKind::Inventory(items)), Some(types)) = (
                                &self.state.clipboard_suggestion,
                                self.fitting_types.as_deref(),
                            ) {
                                if ui
                                    .add_enabled(
                                        self.state.shopping.draft.is_empty(),
                                        egui::Button::new("Review items"),
                                    )
                                    .on_disabled_hover_text(
                                        "Clear the current shopping draft in Market first.",
                                    )
                                    .clicked()
                                {
                                    self.state.shopping.review_inventory(
                                        items,
                                        &self.resolver,
                                        types,
                                    );
                                    self.activate_view(View::Market);
                                    dismiss_clipboard_suggestion(&mut self.state);
                                }
                            }
                            if ui.button("Dismiss").clicked() {
                                dismiss_clipboard_suggestion(&mut self.state);
                            }
                        });
                    });
            }
        }

        egui::Panel::left("character_rail")
            .exact_size(210.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(TOKENS.bg_deck)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show_separator_line(false)
            .show(ui, |ui| self.show_navigation_rail(ui));

        let canvas_frame = egui::Frame::new()
            .fill(TOKENS.bg_abyss)
            .inner_margin(egui::Margin::same(10));

        egui::CentralPanel::default()
            .frame(canvas_frame)
            .show(ui, |ui| {
                // Dockable workspace (#652): the active
                // workspace tree renders its view panes; each
                // pane scrolls independently.
                self.ensure_tree(self.active_workspace);
                let index = self.active_workspace.index();
                if let Some(mut tree) = self.tiles_trees[index].take() {
                    let previous_view = self.state.view;
                    let mut behavior = ViewBehavior {
                        app: self,
                        focused_view: None,
                    };
                    tree.ui(&mut behavior, ui);
                    for id in tree.active_tiles() {
                        if matches!(
                            tree.tiles.get(id),
                            Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(_)))
                        ) {
                            if let Some(rect) = tree.tiles.rect(id) {
                                ui.painter().rect_stroke(
                                    rect,
                                    0.0,
                                    chrome_hairline(),
                                    egui::StrokeKind::Inside,
                                );
                            }
                        }
                    }
                    let focused = behavior.focused_view;
                    behavior.app.tiles_trees[index] = Some(tree);
                    // The Dashboard links navigate from inside a pane. They take
                    // precedence over the click that also focused their source.
                    let requested_view = behavior.app.state.view;
                    if requested_view != previous_view {
                        tracing::debug!("[UI] pane requested view={}", requested_view.label());
                        behavior.app.activate_view(requested_view);
                        ui.ctx().request_repaint();
                    } else if let Some(view) = focused.filter(|view| *view != previous_view) {
                        behavior.app.state.switch_view(view);
                    }
                }
            });
        // Quick-Sight palette (Cmd+K) above the dock area.
        if let Some(action) =
            ui::quick_sight::show_palette(&ctx, &mut self.quick_sight, &self.quick_sight_index)
        {
            self.apply_quick_sight_action(action);
        }
        if self.quick_sight.open {
            self.state.text_input_focused = true;
        }
        // Persist startup-view edits made inside Settings during this frame and
        // wake egui immediately whenever view rendering or apply_keys queued work
        // after the top-of-frame drain_requests() pass.
        self.persist_startup_view_if_changed();
        self.persist_tiles_layout_if_changed(ctx.input(|i| i.pointer.any_down()));
        self.persist_viewport_popouts_if_changed();
        self.persist_sde_base_url_if_changed();
        self.persist_eve_logs_dir_if_changed();
        self.persist_daemon_logs_enabled_if_changed();
        if self.tiles_persist_pending_since.is_some()
            || self.viewport_persist_pending_since.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let pending_work = self.has_pending_work();
        // Deferred pop-out windows last: showing them
        // parks `state` into the bridge (reclaimed at
        // the top of the next root frame).
        self.show_popout_viewports(&ctx);
        // Final sync for eframe callbacks that run
        // after `ui()` returns: captures a demo toggle
        // made inside a view this frame (with pop-outs
        // parked this reads the same-mode placeholder,
        // which is the same truth).
        self.demo_mode = self.state.demo;
        if pending_work {
            ctx.request_repaint();
        }
    }
}

/// Render one detached workspace inside its deferred
/// pop-out window (#656): a small header with Redock,
/// then the EXISTING per-view `show` function on the
/// parked shared state (no ghost UI, no second
/// backends). Single-key shell navigation deliberately
/// does not run here - it belongs to the root window,
/// whose `collect_keys` reads root-viewport input only,
/// so keyboard focus stays per-window. This viewport's
/// own close button redocks HERE, in the child pass
/// (egui's documented pattern); the root poll in
/// `show_popout_viewports` is only a backup, because
/// eframe clears a viewport's events at the end of
/// that viewport's own pass and a child-first pass
/// could otherwise eat the Close before the root
/// ever sees it (#656 repair P2-1).
fn render_popout(ui: &mut egui::Ui, view: View, parked: &mut ParkedPopout) {
    if ui.ctx().input(|i| i.viewport().close_requested()) && parked.state.viewports.redock(view) {
        tracing::info!(
            "[UI] pop-out close requested in child pass; redocking view={}",
            view.label()
        );
    }
    egui::Panel::top(format!("popout_bar_{}", view.label()))
        .frame(
            egui::Frame::new()
                .fill(TOKENS.bg_panel)
                .stroke(chrome_hairline())
                .inner_margin(egui::Margin::symmetric(10, 5)),
        )
        .show_separator_line(false)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                chrome_heading(ui, view.label());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Redock")
                        .on_hover_text("Close this window and return the pane to the main window")
                        .clicked()
                    {
                        // No explicit Close command: the
                        // redock flag makes the shell stop
                        // showing this viewport next frame,
                        // which closes it (and is correct in
                        // embedded mode too, where this Ui is
                        // the root viewport).
                        tracing::info!("[UI] pop-out Redock clicked view={}", view.label());
                        parked.state.viewports.redock(view);
                    }
                });
            });
        });
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(TOKENS.bg_panel)
                .inner_margin(egui::Margin::same(10)),
        )
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(("popout", view.label()))
                .show(ui, |ui| match view {
                    View::Fittings => ui::fittings::show(
                        ui,
                        &mut parked.state,
                        &parked.resolver,
                        parked.fitting_types.as_deref(),
                        &parked.sde,
                        &mut parked.portraits,
                        parked.dogma.as_deref(),
                        parked.dogma_load_failed,
                        parked.gpu_formats,
                    ),
                    View::CombatAar => ui::combat_aar::show(
                        ui,
                        &mut parked.state,
                        &parked.resolver,
                        parked.fitting_types.as_deref(),
                        parked.dogma.as_deref(),
                        parked.gpu_formats,
                    ),
                    View::StarMap => {
                        if parked.starmap_load_failed {
                            ui.heading("Star Map");
                            ui.label(
                                "The bundled universe data failed to load, so the map is \
                             unavailable in this session. Restart Vardis to try again.",
                            );
                        } else {
                            let data = parked.starmap.as_ref().map(|(graph, picker)| {
                                ui::starmap::StarMapData {
                                    graph,
                                    picker,
                                    gpu_formats: parked.gpu_formats,
                                    location_link: parked.location_link,
                                }
                            });
                            ui::starmap::show(ui, &mut parked.state, data);
                        }
                    }
                    View::Intel => ui::intel::show(ui, &mut parked.state),
                    // detach() admits only the four views
                    // above; anything else stays docked and
                    // can never reach this window.
                    _ => {
                        ui.label("This view stays in the main window.");
                    }
                });
        });
}

/// `egui_tiles` behavior rendering each `View` pane with
/// the shell's existing per-view dispatch. Panes scroll
/// independently; a pointer press inside a pane records
/// it as the focused view so `state.view` follows the
/// dock focus for shortcuts and startup persistence.
struct ViewBehavior<'a> {
    app: &'a mut MimirApp,
    focused_view: Option<View>,
}

impl egui_tiles::Behavior<View> for ViewBehavior<'_> {
    fn pane_ui(
        &mut self,
        ui: &mut egui::Ui,
        _tile_id: egui_tiles::TileId,
        pane: &mut View,
    ) -> egui_tiles::UiResponse {
        let view = *pane;
        if ui.ui_contains_pointer() && ui.ctx().input(|i| i.pointer.any_pressed()) {
            self.focused_view = Some(view);
        }
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, TOKENS.bg_panel);
        let mut body = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("pane_body")
                .accessibility_role(egui::Role::Group)
                .accessibility_label(format!("{} pane", view.label()))
                .max_rect(rect.shrink(10.0)),
        );
        // A popped-out workspace renders only in its own
        // window (#656): the dock pane keeps its tiles
        // slot (layout persists untouched) and offers
        // the way back. Redocking restores this pane to
        // the real view on the next frame.
        if self.app.state.viewports.is_detached(view) {
            body.label("This workspace is open in its own window.");
            if body
                .button("Redock here")
                .on_hover_text("Close the pop-out window and show the pane here again")
                .clicked()
            {
                tracing::debug!("[UI] dock pane requested redock view={}", view.label());
                self.app.state.viewports.redock(view);
            }
            return egui_tiles::UiResponse::None;
        }
        egui::ScrollArea::vertical()
            .id_salt(("pane", view.label()))
            .show(&mut body, |ui| self.app.show_view_pane(ui, view));
        egui_tiles::UiResponse::None
    }

    fn simplification_options(&self) -> egui_tiles::SimplificationOptions {
        egui_tiles::SimplificationOptions {
            all_panes_must_have_tabs: true,
            ..Default::default()
        }
    }

    fn gap_width(&self, _style: &egui::Style) -> f32 {
        8.0
    }

    fn resize_stroke(&self, _style: &egui::Style, state: egui_tiles::ResizeState) -> egui::Stroke {
        match state {
            egui_tiles::ResizeState::Idle => egui::Stroke::NONE,
            egui_tiles::ResizeState::Hovering => chrome_hairline(),
            egui_tiles::ResizeState::Dragging => egui::Stroke::new(1.0, TOKENS.brass_sight),
        }
    }

    fn tab_bar_height(&self, _style: &egui::Style) -> f32 {
        28.0
    }

    fn tab_bar_color(&self, _visuals: &egui::Visuals) -> egui::Color32 {
        TOKENS.bg_panel
    }

    fn tab_bar_hline_stroke(&self, _visuals: &egui::Visuals) -> egui::Stroke {
        chrome_hairline()
    }

    fn tab_bg_color(
        &self,
        _visuals: &egui::Visuals,
        _tiles: &egui_tiles::Tiles<View>,
        _tile_id: egui_tiles::TileId,
        state: &egui_tiles::TabState,
    ) -> egui::Color32 {
        if state.active {
            TOKENS.bg_panel
        } else {
            egui::Color32::TRANSPARENT
        }
    }

    fn tab_outline_stroke(
        &self,
        _visuals: &egui::Visuals,
        _tiles: &egui_tiles::Tiles<View>,
        _tile_id: egui_tiles::TileId,
        state: &egui_tiles::TabState,
    ) -> egui::Stroke {
        if state.active {
            chrome_hairline()
        } else {
            egui::Stroke::NONE
        }
    }

    fn tab_text_color(
        &self,
        _visuals: &egui::Visuals,
        _tiles: &egui_tiles::Tiles<View>,
        _tile_id: egui_tiles::TileId,
        state: &egui_tiles::TabState,
    ) -> egui::Color32 {
        if state.active {
            TOKENS.brass_sight
        } else {
            TOKENS.text_muted
        }
    }

    fn tab_title_for_pane(&mut self, pane: &View) -> egui::WidgetText {
        egui::RichText::new(pane.label())
            .size(TOKENS.typography.small)
            .color(ui::tokens::INHERIT_TEXT_COLOR)
            .into()
    }

    fn on_tab_button(
        &mut self,
        tiles: &mut egui_tiles::Tiles<View>,
        tile_id: egui_tiles::TileId,
        response: egui::Response,
    ) -> egui::Response {
        if response.clicked() {
            if let Some(egui_tiles::Tile::Pane(view)) = tiles.get(tile_id) {
                self.focused_view = Some(*view);
            }
        }
        response
    }
}

impl MimirApp {
    /// Render one view's body (the pre-#652 central
    /// dispatch, now per dock pane).
    fn show_view_pane(&mut self, ui: &mut egui::Ui, view: View) {
        match view {
            View::Dashboard => ui::dashboard::show(
                ui,
                &mut self.state,
                &self.sde,
                &self.resolver,
                &mut self.portrait_textures,
                self.fitting_types
                    .as_deref()
                    .zip(self.dogma_catalogue.as_deref()),
            ),
            View::Characters => ui::characters::show(
                ui,
                &mut self.state,
                &self.resolver,
                &mut self.portrait_textures,
            ),
            View::Skills => {
                ui::skills::show(ui, &mut self.state, &self.sde, &mut self.portrait_textures)
            }
            View::Wallet => ui::wallet::show(ui, &mut self.state, &self.resolver),
            View::Assets => ui::assets::show(
                ui,
                &mut self.state,
                &self.resolver,
                &mut self.portrait_textures,
            ),
            View::Market => ui::market::show(
                ui,
                &mut self.state,
                &self.resolver,
                &mut self.portrait_textures,
                self.fitting_types.as_deref(),
            ),
            View::Industry => ui::industry::show(
                ui,
                &mut self.state,
                &self.resolver,
                self.industry_data.as_deref(),
                self.fitting_types.as_deref(),
            ),
            View::Planets => ui::planets::show(
                ui,
                &mut self.state,
                &self.resolver,
                self.planet_schematics.as_deref(),
            ),
            View::Fittings => ui::fittings::show(
                ui,
                &mut self.state,
                &self.resolver,
                self.fitting_types.as_deref(),
                &self.sde,
                &mut self.portrait_textures,
                self.dogma_catalogue.as_deref(),
                self.dogma_load_failed,
                self.wgpu_formats,
            ),
            View::Settings => ui::settings::show(ui, &mut self.state),
            View::Exploration => ui::exploration::show(ui, &mut self.state),
            View::Pantry => ui::pantry::show(
                ui,
                &mut self.state,
                &self.resolver,
                &mut self.portrait_textures,
            ),
            View::Mining => ui::mining::show(
                ui,
                &mut self.state,
                &self.resolver,
                self.fitting_types.as_deref(),
                self.dogma_catalogue.as_deref(),
            ),
            View::Corporation => ui::corporation::show(ui, &mut self.state, &self.resolver),
            View::CombatAar => ui::combat_aar::show(
                ui,
                &mut self.state,
                &self.resolver,
                self.fitting_types.as_deref(),
                self.dogma_catalogue.as_deref(),
                self.wgpu_formats,
            ),
            View::StarMap => {
                if self.starmap_load_failed {
                    ui.heading("Star Map");
                    ui.label(
                        "The bundled universe data failed to load, so the map is \
                         unavailable in this session. Restart Vardis to try again.",
                    );
                    return;
                }
                self.ensure_starmap_universe();
                // Location link from stored token scopes
                // (#645 repair, P2-5): the pill must be
                // right before Characters ever loads.
                let location_link = match self.state.active_character_id {
                    Some(character_id) => crate::starmap::waypoint_guard::location_link(
                        &self.active_token_scopes(character_id),
                        self.state.demo,
                    ),
                    None => crate::starmap::waypoint_guard::location_link(&[], self.state.demo),
                };
                let data = match (&self.starmap_universe, &self.starmap_picker) {
                    (Some(graph), Some(picker)) => Some(ui::starmap::StarMapData {
                        graph,
                        picker,
                        gpu_formats: self.wgpu_formats,
                        location_link,
                    }),
                    _ => None,
                };
                ui::starmap::show(ui, &mut self.state, data)
            }
            View::Intel => ui::intel::show(ui, &mut self.state),
        }
    }

    /// Build the shared Star Map universe + picker once
    /// (#645): the bundled real extract with the local
    /// SDE tables overlaid under a short DB lock (never
    /// held across `.await`; this is synchronous). A
    /// failure is cached for the shell lifetime
    /// (`starmap_load_failed`, the `dogma_load_failed`
    /// pattern from #640) so the parse + overlay is
    /// never retried every frame (#645 repair, P3).
    fn ensure_starmap_universe(&mut self) {
        if self.starmap_universe.is_some() || self.starmap_load_failed {
            return;
        }
        match self.state.gate_graph() {
            Some(graph) => {
                let shared = crate::starmap::UniverseGraph::shared_bundled();
                let picker = match &shared {
                    Some(base) if Arc::ptr_eq(base, &graph) => {
                        crate::starmap::StarPicker::shared_bundled()
                            .expect("shared picker builds from shared graph")
                    }
                    _ => Arc::new(crate::starmap::StarPicker::from_graph(&graph)),
                };
                tracing::info!(
                    "[STARMAP] universe ready systems={} gates={}",
                    graph.nodes().len(),
                    graph.gates().len()
                );
                self.starmap_picker = Some(picker);
                self.starmap_universe = Some(graph);
            }
            None => {
                self.starmap_load_failed = true;
                tracing::warn!("[EXPLORE] no complete map available");
            }
        }
    }

    /// Stored token scopes for one character (empty when
    /// no backends are wired, no token row exists, or
    /// the DB lock fails). Synchronous short lock, never
    /// held across `.await`.
    fn active_token_scopes(&self, character_id: i64) -> Vec<String> {
        let Some(backends) = self.backends.as_ref() else {
            return Vec::new();
        };
        match backends.db.lock() {
            Ok(conn) => match repositories::get_token_meta(&conn, character_id) {
                Ok(Some(meta)) => oauth::split_scopes(&meta.scopes),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        }
    }

    /// Start a confirmed autopilot waypoint write (#645).
    /// Re-runs the full `waypoint_guard` with the stored
    /// token scopes before any HTTP: ungranted sets the
    /// reauthorize panel state instead of sending.
    fn start_waypoint_write(&mut self, request: WaypointWriteRequest) {
        let character_id = request.character_id;
        let system_name = self
            .starmap_universe
            .as_ref()
            .and_then(|graph| graph.index_of(request.system_id))
            .and_then(|index| {
                self.starmap_universe
                    .as_ref()
                    .and_then(|graph| graph.node(index))
            })
            .map(|node| node.name.clone())
            .unwrap_or_else(|| "Unknown Location".to_string());
        // One pure decision gates every refusal before
        // any state write or HTTP (#645 repair, P2-4).
        let backends_wired = self.backends.is_some() && self.runtime.is_some();
        let granted = if backends_wired {
            self.active_token_scopes(character_id)
        } else {
            Vec::new()
        };
        match waypoint_start_decision(
            self.state.demo,
            self.state.starmap_waypoint_in_flight.is_some(),
            backends_wired,
            &granted,
        ) {
            WaypointStart::Proceed => {}
            WaypointStart::RefuseDemo => {
                tracing::warn!("[STARMAP] waypoint refused in demo mode");
                self.state.status_message = crate::starmap::waypoint_guard::WaypointError::DemoMode
                    .label()
                    .to_string();
                return;
            }
            WaypointStart::RefuseInFlight => {
                tracing::warn!("[STARMAP] waypoint refused: another send is in flight");
                self.state.status_message =
                    "A waypoint send is already in flight; wait for it to finish.".to_string();
                return;
            }
            WaypointStart::RefuseNoBackends => {
                self.state.status_message =
                    "Waypoint send unavailable: live backends not wired.".to_string();
                return;
            }
            WaypointStart::RefuseScope => {
                let error = crate::starmap::waypoint_guard::WaypointError::ScopeNotGranted;
                tracing::info!(
                    "[STARMAP] waypoint refused character_id={} error={:?}",
                    character_id,
                    error
                );
                self.state.starmap_waypoint_needs_reauthorize = true;
                self.state.status_message = error.label().to_string();
                return;
            }
        }
        let (Some(backends), Some(runtime)) = (self.backends.as_ref(), self.runtime.as_ref())
        else {
            self.state.status_message =
                "Waypoint send unavailable: live backends not wired.".to_string();
            return;
        };
        self.state.starmap_waypoint_generation =
            self.state.starmap_waypoint_generation.wrapping_add(1);
        let generation = self.state.starmap_waypoint_generation;
        self.state.starmap_waypoint_in_flight = Some(WaypointWriteInFlight {
            character_id,
            generation,
        });
        let esi = backends.esi.clone();
        let tx = self.tx.clone();
        let (add_to_beginning, clear_other) = request.action.esi_flags();
        let destination_id = request.system_id;
        tracing::info!(
            "[STARMAP] waypoint send started character_id={} target={} generation={}",
            character_id,
            system_name,
            generation
        );
        runtime.spawn(async move {
            let outcome = match endpoints::set_autopilot_waypoint(
                &esi,
                character_id,
                destination_id,
                add_to_beginning,
                clear_other,
            )
            .await
            {
                Ok(()) => WaypointWriteOutcome::Sent,
                Err(error) => {
                    let (class, reauthorize) = endpoints::classify_write_error(&error, false);
                    tracing::warn!(
                        "[STARMAP] waypoint send failed class={:?} error={}",
                        class,
                        error
                    );
                    if reauthorize {
                        WaypointWriteOutcome::NeedsReauthorize
                    } else {
                        WaypointWriteOutcome::Failed
                    }
                }
            };
            tx.send(BackendMsg::WaypointWriteDone {
                character_id,
                generation,
                outcome,
                system_name,
            });
        });
    }
}

impl Drop for MimirApp {
    fn drop(&mut self) {
        // Bounded join: the worker checks its stop flag at least
        // every 200 ms, so this never hangs app exit or tests.
        self.stop_log_worker();
    }
}

impl eframe::App for MimirApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.reclaim_popout_state();
        self.tray.ensure_started();
        self.start_hud_backend();
        self.sync_shortcuts();
        self.begin_frame(ctx);
        #[cfg(target_os = "macos")]
        self.sync_multibox(ctx, _frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // #640/#645: GPU canvases render through egui_wgpu
        // paint callbacks only when this frame carries a
        // RenderState; their pipelines must target this
        // frame's actual color AND depth formats. egui-wgpu
        // 0.37 exposes no depth accessor on RenderState,
        // so depth is derived with the same public mapping
        // eframe applies to NativeOptions (main.rs sets
        // depth_buffer 32, stencil default 0 ->
        // Depth32Float; pinned by a unit test).
        self.wgpu_formats =
            frame
                .wgpu_render_state()
                .map(|state| crate::ui::canvases::GpuFormats {
                    color: state.target_format,
                    depth: eframe::egui_wgpu::depth_format_from_bits(32, 0),
                });
        self.paint_shell(ui);
    }

    fn persist_egui_memory(&self) -> bool {
        // Read the never-parked flag, NOT `state.demo`:
        // eframe calls this from autosave/exit AFTER
        // `ui()` returns, when a pop-out frame has
        // parked the real state and `self.state` is
        // only the placeholder (#656 repair P1-3).
        !self.demo_mode
    }
}

#[cfg(test)]
mod offline_gate_route;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::Standing as StandingModel;

    fn selected_state() -> (AppState, MarketSelection) {
        let mut state = AppState::new(false);
        state.active_character_id = Some(42);
        state.set_market_selection(34, "Tritanium".to_string());
        let selection = MarketSelection {
            type_id: 34,
            type_name: "Tritanium".to_string(),
            region_id: state.market_region_id,
            character_id: Some(42),
        };
        (state, selection)
    }

    #[test]
    fn market_result_identity_requires_all_four_matches() {
        let (state, selection) = selected_state();
        let gen = state.market_generation;
        assert!(market_result_matches(&state, gen, &selection));
        // Nothing selected can never match.
        assert!(!market_result_matches(
            &AppState::new(false),
            gen,
            &selection
        ));
        // Each single mismatch alone drops the result.
        assert!(!market_result_matches(
            &state,
            gen.wrapping_add(1),
            &selection
        ));
        assert!(!market_result_matches(
            &state,
            gen,
            &MarketSelection {
                type_id: 35,
                ..selection.clone()
            }
        ));
        assert!(!market_result_matches(
            &state,
            gen,
            &MarketSelection {
                region_id: 10000043,
                ..selection.clone()
            }
        ));
        assert!(!market_result_matches(
            &state,
            gen,
            &MarketSelection {
                character_id: None,
                ..selection.clone()
            }
        ));
        assert!(!market_result_matches(
            &state,
            gen,
            &MarketSelection {
                character_id: Some(7),
                ..selection
            }
        ));
    }

    #[test]
    fn planetary_result_identity_requires_all_three_matches() {
        let mut state = AppState::new(false);
        state.active_character_id = Some(42);
        state.set_planetary_selection(700000001);
        let gen = state.planetary_generation;
        let selection = PlanetSelection {
            character_id: 42,
            planet_id: 700000001,
        };
        assert!(planetary_result_matches(&state, gen, &selection));
        // Nothing selected can never match, even at the same generation.
        let mut unselected = AppState::new(false);
        unselected.active_character_id = Some(42);
        unselected.planetary_generation = gen;
        assert!(!planetary_result_matches(&unselected, gen, &selection));
        // Each single mismatch alone drops the result.
        assert!(!planetary_result_matches(
            &state,
            gen.wrapping_add(1),
            &selection
        ));
        assert!(!planetary_result_matches(
            &state,
            gen,
            &PlanetSelection {
                planet_id: 700000002,
                ..selection
            }
        ));
        assert!(!planetary_result_matches(
            &state,
            gen,
            &PlanetSelection {
                character_id: 7,
                ..selection
            }
        ));
    }

    #[test]
    fn market_lookup_freshness_requires_generation_and_current_text() {
        let (mut state, _) = selected_state();
        state.market_search = "  Tritanium ".to_string();
        let gen = state.market_lookup_generation;
        assert!(market_lookup_is_current(&state, gen, "Tritanium"));
        assert!(!market_lookup_is_current(
            &state,
            gen.wrapping_add(1),
            "Tritanium"
        ));
        assert!(!market_lookup_is_current(&state, gen, "Pyerite"));
        assert!(!market_lookup_is_current(&state, gen, "  Tritanium "));
    }

    fn fitting(id: i64) -> CharacterFitting {
        CharacterFitting {
            fitting_id: id,
            ..CharacterFitting::default()
        }
    }

    #[test]
    fn fittings_selection_survives_unless_ok_list_proves_it_gone() {
        let present = Ok(vec![fitting(1), fitting(2)]);
        // A surviving selection is kept.
        assert!(!fittings_selection_is_stale(Some(2), &present));
        // A successful list without the selection clears it.
        assert!(fittings_selection_is_stale(Some(3), &present));
        // No selection is never stale.
        assert!(!fittings_selection_is_stale(None, &present));
        // A failed list proves nothing: the selection survives.
        let failed: SectionResult<Vec<CharacterFitting>> = Err(SectionError {
            message: "fittings request failed".to_string(),
            needs_reauthorize: false,
        });
        assert!(!fittings_selection_is_stale(Some(3), &failed));
        // An empty successful list proves every selection gone.
        assert!(fittings_selection_is_stale(Some(1), &Ok(Vec::new())));
    }

    #[test]
    fn fittings_observed_reauthorize_blocks_shortcut_only_on_scope_refusal() {
        let fittings_scope = vec!["esi-fittings.read_fittings.v1".to_string()];
        let other_scope = vec!["esi-assets.read_assets.v1".to_string()];
        let mut state = AppState::new(false);
        // Nothing loaded yet: shortcut allowed.
        assert!(!fittings_stepup_observed(&fittings_scope, &state));
        state.fittings = LoadState::Ready(FittingsData {
            fittings: Err(SectionError {
                message: "fittings request failed".to_string(),
                needs_reauthorize: true,
            }),
        });
        // Scope refusal + fittings request blocks the shortcut.
        assert!(fittings_stepup_observed(&fittings_scope, &state));
        // An unrelated request is not blocked by the fittings arm.
        assert!(!fittings_stepup_observed(&other_scope, &state));
        // A plain (non-scope) failure does not block it.
        state.fittings = LoadState::Ready(FittingsData {
            fittings: Err(SectionError {
                message: "fittings request failed".to_string(),
                needs_reauthorize: false,
            }),
        });
        assert!(!fittings_stepup_observed(&fittings_scope, &state));
        // A loaded list does not block it.
        state.fittings = LoadState::Ready(FittingsData {
            fittings: Ok(vec![fitting(1)]),
        });
        assert!(!fittings_stepup_observed(&fittings_scope, &state));
    }

    #[test]
    fn structures_observed_reauthorize_blocks_shortcut_only_when_flag_set() {
        let structures_scope = vec!["esi-universe.read_structures.v1".to_string()];
        let other_scope = vec!["esi-assets.read_assets.v1".to_string()];
        let mut state = AppState::new(false);
        // Flag unset: shortcut allowed.
        assert!(!structures_stepup_observed(&structures_scope, &state));
        // Flag set + structures request blocks the shortcut.
        state.structures_needs_reauthorize = true;
        assert!(structures_stepup_observed(&structures_scope, &state));
        // An unrelated request is not blocked by the structures arm.
        assert!(!structures_stepup_observed(&other_scope, &state));
    }

    #[test]
    fn fittings_write_stepup_observed_needs_scope_and_flag() {
        let write_scope = vec!["esi-fittings.write_fittings.v1".to_string()];
        let read_scope = vec!["esi-fittings.read_fittings.v1".to_string()];
        let mut state = AppState::new(false);
        // Flag unset: shortcut allowed even for the write scope.
        assert!(!fittings_write_stepup_observed(&write_scope, &state));
        // Flag set + write scope request blocks the shortcut.
        state.fittings_write_needs_reauthorize = true;
        assert!(fittings_write_stepup_observed(&write_scope, &state));
        // The read scope alone never triggers the write arm.
        assert!(!fittings_write_stepup_observed(&read_scope, &state));
        // Flag clear again: shortcut allowed.
        state.fittings_write_needs_reauthorize = false;
        assert!(!fittings_write_stepup_observed(&write_scope, &state));
    }

    #[test]
    fn fitting_write_landing_drops_whole_on_character_mismatch() {
        let mut state = AppState::new(false);
        state.active_character_id = Some(42);
        let outcomes = [
            FittingWriteOutcome::Saved { fitting_id: 7 },
            FittingWriteOutcome::Deleted { fitting_id: 7 },
            FittingWriteOutcome::Failed {
                class: WriteFailureClass::Unknown,
                needs_reauthorize: false,
            },
        ];
        for outcome in outcomes {
            for kind in [FittingWriteKind::Save, FittingWriteKind::Delete] {
                let landing = decide_fitting_write_landing(
                    &state,
                    7,
                    kind,
                    state.fittings_write_generation,
                    &outcome,
                );
                assert!(landing.stale, "mismatch drops whole");
                assert_eq!(landing.status, None, "no status on a stale landing");
                assert!(!landing.queue_refresh, "no refresh on a stale landing");
                assert_eq!(landing.record_pending, None);
                assert!(!landing.set_reauthorize);
            }
        }
        // Generation mismatch with matching character also drops whole.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            state.fittings_write_generation.wrapping_add(1),
            &FittingWriteOutcome::Saved { fitting_id: 7 },
        );
        assert!(landing.stale, "generation mismatch drops whole");
        assert_eq!(landing.status, None);
        assert!(!landing.queue_refresh);
        assert_eq!(landing.record_pending, None);
    }

    #[test]
    fn fitting_write_landing_matrix_on_match() {
        let mut state = AppState::new(false);
        state.active_character_id = Some(42);
        let gen = state.fittings_write_generation;
        // Saved: refresh queued, pending selection recorded.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            gen,
            &FittingWriteOutcome::Saved { fitting_id: 4242 },
        );
        assert!(!landing.stale);
        assert_eq!(
            landing.status.as_deref(),
            Some("Saved the fitting to EVE. Refreshing your fitting list...")
        );
        assert!(landing.queue_refresh);
        assert_eq!(landing.record_pending, Some((42, 4242)));
        // Deleted: refresh queued, no pending selection.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Delete,
            gen,
            &FittingWriteOutcome::Deleted { fitting_id: 4242 },
        );
        assert_eq!(
            landing.status.as_deref(),
            Some("Deleted the fitting from EVE. Refreshing your fitting list...")
        );
        assert!(landing.queue_refresh);
        assert_eq!(landing.record_pending, None);
        // Unknown: refresh queued (the reconciliation), no pending.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            gen,
            &FittingWriteOutcome::Failed {
                class: WriteFailureClass::Unknown,
                needs_reauthorize: false,
            },
        );
        assert!(landing.queue_refresh);
        assert_eq!(landing.record_pending, None);
        assert!(!landing.set_reauthorize);
        // Definitive: no refresh, no pending.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            gen,
            &FittingWriteOutcome::Failed {
                class: WriteFailureClass::Definitive,
                needs_reauthorize: false,
            },
        );
        assert!(!landing.queue_refresh);
        assert_eq!(landing.record_pending, None);
        // Reauthorize failure: flag set, no refresh.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            gen,
            &FittingWriteOutcome::Failed {
                class: WriteFailureClass::Definitive,
                needs_reauthorize: true,
            },
        );
        assert!(landing.set_reauthorize);
        assert!(!landing.queue_refresh);
        // NotSent: no refresh.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            gen,
            &FittingWriteOutcome::Failed {
                class: WriteFailureClass::NotSent,
                needs_reauthorize: false,
            },
        );
        assert!(!landing.queue_refresh);
        // AlreadyGone: refresh queued.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Delete,
            gen,
            &FittingWriteOutcome::Failed {
                class: WriteFailureClass::AlreadyGone,
                needs_reauthorize: false,
            },
        );
        assert!(landing.queue_refresh);
        // RateLimited: no refresh.
        let landing = decide_fitting_write_landing(
            &state,
            42,
            FittingWriteKind::Save,
            gen,
            &FittingWriteOutcome::Failed {
                class: WriteFailureClass::RateLimited { reset_secs: 42 },
                needs_reauthorize: false,
            },
        );
        assert!(!landing.queue_refresh);
    }

    #[test]
    fn fitting_write_status_wording_matches_the_locked_table() {
        use FittingWriteKind::{Delete, Save};
        // Reauthorize row (either kind).
        assert_eq!(
            fitting_write_status_message(Save, WriteFailureClass::Definitive, true),
            "EVE refused the save: this character has not granted fitting changes. Re-authorize in the Fittings view."
        );
        assert_eq!(
            fitting_write_status_message(Delete, WriteFailureClass::Definitive, true),
            "EVE refused the delete: this character has not granted fitting changes. Re-authorize in the Fittings view."
        );
        // NotSent row (same for both kinds).
        for kind in [Save, Delete] {
            assert_eq!(
                fitting_write_status_message(kind, WriteFailureClass::NotSent, false),
                "Nothing was sent to EVE. Check the connection and try again."
            );
        }
        // Definitive 4xx row.
        assert_eq!(
            fitting_write_status_message(Save, WriteFailureClass::Definitive, false),
            "EVE refused the save and nothing was saved. See the log for details."
        );
        assert_eq!(
            fitting_write_status_message(Delete, WriteFailureClass::Definitive, false),
            "EVE refused the delete and nothing was deleted. See the log for details."
        );
        // AlreadyGone row (delete 404).
        assert_eq!(
            fitting_write_status_message(Delete, WriteFailureClass::AlreadyGone, false),
            "That fitting is already gone from EVE. Refreshing your fitting list..."
        );
        // RateLimited row, {s} = 42 per design section 9.2.
        assert_eq!(
            fitting_write_status_message(
                Save,
                WriteFailureClass::RateLimited { reset_secs: 42 },
                false
            ),
            "EVE is rate-limiting requests. Nothing was saved; wait 42 seconds and try again."
        );
        assert_eq!(
            fitting_write_status_message(
                Delete,
                WriteFailureClass::RateLimited { reset_secs: 42 },
                false
            ),
            "EVE is rate-limiting requests. Nothing was deleted; wait 42 seconds and try again."
        );
        // A missing reset header arrives as 0; never "wait 0 seconds".
        assert_eq!(
            fitting_write_status_message(
                Save,
                WriteFailureClass::RateLimited { reset_secs: 0 },
                false
            ),
            "EVE is rate-limiting requests. Nothing was saved; wait a few seconds and try again."
        );
        // Unknown row.
        assert_eq!(
            fitting_write_status_message(Save, WriteFailureClass::Unknown, false),
            "The save may or may not have reached EVE. Check the refreshed fitting list before saving again, so you do not create a duplicate."
        );
        assert_eq!(
            fitting_write_status_message(Delete, WriteFailureClass::Unknown, false),
            "The delete may or may not have reached EVE. Check the refreshed fitting list; if the fitting is still there, you can delete it again."
        );
    }

    #[test]
    fn fitting_write_start_refusals_follow_design_order() {
        // Every input permissive: the write may start.
        let ready = FittingWriteStart {
            demo: false,
            auth_busy: false,
            flight_active: false,
            character_known: true,
            is_active: true,
            backends_wired: true,
            scope_granted: true,
        };
        assert_eq!(decide_fitting_write_start(ready), None);
        // Each single blocker refuses with its own kind; removing
        // any one guard must fail this table (the reviewer F1
        // mutations: single-flight, scope pre-check, demo).
        let cases: Vec<(FittingWriteStart, FittingWriteRefusal)> = vec![
            (
                FittingWriteStart {
                    demo: true,
                    ..ready
                },
                FittingWriteRefusal::Demo,
            ),
            (
                FittingWriteStart {
                    auth_busy: true,
                    ..ready
                },
                FittingWriteRefusal::AuthBusy,
            ),
            (
                FittingWriteStart {
                    flight_active: true,
                    ..ready
                },
                FittingWriteRefusal::FlightActive,
            ),
            (
                FittingWriteStart {
                    character_known: false,
                    ..ready
                },
                FittingWriteRefusal::UnknownCharacter,
            ),
            (
                FittingWriteStart {
                    is_active: false,
                    ..ready
                },
                FittingWriteRefusal::NotActive,
            ),
            (
                FittingWriteStart {
                    backends_wired: false,
                    ..ready
                },
                FittingWriteRefusal::BackendsMissing,
            ),
            (
                FittingWriteStart {
                    scope_granted: false,
                    ..ready
                },
                FittingWriteRefusal::ScopeAbsent,
            ),
        ];
        for (start, want) in cases {
            assert_eq!(decide_fitting_write_start(start), Some(want));
        }
        // Order: earlier refusals win over later ones, so a demo
        // session with a flight active and no scope still reports
        // the demo refusal, and missing backends outrank the
        // scope (whose evidence needs the backends to exist).
        assert_eq!(
            decide_fitting_write_start(FittingWriteStart {
                demo: true,
                flight_active: true,
                scope_granted: false,
                ..ready
            }),
            Some(FittingWriteRefusal::Demo)
        );
        assert_eq!(
            decide_fitting_write_start(FittingWriteStart {
                backends_wired: false,
                scope_granted: false,
                ..ready
            }),
            Some(FittingWriteRefusal::BackendsMissing)
        );
        // Locked wording pins (independent literals).
        assert_eq!(
            FittingWriteRefusal::Demo.status_message(),
            "Demo mode uses sample data. Saving or deleting fittings in EVE is disabled."
        );
        assert_eq!(
            FittingWriteRefusal::FlightActive.status_message(),
            "A fitting change is already in progress. Wait for it to finish."
        );
        assert_eq!(
            FittingWriteRefusal::ScopeAbsent.status_message(),
            "Saving and deleting fittings needs one more EVE permission. Re-authorize in the Fittings view."
        );
    }

    #[test]
    fn pending_fitting_selection_is_judged_by_first_ok_refresh_only() {
        let pending = Some((42, 4242));
        let contains = Ok(vec![fitting(4242)]);
        let (keep, select) = apply_pending_fitting_selection(pending, 42, &contains);
        assert_eq!(keep, None, "judged pending is consumed");
        assert_eq!(select, Some(4242), "a contained id is selected");
        let missing = Ok(vec![fitting(1)]);
        let (keep, select) = apply_pending_fitting_selection(pending, 42, &missing);
        assert_eq!(keep, None, "a missing id consumes without selecting");
        assert_eq!(select, None);
        let failed: SectionResult<Vec<CharacterFitting>> = Err(SectionError {
            message: "fittings request failed".to_string(),
            needs_reauthorize: false,
        });
        let (keep, select) = apply_pending_fitting_selection(pending, 42, &failed);
        assert_eq!(
            keep,
            Some((42, 4242)),
            "an Err list keeps the pending value"
        );
        assert_eq!(select, None);
        let (keep, select) = apply_pending_fitting_selection(pending, 7, &contains);
        assert_eq!(
            keep,
            Some((42, 4242)),
            "a refresh for another character ignores the pending value"
        );
        assert_eq!(select, None);
        let (keep, select) = apply_pending_fitting_selection(None, 42, &contains);
        assert_eq!(keep, None);
        assert_eq!(select, None);
    }

    #[test]
    fn view_key_hints_keep_digits_and_give_exploration_e() {
        assert_eq!(view_key_hint(View::Dashboard), "1");
        assert_eq!(view_key_hint(View::Fittings), "9");
        assert_eq!(view_key_hint(View::Settings), "0");
        assert_eq!(view_key_hint(View::Exploration), "E");
        // Views past the eleventh keep the placeholder: index-based
        // keys give Pantry and Mining no digit (cards #642/#648).
        assert_eq!(view_key_hint(View::Pantry), "\u{b7}");
        assert_eq!(view_key_hint(View::Mining), "\u{b7}");
        // Corporation (card #649) also takes no single key.
        assert_eq!(view_key_hint(View::Corporation), "\u{b7}");
        // Star Map (card #645) likewise: rail and Quick-Sight only.
        assert_eq!(view_key_hint(View::StarMap), "\u{b7}");
        // Combat AAR (card #641) likewise takes no single key.
        assert_eq!(view_key_hint(View::CombatAar), "\u{b7}");
        // Intel (card #647) likewise takes no digit.
        assert_eq!(view_key_hint(View::Intel), "\u{b7}");
        let mut hints: Vec<&str> = View::ALL.iter().map(|v| view_key_hint(*v)).collect();
        assert_eq!(hints.len(), 17);
        hints.sort_unstable();
        hints.dedup();
        assert_eq!(
            hints.len(),
            12,
            "bound keys are unique; unbound views share the placeholder"
        );
    }

    #[test]
    fn same_build_release_spawn_uses_official_default_and_gates_demo_and_in_flight() {
        // Demo never spawns, even with a URL configured.
        assert!(!should_spawn_sde_sync(
            true,
            "http://127.0.0.1:9/sde",
            false
        ));
        // Blank selects the official service.
        assert!(should_spawn_sde_sync(false, "", false));
        assert!(should_spawn_sde_sync(false, "   ", false));
        // Live with a configured URL spawns.
        assert!(should_spawn_sde_sync(
            false,
            "http://127.0.0.1:9/sde",
            false
        ));
        // An in-flight sync blocks a second spawn.
        assert!(!should_spawn_sde_sync(
            false,
            "http://127.0.0.1:9/sde",
            true
        ));
    }

    #[test]
    fn demo_app_state_defaults_cannot_trigger_sde_sync() {
        let mut state = AppState::new(true);
        assert!(state.demo);
        assert!(!state.sde_sync_requested);
        assert!(!state.sde_sync_in_flight);
        // Even a URL typed into a demo session cannot trigger sync.
        state.sde_base_url = "http://127.0.0.1:9/sde".to_string();
        state.sde_sync_requested = true;
        assert!(!should_spawn_sde_sync(
            state.demo,
            &state.sde_base_url,
            state.sde_sync_in_flight
        ));
        // Live defaults select the official service.
        let live = AppState::new(false);
        assert!(should_spawn_sde_sync(
            live.demo,
            &live.sde_base_url,
            live.sde_sync_in_flight
        ));
    }

    #[test]
    fn corp_fetch_gate_blocks_demo_in_flight_and_no_character() {
        // Card #649: demo issues zero network calls, and a
        // second spawn can never overlap a running round.
        assert!(should_spawn_corp_fetch(false, false, Some(1)));
        assert!(!should_spawn_corp_fetch(true, false, Some(1)));
        assert!(!should_spawn_corp_fetch(false, true, Some(1)));
        assert!(!should_spawn_corp_fetch(false, false, None));
        assert!(!should_spawn_corp_fetch(true, true, None));
    }

    #[test]
    fn corp_fetch_requested_mid_flight_defers_instead_of_dropping() {
        // Repair P2-1: a request arriving while a round is in
        // flight (the character-switch-mid-fetch scenario)
        // defers with its flag retained, so the CorpFetched
        // landing re-triggers it for the new context. Demo and
        // no-character requests are the only drops.
        assert_eq!(corp_fetch_gate(false, false, Some(1)), CorpFetchGate::Spawn);
        assert_eq!(corp_fetch_gate(false, true, Some(1)), CorpFetchGate::Defer);
        assert_eq!(corp_fetch_gate(true, true, Some(1)), CorpFetchGate::Drop);
        assert_eq!(corp_fetch_gate(true, false, Some(1)), CorpFetchGate::Drop);
        assert_eq!(corp_fetch_gate(false, true, None), CorpFetchGate::Drop);
        assert_eq!(corp_fetch_gate(false, false, None), CorpFetchGate::Drop);
    }

    #[test]
    fn daemon_decision_helpers_cover_every_demo_opt_in_combination() {
        // Log watcher: only live + enabled runs.
        assert!(should_run_log_watcher(false, true));
        assert!(!should_run_log_watcher(false, false));
        assert!(!should_run_log_watcher(true, true));
        assert!(!should_run_log_watcher(true, false));
        // Clipboard guard: only live + opt-in may poll.
        for (demo, opt_in, expected) in [
            (false, true, true),
            (false, false, false),
            (true, true, false),
            (true, false, false),
        ] {
            assert_eq!(
                ClipboardGuard {
                    demo,
                    clipboard_opt_in: opt_in
                }
                .may_poll(),
                expected,
                "demo={demo} opt_in={opt_in}"
            );
        }
        let (game, chat) = eve_log_subdirs("/tmp/eve/logs");
        assert!(game.ends_with("Gamelogs") && chat.ends_with("Chatlogs"));
    }

    #[test]
    fn app_state_daemon_defaults_keep_clipboard_off() {
        for demo in [false, true] {
            let state = AppState::new(demo);
            assert!(!state.clipboard_opt_in, "clipboard must default off");
            assert!(state.daemon_logs_enabled);
            assert!(state.clipboard_suggestion.is_none());
            assert!(state.recent_log_events.is_empty());
            assert_eq!(state.daemon_event_count, 0);
            assert!(!state.eve_logs_dir.trim().is_empty());
        }
        let mut demo_state = AppState::new(false);
        demo_state.clipboard_opt_in = true;
        crate::demo::data::seed_demo_state(&mut demo_state);
        assert!(!demo_state.clipboard_opt_in);
        assert!(demo_state.clipboard_suggestion.is_none());
    }

    #[test]
    fn clipboard_hash_dedupe_surfaces_same_text_once() {
        let types = FittingTypes::from_json(
            r#"{"types":[{"typeId":587,"typeName":"Rifter","categoryId":6,"slotEffects":[]}]}"#,
        )
        .expect("fixture catalogue");
        let guard = ClipboardGuard {
            demo: false,
            clipboard_opt_in: true,
        };
        let mut last_hash = 0u64;
        let mut surfaced = 0usize;
        for _ in 0..2 {
            let kind = poll_clipboard_once(guard, &types, || {
                let text = "[Rifter, Brawl]\n200mm AutoCannon I\n";
                let hash = clipboard_text_hash(text);
                if hash == last_hash {
                    return None;
                }
                last_hash = hash;
                Some(text.to_string())
            });
            if kind.is_some() {
                surfaced += 1;
            }
        }
        assert_eq!(surfaced, 1, "same clipboard text must surface once");
        assert_ne!(last_hash, 0);
    }

    // #641 repair (P1-1/P2-3): landing fencing is a pure
    // decision over the identity captured at request
    // time. Every mismatch drops; a different selected
    // encounter persists without displaying.
    #[test]
    fn aar_landing_disposition_fences_character_encounter_and_generation() {
        let key = "2026.11.28 10:00:00|3|100|20|9";
        assert_eq!(
            aar_landing_disposition(false, 7, 7, 42, Some(42), key, Some(key)),
            AarLanding::PersistAndShow
        );
        // Demo, stale generation, wrong/absent character.
        assert_eq!(
            aar_landing_disposition(true, 7, 7, 42, Some(42), key, Some(key)),
            AarLanding::DropStale
        );
        assert_eq!(
            aar_landing_disposition(false, 6, 7, 42, Some(42), key, Some(key)),
            AarLanding::DropStale
        );
        assert_eq!(
            aar_landing_disposition(false, 7, 7, 42, Some(43), key, Some(key)),
            AarLanding::DropStale
        );
        assert_eq!(
            aar_landing_disposition(false, 7, 7, 42, None, key, Some(key)),
            AarLanding::DropStale
        );
        // Same pilot, user moved to another fight (or
        // none selected): persist to its own report,
        // never show under the wrong encounter.
        assert_eq!(
            aar_landing_disposition(false, 7, 7, 42, Some(42), key, Some("other|1|2|3|4")),
            AarLanding::PersistOnly
        );
        assert_eq!(
            aar_landing_disposition(false, 7, 7, 42, Some(42), key, None),
            AarLanding::PersistOnly
        );
    }

    // #641 repair (P2-5): the frozen evidence summary
    // carries typed damage, correlation, resist holes,
    // the evidence score, and the attached baseline —
    // never bare totals alone.
    #[test]
    fn aar_evidence_summary_carries_typed_correlation_holes_and_baseline() {
        let types = crate::names::fitting_types::FittingTypes::load_bundled().expect("catalogue");
        let event = |body: &str| {
            crate::combat_aar::parse_combat_body(body, Some("2026.11.28 10:00:00"))
                .expect("fixture parses")
        };
        let encounter = crate::combat_aar::Encounter {
            started_at: Some("2026.11.28 10:00:00".to_string()),
            events: vec![event("500 from Pilot Alpha - Scourge Light Missile - Hits")],
        };
        let defense = crate::combat_aar::DefenseProfile {
            shield: crate::combat_aar::DefenseLayer {
                hp: 1000.0,
                resists_percent: [0.0, 20.0, 40.0, 50.0],
            },
            armor: crate::combat_aar::DefenseLayer {
                hp: 1000.0,
                resists_percent: [50.0, 35.0, 25.0, 10.0],
            },
            hull: crate::combat_aar::DefenseLayer {
                hp: 1000.0,
                resists_percent: [33.0, 33.0, 33.0, 33.0],
            },
            tank_layer: 1,
        };
        let baseline = crate::combat_aar::FitInventory {
            hull_type_id: 587,
            hull_name: "Rifter".to_string(),
            fit_name: "Brawler".to_string(),
            items: Vec::new(),
            complete: true,
        };
        let summary = aar_evidence_summary(
            &encounter,
            &types,
            &[],
            Some(&defense),
            None,
            Some(&baseline),
        );
        assert!(summary.contains("Typed incoming damage:"), "{summary}");
        assert!(summary.contains("Kinetic 100%"), "{summary}");
        assert!(summary.contains("Correlation: correlated"), "{summary}");
        assert!(summary.contains("NPC split unavailable"), "{summary}");
        assert!(summary.contains("shield lowest EM 0%"), "{summary}");
        assert!(
            summary.contains("Evidence score: not assessed yet"),
            "{summary}"
        );
        assert!(
            summary.contains("Baseline fit attached: Brawler on Rifter"),
            "{summary}"
        );
        assert!(summary.contains("Pilot Alpha dealt"), "{summary}");
    }

    // #650 repair (P2-3): a failing campaigns landing
    // through the REAL shell drain keeps the prior
    // snapshot, records the error + staleness, and
    // leaves wallet/skills byte-untouched.
    #[test]
    fn campaigns_failed_landing_keeps_snapshot_and_other_sections() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        let seeded = crate::campaigns::demo_snapshot(1000);
        app.state.campaigns.on_success(seeded.clone());
        app.campaigns_fetch_in_flight = true;
        let wallet_before = format!("{:?}", app.state.wallet);
        let skills_before = format!("{:?}", app.state.skills);
        app.tx.send(BackendMsg::CampaignsFetched {
            result: Err("ESI 503".to_string()),
        });
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
            app.show_shell_for_kittest(ui);
        });
        output.textures_delta.clear();
        assert!(!app.campaigns_fetch_in_flight, "landing clears the flag");
        assert_eq!(
            app.state.campaigns.snapshot.as_ref(),
            Some(&seeded),
            "prior snapshot wins on failure"
        );
        assert_eq!(app.state.campaigns.last_error.as_deref(), Some("ESI 503"));
        assert!(app.state.campaigns.failed_at_unix.is_some());
        let label = crate::campaigns::staleness_label(
            1000 + crate::campaigns::STALE_THRESHOLD_SECS + 60,
            1000,
        );
        assert!(label.starts_with("stale"), "staleness badge data: {label}");
        assert_eq!(
            format!("{:?}", app.state.wallet),
            wallet_before,
            "wallet state untouched by campaigns failure"
        );
        assert_eq!(
            format!("{:?}", app.state.skills),
            skills_before,
            "skills state untouched by campaigns failure"
        );
    }

    #[derive(Default)]
    struct CountingKeys {
        reads: std::sync::atomic::AtomicUsize,
        present: bool,
    }

    impl CountingKeys {
        fn reads(&self) -> usize {
            self.reads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl crate::ai::SecretStore for CountingKeys {
        fn has_key(&self) -> bool {
            self.get_key().is_some()
        }

        fn get_key(&self) -> Option<String> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.present.then(|| "fixture".into())
        }

        fn set_key(&self, _: &str) -> Result<(), String> {
            panic!("unexpected key save")
        }

        fn delete_key(&self) -> Result<(), String> {
            panic!("unexpected key removal")
        }
    }

    #[test]
    fn ai_key_is_unread_at_startup_during_navigation_and_on_idle_frames() {
        use egui_kittest::kittest::Queryable;

        let keys = Arc::new(CountingKeys {
            present: true,
            ..Default::default()
        });
        let mut app = MimirApp::with_ai_secrets(false, Arc::default(), None, None, keys.clone());
        assert_eq!(keys.reads(), 0, "startup");
        app.state.daemon_logs_enabled = false;
        app.state.combat_aar.ai_mode = crate::ai::AiMode::Byok;
        app.state.combat_aar.ai_model = "test".into();
        app.state.session.open = true;
        app.state.session_briefing.open = true;
        app.state.combat_aar.tab = crate::app::state::AarTab::Coaching;
        app.state.push_log_event(LogEvent {
            source: crate::daemon::LogSource::GameLog,
            kind: crate::daemon::LogEventKind::Combat,
            timestamp: Some("2026.12.19 01:00:00".into()),
            listener: None,
            channel: None,
            speaker: None,
            body: "100 to Capsule - Hits".into(),
        });
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1440.0, 900.0))
            .build_ui_state(|ui, app| app.show_shell(ui), app);
        for (view, label) in [
            (View::Dashboard, "Back to dashboard"),
            (View::CombatAar, "Generate coaching"),
            (View::Pantry, "Generate advice"),
            (View::Settings, "Save key to keychain"),
        ] {
            harness.state_mut().activate_view(view);
            harness.run_steps(2);
            harness.get_by_label(label);
            assert_eq!(keys.reads(), 0, "opening {view:?}");
            harness.run_steps(3);
            assert_eq!(keys.reads(), 0, "idle in {view:?}");
            assert!(!harness.state().state.combat_aar.ai_key_checked);
        }
    }

    #[test]
    fn ai_key_status_tracks_coaching_and_advisor_worker_results() {
        use crate::ai::{AiMode, KeyStatus};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        // Close each local request without replying to force a transport error
        // after the provider read. No external service or real key is involved.
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let mut app = MimirApp::with_ai_secrets(
            false,
            Arc::default(),
            Some(runtime),
            None,
            Arc::new(CountingKeys::default()),
        );
        app.state.daemon_logs_enabled = false;
        app.state.active_character_id = Some(1);
        app.last_active_id = Some(1);
        app.state
            .combat_aar
            .encounters
            .push(crate::combat_aar::Encounter::default());
        app.state.combat_aar.ai_mode = AiMode::Byok;
        let large = "m".repeat(crate::ai::provider::MAX_REQUEST_BYTES);
        for (base, model, observed, newer_write) in [
            (endpoint.as_str(), "", KeyStatus::Unknown, None),
            ("invalid", "model", KeyStatus::Unknown, None),
            (&endpoint, &large, KeyStatus::Unknown, None),
            (&endpoint, "model", KeyStatus::Absent, None),
            (&endpoint, "model", KeyStatus::Present, None),
            (&endpoint, "model", KeyStatus::Absent, Some(true)),
            (&endpoint, "model", KeyStatus::Present, Some(false)),
        ] {
            app.state.combat_aar.ai_base_url = base.into();
            app.state.combat_aar.ai_model = model.into();
            for coaching in [true, false] {
                let keys = Arc::new(CountingKeys {
                    present: observed == KeyStatus::Present,
                    ..Default::default()
                });
                app.ai_secrets = keys.clone();
                app.state.combat_aar.ai_key_checked = false;
                app.state.combat_aar.ai_key_present = false;
                if coaching {
                    app.state.combat_aar.ai_generate_requested = true;
                    app.drain_aar_ai_requests();
                    assert!(app.state.combat_aar.ai_in_flight);
                } else {
                    app.state.pantry_advisor.generate_requested = true;
                    app.drain_pantry_advisor_requests();
                    assert!(app.state.pantry_advisor.in_flight);
                }
                let result = app.rx.recv_timeout(Duration::from_secs(10)).unwrap();
                // A save or removal can land between the read and the provider reply.
                if let Some(present) = newer_write {
                    app.tx.send(BackendMsg::AarKeyUpdated {
                        present,
                        error: None,
                    });
                }
                app.tx.send(result);
                app.drain_requests();
                assert!(!app.state.combat_aar.ai_in_flight && !app.state.pantry_advisor.in_flight);
                let aar = &app.state.combat_aar;
                assert_eq!(aar.ai_key_checked, observed != KeyStatus::Unknown);
                assert_eq!(
                    aar.ai_key_present,
                    newer_write.unwrap_or(observed == KeyStatus::Present)
                );
                assert_eq!(keys.reads(), usize::from(observed != KeyStatus::Unknown));
            }
        }
    }

    // #641 repair (P2-8): log scan / view open fires
    // ZERO AI requests. The drain is inert without the
    // explicit Generate flag, and even with the flag set
    // demo drops before any spawn (no runtime here, so
    // any spawn attempt would surface as in-flight).
    #[test]
    fn aar_scan_and_open_paths_never_spawn_ai_requests() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.combat_aar.encounters = vec![crate::combat_aar::Encounter::default()];
        let generation = app.state.combat_aar.ai_generation;
        for _ in 0..3 {
            app.drain_aar_ai_requests();
        }
        assert_eq!(app.state.combat_aar.ai_generation, generation);
        assert!(!app.state.combat_aar.ai_in_flight);
        assert!(app.state.combat_aar.ai_error.is_none());

        // Demo backstop: explicit flag drops with the
        // offline message and spawns nothing.
        let mut demo_app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        demo_app.state.daemon_logs_enabled = false;
        let demo_generation = demo_app.state.combat_aar.ai_generation;
        demo_app.state.combat_aar.ai_generate_requested = true;
        demo_app.drain_aar_ai_requests();
        assert_eq!(demo_app.state.combat_aar.ai_generation, demo_generation);
        assert!(!demo_app.state.combat_aar.ai_in_flight);
        assert!(
            demo_app
                .state
                .combat_aar
                .ai_error
                .as_deref()
                .is_some_and(|message| message.contains("nothing was sent")),
            "{:?}",
            demo_app.state.combat_aar.ai_error
        );
    }

    // #644: advisor landings are fenced by generation,
    // character, snapshot hash, AND the Pantry fingerprint.
    #[test]
    fn advisor_landing_fences_generation_character_and_fingerprints() {
        let sha = "abc123";
        let fp = "inputs-v1";
        let accepted = |demo: bool,
                        landing_gen: u64,
                        current_gen: u64,
                        landing_char: Option<i64>,
                        active_char: Option<i64>,
                        landing_sha: &str,
                        current_sha: Option<&str>,
                        landing_fp: &str,
                        live_fp: &str,
                        landing_pantry: Option<u64>,
                        current_pantry: Option<u64>| {
            advisor_landing_accepted(
                demo,
                landing_gen,
                current_gen,
                landing_char,
                active_char,
                landing_sha,
                current_sha,
                landing_fp,
                live_fp,
                landing_pantry,
                current_pantry,
            )
        };
        assert!(accepted(
            false,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            fp,
            Some(99),
            Some(99)
        ));
        // Industry request sent before Pantry loaded: None
        // matches None end to end (no 0 sentinel).
        assert!(accepted(
            false,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            fp,
            None,
            None
        ));
        // Demo, stale generation, wrong character.
        assert!(!accepted(
            true,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            fp,
            Some(99),
            Some(99)
        ));
        assert!(!accepted(
            false,
            6,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            fp,
            Some(99),
            Some(99)
        ));
        assert!(!accepted(
            false,
            7,
            7,
            Some(42),
            Some(43),
            sha,
            Some(sha),
            fp,
            fp,
            Some(99),
            Some(99)
        ));
        // Snapshot hash, live inputs, or Pantry moved.
        assert!(!accepted(
            false,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some("other"),
            fp,
            fp,
            Some(99),
            Some(99)
        ));
        assert!(!accepted(
            false,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            "inputs-v2",
            Some(99),
            Some(99)
        ));
        assert!(!accepted(
            false,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            fp,
            Some(99),
            Some(100)
        ));
        assert!(!accepted(
            false,
            7,
            7,
            Some(42),
            Some(42),
            sha,
            Some(sha),
            fp,
            fp,
            Some(99),
            None
        ));
    }

    // #644: opening Pantry/Industry fires ZERO advisor
    // requests (drain inert without the flag), and the demo
    // Generate path answers offline from the real seeded
    // snapshot with no runtime and no database.
    // #644 repair (P2-3): the shell cache cycle — a
    // seeded row lands from_cache with zero model calls,
    // a tampered row fails revalidation and never
    // displays, and persist writes the landed report.
    #[test]
    fn advisor_cache_hit_tamper_rejection_and_persist_cycle() {
        let conn = db::open_in_memory().expect("in-memory db");
        let dir = tempfile::tempdir().expect("tempdir");
        let db_handle = Arc::new(Mutex::new(conn));
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: db_handle.clone(),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let keys = Arc::new(CountingKeys::default());
        let mut app = MimirApp::with_ai_secrets(
            false,
            Arc::new(Mutex::new(Vec::new())),
            Some(runtime),
            Some(backends),
            keys.clone(),
        );
        app.state.daemon_logs_enabled = false;
        app.state.combat_aar.ai_mode = crate::ai::AiMode::Byok;
        app.state.combat_aar.ai_model = crate::pantry::ai_advisor::DEMO_MODEL_ID.to_string();
        let snapshot = app.build_advisor_snapshot();
        let report = crate::pantry::ai_advisor::demo_report(&snapshot);
        let key = report.snapshot_sha256.clone();
        let payload = serde_json::to_string(&report).expect("payload");
        {
            let conn = db_handle.lock().expect("db lock");
            crate::storage::repositories::save_ai_pantry_report(
                &conn,
                &key,
                crate::pantry::ai_advisor::DEMO_MODEL_ID,
                100,
                &payload,
            )
            .expect("seed cache row");
        }
        let ctx = egui::Context::default();
        let drive_until = |app: &mut MimirApp, done: &dyn Fn(&MimirApp) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(app) && Instant::now() < deadline {
                let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
                    app.show_shell_for_kittest(ui);
                });
                output.textures_delta.clear();
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Cache hit: revalidated row displays, flagged.
        app.state.pantry_advisor.generate_requested = true;
        drive_until(&mut app, &|app: &MimirApp| {
            app.state.pantry_advisor.report.is_some()
        });
        assert!(app.state.pantry_advisor.from_cache, "seeded row must hit");
        assert!(!app.state.pantry_advisor.in_flight);
        assert_eq!(keys.reads(), 0);
        assert!(!app.state.combat_aar.ai_key_checked);
        // Tamper: digits in the summary fail the guard on
        // revalidation, so the request reaches the empty
        // key store and the tampered text never displays.
        let mut tampered = report.clone();
        tampered.summary = "Buy 50,000 units for 12.4B ISK profit.".to_string();
        {
            let conn = db_handle.lock().expect("db lock");
            crate::storage::repositories::save_ai_pantry_report(
                &conn,
                &key,
                crate::pantry::ai_advisor::DEMO_MODEL_ID,
                200,
                &serde_json::to_string(&tampered).expect("tamper payload"),
            )
            .expect("tamper row");
        }
        app.state.pantry_advisor.generate_requested = true;
        drive_until(&mut app, &|app: &MimirApp| {
            app.state.pantry_advisor.error.is_some() && !app.state.pantry_advisor.in_flight
        });
        let shown = app
            .state
            .pantry_advisor
            .report
            .as_ref()
            .map(|report| report.summary.clone());
        assert_ne!(
            shown.as_deref(),
            Some("Buy 50,000 units for 12.4B ISK profit."),
            "tampered prose must never display"
        );
        assert!(
            app.state.pantry_advisor.error.is_some(),
            "tampered row must fall through to a live attempt, not display"
        );
        assert_eq!(keys.reads(), 1);
        assert!(app.state.combat_aar.ai_key_checked);
        assert!(!app.state.combat_aar.ai_key_present);
        // Persist: a landed report writes its row.
        {
            let conn = db_handle.lock().expect("db lock");
            conn.execute("DELETE FROM ai_pantry_reports", [])
                .expect("clear rows");
        }
        app.persist_advisor_report(&report);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut persisted = false;
        while Instant::now() < deadline {
            let found = {
                let conn = db_handle.lock().expect("db lock");
                crate::storage::repositories::get_ai_pantry_report(&conn, &key)
                    .expect("read back")
                    .is_some()
            };
            if found {
                persisted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(persisted, "landed report must persist off-thread");
    }

    #[test]
    fn advisor_open_never_spawns_and_demo_generate_answers_offline() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        let generation = app.state.pantry_advisor.generation;
        for _ in 0..3 {
            app.drain_pantry_advisor_requests();
        }
        assert_eq!(app.state.pantry_advisor.generation, generation);
        assert!(!app.state.pantry_advisor.in_flight);
        assert!(app.state.pantry_advisor.report.is_none());

        let mut demo_app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        demo_app.state.daemon_logs_enabled = false;
        assert!(
            demo_app.state.pantry.as_ready().is_some(),
            "demo seeds a real Pantry snapshot"
        );
        demo_app.state.pantry_advisor.generate_requested = true;
        demo_app.drain_pantry_advisor_requests();
        assert!(!demo_app.state.pantry_advisor.in_flight);
        let report = demo_app
            .state
            .pantry_advisor
            .report
            .as_ref()
            .expect("demo Generate produces an offline report");
        assert_eq!(report.model_id, crate::pantry::ai_advisor::DEMO_MODEL_ID);
        assert!(!report.summary.is_empty());
        assert_eq!(
            demo_app.state.pantry_advisor.snapshot_sha256.as_deref(),
            Some(report.snapshot_sha256.as_str())
        );
        // Every demo action is grounded in the snapshot the
        // shell just built (names resolve, no invented rows).
        let snapshot = demo_app.build_advisor_snapshot();
        assert_eq!(
            report.snapshot_sha256,
            snapshot.cache_key(crate::pantry::ai_advisor::DEMO_MODEL_ID)
        );
        for action in &report.actions {
            assert!(snapshot.entry(action.type_id).is_some());
        }
    }

    #[test]
    fn clipboard_suggestion_dismiss_and_opt_out_clear_it() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
                                               // Test isolation: never watch the operator's real EVE logs.
        app.state.daemon_logs_enabled = false;
        app.state.clipboard_opt_in = true;
        app.state.clipboard_suggestion = Some(ClipboardKind::ShipDna {
            ship: "Rifter".to_string(),
        });
        dismiss_clipboard_suggestion(&mut app.state);
        assert!(app.state.clipboard_suggestion.is_none());
        app.state.clipboard_suggestion = Some(ClipboardKind::SurveyScan { rows: 2 });
        app.state.clipboard_opt_in = false;
        app.sync_daemon_state();
        assert!(app.state.clipboard_suggestion.is_none());
        assert!(app.clipboard.is_none(), "opt-out must drop the handle");
        assert!(
            app.log_worker.is_none(),
            "disabled logs must hold no worker"
        );
    }

    #[test]
    fn log_worker_thread_delivers_backend_log_event_within_250ms() {
        use std::io::Write as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let game = tmp.path().join("Gamelogs");
        let chat = tmp.path().join("Chatlogs");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        let path = game.join("20261128_100000.txt");
        std::fs::write(
            &path,
            "------------------------------------------------------------\n  Gamelog\n  Listener:  Jane Capsuleer\n  Session Started: 2026.11.28 10:00:00\n------------------------------------------------------------\n",
        )
        .unwrap();
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.daemon_logs_enabled = true;
        app.state.clipboard_opt_in = false;
        app.state.eve_logs_dir = tmp.path().to_string_lossy().into_owned();
        app.committed_eve_logs_dir = Some(app.state.eve_logs_dir.clone());
        app.sync_daemon_state();
        assert!(app.log_worker.is_some(), "live+enabled must spawn worker");
        // Wait until the worker has finished its initial scan (it
        // reports Watching only after the header-only pass), so the
        // append below is not mistaken for pre-existing history.
        let ready_deadline = Instant::now() + Duration::from_millis(250);
        while app.state.daemon_status != "Watching EVE logs" && Instant::now() < ready_deadline {
            app.drain_requests();
            if app.state.daemon_status != "Watching EVE logs" {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(app.state.daemon_status, "Watching EVE logs");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "[ 2026.11.28 10:05:00 ] (combat) worker thread hit").unwrap();
        f.flush().unwrap();
        drop(f);
        // Bounded deadline loop: drain BackendMsg until the worker's
        // LogEvent lands (or the 250 ms budget expires).
        let deadline = Instant::now() + Duration::from_millis(250);
        while app.state.recent_log_events.is_empty() && Instant::now() < deadline {
            app.drain_requests();
            if app.state.recent_log_events.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(
            app.state.recent_log_events.len(),
            1,
            "worker must deliver BackendMsg::LogEvent within 250ms"
        );
        assert!(app.state.recent_log_events[0]
            .body
            .contains("worker thread hit"));
        assert_eq!(app.state.daemon_event_count, 1);
        // Disable stops and joins the worker cleanly.
        app.state.daemon_logs_enabled = false;
        app.sync_daemon_state();
        assert!(app.log_worker.is_none(), "disable must stop worker");
    }

    #[test]
    fn audio_spotter_intel_is_live_and_panic_mute_drops_the_pending_summary() {
        use crate::daemon::hotkey::{GlobalHotkeyBackend, HotkeyBindError};
        use crate::daemon::{LogEventKind, LogSource};
        struct Mute;
        impl GlobalHotkeyBackend for Mute {
            fn register(&mut self, _: HotkeyChord) -> Result<(), HotkeyBindError> {
                Ok(())
            }
            fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
                vec![HotkeyChord::panic_mute()]
            }
        }
        let mut app = MimirApp::new(false, Arc::default(), None, None);
        app.state.daemon_logs_enabled = false;
        app.state.audio.settings.enabled = true;
        app.state.characters.push(CharacterRow {
            character_id: 1,
            name: "Scout".into(),
            ..Default::default()
        });
        app.state.set_active_character(1);
        let mut event = LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Notify,
            listener: Some("Scout".into()),
            timestamp: Some(app.state.now_utc().format("%Y.%m.%d %H:%M:%S").to_string()),
            channel: None,
            speaker: None,
            body: "Jumping from Perimeter to Jita.".into(),
        };
        app.state.push_log_event(event.clone());
        event.source = LogSource::ChatLog;
        event.kind = LogEventKind::Chat;
        event.channel = Some("Scout Intel".into());
        event.body = "Sabre +1 Perimeter".into();
        app.ingest_intel_event(&event);
        assert_eq!(app.state.intel.reports().len(), 1);
        assert!(app.state.audio.pending());
        let mut keys = HotkeyRegistry::new(Box::new(Mute));
        keys.bind(HotkeyChord::panic_mute(), HotkeyAction::PanicMute)
            .unwrap();
        app.hotkeys = Some(keys);
        app.sync_daemon_state();
        assert!(app.state.audio.settings.muted);
        assert!(!app.state.audio.pending());
        app.sync_daemon_state();
        assert!(
            app.state.audio.settings.muted,
            "repeat presses never unmute"
        );
        app.state.audio.toggle_mute();
        assert!(!app.state.audio.settings.muted);
        assert!(!app.state.audio.pending());
    }

    #[test]
    fn audio_spotter_preserves_pending_mute_when_multibox_client_exits() {
        use crate::daemon::hotkey::{GlobalHotkeyBackend, HotkeyBindError};
        use crate::multibox::{TccStatus, WindowInfo};
        struct Pending;
        impl GlobalHotkeyBackend for Pending {
            fn register(&mut self, _: HotkeyChord) -> Result<(), HotkeyBindError> {
                Ok(())
            }
            fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
                vec![HotkeyChord::pilot(0).unwrap(), HotkeyChord::panic_mute()]
            }
        }
        let mut app = MimirApp::new(false, Arc::default(), None, None);
        app.state.audio.settings.enabled = true;
        let dock = &mut app.state.multibox;
        dock.visible = true;
        dock.status = TccStatus::Granted;
        dock.update_windows(
            &[WindowInfo {
                pid: 101,
                window_id: 1,
                title: "EVE - Scout".into(),
            }],
            &[],
        );
        dock.set_pilot_enabled("Scout", true);
        assert!(dock.set_hotkey("Scout", Some(13)));
        app.sync_shortcuts();
        let mut keys = HotkeyRegistry::new(Box::new(Pending));
        let (chord, action) = app.client_bindings.actions().next().unwrap();
        keys.bind(chord, action).unwrap();
        keys.bind(HotkeyChord::panic_mute(), HotkeyAction::PanicMute)
            .unwrap();
        app.hotkeys = Some(keys);

        app.state.multibox.update_windows(&[], &[]);
        app.sync_shortcuts();
        assert!(app.client_bindings.actions().next().is_none());
        assert!(app.state.audio.settings.muted);
    }

    #[test]
    fn audio_spotter_only_persists_live_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Mutex::new(db::open_in_memory().unwrap()));
        let services = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: db.clone(),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().into())),
        };
        let mut app = MimirApp::new(false, Arc::default(), None, Some(services));
        let ctx = egui::Context::default();
        let saved =
            || repositories::get_setting(&db.lock().unwrap(), crate::audio::SETTINGS_KEY).unwrap();
        assert!(saved().is_none());
        app.state.audio.settings.enabled = true;
        app.state.audio.settings.master = 0.45;
        app.update_audio(&ctx);
        let live = saved().unwrap();
        assert_eq!(
            crate::audio::AudioSettings::restore(Some(&live)),
            app.state.audio.settings
        );
        app.state.demo = true;
        app.state.audio.settings.master = 0.25;
        app.update_audio(&ctx);
        app.last_demo_mode = true;
        app.state.demo = false;
        app.update_audio(&ctx);
        assert_eq!(saved(), Some(live));
    }

    #[test]
    fn hud_pill_hidden_dock_drains_events_and_hotkeys_without_building_tiles() {
        use crate::daemon::hotkey::{GlobalHotkeyBackend, HotkeyBindError};
        struct LayoutPress;
        impl GlobalHotkeyBackend for LayoutPress {
            fn register(&mut self, _: HotkeyChord) -> Result<(), HotkeyBindError> {
                Ok(())
            }
            fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
                vec![HotkeyChord::hud_layout()]
            }
        }
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false;
        app.state.hud.visible = true;
        let mut keys = HotkeyRegistry::new(Box::new(LayoutPress));
        keys.bind(HotkeyChord::hud_layout(), HotkeyAction::ToggleHudLayout)
            .unwrap();
        app.hotkeys = Some(keys);
        app.tx.send(BackendMsg::LogEvent(LogEvent {
            source: crate::daemon::LogSource::GameLog,
            kind: crate::daemon::LogEventKind::Notify,
            timestamp: None,
            listener: None,
            channel: None,
            speaker: None,
            body: "Test receipt".into(),
        }));
        let mut input = shell_test_input(Vec::new());
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .minimized = Some(true);
        let ctx = egui::Context::default();
        let _ = ctx.run_logic(&input, |ctx| app.begin_frame(ctx));
        assert!(app.state.hud.layout_mode);
        assert_eq!(app.state.daemon_event_count, 1);
        assert!(app.clipboard.is_none());
        let mut output = ctx.run_ui(input, |ui| app.paint_shell(ui));
        output.textures_delta.clear();
        assert!(app.tiles_trees.iter().all(Option::is_none));
    }

    #[test]
    fn hud_pill_only_writes_live_geometry_and_never_demo_edits() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Mutex::new(db::open_in_memory().unwrap()));
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: db.clone(),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let mut app = MimirApp::new(
            false,
            Arc::new(Mutex::new(Vec::new())),
            None,
            Some(backends),
        );
        app.state.daemon_logs_enabled = false;
        let saved =
            || repositories::get_setting(&db.lock().unwrap(), crate::hud::SETTINGS_KEY).unwrap();
        assert_eq!(saved(), None);
        app.state.hud.toggle_layout_mode();
        app.persist_hud_if_changed();
        let live = saved().unwrap();
        assert!(!live.contains("layout_mode"));
        app.state.demo = true;
        app.state.hud.preset = crate::hud::model::HudPreset::SessionTimers;
        app.persist_hud_if_changed();
        app.last_demo_mode = true;
        app.state.demo = false;
        app.persist_hud_if_changed();
        assert_eq!(saved().as_deref(), Some(live.as_str()));
    }

    #[test]
    fn demo_shell_frames_hold_no_watcher_or_clipboard_handle() {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let ctx = egui::Context::default();
        for view in View::ALL {
            app.state.switch_view(view);
            let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
                app.show_shell(ui);
            });
            output.textures_delta.clear();
        }
        assert!(app.log_worker.is_none(), "demo must hold no log worker");
        assert!(
            app.clipboard.is_none(),
            "demo must hold no clipboard handle"
        );
        assert!(app.state.clipboard_suggestion.is_none());
        assert!(!app.state.clipboard_opt_in);
    }

    #[test]
    fn startup_view_labels_round_trip_including_exploration() {
        for view in View::ALL {
            assert_eq!(view_for_startup_label(view.label()), view);
        }
        assert_eq!(view_for_startup_label("Exploration"), View::Exploration);
        // A label saved by a newer build, or garbage, falls back.
        assert_eq!(view_for_startup_label("No Such View"), View::Dashboard);
        assert_eq!(view_for_startup_label(""), View::Dashboard);
    }

    #[test]
    fn exploration_startup_load_is_ready_or_fixed_error_sentence() {
        match exploration_load_state(ExplorationRef::load_bundled()) {
            LoadState::Ready(data) => {
                assert_eq!(data.reference.types.len(), 130);
                assert_eq!(data.reference.systems.len(), 2631);
                assert_eq!(data.reference.effects.len(), 36);
                assert_eq!(data.reference.statics.len(), 0);
                assert_eq!(data.reference.manifest.sde_build, 3503375);
            }
            _ => panic!("bundled exploration reference must load"),
        }
        let failed = exploration_load_state(ExplorationRef::from_json("{not json"));
        match failed {
            LoadState::Error(message) => {
                assert_eq!(message, crate::ui::exploration::EXPLORATION_ERROR)
            }
            _ => panic!("malformed bundled data must be the whole-view error state"),
        }
    }

    #[test]
    fn fitting_types_startup_load_is_catalogue_or_none() {
        let loaded = fitting_types_load(FittingTypes::load_bundled())
            .expect("bundled fitting types must load");
        assert!(loaded.type_count() > 20_000);
        // A failed load stores None so the panel shows its fixed
        // catalogue-unavailable sentence; never an empty catalogue.
        assert!(fitting_types_load(FittingTypes::from_json("{not json")).is_none());
    }

    #[test]
    fn industry_startup_load_is_catalogue_or_none() {
        // Startup now takes the process-shared bundle
        // (#641 repair): same pinned counts, and a corrupt
        // payload still fails to parse (the shared getter
        // caches that failure as None).
        let loaded = IndustryRef::shared_bundled().expect("bundled industry data must load");
        assert_eq!(loaded.manufacturing_blueprint_count(), 4788);
        assert_eq!(loaded.reaction_blueprint_count(), 112);
        assert!(IndustryRef::from_json("{not json").is_err());
    }

    #[test]
    fn planet_schematics_startup_load_is_catalogue_or_none() {
        let loaded =
            PlanetSchematicsRef::shared_bundled().expect("bundled planet schematics must load");
        assert_eq!(loaded.schematic_count(), 68);
        assert!(PlanetSchematicsRef::from_json("{not json").is_err());
    }

    #[test]
    fn portrait_start_decision_table() {
        use PortraitStartRefusal::*;
        assert_eq!(decide_portrait_start(true, true), Some(Demo));
        // Demo wins even with no backends: zero network calls first.
        assert_eq!(decide_portrait_start(true, false), Some(Demo));
        assert_eq!(decide_portrait_start(false, false), Some(BackendsMissing));
        assert_eq!(decide_portrait_start(false, true), None);
    }

    fn two_character_state() -> AppState {
        let mut state = AppState::new(false);
        state.characters = vec![
            CharacterRow {
                character_id: 1,
                name: "One".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: true,
            },
            CharacterRow {
                character_id: 2,
                name: "Two".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: false,
            },
        ];
        state.set_active_character(1);
        state
    }

    fn test_image(width: u32, height: u32) -> Arc<image::DynamicImage> {
        Arc::new(image::DynamicImage::new_rgb8(width, height))
    }

    #[test]
    fn portrait_landing_applies_to_a_known_character() {
        let mut state = two_character_state();
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Character,
            1,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Character, 1) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("known character must land Ready, got {other:?}"),
        }
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Character,
            2,
            Err(PortraitError::Status(404))
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Character, 2),
            PortraitState::Failed
        ));
    }

    #[test]
    fn portrait_landing_for_switched_away_character_never_touches_active() {
        let mut state = two_character_state();
        state.set_active_character(2);
        // Late result for character 1 while character 2 is active:
        // it lands in character 1's own slot; character 2's entry
        // stays untouched (no entry, so still NotRequested).
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Character,
            1,
            Ok(test_image(8, 8))
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Character, 1),
            PortraitState::Ready(_)
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Character, 2),
            PortraitState::NotRequested
        ));
        assert_eq!(state.active_character_id, Some(2));
    }

    // T20: skill_plan_route_prefers_demo_memory (skill-plans
    // design section 12). The full 2x2, named so a future reorder
    // of the checks fails loudly: demo wins in both demo cells, so
    // the live-database arm is unreachable while demo is on.
    #[test]
    fn skill_plan_route_prefers_demo_memory() {
        assert_eq!(
            decide_skill_plan_route(true, true),
            SkillPlanRoute::DemoMemory
        );
        assert_eq!(
            decide_skill_plan_route(true, false),
            SkillPlanRoute::DemoMemory
        );
        assert_eq!(
            decide_skill_plan_route(false, true),
            SkillPlanRoute::LiveDatabase
        );
        assert_eq!(
            decide_skill_plan_route(false, false),
            SkillPlanRoute::Unavailable
        );
    }

    #[test]
    fn portrait_landing_for_removed_character_drops_whole() {
        let mut state = two_character_state();
        state.remove_character(2);
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Character,
            2,
            Ok(test_image(8, 8))
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Character, 2),
            PortraitState::NotRequested
        ));
        assert!(!state.portraits.contains_key(&(ImageKind::Character, 2)));
    }

    #[test]
    fn corporation_landing_writes_only_its_slot() {
        let mut state = two_character_state();
        state.set_active_character(2);
        // A corporation landing writes only its own slot: the
        // corporation 1000125 key stays NotRequested and the
        // character keys are untouched. A logo for corporation A
        // never paints under corporation B.
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Corporation,
            1000166,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Corporation, 1000166) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("known corporation must land Ready, got {other:?}"),
        }
        assert!(matches!(
            state.portrait_state(ImageKind::Corporation, 1000125),
            PortraitState::NotRequested
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Character, 1),
            PortraitState::NotRequested
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Character, 2),
            PortraitState::NotRequested
        ));
    }

    #[test]
    fn landing_with_the_wrong_kind_for_an_id_drops_whole() {
        let mut state = two_character_state();
        // 2 is a character id but no row's corporation; 1000166 is a
        // corporation but not a character.
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Corporation,
            2,
            Ok(test_image(8, 8))
        ));
        assert!(!state.portraits.contains_key(&(ImageKind::Corporation, 2)));
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Character,
            1000166,
            Ok(test_image(8, 8))
        ));
        assert!(!state
            .portraits
            .contains_key(&(ImageKind::Character, 1000166)));
    }

    #[test]
    fn landing_for_an_unreferenced_alliance_drops_whole() {
        let mut state = two_character_state();
        // Every row has alliance_id None, and no detail is loaded.
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Alliance,
            99003581,
            Ok(test_image(8, 8))
        ));
        assert!(!state
            .portraits
            .contains_key(&(ImageKind::Alliance, 99003581)));
        assert!(matches!(
            state.portrait_state(ImageKind::Alliance, 99003581),
            PortraitState::NotRequested
        ));
    }

    #[test]
    fn late_failure_does_not_overwrite_a_ready_logo() {
        let mut state = two_character_state();
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Corporation,
            1000166,
            Ok(test_image(8, 8))
        ));
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Corporation,
            1000166,
            Err(PortraitError::Status(404))
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Corporation, 1000166),
            PortraitState::Ready(_)
        ));
    }

    /// State whose loaded standings carry one faction entry
    /// (500001); every other detail section is an Err fixture.
    fn standings_state() -> AppState {
        let mut state = two_character_state();
        let err = || SectionError {
            message: "forbidden".to_string(),
            needs_reauthorize: true,
        };
        state.character_details = LoadState::Ready(CharacterDetailData {
            attributes: Err(err()),
            implants: Err(err()),
            clones: Err(err()),
            standings: Ok(vec![StandingModel {
                from_id: 500001,
                from_type: "faction".to_string(),
                standing: 5.0,
            }]),
            location: Err(err()),
            ship: Err(err()),
            online: Err(err()),
        });
        state
    }

    #[test]
    fn standings_landing_applies_then_drops_after_switch() {
        let mut state = standings_state();
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Faction,
            500001,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Faction, 500001) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("known faction must land Ready, got {other:?}"),
        }
        // Mid-fetch switch: the bundle resets, so a second
        // landing for the same entity drops whole and writes
        // nothing new.
        state.set_active_character(2);
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Faction,
            500001,
            Ok(test_image(4, 4))
        ));
        match state.portrait_state(ImageKind::Faction, 500001) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8, "dropped landing must write nothing");
                assert_eq!(image.height(), 8);
            }
            other => panic!("dropped landing must leave the earlier image, got {other:?}"),
        }
    }

    #[test]
    fn standings_landing_rejects_the_wrong_kind() {
        // A faction standing authorizes the faction key only, not
        // the corporation key at the same number.
        let mut state = standings_state();
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Corporation,
            500001,
            Ok(test_image(8, 8))
        ));
        assert!(!state
            .portraits
            .contains_key(&(ImageKind::Corporation, 500001)));
        assert!(matches!(
            state.portrait_state(ImageKind::Corporation, 500001),
            PortraitState::NotRequested
        ));
    }

    fn type_item(type_id: i64) -> crate::esi::models::FittingItem {
        crate::esi::models::FittingItem {
            flag: "Cargo".to_string(),
            quantity: 1,
            type_id,
        }
    }

    fn asset_fixture_state() -> AppState {
        let mut state = two_character_state();
        state.fittings = LoadState::Loading;
        state.assets = LoadState::Ready(AssetsData {
            items: vec![crate::esi::models::AssetItem {
                item_id: 1,
                type_id: 3300,
                quantity: 1,
                location_id: 60003760,
                ..Default::default()
            }],
            custom_names: Default::default(),
        });
        state
    }

    /// Two-character state with the design section 10 fittings
    /// fixture: fitting A (ship 587, items 2048 and 34) and
    /// fitting B (ship 597, item 178).
    fn type_fixture_state() -> AppState {
        let mut state = two_character_state();
        let fitting_a = CharacterFitting {
            fitting_id: 587,
            name: "Fitting".to_string(),
            description: None,
            ship_type_id: 587,
            items: vec![type_item(2048), type_item(34)],
        };
        let fitting_b = CharacterFitting {
            fitting_id: 597,
            name: "Fitting".to_string(),
            description: None,
            ship_type_id: 597,
            items: vec![type_item(178)],
        };
        state.fittings = LoadState::Ready(FittingsData {
            fittings: Ok(vec![fitting_a, fitting_b]),
        });
        state
    }

    #[test]
    fn type_icon_landing_applies_then_drops_after_switch() {
        let mut state = type_fixture_state();
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            2048,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Type, 2048) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("known type must land Ready, got {other:?}"),
        }
        // Mid-fetch switch: the fittings bundle resets, so a
        // second landing for the same type drops whole and
        // writes nothing new.
        state.set_active_character(2);
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            2048,
            Ok(test_image(4, 4))
        ));
        match state.portrait_state(ImageKind::Type, 2048) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8, "dropped landing must write nothing");
                assert_eq!(image.height(), 8);
            }
            other => panic!("dropped landing must leave the earlier image, got {other:?}"),
        }
    }

    #[test]
    fn market_type_icon_landing_drops_after_deselect() {
        // X is not in any loaded saved fitting: only the market
        // selection authorizes its type icon.
        let mut state = two_character_state();
        state.set_market_selection(3300, "Type X".to_string());
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            3300,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Type, 3300) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("selected type must land Ready, got {other:?}"),
        }
        // Selecting another item revokes X: a late landing for X
        // drops whole and writes nothing new.
        state.set_market_selection(12345, "Type Y".to_string());
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            3300,
            Ok(test_image(4, 4))
        ));
        match state.portrait_state(ImageKind::Type, 3300) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8, "dropped landing must write nothing");
                assert_eq!(image.height(), 8);
            }
            other => panic!("dropped landing must leave the earlier image, got {other:?}"),
        }
    }

    #[test]
    fn asset_type_icon_landing_drops_after_switch() {
        // A (3300) is held as an asset and in no saved fitting:
        // only the loaded assets authorize its type icon.
        let mut state = asset_fixture_state();
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            3300,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Type, 3300) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("held asset type must land Ready, got {other:?}"),
        }
        // Mid-fetch switch: the assets bundle resets to Loading,
        // so a late landing for the same type drops whole and
        // writes nothing new.
        state.set_active_character(2);
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            3300,
            Ok(test_image(4, 4))
        ));
        match state.portrait_state(ImageKind::Type, 3300) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8, "dropped landing must write nothing");
                assert_eq!(image.height(), 8);
            }
            other => panic!("dropped landing must leave the earlier image, got {other:?}"),
        }
    }

    #[test]
    fn skill_type_icon_landing_survives_character_switch() {
        // 3300 (Gunnery) is a bundled catalogue skill type only:
        // in no saved fitting, held asset, or market selection,
        // so only the catalogue arm authorizes it — the opposite
        // locked outcome to
        // `asset_type_icon_landing_drops_after_switch`.
        let sde = crate::names::sde::Sde::load_bundled().expect("bundled SDE loads");
        let mut state = two_character_state();
        state.install_skill_catalogue_type_ids(&sde);
        // 999999 is in no catalogue: landing drops whole before
        // and after the switch and writes nothing.
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            999999,
            Ok(test_image(8, 8))
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Type, 999999),
            PortraitState::NotRequested
        ));
        assert!(!state.portraits.contains_key(&(ImageKind::Type, 999999)));
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            3300,
            Ok(test_image(8, 8))
        ));
        match state.portrait_state(ImageKind::Type, 3300) {
            PortraitState::Ready(image) => {
                assert_eq!(image.width(), 8);
                assert_eq!(image.height(), 8);
            }
            other => panic!("catalogue type must land Ready, got {other:?}"),
        }
        // Mid-fetch switch never revokes the static arm, so a
        // late landing still replaces the image.
        state.set_active_character(2);
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            999999,
            Ok(test_image(4, 4))
        ));
        assert!(!state.portraits.contains_key(&(ImageKind::Type, 999999)));
        assert!(apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            3300,
            Ok(test_image(4, 4))
        ));
        match state.portrait_state(ImageKind::Type, 3300) {
            PortraitState::Ready(image) => {
                assert_eq!(
                    image.width(),
                    4,
                    "landing after switch must replace, not drop"
                );
                assert_eq!(image.height(), 4);
            }
            other => panic!("landing after switch must replace the image, got {other:?}"),
        }
    }

    #[test]
    fn market_type_icon_demo_selection_never_goes_ready() {
        // Demo selection queues normally, but the drain refusal
        // governs: nothing spawns, so the key never becomes Ready.
        let mut state = AppState::new(true);
        state.set_market_selection(3300, "Type X".to_string());
        crate::ui::portraits::ensure_type_icon_requested(&mut state, 3300);
        assert_eq!(
            state.take_portrait_requests(),
            vec![(ImageKind::Type, 3300)]
        );
        assert_eq!(
            decide_portrait_start(true, false),
            Some(PortraitStartRefusal::Demo)
        );
        assert!(matches!(
            state.portrait_state(ImageKind::Type, 3300),
            PortraitState::Loading
        ));
    }

    #[test]
    fn type_id_landing_rejects_the_wrong_kind() {
        // A fitting type id authorizes the type key only, not the
        // corporation key at the same number.
        let mut state = type_fixture_state();
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Corporation,
            2048,
            Ok(test_image(8, 8))
        ));
        assert!(!state
            .portraits
            .contains_key(&(ImageKind::Corporation, 2048)));
        assert!(matches!(
            state.portrait_state(ImageKind::Corporation, 2048),
            PortraitState::NotRequested
        ));
    }

    #[test]
    fn needs_tick_ignores_all_finished_queue() {
        let now = crate::ui::widgets::parse_esi_date("2026-11-21T00:00:00Z").expect("valid date");
        let finished = vec![crate::esi::models::SkillQueueItem {
            skill_id: 3300,
            finished_level: 5,
            queue_position: 0,
            finish_date: Some("2026-11-20T12:00:00Z".to_string()),
            ..Default::default()
        }];
        assert!(!queue_has_unfinished_skill(&finished, now));

        let active = vec![
            finished[0].clone(),
            crate::esi::models::SkillQueueItem {
                skill_id: 3301,
                finished_level: 4,
                queue_position: 1,
                finish_date: Some("2026-11-25T12:00:00Z".to_string()),
                ..Default::default()
            },
        ];
        assert!(queue_has_unfinished_skill(&active, now));
    }

    #[test]
    fn collect_live_name_ids_skips_container_items_and_uses_upwell_threshold() {
        use crate::app::state::AssetsData;
        use crate::esi::models::{AssetItem, CharacterBlueprint, CharacterShip};

        let mut state = AppState::new(false);
        state.characters = vec![CharacterRow {
            character_id: 2_112_625_428,
            name: "Pilot".to_string(),
            corporation_id: 1_000_000_042, // below 1e12, must NOT be treated as a structure
            alliance_id: None,
            is_active: true,
        }];
        let active_ship_id = 1_040_000_000_099;
        let ship_item_id = 1_040_000_000_001;
        let container_item_id = 1_040_000_000_002;
        let real_structure_id = 1_030_000_000_123;
        state.character_details = LoadState::Ready(CharacterDetailData {
            attributes: Ok(Default::default()),
            implants: Ok(Vec::new()),
            clones: Ok(Default::default()),
            standings: Ok(Vec::new()),
            location: Ok(Default::default()),
            ship: Ok(CharacterShip {
                ship_item_id: active_ship_id,
                ship_name: "Active Frigate".to_string(),
                ship_type_id: 587,
            }),
            online: Ok(Default::default()),
        });
        state.assets = LoadState::Ready(AssetsData {
            items: vec![
                AssetItem {
                    item_id: ship_item_id,
                    type_id: 587,
                    quantity: 1,
                    location_id: real_structure_id,
                    // Live ESI uses location_type="item" for items docked in Upwell structures!
                    location_flag: "Hangar".to_string(),
                    location_type: "item".to_string(),
                    is_singleton: true,
                    is_blueprint_copy: None,
                },
                AssetItem {
                    item_id: container_item_id,
                    type_id: 2048,
                    quantity: 1,
                    location_id: ship_item_id,
                    location_flag: "LoSlot0".to_string(),
                    location_type: "item".to_string(),
                    is_singleton: true,
                    is_blueprint_copy: None,
                },
                AssetItem {
                    item_id: 1_040_000_000_003,
                    type_id: 34,
                    quantity: 100,
                    location_id: container_item_id,
                    location_flag: "Cargo".to_string(),
                    // Even if location_type isn't "item", matching parent item_id is skipped.
                    location_type: "other".to_string(),
                    is_singleton: false,
                    is_blueprint_copy: None,
                },
                AssetItem {
                    item_id: 1_040_000_000_005,
                    type_id: 2889,
                    quantity: 1,
                    location_id: active_ship_id,
                    location_flag: "HiSlot0".to_string(),
                    location_type: "item".to_string(),
                    is_singleton: true,
                    is_blueprint_copy: None,
                },
            ],
            custom_names: Default::default(),
        });
        state.industry = LoadState::Ready(IndustryData {
            jobs: Ok(IndustryJobsData::default()),
            blueprints: Ok(BlueprintsData {
                blueprints: vec![CharacterBlueprint {
                    item_id: 1_040_000_000_004,
                    type_id: 681,
                    location_id: container_item_id,
                    location_flag: "Locked".to_string(),
                    quantity: -1,
                    time_efficiency: 0,
                    material_efficiency: 0,
                    runs: -1,
                }],
                truncated: false,
            }),
        });

        let (ids, structures) = MimirApp::collect_live_name_ids(&state, None);
        assert!(ids.contains(&1_000_000_042));
        assert_eq!(structures, vec![real_structure_id]);
    }

    #[test]
    fn collect_live_name_ids_skips_blueprint_ship_internal_flags() {
        use crate::esi::models::CharacterBlueprint;

        let mut state = AppState::new(false);
        let ship_item_id = 1_040_000_000_777;
        let real_structure_id = 1_030_000_000_888;
        state.industry = LoadState::Ready(IndustryData {
            jobs: Ok(IndustryJobsData::default()),
            blueprints: Ok(BlueprintsData {
                blueprints: vec![
                    CharacterBlueprint {
                        item_id: 1_040_000_000_778,
                        type_id: 681,
                        location_id: ship_item_id,
                        location_flag: "Cargo".to_string(),
                        quantity: -1,
                        time_efficiency: 0,
                        material_efficiency: 0,
                        runs: -1,
                    },
                    CharacterBlueprint {
                        item_id: 1_040_000_000_779,
                        type_id: 682,
                        location_id: real_structure_id,
                        location_flag: "Hangar".to_string(),
                        quantity: -1,
                        time_efficiency: 0,
                        material_efficiency: 0,
                        runs: -1,
                    },
                ],
                truncated: false,
            }),
        });

        let (ids, structures) = MimirApp::collect_live_name_ids(&state, None);
        assert!(ids.contains(&681));
        assert!(ids.contains(&682));
        assert_eq!(structures, vec![real_structure_id]);
    }

    #[test]
    fn refreshed_updates_character_corp_and_alliance_in_roster() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.characters = vec![
            CharacterRow {
                character_id: 101,
                name: "Alpha".to_string(),
                corporation_id: 0,
                alliance_id: None,
                is_active: true,
            },
            CharacterRow {
                character_id: 202,
                name: "Beta".to_string(),
                corporation_id: 0,
                alliance_id: None,
                is_active: false,
            },
        ];
        app.state.set_active_character(101);
        app.refresh_generation.insert(101, 1);
        app.refresh_generation.insert(202, 1);

        let send_refresh = |id: i64, corp_id: i64, alliance_id: Option<i64>, name: &str| {
            app.tx.send(BackendMsg::Refreshed {
                generation: 1,
                character_id: id,
                info: Box::new(CharacterPublicInfo {
                    name: name.to_string(),
                    corporation_id: corp_id,
                    alliance_id,
                    ..Default::default()
                }),
                queue: Vec::new(),
                wallet: Box::new(WalletData::default()),
                detail: Box::new(CharacterDetailData {
                    attributes: Ok(Default::default()),
                    implants: Ok(Vec::new()),
                    clones: Ok(Default::default()),
                    standings: Ok(Vec::new()),
                    location: Ok(Default::default()),
                    ship: Ok(Default::default()),
                    online: Ok(Default::default()),
                }),
                blueprints: Ok(BlueprintsData::default()),
                planetary_colonies: Ok(Vec::new()),
                fittings_list: Ok(Vec::new()),
            });
        };

        send_refresh(101, 98_000_001, Some(99_000_001), "Alpha Renamed");
        send_refresh(202, 98_000_002, None, "Beta");
        app.drain_requests();

        assert_eq!(app.state.characters[0].name, "Alpha Renamed");
        assert_eq!(app.state.characters[0].corporation_id, 98_000_001);
        assert_eq!(app.state.characters[0].alliance_id, Some(99_000_001));
        assert_eq!(app.state.characters[1].corporation_id, 98_000_002);
        let (ids, _) = MimirApp::collect_live_name_ids(&app.state, None);
        assert!(ids.contains(&98_000_001));
        assert!(ids.contains(&99_000_001));
        assert!(ids.contains(&98_000_002));
    }

    #[test]
    fn has_pending_work_detects_queued_portraits_and_clears_after_drain() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.characters = vec![CharacterRow {
            character_id: 42,
            name: "Pilot".to_string(),
            corporation_id: 1000166,
            alliance_id: None,
            is_active: true,
        }];
        app.state.active_character_id = Some(42);
        app.last_active_id = Some(42);
        assert!(!app.has_pending_work());

        crate::ui::portraits::ensure_portrait_requested(&mut app.state, 42);
        assert!(app.has_pending_work());
        app.drain_requests();
        assert!(!app.has_pending_work());

        app.state.demo = true;
        assert!(app.has_pending_work());
        app.drain_requests();
        assert!(!app.has_pending_work());
    }

    #[test]
    fn demo_mode_drops_late_live_names_portraits_structures_and_fitting_writes() {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let active_id = app
            .state
            .active_character_id
            .expect("demo active character");
        app.state.fittings_write_generation = 1;
        app.state.fittings_write_in_flight = Some(FittingWriteInFlight {
            character_id: active_id,
            kind: FittingWriteKind::Save,
            fitting_id: None,
            generation: 1,
        });
        let status_before = app.state.status_message.clone();

        app.tx.send(BackendMsg::NamesResolved {
            names: vec![UniverseName {
                id: 98_111_111,
                name: "Live Leak Corp".to_string(),
                category: "corporation".to_string(),
            }],
            rejected: vec![30000142],
        });
        app.tx.send(BackendMsg::StructuresResolved {
            character_id: active_id,
            names: vec![UniverseName {
                id: 1_030_000_000_999,
                name: "Live Leak Keepstar".to_string(),
                category: "structure".to_string(),
            }],
            denied: vec![],
        });
        app.tx.send(BackendMsg::PortraitFetched {
            kind: ImageKind::Type,
            id: 34,
            image: Ok(test_image(8, 8)),
        });
        app.tx.send(BackendMsg::FittingWriteDone {
            character_id: active_id,
            kind: FittingWriteKind::Save,
            outcome: FittingWriteOutcome::Saved { fitting_id: 777 },
            generation: 1,
        });
        app.drain_requests();

        assert_eq!(app.resolver.cached(98_111_111), None);
        assert_eq!(app.resolver.cached(1_030_000_000_999), None);
        assert!(matches!(
            app.state.portrait_state(ImageKind::Type, 34),
            PortraitState::NotRequested
        ));
        assert!(app.state.fittings_write_in_flight.is_none());
        assert!(app.state.fittings_pending_selection.is_none());
        assert_eq!(app.state.status_message, status_before);
    }

    #[test]
    fn live_startup_activates_first_character_when_none_flagged_active() {
        let conn = db::open_in_memory().expect("in-memory db");
        repositories::upsert_character(
            &conn,
            &CharacterRow {
                character_id: 11,
                name: "Alice".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: false,
            },
        )
        .expect("insert 11");
        repositories::upsert_character(
            &conn,
            &CharacterRow {
                character_id: 22,
                name: "Bob".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: false,
            },
        )
        .expect("insert 22");

        let dir = tempfile::tempdir().expect("tempdir");
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: Arc::new(Mutex::new(conn)),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let app = MimirApp::new(
            false,
            Arc::new(Mutex::new(Vec::new())),
            None,
            Some(backends),
        );
        assert_eq!(app.state.characters.len(), 2);
        assert_eq!(app.state.active_character_id, Some(11));
        assert!(app.state.characters[0].is_active);
        assert!(!app.state.characters[1].is_active);
    }

    #[test]
    fn packaged_demo_desktop_needs_no_live_storage_runtime_or_credentials() {
        let mut app = MimirApp::for_desktop(true, Arc::default(), None);
        assert!(app.backends.is_none());
        assert!(app.open_live_on_demo_exit);
        assert!(!app.state.sde_sync_requested);
        assert!(!app.state.login_requested);
        assert!(!app.state.combat_aar.ai_key_present);
        app.apply_initial_view(View::Fittings);
        assert!(app.state.fittings_selected_fitting_id.is_some());
        app.apply_initial_view(View::Pantry);
        assert!(app.state.pantry.as_ready().is_some());
        assert!(app.demo_bundle.is_some());
    }

    #[test]
    fn demo_exit_does_not_flush_demo_startup_view_into_live_db() {
        let conn = db::open_in_memory().expect("in-memory db");
        repositories::set_setting(&conn, "startup_view", View::Wallet.label())
            .expect("seed startup_view");

        let dir = tempfile::tempdir().expect("tempdir");
        let db_handle = Arc::new(Mutex::new(conn));
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: db_handle.clone(),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let mut app = MimirApp::new(
            false,
            Arc::new(Mutex::new(Vec::new())),
            None,
            Some(backends),
        );
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        assert_eq!(app.state.startup_view, View::Wallet);

        // Enter demo and edit startup_view while in demo mode.
        app.state.demo = true;
        crate::demo::data::seed_demo_state(&mut app.state);
        app.drain_requests();
        app.state.startup_view = View::Fittings;
        app.persist_startup_view_if_changed();

        // Exit demo in UI: state.demo becomes false while last_demo_mode is still true.
        app.state.clear_for_demo_exit();
        app.persist_startup_view_if_changed();
        {
            let conn = db_handle.lock().expect("db lock");
            assert_eq!(
                repositories::get_setting(&conn, "startup_view").expect("read setting"),
                Some(View::Wallet.label().to_string())
            );
        }

        // Next frame drain reloads the live startup_view without touching live DB.
        app.drain_requests();
        assert_eq!(app.state.startup_view, View::Wallet);
        app.persist_startup_view_if_changed();
        let conn = db_handle.lock().expect("db lock");
        assert_eq!(
            repositories::get_setting(&conn, "startup_view").expect("read setting"),
            Some(View::Wallet.label().to_string())
        );
    }

    #[test]
    fn needs_tick_ignores_planetary_detail_for_unselected_planet() {
        use crate::esi::models::{ExtractorDetails, PlanetColonyDetail, PlanetPin};

        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.active_character_id = Some(42);
        app.state.planetary_selected_planet_id = Some(700000002);
        app.state.planetary = LoadState::Ready(PlanetaryData {
            colonies: Ok(Vec::new()),
            detail: Some(SelectedColonyDetail {
                selection: PlanetSelection {
                    character_id: 42,
                    planet_id: 700000001,
                },
                result: Ok(PlanetColonyDetail {
                    pins: vec![PlanetPin {
                        pin_id: 1,
                        type_id: 20001,
                        expiry_time: Some(
                            (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339(),
                        ),
                        extractor_details: Some(ExtractorDetails {
                            product_type_id: Some(34),
                            qty_per_cycle: Some(100),
                            cycle_time: Some(3600),
                        }),
                        ..Default::default()
                    }],
                    links: Vec::new(),
                    routes: Vec::new(),
                }),
            }),
        });

        assert!(
            !app.needs_tick(),
            "detail stamped for planet 700000001 must not trigger ticks while 700000002 is selected"
        );

        app.state.planetary_selected_planet_id = Some(700000001);
        assert!(app.needs_tick());
    }

    #[test]
    fn load_cached_state_preserves_existing_location_and_ship_summary() {
        let conn = db::open_in_memory().expect("in-memory db");
        repositories::upsert_character(
            &conn,
            &CharacterRow {
                character_id: 42,
                name: "Pilot".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: true,
            },
        )
        .expect("insert character");
        repositories::set_wallet_balance(
            &conn,
            &repositories::WalletBalanceRow {
                character_id: 42,
                balance: 123_456.78,
            },
        )
        .expect("insert wallet balance");

        let sde = Sde::load_bundled().expect("bundled SDE loads");
        let mut state = AppState::new(false);
        state.summaries.insert(
            42,
            CharacterSummary {
                balance: Some(100.0),
                location_name: Some("Jita IV - Moon 4".to_string()),
                ship_name: Some("Rifter".to_string()),
                ..Default::default()
            },
        );

        load_cached_state(&conn, &sde, &mut state, 42);
        let summary = state.summaries.get(&42).expect("summary retained");
        assert_eq!(summary.balance, Some(123_456.78));
        assert_eq!(summary.location_name.as_deref(), Some("Jita IV - Moon 4"));
        assert_eq!(summary.ship_name.as_deref(), Some("Rifter"));
    }

    #[test]
    fn market_lookup_does_not_invalidate_in_flight_market_fetch() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.active_character_id = Some(42);
        app.last_active_id = Some(42);
        app.state.set_market_selection(34, "Tritanium".to_string());
        let fetch_gen = app.state.market_generation;
        app.state.market_fetch_requested = false;
        assert!(matches!(app.state.market, LoadState::Loading));

        // Simulate an already-spawned unrelated lookup yielding no match while
        // the market fetch at `fetch_gen` is still in flight.
        app.state.market_search = "Tritaniumm".to_string();
        app.state.market_lookup_message = Some("Looking up that item name…".to_string());
        app.state.market_lookup_generation = app.state.market_lookup_generation.wrapping_add(1);
        let lookup_gen = app.state.market_lookup_generation;

        assert_eq!(app.state.market_generation, fetch_gen);
        app.tx.send(BackendMsg::MarketLookupDone {
            generation: lookup_gen,
            query: "Tritaniumm".to_string(),
            result: Ok(Vec::new()),
        });
        app.tx.send(BackendMsg::MarketFetched {
            generation: fetch_gen,
            data: Box::new(MarketData {
                selection: MarketSelection {
                    type_id: 34,
                    type_name: "Tritanium".to_string(),
                    region_id: app.state.market_region_id,
                    character_id: Some(42),
                },
                public_orders: Ok(PublicOrdersData::default()),
                history: Ok(Vec::new()),
                character_orders: Ok(CharacterOrdersData::default()),
            }),
        });
        app.drain_requests();

        assert!(
            app.state.market.is_ready(),
            "in-flight market fetch must apply instead of staying stuck on Loading"
        );
        assert_eq!(
            app.state.market_lookup_message.as_deref(),
            Some(MARKET_LOOKUP_NOT_FOUND)
        );
    }

    #[test]
    fn demo_market_region_switch_without_characters_settles_empty() {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let ids: Vec<i64> = app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        for id in ids {
            app.state.remove_character(id);
        }
        assert!(app.state.active_character_id.is_none());
        assert!(app.state.market_selected_type_id.is_some());

        app.state.set_market_region(10000043);
        assert!(matches!(app.state.market, LoadState::Loading));
        assert!(app.state.market_fetch_requested);

        app.drain_requests();
        assert!(
            matches!(app.state.market, LoadState::Empty),
            "demo region switch without active demo character must settle to Empty"
        );
        assert!(!app.state.market_fetch_requested);
    }

    #[test]
    fn same_frame_aba_character_switch_reloads_all_views() {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let a = app.state.characters[0].character_id;
        let b = app.state.characters[1].character_id;

        app.state.set_active_character(b);
        app.state.set_active_character(a);
        assert_eq!(app.state.active_character_id, Some(a));
        assert!(app.has_pending_work());

        app.drain_requests();
        assert!(!app.has_pending_work());
        assert!(app.state.skills.is_ready());
        assert!(app.state.skill_plans.is_ready());
        assert!(app.state.market.is_ready());
        assert_eq!(app.state.skill_plans_owner, Some(a));
    }

    #[test]
    fn logged_in_preserves_signed_in_refreshing_status_message() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.tx.send(BackendMsg::LoggedIn {
            row: CharacterRow {
                character_id: 777,
                name: "Pilot".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: true,
            },
        });
        app.drain_requests();

        assert_eq!(app.state.active_character_id, Some(777));
        assert_eq!(app.state.status_message, "Signed in. Refreshing...");
    }

    #[test]
    fn fitting_write_survives_mode_switch_as_single_flight_and_drops_stale_landing() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.characters = vec![CharacterRow {
            character_id: 90000001,
            name: "Live Pilot".to_string(),
            corporation_id: 1000166,
            alliance_id: None,
            is_active: true,
        }];
        app.state.set_active_character(90000001);
        app.last_active_id = Some(90000001);
        app.state.fittings_write_generation = 1;
        app.state.fittings_write_in_flight = Some(FittingWriteInFlight {
            character_id: 90000001,
            kind: FittingWriteKind::Save,
            fitting_id: None,
            generation: 1,
        });

        // Toggle into Demo mode and back to live while Write 1 stays in flight.
        crate::demo::data::seed_demo_state(&mut app.state);
        app.drain_requests();
        assert!(app.state.fittings_write_in_flight.is_some());
        assert!(app.state.fittings_write_generation > 1);

        app.state.clear_for_demo_exit();
        app.state.characters = vec![CharacterRow {
            character_id: 90000001,
            name: "Live Pilot".to_string(),
            corporation_id: 1000166,
            alliance_id: None,
            is_active: true,
        }];
        app.state.set_active_character(90000001);
        app.last_active_id = Some(90000001);

        // Returning to live mode keeps the global single-flight guard active.
        assert_eq!(
            decide_fitting_write_start(FittingWriteStart {
                demo: app.state.demo,
                auth_busy: false,
                flight_active: app.state.fittings_write_in_flight.is_some(),
                character_known: true,
                is_active: true,
                backends_wired: true,
                scope_granted: true,
            }),
            Some(FittingWriteRefusal::FlightActive)
        );

        // A mismatched completion generation cannot unlock the active flight.
        app.tx.send(BackendMsg::FittingWriteDone {
            character_id: 90000001,
            kind: FittingWriteKind::Save,
            outcome: FittingWriteOutcome::Saved { fitting_id: 888 },
            generation: 999,
        });
        app.drain_requests();
        assert!(app.state.fittings_write_in_flight.is_some());

        // Write 1's actual completion unlocks the flight but drops the stale outcome.
        let status_before = app.state.status_message.clone();
        app.tx.send(BackendMsg::FittingWriteDone {
            character_id: 90000001,
            kind: FittingWriteKind::Save,
            outcome: FittingWriteOutcome::Saved { fitting_id: 777 },
            generation: 1,
        });
        app.drain_requests();

        assert!(app.state.fittings_write_in_flight.is_none());
        assert_eq!(app.state.fittings_pending_selection, None);
        assert!(!app.state.refresh_requested);
        assert_eq!(app.state.status_message, status_before);
    }

    #[test]
    fn market_and_planetary_refetches_bump_generation_and_drop_older_results() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.active_character_id = Some(42);
        app.last_active_id = Some(42);

        app.state.set_market_selection(34, "Tritanium".to_string());
        let before_first = app.state.market_generation;
        app.state.market_fetch_requested = true;
        app.drain_requests();
        let gen_1 = app.state.market_generation;
        assert!(gen_1 > before_first);

        app.state.market_fetch_requested = true;
        app.drain_requests();
        let gen_2 = app.state.market_generation;
        assert!(gen_2 > gen_1);

        app.tx.send(BackendMsg::MarketFetched {
            generation: gen_2,
            data: Box::new(MarketData {
                selection: MarketSelection {
                    type_id: 34,
                    type_name: "Tritanium".to_string(),
                    region_id: app.state.market_region_id,
                    character_id: Some(42),
                },
                public_orders: Ok(PublicOrdersData::default()),
                history: Ok(Vec::new()),
                character_orders: Ok(CharacterOrdersData::default()),
            }),
        });
        app.drain_requests();
        assert!(matches!(
            &app.state.market,
            LoadState::Ready(bundle) if bundle.character_orders.is_ok()
        ));

        app.tx.send(BackendMsg::MarketFetched {
            generation: gen_1,
            data: Box::new(MarketData {
                selection: MarketSelection {
                    type_id: 34,
                    type_name: "Tritanium".to_string(),
                    region_id: app.state.market_region_id,
                    character_id: Some(42),
                },
                public_orders: Err(crate::app::state::SectionError {
                    message: "public orders request failed".to_string(),
                    needs_reauthorize: false,
                }),
                history: Ok(Vec::new()),
                character_orders: Err(crate::app::state::SectionError {
                    message: "character orders request failed".to_string(),
                    needs_reauthorize: true,
                }),
            }),
        });
        app.drain_requests();
        assert!(
            matches!(
                &app.state.market,
                LoadState::Ready(bundle) if bundle.character_orders.is_ok() && bundle.public_orders.is_ok()
            ),
            "older market fetch must not overwrite newer authorized data"
        );

        app.state.planetary = LoadState::Ready(crate::app::state::PlanetaryData {
            colonies: Ok(Vec::new()),
            detail: None,
        });
        app.state.set_planetary_selection(40000001);
        let p_before = app.state.planetary_generation;
        app.state.planetary_detail_fetch_requested = true;
        app.drain_requests();
        let p_gen_1 = app.state.planetary_generation;
        assert!(p_gen_1 > p_before);

        app.state.planetary_detail_fetch_requested = true;
        app.drain_requests();
        let p_gen_2 = app.state.planetary_generation;
        assert!(p_gen_2 > p_gen_1);

        let selection = PlanetSelection {
            character_id: 42,
            planet_id: 40000001,
        };
        app.tx.send(BackendMsg::PlanetaryDetailFetched {
            generation: p_gen_2,
            selection,
            result: Ok(crate::esi::models::PlanetColonyDetail {
                pins: Vec::new(),
                links: Vec::new(),
                routes: Vec::new(),
            }),
        });
        app.drain_requests();
        assert!(matches!(
            &app.state.planetary,
            LoadState::Ready(bundle) if bundle.detail.as_ref().is_some_and(|d| d.result.is_ok())
        ));

        app.tx.send(BackendMsg::PlanetaryDetailFetched {
            generation: p_gen_1,
            selection,
            result: Err(crate::app::state::SectionError {
                message: "colony detail request failed".to_string(),
                needs_reauthorize: true,
            }),
        });
        app.drain_requests();
        assert!(
            matches!(
                &app.state.planetary,
                LoadState::Ready(bundle) if bundle.detail.as_ref().is_some_and(|d| d.result.is_ok())
            ),
            "older planetary detail fetch must not overwrite newer result"
        );
    }

    #[test]
    fn stepup_for_non_active_character_sets_truthful_status_without_refresh() {
        let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        app.state.characters = vec![
            CharacterRow {
                character_id: 1,
                name: "One".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: false,
            },
            CharacterRow {
                character_id: 2,
                name: "Two".to_string(),
                corporation_id: 1000166,
                alliance_id: None,
                is_active: true,
            },
        ];
        app.state.set_active_character(2);
        app.last_active_id = Some(2);
        app.last_active_generation = app.state.active_character_generation;

        app.tx.send(BackendMsg::StepUpLoggedIn { character_id: 1 });
        app.drain_requests();

        assert_eq!(app.state.status_message, "Permission granted.");
        assert!(!app.state.refresh_requested);
        assert!(!app.state.market_fetch_requested);
        assert!(!app.state.planetary_detail_fetch_requested);
    }

    #[test]
    fn stale_portrait_landing_clears_loading_so_reselection_can_refetch() {
        let mut state = AppState::new(false);
        state.set_market_selection(34, "Tritanium".to_string());
        crate::ui::portraits::ensure_type_icon_requested(&mut state, 34);
        assert_eq!(state.take_portrait_requests(), vec![(ImageKind::Type, 34)]);
        assert!(matches!(
            state.portrait_state(ImageKind::Type, 34),
            PortraitState::Loading
        ));

        // Switching away drops authorization for type 34 while the fetch is in flight.
        state.set_market_selection(35, "Pyerite".to_string());
        assert!(!apply_portrait_landing(
            &mut state,
            ImageKind::Type,
            34,
            Ok(test_image(8, 8))
        ));
        assert!(matches!(
            state.portrait_state(ImageKind::Type, 34),
            PortraitState::NotRequested
        ));

        // Re-selecting Tritanium can now queue a fresh fetch instead of sticking on Loading.
        state.set_market_selection(34, "Tritanium".to_string());
        crate::ui::portraits::ensure_type_icon_requested(&mut state, 34);
        assert_eq!(state.take_portrait_requests(), vec![(ImageKind::Type, 34)]);
        assert!(matches!(
            state.portrait_state(ImageKind::Type, 34),
            PortraitState::Loading
        ));
    }

    #[test]
    fn start_portrait_fetches_clears_loading_when_entity_becomes_unknown_before_spawn() {
        let conn = db::open_in_memory().expect("in-memory db");
        let dir = tempfile::tempdir().expect("tempdir");
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: Arc::new(Mutex::new(conn)),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let mut app = MimirApp::new(
            false,
            Arc::new(Mutex::new(Vec::new())),
            Some(rt),
            Some(backends),
        );

        app.state = standings_state();
        app.state.daemon_logs_enabled = false; // test isolation: never watch real EVE logs
        crate::ui::portraits::ensure_logo_requested(&mut app.state, ImageKind::Faction, 500001);
        assert!(matches!(
            app.state.portrait_state(ImageKind::Faction, 500001),
            PortraitState::Loading
        ));
        assert_eq!(
            app.state.portrait_requests,
            vec![(ImageKind::Faction, 500001)]
        );

        // Removing active character 1 clears character_details after retaining the queued request.
        app.state.remove_character(1);
        app.start_portrait_fetches();
        assert!(matches!(
            app.state.portrait_state(ImageKind::Faction, 500001),
            PortraitState::NotRequested
        ));
        assert!(app.state.portrait_requests.is_empty());

        // When character 2 later loads the same standing, the logo can be requested cleanly.
        app.state.character_details = standings_state().character_details;
        crate::ui::portraits::ensure_logo_requested(&mut app.state, ImageKind::Faction, 500001);
        assert_eq!(
            app.state.portrait_requests,
            vec![(ImageKind::Faction, 500001)]
        );
    }

    fn shell_test_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events,
            ..Default::default()
        }
    }

    #[test]
    fn full_shell_smoke_renders_every_view_without_panic() {
        assert_eq!(View::ALL.len(), 17);
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let ctx = egui::Context::default();
        for view in View::ALL {
            // Activate through the workspace dock so the
            // view's pane is the visible one under test.
            app.activate_view(view);
            let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
                app.show_shell(ui);
            });
            output.textures_delta.clear();
            assert!(
                !output.shapes.is_empty(),
                "view {} produced no shapes",
                view.label()
            );
            assert!(
                output.viewport_output.contains_key(&egui::ViewportId::ROOT),
                "view {} produced no root viewport output",
                view.label()
            );
        }
    }

    #[test]
    fn popout_frame_registers_deferred_viewport_and_round_trips_state() {
        // #656: detaching registers a deferred viewport
        // for the real view, the shared state parks for
        // the callback and reclaims whole (demo roster
        // intact), and redocking stops registering it.
        // Live OS window creation itself cannot run on
        // this headless Linux host; this pins everything
        // up to the window-manager boundary.
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let ctx = egui::Context::default();
        // Headless contexts embed viewports by default;
        // eframe's multi-viewport backend turns that
        // off, which is the configuration under test.
        ctx.set_embed_viewports(false);
        let roster = app.state.characters.len();
        assert!(roster > 0, "demo roster seeded");
        assert!(app.state.viewports.detach(View::Intel));
        app.activate_view(View::Intel);
        // First frame registers the deferred viewport;
        // its output lands once egui runs that pass.
        let mut first = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
            app.show_shell(ui);
        });
        first.textures_delta.clear();
        let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
            app.show_shell(ui);
        });
        output.textures_delta.clear();
        let popout_id = crate::app::viewports::viewport_id(View::Intel);
        assert!(
            output.viewport_output.contains_key(&popout_id),
            "deferred pop-out viewport registered from the root frame; keys={:?}",
            output.viewport_output.keys().collect::<Vec<_>>()
        );
        app.reclaim_popout_state();
        assert_eq!(
            app.state.characters.len(),
            roster,
            "the one shared AppState round-tripped, not a copy"
        );
        assert!(app.state.viewports.is_detached(View::Intel));
        // Simulate the operator closing the pop-out OS
        // window: the backend reports a Close event plus
        // the final outer rect for that viewport, and
        // the shell must redock + record the geometry.
        let mut close_input = shell_test_input(Vec::new());
        close_input.viewports.insert(
            popout_id,
            egui::ViewportInfo {
                events: vec![egui::ViewportEvent::Close],
                outer_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(300.0, 200.0),
                    egui::vec2(900.0, 650.0),
                )),
                ..Default::default()
            },
        );
        let mut output = ctx.run_ui(close_input, |ui| {
            app.show_shell(ui);
        });
        output.textures_delta.clear();
        assert!(
            !app.state.viewports.is_detached(View::Intel),
            "OS window close redocks the workspace"
        );
        // Headless egui reports a synthesized outer
        // rect here (no real window manager), so pin
        // only that restore-safe geometry is on file;
        // exact live-rect recording is covered by the
        // ViewportState record/restore unit tests.
        let recorded = app.state.viewports.geometry(View::Intel);
        assert!(
            recorded.width >= crate::app::viewports::MIN_WIDTH
                && recorded.height >= crate::app::viewports::MIN_HEIGHT,
            "restore-safe geometry on file: {recorded:?}"
        );
    }

    #[test]
    fn demo_popout_parked_placeholder_never_persists_egui_memory() {
        // P1-3 regression: eframe reads
        // persist_egui_memory() AFTER ui() returns,
        // while the real state is parked. The
        // never-parked demo_mode flag (and the
        // same-mode placeholder) must keep demo at
        // zero disk writes with a pop-out open.
        use eframe::App as _;
        let live = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
        assert!(!live.demo_mode);
        assert!(live.persist_egui_memory(), "live mode persists memory");
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        assert!(app.demo_mode);
        assert!(!app.persist_egui_memory());
        assert!(
            !app.drain_requests(),
            "empty drain reports no background landing"
        );
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        assert!(app.state.viewports.detach(View::Intel));
        app.activate_view(View::Intel);
        let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
            app.show_shell(ui);
        });
        output.textures_delta.clear();
        // State is now parked; self.state is the
        // placeholder eframe callbacks would observe.
        assert!(app.demo_mode, "never-parked flag stays demo");
        assert!(
            app.state.demo,
            "placeholder built with AppState::new(demo_mode)"
        );
        assert!(
            !app.persist_egui_memory(),
            "demo must never persist egui memory while parked"
        );
        app.reclaim_popout_state();
        assert!(app.state.demo);
        assert!(!app.persist_egui_memory());
    }

    #[test]
    fn popout_child_pass_close_requested_redocks() {
        // P2-1 regression: the Close event consumed in
        // the CHILD pass (render_popout itself) must
        // redock, without waiting for the root poll.
        fn parked_intel() -> ParkedPopout {
            let mut state = AppState::new(true);
            assert!(state.viewports.detach(View::Intel));
            ParkedPopout {
                state,
                portraits: ui::portraits::PortraitImageCache::new(),
                resolver: NameResolver::new(),
                sde: Sde::default(),
                fitting_types: None,
                dogma: None,
                dogma_load_failed: false,
                gpu_formats: None,
                starmap: None,
                starmap_load_failed: false,
                location_link: crate::starmap::waypoint_guard::LocationLink::Demo,
            }
        }
        let ctx = egui::Context::default();
        // No Close: stays detached.
        let mut parked = parked_intel();
        let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
            render_popout(ui, View::Intel, &mut parked);
        });
        output.textures_delta.clear();
        assert!(parked.state.viewports.is_detached(View::Intel));
        // Close in this viewport's own input: redocks.
        let mut parked = parked_intel();
        let mut close_input = shell_test_input(Vec::new());
        close_input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                events: vec![egui::ViewportEvent::Close],
                ..Default::default()
            },
        );
        let mut output = ctx.run_ui(close_input, |ui| {
            render_popout(ui, View::Intel, &mut parked);
        });
        output.textures_delta.clear();
        assert!(
            !parked.state.viewports.is_detached(View::Intel),
            "child-pass close_requested redocks immediately"
        );
    }

    #[test]
    fn shortcut_hints_name_the_key_on_the_players_own_keyboard() {
        assert_eq!(command_hint(true, "K"), "⌘K");
        assert_eq!(command_hint(false, "1"), "Ctrl+1");
    }

    #[test]
    fn popout_frames_open_no_second_backends() {
        // Acceptance invariant (#656): pop-outs share
        // the ONE AppState/backends - no second
        // rusqlite connection or EsiClient is opened
        // across detach + deferred frames + reclaim.
        let conn = db::open_in_memory().expect("in-memory db");
        let dir = tempfile::tempdir().expect("tempdir");
        let backends = Backends {
            esi: Arc::new(EsiClient::default()),
            token_store: Arc::new(TokenStore::file_only(dir.path().join("tokens.json"))),
            db: Arc::new(Mutex::new(conn)),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(dir.path().to_path_buf())),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let mut app = MimirApp::new(
            false,
            Arc::new(Mutex::new(Vec::new())),
            Some(rt),
            Some(backends),
        );
        app.state.daemon_logs_enabled = false; // test isolation
        app.state.status_message = "shared-state marker".to_string();
        let (db_before, esi_before) = {
            let backends = app.backends.as_ref().expect("backends wired");
            (backends.db.clone(), backends.esi.clone())
        };
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        assert!(app.state.viewports.detach(View::Intel));
        app.activate_view(View::Intel);
        for _ in 0..2 {
            let mut output = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
                app.show_shell(ui);
            });
            output.textures_delta.clear();
        }
        app.reclaim_popout_state();
        assert_eq!(
            app.state.status_message, "shared-state marker",
            "the same AppState round-tripped through the bridge"
        );
        let backends = app.backends.as_ref().expect("backends still wired");
        assert!(
            Arc::ptr_eq(&db_before, &backends.db),
            "same rusqlite connection Arc, no second connection"
        );
        assert!(
            Arc::ptr_eq(&esi_before, &backends.esi),
            "same EsiClient Arc, no second client"
        );
        // Identity, not refcount: background workers
        // legitimately clone these Arcs, but every
        // clone still points at the one connection /
        // one client proven above.
    }

    #[test]
    fn quick_sight_and_workspace_keys_respect_text_focus_guard() {
        // #652 focus guard regression: Cmd+K and Cmd+1..4
        // must not fire while text input owns the keyboard,
        // and must fire when it does not.
        fn cmd_key(key: egui::Key) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    command: true,
                    ctrl: true,
                    mac_cmd: true,
                    ..Default::default()
                },
            }
        }
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let ctx = egui::Context::default();
        let frame = |app: &mut MimirApp, events: Vec<egui::Event>| {
            // egui derives InputState.modifiers from the
            // ModifiersChanged event stream, not per-event
            // Key fields alone.
            let mut with_mods = vec![egui::Event::ModifiersChanged(egui::Modifiers {
                command: true,
                ctrl: true,
                mac_cmd: true,
                ..Default::default()
            })];
            with_mods.extend(events);
            let mut output = ctx.run_ui(shell_test_input(with_mods), |ui| {
                app.show_shell(ui);
            });
            output.textures_delta.clear();
        };
        frame(&mut app, Vec::new());
        // Typing: neither shortcut fires.
        app.state.text_input_focused = true;
        frame(&mut app, vec![cmd_key(egui::Key::K)]);
        assert!(!app.quick_sight.open, "Cmd+K must not open while typing");
        app.state.text_input_focused = true;
        frame(&mut app, vec![cmd_key(egui::Key::Num2)]);
        assert_eq!(
            app.active_workspace,
            ui::tiles::Workspace::CommandDeck,
            "Cmd+2 must not switch workspace while typing"
        );
        // Not typing: both fire.
        frame(&mut app, vec![cmd_key(egui::Key::Num2)]);
        assert_eq!(app.active_workspace, ui::tiles::Workspace::FittingHangar);
        frame(&mut app, vec![cmd_key(egui::Key::K)]);
        assert!(
            app.quick_sight.open,
            "Cmd+K opens Quick-Sight when not typing"
        );
        assert!(
            !app.quick_sight_index.is_empty(),
            "opening builds the search index"
        );
    }

    #[test]
    fn slash_focuses_only_the_focused_panes_search_box() {
        // Each Fitting & Hangar tab must take '/' after it is activated.
        // The focused widget id differs between the two views.
        fn focused_after_slash(view: View) -> Option<egui::Id> {
            let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
            let ctx = egui::Context::default();
            let run = |app: &mut MimirApp, events: Vec<egui::Event>| {
                let mut output = ctx.run_ui(shell_test_input(events), |ui| {
                    app.show_shell(ui);
                });
                output.textures_delta.clear();
            };
            run(&mut app, Vec::new());
            app.activate_view(view);
            run(&mut app, Vec::new());
            run(&mut app, vec![egui::Event::Text("/".to_string())]);
            // One more frame so request_focus lands.
            run(&mut app, Vec::new());
            assert!(!app.state.focus_search, "slash must be consumed");
            ctx.memory(|m| m.focused())
        }
        let fittings_focus = focused_after_slash(View::Fittings);
        let assets_focus = focused_after_slash(View::Assets);
        assert!(fittings_focus.is_some(), "fittings search takes focus");
        assert!(assets_focus.is_some(), "assets search takes focus");
        assert_ne!(
            fittings_focus, assets_focus,
            "slash must route to the focused pane, not the first rendered"
        );
    }

    #[test]
    fn top_bar_refresh_button_still_clickable_over_drag_area() {
        use egui_kittest::kittest::Queryable;

        let mut harness = shell_accesskit_harness(egui::vec2(1280.0, 800.0));
        assert!(!harness.state().state.refresh_requested);
        harness.get_by_label("Refresh").click();
        // A subsequent frame consumes the request; the message records the
        // demo refresh response even after the flag has been cleared.
        harness.run_steps(2);
        assert!(
            harness
                .state()
                .state
                .status_message
                .contains("no network refresh"),
            "Refresh button click must survive the instrument bar drag area"
        );
    }

    fn shell_accesskit_harness(size: egui::Vec2) -> egui_kittest::Harness<'static, MimirApp> {
        let app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        egui_kittest::Harness::builder()
            .with_size(size)
            .build_ui_state(|ui, app| app.show_shell(ui), app)
    }

    #[test]
    fn quick_sight_button_is_centered_and_opens_from_instrument_bar() {
        use egui_kittest::kittest::Queryable;

        for width in [1280.0, 1440.0] {
            let mut harness = shell_accesskit_harness(egui::vec2(width, 800.0));
            let search = harness.get_by_label("Sight ship, solar system, blueprint…");
            assert!((search.rect().center().x - width / 2.0).abs() <= 1.0);
            search.click();
            harness.run_steps(2);
            let app = harness.state();
            assert!(app.quick_sight.open && !app.quick_sight_index.is_empty());
        }
    }

    #[test]
    fn navigation_rail_keeps_footer_visible_when_all_views_expands() {
        use egui_kittest::kittest::Queryable;

        let mut harness = shell_accesskit_harness(egui::vec2(1280.0, 800.0));
        let footer = harness.get_by_label("Zero Raw IDs · Honest Math").rect();
        assert!(
            footer.bottom() <= 800.0 && footer.top() >= 750.0,
            "{footer:?}"
        );
        assert!(harness.query_by_label("Mining").is_none());

        harness.get_by_label("All views").click();
        harness.run_steps(4);
        assert!(harness.query_by_label("Mining").is_some());
        assert_eq!(
            footer,
            harness.get_by_label("Zero Raw IDs · Honest Math").rect()
        );
    }

    #[test]
    fn pilot_card_switches_character_by_accesskit_name() {
        use egui_kittest::kittest::Queryable;

        let mut harness = shell_accesskit_harness(egui::vec2(1280.0, 800.0));
        let state = &harness.state().state;
        let next = state
            .characters
            .iter()
            .find(|row| Some(row.character_id) != state.active_character_id)
            .expect("demo has multiple pilots");
        let (id, name) = (next.character_id, next.name.clone());
        harness
            .get_all_by_role_and_label(egui::Role::Button, &name)
            .find(|node| node.rect().right() <= 210.0)
            .expect("pilot selector in navigation rail")
            .click_accesskit();
        harness.run_steps(2);
        assert_eq!(harness.state().state.active_character_id, Some(id));
    }

    #[test]
    fn dashboard_links_open_the_destination_pane_in_its_workspace() {
        use egui_kittest::kittest::Queryable;
        use ui::tiles::Workspace;

        let mut harness = shell_accesskit_harness(egui::vec2(1280.0, 800.0));
        for (label, view, workspace) in [
            ("Open Wallet (key 4)", View::Wallet, Workspace::CommandDeck),
            (
                "Open Skills (key 3)",
                View::Skills,
                Workspace::ExplorationOps,
            ),
        ] {
            harness.state_mut().activate_view(View::Dashboard);
            harness.run_steps(2);
            harness.get_by_label(label).click();
            harness.run_steps(2);

            let app = harness.state();
            assert_eq!(app.state.view, view);
            assert_eq!(app.active_workspace, workspace);
            let tree = app.tiles_trees[workspace.index()].as_ref().unwrap();
            assert!(tree.active_tiles().into_iter().any(|id| {
                matches!(tree.tiles.get(id), Some(egui_tiles::Tile::Pane(pane)) if *pane == view)
            }));
        }
    }

    #[test]
    fn live_initial_view_preserves_the_workspace_layout() {
        use ui::tiles::Workspace;

        // Exercise the live routing branch without opening live backends or the keyring.
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        app.state.demo = false;
        let workspace = Workspace::FittingHangar;
        let saved_tree = egui_tiles::Tree::new_horizontal(
            egui::Id::unique("test_custom_fitting_layout"),
            vec![View::CombatAar, View::Fittings],
        );
        app.tiles_trees[workspace.index()] = Some(saved_tree.clone());

        app.apply_initial_view(View::CombatAar);

        assert_eq!(app.active_workspace, workspace);
        assert_eq!(app.state.view, View::CombatAar);
        assert_eq!(app.tiles_trees[workspace.index()], Some(saved_tree));
    }

    #[test]
    fn demo_exit_restores_the_startup_workspace_preset_without_live_storage() {
        use ui::tiles::{default_tree, Workspace};

        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        app.apply_initial_view(View::CombatAar);
        app.state.daemon_logs_enabled = false;
        let workspace = Workspace::FittingHangar;
        let preset = default_tree(workspace);
        assert_ne!(app.tiles_trees[workspace.index()].as_ref(), Some(&preset));

        app.state.demo = false;
        app.drain_requests();

        assert_eq!(app.tiles_trees[workspace.index()], Some(preset));
        assert_eq!(app.state.view, View::CombatAar);
    }

    #[test]
    fn top_bar_drag_emits_start_drag_viewport_command() {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let ctx = egui::Context::default();
        // Warm-up frame establishes the top-bar layout and widget ids.
        let mut warmup = ctx.run_ui(shell_test_input(Vec::new()), |ui| {
            app.show_shell(ui);
        });
        warmup.textures_delta.clear();

        let press_pos = egui::pos2(340.0, 16.0);
        let mut press = ctx.run_ui(
            shell_test_input(vec![egui::Event::PointerButton {
                pos: press_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }]),
            |ui| {
                app.show_shell(ui);
            },
        );
        press.textures_delta.clear();

        let mut saw_start_drag = false;
        for moved in [egui::pos2(360.0, 16.0), egui::pos2(400.0, 16.0)] {
            let mut output = ctx.run_ui(
                shell_test_input(vec![egui::Event::PointerMoved(moved)]),
                |ui| {
                    app.show_shell(ui);
                },
            );
            output.textures_delta.clear();
            if output.viewport_output.values().any(|viewport| {
                viewport
                    .commands
                    .contains(&egui::ViewportCommand::StartDrag)
            }) {
                saw_start_drag = true;
            }
        }
        assert!(
            saw_start_drag,
            "press+move over the empty top bar must emit ViewportCommand::StartDrag"
        );
    }

    #[test]
    fn waypoint_start_refuses_demo_inflight_and_ungranted_before_http() {
        // #645 repair (P2-4): the shell guardrail, at the
        // decision level start_waypoint_write obeys.
        let granted = vec![crate::starmap::waypoint_guard::WAYPOINT_SCOPE.to_string()];
        let ungranted = vec!["esi-skills.read_skills.v1".to_string()];
        // Demo refuses even a granted, idle, wired send.
        assert_eq!(
            waypoint_start_decision(true, false, true, &granted),
            WaypointStart::RefuseDemo
        );
        // A second send while one is in flight refuses.
        assert_eq!(
            waypoint_start_decision(false, true, true, &granted),
            WaypointStart::RefuseInFlight
        );
        // No live backends: nothing can send.
        assert_eq!(
            waypoint_start_decision(false, false, false, &granted),
            WaypointStart::RefuseNoBackends
        );
        // Missing scope refuses (the caller sets
        // needs_reauthorize instead of sending).
        assert_eq!(
            waypoint_start_decision(false, false, true, &ungranted),
            WaypointStart::RefuseScope
        );
        assert_eq!(
            waypoint_start_decision(false, false, true, &[]),
            WaypointStart::RefuseScope
        );
        // Only live + idle + wired + granted proceeds.
        assert_eq!(
            waypoint_start_decision(false, false, true, &granted),
            WaypointStart::Proceed
        );
    }

    #[test]
    fn waypoint_stale_results_are_dropped_by_generation_or_character() {
        // Current generation + active character: lands.
        assert!(!waypoint_result_stale(7, 7, 42, Some(42)));
        // Superseded generation: stale.
        assert!(waypoint_result_stale(6, 7, 42, Some(42)));
        // Another character is active now: stale.
        assert!(waypoint_result_stale(7, 7, 42, Some(99)));
        // No active character: stale.
        assert!(waypoint_result_stale(7, 7, 42, None));
    }
}
