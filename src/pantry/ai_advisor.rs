//! Solver-grounded AI Pantry & Industry Bottleneck Copilot
//! (#644, ADR-012).
//!
//! The deterministic solvers stay the only source of numbers:
//! [`PantryDagSnapshot`] is built from the shipped Pantry index
//! (`indexer::aggregate_available_by_type`) and the Sankey-DAG
//! solvers (`industry_dag` graph + `make_vs_buy::quote_batch`),
//! and every figure a model may cite already exists in that
//! snapshot. The prompt carries item NAMES and counts only —
//! never OAuth metadata, account identifiers, private
//! corporation rows, or raw numeric EVE ids — so type ids are
//! resolved back deterministically by
//! [`hallucination_guard`] before anything renders.
//!
//! Network discipline mirrors #641: the single network path is
//! [`generate_advice`], called by the shell only from the
//! explicit Generate action. Building a snapshot, assembling a
//! prompt, parsing, and validating never touch the transport.
//! Validated reports cache in SQLite `ai_pantry_reports` keyed
//! by the snapshot SHA-256 (see `storage::repositories`); demo
//! mode answers from [`demo_report`] with zero network and
//! zero database writes. Logs with `[AI]` / `[PANTRY]`; secret
//! values are never logged.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ai::provider::{
    validate_endpoint_url, AiConfig, AiError, AiMode, ChatRequest, ChatTransport, SecretStore,
    MAX_REQUEST_BYTES,
};
use crate::industry_dag::make_vs_buy::{quote_batch, OrderBooks};
use crate::industry_dag::DagGraph;
use crate::pantry::indexer::{aggregate_available_by_type, PantryItem};

/// Hard ceiling on actions accepted from one response.
pub const MAX_ADVISOR_ACTIONS: usize = 8;
/// Model id stamped on the deterministic offline demo report.
pub const DEMO_MODEL_ID: &str = "demo-offline";
/// Prompt/guard contract version, folded into the cache
/// key so a prompt change can never replay stale-shaped
/// reports (v2: per-kind ISK figures + digit-free prose).
pub const PROMPT_VERSION: &str = "advisor-prompt-v2";
/// Pantry-only projection bound: the largest stacks the
/// advisor may see when no production target is selected.
/// Keeps multi-thousand-type hangars inside the request
/// size cap and sends a cloud model only what the
/// liquidation surface needs.
pub const PANTRY_ONLY_MAX_ITEMS: usize = 200;

/// One deterministic snapshot row: a resolved item name plus
/// every quantity/ISK figure an advisor action may cite for
/// that item. `type_id` is internal identity only — it is part
/// of the cache fingerprint, never of the prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub type_id: i64,
    pub item_name: String,
    pub tier: String,
    pub quantity_required: i64,
    pub quantity_supplied: i64,
    pub quantity_on_hand: i64,
    /// `max(required - on_hand, 0)`, computed at build time so
    /// a Buy quantity is itself a snapshot figure.
    pub quantity_missing: i64,
    /// Per-kind solver figures (whole ISK, `quote_batch`
    /// complete fills only; `None` is the honest "no
    /// quote" state, never zero). Each is THE figure an
    /// action of that kind must cite — the guard compares
    /// kind-to-kind so a Buy never shows a batch price or
    /// a Liquidate a purchase cost.
    /// Cost to buy exactly `quantity_missing` from asks.
    pub buy_cost_isk: Option<i64>,
    /// Bid-side value of selling `quantity_on_hand`.
    pub liquidate_value_isk: Option<i64>,
    /// Buy-the-output minus buy-its-direct-inputs delta
    /// (both ask-priced); `None` unless every side quotes.
    pub build_savings_isk: Option<i64>,
}

impl SnapshotEntry {
    /// The one figure an action of `kind` may cite.
    pub fn isk_for(&self, kind: AdvisorActionKind) -> Option<i64> {
        match kind {
            AdvisorActionKind::Buy => self.buy_cost_isk,
            AdvisorActionKind::Liquidate => self.liquidate_value_isk,
            AdvisorActionKind::Build => self.build_savings_isk,
        }
    }
}

/// One deterministic material-flow edge (material -> product).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotEdge {
    pub from_type_id: i64,
    pub to_type_id: i64,
    pub quantity: i64,
}

/// The deterministic solver snapshot handed (by name) to the
/// model and used (by id) to validate its answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PantryDagSnapshot {
    pub product_name: Option<String>,
    pub entries: Vec<SnapshotEntry>,
    pub edges: Vec<SnapshotEdge>,
}

impl PantryDagSnapshot {
    /// Pantry-only snapshot: cross-character available stock
    /// aggregated by the shipped indexer. Quantities required
    /// stay zero (no production target selected), so the
    /// honest advisor surface is liquidation/coverage only.
    pub fn from_pantry_items(items: &[PantryItem], name_for: &dyn Fn(i64) -> String) -> Self {
        let totals = aggregate_available_by_type(items);
        // Bound the projection to the largest stacks:
        // an unbounded hangar dump both breaches the
        // request size cap for real accounts and sends a
        // cloud model far more inventory than liquidation
        // advice needs. Unresolved names are excluded
        // outright — "Unknown Item" can never be cited
        // unambiguously.
        let mut ranked: Vec<(i64, i64, String)> = totals
            .into_iter()
            .map(|(type_id, on_hand)| (type_id, on_hand, name_for(type_id)))
            .filter(|(_, _, name)| name != "Unknown Item")
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(PANTRY_ONLY_MAX_ITEMS);
        let entries = ranked
            .into_iter()
            .map(|(type_id, on_hand, item_name)| SnapshotEntry {
                type_id,
                item_name,
                tier: "Pantry".to_string(),
                quantity_required: 0,
                quantity_supplied: 0,
                quantity_on_hand: on_hand,
                quantity_missing: 0,
                buy_cost_isk: None,
                liquidate_value_isk: None,
                build_savings_isk: None,
            })
            .collect();
        let snapshot = Self {
            product_name: None,
            entries,
            edges: Vec::new(),
        }
        .normalized();
        tracing::debug!(
            "[PANTRY] advisor snapshot from pantry entries={}",
            snapshot.entries.len()
        );
        snapshot
    }

    /// DAG snapshot: node demand/supply from the shipped
    /// `industry_dag` graph, on-hand totals from the Pantry
    /// snapshot, batch values from `make_vs_buy::quote_batch`
    /// over the loaded order books (complete fills only).
    pub fn from_dag(
        graph: &DagGraph,
        pantry_totals: Option<&BTreeMap<i64, i64>>,
        books: Option<&OrderBooks>,
        name_for: &dyn Fn(i64) -> String,
        product_name: Option<String>,
    ) -> Self {
        use petgraph::visit::{EdgeRef, IntoEdgeReferences};
        // Complete-fill whole-ISK quote helper; partial
        // depth is the honest "no quote" state.
        let quote_isk =
            |levels: &[crate::industry_dag::make_vs_buy::BookLevel], volume: i64| -> Option<i64> {
                quote_batch(levels, volume)
                    .total_cost()
                    .filter(|cost| cost.is_finite() && *cost >= 0.0)
                    .map(|cost| cost.round() as i64)
            };
        let entries = graph
            .node_indices()
            .filter_map(|index| {
                let node = &graph[index];
                // Unresolved names never enter the snapshot:
                // "Unknown Item" cannot be cited unambiguously.
                let item_name = name_for(node.type_id);
                if item_name == "Unknown Item" {
                    return None;
                }
                let on_hand = pantry_totals
                    .and_then(|totals| totals.get(&node.type_id).copied())
                    .unwrap_or(0);
                let missing = (node.quantity_required - on_hand).max(0);
                let (buy_cost_isk, liquidate_value_isk, build_savings_isk) = match books {
                    None => (None, None, None),
                    Some(books) => {
                        let buy = quote_isk(books.asks_for(node.type_id), missing);
                        let liquidate = quote_isk(books.bids_for(node.type_id), on_hand);
                        // Build delta: buying the required
                        // output batch vs buying its direct
                        // inputs (both ask-priced). Only when
                        // every side quotes completely.
                        let output_cost =
                            quote_isk(books.asks_for(node.type_id), node.quantity_required);
                        let mut inputs_cost: i64 = 0;
                        let mut inputs_complete = output_cost.is_some();
                        for edge in graph.edges_directed(index, petgraph::Direction::Incoming) {
                            let input = &graph[edge.source()];
                            match quote_isk(books.asks_for(input.type_id), edge.weight().quantity) {
                                Some(cost) => inputs_cost += cost,
                                None => inputs_complete = false,
                            }
                        }
                        if graph
                            .edges_directed(index, petgraph::Direction::Incoming)
                            .next()
                            .is_none()
                        {
                            inputs_complete = false;
                        }
                        let savings = match (output_cost, inputs_complete) {
                            (Some(output), true) => Some(output - inputs_cost),
                            _ => None,
                        };
                        (buy, liquidate, savings)
                    }
                };
                Some(SnapshotEntry {
                    type_id: node.type_id,
                    item_name,
                    tier: node.tier.label().to_string(),
                    quantity_required: node.quantity_required,
                    quantity_supplied: node.quantity_supplied,
                    quantity_on_hand: on_hand,
                    quantity_missing: missing,
                    buy_cost_isk,
                    liquidate_value_isk,
                    build_savings_isk,
                })
            })
            .collect();
        let edges = graph
            .edge_references()
            .map(|edge| SnapshotEdge {
                from_type_id: graph[edge.source()].type_id,
                to_type_id: graph[edge.target()].type_id,
                quantity: edge.weight().quantity,
            })
            .collect();
        let snapshot = Self {
            product_name,
            entries,
            edges,
        }
        .normalized();
        tracing::debug!(
            "[PANTRY] advisor snapshot from dag entries={} edges={}",
            snapshot.entries.len(),
            snapshot.edges.len()
        );
        snapshot
    }

    /// Stable order for hashing and prompting: entries by
    /// type id, edges by (from, to, quantity). Two equivalent
    /// builds normalize to byte-identical snapshots.
    pub fn normalized(mut self) -> Self {
        self.entries.sort_by(|a, b| {
            a.type_id
                .cmp(&b.type_id)
                .then_with(|| a.item_name.cmp(&b.item_name))
        });
        self.edges.sort_by(|a, b| {
            (a.from_type_id, a.to_type_id, a.quantity).cmp(&(
                b.from_type_id,
                b.to_type_id,
                b.quantity,
            ))
        });
        self
    }

    /// Canonical JSON of the normalized snapshot (serde struct
    /// field order is declaration order, so this is stable).
    pub fn canonical_json(&self) -> String {
        serde_json::to_string(&self.clone().normalized())
            .unwrap_or_else(|_| "{\"entries\":[],\"edges\":[]}".to_string())
    }

    /// Cache fingerprint: SHA-256 hex over [`Self::canonical_json`].
    pub fn sha256_hex(&self) -> String {
        let digest = Sha256::digest(self.canonical_json().as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// SQLite cache key: content hash plus prompt
    /// contract version and model id, so switching models
    /// or shipping a prompt change can never replay a
    /// stale-shaped report. Stored in the same
    /// `snapshot_sha256` column (table shape unchanged)
    /// and stamped onto validated reports.
    pub fn cache_key(&self, model_id: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.canonical_json().as_bytes());
        hasher.update(b"\n");
        hasher.update(PROMPT_VERSION.as_bytes());
        hasher.update(b"\n");
        hasher.update(model_id.as_bytes());
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn entry(&self, type_id: i64) -> Option<&SnapshotEntry> {
        self.entries.iter().find(|entry| entry.type_id == type_id)
    }

    /// Exact-name lookup (case-sensitive): the model must cite
    /// the snapshot's own spelling or the guard rejects it.
    pub fn entry_by_name(&self, item_name: &str) -> Option<&SnapshotEntry> {
        self.entries
            .iter()
            .find(|entry| entry.item_name == item_name)
    }

    /// The prompt-facing projection: names and counts only.
    /// No type ids, no character/corporation/account data can
    /// appear here because the snapshot never carries them.
    pub fn prompt_json(&self) -> String {
        let normalized = self.clone().normalized();
        let name_of = |type_id: i64| {
            normalized
                .entry(type_id)
                .map(|entry| entry.item_name.clone())
                .unwrap_or_else(|| "Unknown Item".to_string())
        };
        let payload = serde_json::json!({
            "product": normalized.product_name,
            "items": normalized.entries.iter().map(|entry| serde_json::json!({
                "name": entry.item_name,
                "tier": entry.tier,
                "required": entry.quantity_required,
                "supplied": entry.quantity_supplied,
                "on_hand": entry.quantity_on_hand,
                "missing": entry.quantity_missing,
                "buy_cost_isk": entry.buy_cost_isk,
                "liquidate_value_isk": entry.liquidate_value_isk,
                "build_savings_isk": entry.build_savings_isk,
            })).collect::<Vec<_>>(),
            "flows": normalized.edges.iter().map(|edge| serde_json::json!({
                "from": name_of(edge.from_type_id),
                "to": name_of(edge.to_type_id),
                "quantity": edge.quantity,
            })).collect::<Vec<_>>(),
        });
        payload.to_string()
    }
}

/// Whether the shared #641 provider settings can answer an
/// advisor request right now: endpoint + model present, and a
/// keychain key when the route is BYOK. Pure; drives the
/// one-click Configure CTA in both advisor surfaces.
pub fn advisor_configured(mode: AiMode, base_url: &str, model: &str, key_present: bool) -> bool {
    !base_url.trim().is_empty()
        && !model.trim().is_empty()
        && (mode == AiMode::Local || key_present)
}

/// Build the OpenAI-compatible request body for one snapshot.
/// The system prompt demands JSON-only output citing snapshot
/// names/quantities/ISK verbatim; oversize payloads reject
/// with [`AiError::RequestTooLarge`] before any key fetch.
pub fn build_advisor_request_body(
    config: &AiConfig,
    snapshot: &PantryDagSnapshot,
) -> Result<String, AiError> {
    let system = "You are an EVE Online industry advisor. Answer with JSON only, no markdown. \
Schema: {\"summary\": string, \"actions\": [{\"action\": \"buy\"|\"build\"|\"liquidate\", \
\"item_name\": string, \"quantity\": integer, \"isk_value\": integer or null, \
\"rationale\": string, \"bottleneck_names\": [string]}]}. \
Use ONLY item names, quantities, and ISK figures that appear verbatim in the snapshot: \
buy quantity must equal that item's missing count and isk_value its buy_cost_isk, \
build quantity its required count and isk_value its build_savings_isk, \
liquidate quantity its on-hand count and isk_value its liquidate_value_isk (or null). \
Never invent items, quantities, or prices. IMPORTANT: summary and rationale must \
contain NO digits at all — numbers render separately from the solver figures, and \
any digit in prose rejects the whole report. Rank the most valuable actions first.";
    let user = format!(
        "Deterministic Pantry/industry snapshot (solver output, names and counts only):\n{}\n\
Recommend at most {MAX_ADVISOR_ACTIONS} ranked production or liquidation actions.",
        snapshot.prompt_json()
    );
    let body = serde_json::json!({
        "model": config.model,
        "temperature": 0,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    });
    let text = body.to_string();
    if text.len() > MAX_REQUEST_BYTES {
        tracing::warn!(
            "[AI] advisor request rejected bytes={} limit={}",
            text.len(),
            MAX_REQUEST_BYTES
        );
        return Err(AiError::RequestTooLarge);
    }
    tracing::debug!(
        "[AI] advisor prompt assembled entries={} bytes={}",
        snapshot.entries.len(),
        text.len()
    );
    Ok(text)
}

/// Recommendation kinds the guard can ground in the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdvisorActionKind {
    Buy,
    Build,
    Liquidate,
}

impl AdvisorActionKind {
    pub fn label(&self) -> &'static str {
        match self {
            AdvisorActionKind::Buy => "Buy",
            AdvisorActionKind::Build => "Build",
            AdvisorActionKind::Liquidate => "Liquidate",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "buy" => Some(AdvisorActionKind::Buy),
            "build" => Some(AdvisorActionKind::Build),
            "liquidate" | "sell" => Some(AdvisorActionKind::Liquidate),
            _ => None,
        }
    }
}

/// One validated recommendation: every id was resolved from
/// the snapshot by exact name, and quantity/ISK matched the
/// snapshot figures exactly (see [`hallucination_guard`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisorAction {
    pub kind: AdvisorActionKind,
    pub type_id: i64,
    pub item_name: String,
    pub quantity: i64,
    pub isk_value: Option<i64>,
    pub rationale: String,
    pub bottleneck_type_ids: Vec<i64>,
}

/// One validated advisor report, cached by snapshot SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisorReport {
    pub summary: String,
    pub actions: Vec<AdvisorAction>,
    pub snapshot_sha256: String,
    pub model_id: String,
}

/// Cheap live-input identity for staleness fencing
/// (#644 repair): selected Industry product,
/// run quantity, Pantry content fingerprint (an
/// `Option` end to end — `None` means Pantry not
/// loaded, never a `0` sentinel), and the market-books
/// generation. Landings compare against the LIVE value
/// and the panel shows a stale hint whenever the
/// displayed report's fingerprint differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AdvisorInputs {
    pub product_type_id: Option<i64>,
    pub quantity: i64,
    pub pantry_fingerprint: Option<u64>,
    pub market_generation: u64,
}

impl AdvisorInputs {
    pub fn fingerprint(&self) -> String {
        let canonical = serde_json::to_string(self).unwrap_or_default();
        Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// One unvalidated action exactly as the model sent it. The
/// optional `type_id` is never trusted: when present it must
/// agree with the name resolution or the report rejects.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RawAdvisorAction {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub item_name: String,
    #[serde(default)]
    pub type_id: Option<i64>,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub isk_value: Option<i64>,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub bottleneck_names: Vec<String>,
}

/// One unvalidated report exactly as the model sent it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RawAdvisorReport {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub actions: Vec<RawAdvisorAction>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletion {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    content: String,
}

/// Parse a chat-completion response into the raw report.
/// Accepts the OpenAI envelope or a bare payload object, with
/// one optional markdown fence (the #641 tolerance). Any
/// shape failure is a typed `MalformedResponse`; semantic
/// grounding is the guard's job, not the parser's.
pub fn parse_advisor_response(text: &str) -> Result<RawAdvisorReport, AiError> {
    let payload_text = if let Ok(completion) = serde_json::from_str::<ChatCompletion>(text) {
        completion
            .choices
            .into_iter()
            .next()
            .map(|choice| choice.message.content)
            .ok_or_else(|| AiError::MalformedResponse("response held no choices".to_string()))?
    } else {
        text.to_string()
    };
    let trimmed = payload_text.trim();
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let mut report: RawAdvisorReport = serde_json::from_str(unfenced).map_err(|error| {
        AiError::MalformedResponse(format!("structured advisor output did not parse: {error}"))
    })?;
    report.actions.truncate(MAX_ADVISOR_ACTIONS);
    Ok(report)
}

/// Strict ADR-012 grounding: a raw report becomes an
/// [`AdvisorReport`] only when EVERY action's item, quantity,
/// ISK figure, and bottleneck reference matches the snapshot
/// exactly. Any mismatch rejects the whole candidate.
pub mod hallucination_guard {
    use super::{
        AdvisorAction, AdvisorActionKind, AdvisorReport, PantryDagSnapshot, RawAdvisorReport,
    };

    /// Validate `raw` against `snapshot`. On failure returns
    /// the itemized rejection reasons (names only, safe to
    /// log/display) and no partial report ever escapes.
    /// Model echo in rejection text is length-bounded:
    /// a hostile or broken model must not be able to
    /// flood the error panel or logs.
    fn short(text: &str) -> String {
        let mut out: String = text.chars().take(48).collect();
        if text.chars().count() > 48 {
            out.push('…');
        }
        out
    }

    fn has_ascii_digits(text: &str) -> bool {
        text.chars().any(|ch| ch.is_ascii_digit())
    }

    pub fn validate_report(
        raw: &RawAdvisorReport,
        snapshot: &PantryDagSnapshot,
        model_id: &str,
    ) -> Result<AdvisorReport, Vec<String>> {
        let mut reasons: Vec<String> = Vec::new();
        // Free text renders, so it is graded like a
        // figure: ANY digit in prose is an unverified
        // number (counts, prices and margins all render
        // from the solver fields instead).
        if has_ascii_digits(&raw.summary) {
            reasons.push(
                "summary carries digits; prose must not state numbers (figures render from the \
                 solver snapshot)"
                    .to_string(),
            );
        }
        let mut actions: Vec<AdvisorAction> = Vec::new();
        for raw_action in &raw.actions {
            let label = if raw_action.item_name.trim().is_empty() {
                "(unnamed item)".to_string()
            } else {
                short(raw_action.item_name.trim())
            };
            if has_ascii_digits(&raw_action.rationale) {
                reasons.push(format!(
                    "{label}: rationale carries digits; prose must not state numbers"
                ));
                continue;
            }
            let Some(kind) = AdvisorActionKind::parse(&raw_action.action) else {
                reasons.push(format!("{label}: unknown action {:?}", raw_action.action));
                continue;
            };
            let name_matches = snapshot
                .entries
                .iter()
                .filter(|entry| entry.item_name == *label)
                .count();
            if name_matches > 1 {
                reasons.push(format!(
                    "{label}: name is ambiguous across {name_matches} snapshot entries"
                ));
                continue;
            }
            let Some(entry) = snapshot.entry_by_name(label.as_str()) else {
                reasons.push(format!("{label}: item is not in the solver snapshot"));
                continue;
            };
            if let Some(claimed) = raw_action.type_id {
                if claimed != entry.type_id {
                    reasons.push(format!(
                        "{label}: claimed type does not match the snapshot entry"
                    ));
                    continue;
                }
            }
            let expected_quantity = match kind {
                AdvisorActionKind::Buy => entry.quantity_missing,
                AdvisorActionKind::Build => entry.quantity_required,
                AdvisorActionKind::Liquidate => entry.quantity_on_hand,
            };
            if expected_quantity <= 0 || raw_action.quantity != expected_quantity {
                reasons.push(format!(
                    "{label}: quantity {} does not match the snapshot figure {} for {}",
                    raw_action.quantity,
                    expected_quantity,
                    kind.label().to_ascii_lowercase()
                ));
                continue;
            }
            if raw_action.isk_value != entry.isk_for(kind) {
                reasons.push(format!(
                    "{label}: ISK figure does not match the snapshot {} figure",
                    kind.label().to_ascii_lowercase()
                ));
                continue;
            }
            let mut bottleneck_type_ids: Vec<i64> = Vec::new();
            let mut bottlenecks_ok = true;
            for name in &raw_action.bottleneck_names {
                match snapshot.entry_by_name(name.trim()) {
                    Some(bottleneck) => {
                        if !bottleneck_type_ids.contains(&bottleneck.type_id) {
                            bottleneck_type_ids.push(bottleneck.type_id);
                        }
                    }
                    None => {
                        reasons.push(format!(
                            "{label}: bottleneck {:?} is not in the solver snapshot",
                            short(name.trim())
                        ));
                        bottlenecks_ok = false;
                    }
                }
            }
            if !bottlenecks_ok {
                continue;
            }
            // A recommendation always highlights at least its
            // own item, so the click->highlight path is never
            // a no-op for a validated action.
            if !bottleneck_type_ids.contains(&entry.type_id) {
                bottleneck_type_ids.push(entry.type_id);
            }
            actions.push(AdvisorAction {
                kind,
                type_id: entry.type_id,
                item_name: entry.item_name.clone(),
                quantity: raw_action.quantity,
                isk_value: raw_action.isk_value,
                rationale: raw_action.rationale.trim().to_string(),
                bottleneck_type_ids,
            });
        }
        if !reasons.is_empty() {
            tracing::warn!(
                "[AI] advisor report rejected by hallucination guard reasons={}",
                reasons.len()
            );
            return Err(reasons);
        }
        tracing::info!("[AI] advisor report validated actions={}", actions.len());
        Ok(AdvisorReport {
            summary: raw.summary.trim().to_string(),
            actions,
            snapshot_sha256: snapshot.cache_key(model_id),
            model_id: model_id.to_string(),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::super::tests::{raw_action, snapshot};
        use super::super::{AdvisorActionKind, RawAdvisorReport};
        use super::*;

        fn report(actions: Vec<super::super::RawAdvisorAction>) -> RawAdvisorReport {
            RawAdvisorReport {
                summary: "Ranked.".to_string(),
                actions,
            }
        }

        #[test]
        fn exact_snapshot_figures_validate_and_resolve_ids() {
            let snap = snapshot();
            let raw = report(vec![raw_action("buy", "Tritanium", 990, Some(4_950))]);
            let validated = validate_report(&raw, &snap, "test-model").expect("validates");
            assert_eq!(validated.actions.len(), 1);
            assert_eq!(validated.actions[0].kind, AdvisorActionKind::Buy);
            assert_eq!(validated.actions[0].type_id, 34);
            assert_eq!(validated.actions[0].bottleneck_type_ids, vec![34]);
            assert_eq!(validated.snapshot_sha256, snap.cache_key("test-model"));
        }

        #[test]
        fn digits_in_summary_or_rationale_reject_whole_report() {
            // Review probe (P1-1): structured fields are
            // perfect but the prose invents numbers.
            let snap = snapshot();
            let mut raw = report(vec![raw_action("buy", "Tritanium", 990, Some(4_950))]);
            raw.summary = "Buy 50,000 Tritanium now; it will net you 12.4B ISK profit.".into();
            let reasons = validate_report(&raw, &snap, "m").expect_err("digit summary rejects");
            assert!(reasons.iter().any(|r| r.contains("summary carries digits")));
            let mut raw2 = report(vec![raw_action("buy", "Tritanium", 990, Some(4_950))]);
            raw2.actions[0].rationale = "Jita sells it at 0.01 ISK, margin 900%".into();
            let reasons = validate_report(&raw2, &snap, "m").expect_err("digit rationale rejects");
            assert!(reasons
                .iter()
                .any(|r| r.contains("rationale carries digits")));
        }

        #[test]
        fn isk_figure_must_match_the_action_kind() {
            let snap = snapshot();
            // Buy citing the liquidate figure (or any
            // other kind's figure) rejects.
            let wrong_kind = report(vec![raw_action("buy", "Tritanium", 990, Some(40))]);
            assert!(validate_report(&wrong_kind, &snap, "m").is_err());
            // Liquidate validates at its own bid-side figure.
            let liquidate = report(vec![raw_action("liquidate", "Tritanium", 10, Some(40))]);
            let validated = validate_report(&liquidate, &snap, "m").expect("liquidate validates");
            assert_eq!(validated.actions[0].isk_value, Some(40));
            // Build with an unquoted margin must cite null.
            let build_none = report(vec![raw_action("build", "Tritanium", 1_000, None)]);
            assert!(validate_report(&build_none, &snap, "m").is_ok());
            let build_some = report(vec![raw_action("build", "Tritanium", 1_000, Some(4_950))]);
            assert!(validate_report(&build_some, &snap, "m").is_err());
        }

        #[test]
        fn hallucinated_item_rejects_whole_report() {
            let snap = snapshot();
            let raw = report(vec![
                raw_action("buy", "Tritanium", 990, Some(4_950)),
                raw_action("buy", "Unobtanium Widget", 5, None),
            ]);
            let reasons = validate_report(&raw, &snap, "m").expect_err("must reject");
            assert!(reasons
                .iter()
                .any(|r| r.contains("not in the solver snapshot")));
        }

        #[test]
        fn altered_isk_and_quantity_reject() {
            let snap = snapshot();
            let bad_isk = report(vec![raw_action("buy", "Tritanium", 990, Some(9_999))]);
            assert!(validate_report(&bad_isk, &snap, "m").is_err());
            let bad_qty = report(vec![raw_action("buy", "Tritanium", 989, Some(4_950))]);
            assert!(validate_report(&bad_qty, &snap, "m").is_err());
            // An ISK figure where the snapshot has no quote
            // is an invention, not an estimate.
            let invented = report(vec![raw_action("liquidate", "Pyerite", 500, Some(1))]);
            assert!(validate_report(&invented, &snap, "m").is_err());
        }

        #[test]
        fn mismatched_claimed_type_and_unknown_bottleneck_reject() {
            let snap = snapshot();
            let mut wrong_type = raw_action("buy", "Tritanium", 990, Some(4_950));
            wrong_type.type_id = Some(35);
            assert!(validate_report(&report(vec![wrong_type]), &snap, "m").is_err());
            let mut wrong_bottleneck = raw_action("buy", "Tritanium", 990, Some(4_950));
            wrong_bottleneck.bottleneck_names = vec!["Ghost Item".to_string()];
            assert!(validate_report(&report(vec![wrong_bottleneck]), &snap, "m").is_err());
            let mut unknown_kind = raw_action("steal", "Tritanium", 990, Some(4_950));
            unknown_kind.action = "steal".to_string();
            assert!(validate_report(&report(vec![unknown_kind]), &snap, "m").is_err());
        }
    }
}

/// Run one advisor request end to end. Alongside
/// `provider::generate_coaching` this is the only network
/// path for AI: callers invoke it solely from the explicit
/// Generate action. Endpoint scheme and payload size fail
/// closed BEFORE any key fetch; the response must survive
/// the hallucination guard or the whole result is a typed
/// `MalformedResponse` and nothing renders from it.
pub async fn generate_advice<T: ChatTransport, S: SecretStore>(
    config: &AiConfig,
    transport: &T,
    secrets: &S,
    snapshot: &PantryDagSnapshot,
) -> Result<AdvisorReport, AiError> {
    if config.model.trim().is_empty() {
        return Err(AiError::MissingModel);
    }
    let validated_base = validate_endpoint_url(config.mode, &config.base_url)?;
    let body_json = build_advisor_request_body(config, snapshot)?;
    let bearer_key = match config.mode {
        AiMode::Local => None,
        AiMode::Byok => Some(secrets.get_key().ok_or(AiError::MissingKey)?),
    };
    let timeout = Duration::from_secs(config.timeout_seconds.max(1));
    let chat_request = ChatRequest {
        url: format!("{validated_base}/chat/completions"),
        body_json,
        bearer_key,
        timeout,
    };
    tracing::info!(
        "[AI] advisor requested mode={} entries={} key_present={}",
        config.mode.label(),
        snapshot.entries.len(),
        chat_request.bearer_key.is_some()
    );
    let response = tokio::time::timeout(timeout, transport.post_chat(chat_request))
        .await
        .map_err(|_| AiError::TimedOut)??;
    let raw = parse_advisor_response(&response)?;
    let report =
        hallucination_guard::validate_report(&raw, snapshot, &config.model).map_err(|reasons| {
            AiError::MalformedResponse(format!(
                "advisor response failed solver grounding: {}",
                reasons.join("; ")
            ))
        })?;
    tracing::info!("[AI] advisor finished actions={}", report.actions.len());
    Ok(report)
}

/// Deterministic offline report for demo mode: ranked Buy
/// actions for the largest snapshot deficits, built as a raw
/// report and pushed through the same hallucination guard a
/// live model answer faces, so demo renders only grounded
/// figures. Zero network, zero database writes.
pub fn demo_report(snapshot: &PantryDagSnapshot) -> AdvisorReport {
    let mut deficits: Vec<&SnapshotEntry> = snapshot
        .entries
        .iter()
        .filter(|entry| entry.quantity_missing > 0)
        .collect();
    deficits.sort_by(|a, b| {
        b.quantity_missing
            .cmp(&a.quantity_missing)
            .then_with(|| a.item_name.cmp(&b.item_name))
    });
    let actions: Vec<RawAdvisorAction> = deficits
        .iter()
        .take(3)
        .map(|entry| RawAdvisorAction {
            action: "buy".to_string(),
            item_name: entry.item_name.clone(),
            type_id: None,
            quantity: entry.quantity_missing,
            isk_value: entry.buy_cost_isk,
            // Digit-free like live prose: counts render
            // from the validated fields beside the action.
            rationale: "Demo solver deficit against the required batch.".to_string(),
            bottleneck_names: vec![entry.item_name.clone()],
        })
        .collect();
    let summary = if actions.is_empty() {
        match &snapshot.product_name {
            Some(product) => format!(
                "Demo advisor: Pantry stock covers every input for {product}; no bottleneck to clear."
            ),
            None => "Demo advisor: no production target is selected, so this offline snapshot \
                     ranks nothing to buy. Pick a Production Chain product in Industry, then generate again."
                .to_string(),
        }
    } else {
        "Demo advisor: bottleneck inputs ranked from the deterministic snapshot (offline, no model contacted)."
            .to_string()
    };
    let raw = RawAdvisorReport { summary, actions };
    match hallucination_guard::validate_report(&raw, snapshot, DEMO_MODEL_ID) {
        Ok(report) => report,
        Err(reasons) => {
            // Construction above only emits snapshot figures,
            // so this is unreachable in practice; degrade to
            // an honest empty report rather than panicking.
            tracing::warn!("[AI] demo advisor report failed grounding: {reasons:?}");
            AdvisorReport {
                summary: "Demo advisor: no grounded recommendation for this snapshot.".to_string(),
                actions: Vec::new(),
                snapshot_sha256: snapshot.sha256_hex(),
                model_id: DEMO_MODEL_ID.to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::ai::provider::{MemorySecretStore, DEFAULT_LOCAL_BASE_URL};

    /// Shared fixture (also used by the guard tests):
    /// Tritanium is the bottleneck (990 missing, quoted),
    /// Pyerite is a liquidatable surplus with no quote.
    pub(super) fn snapshot() -> PantryDagSnapshot {
        PantryDagSnapshot {
            product_name: Some("Final Product".to_string()),
            entries: vec![
                SnapshotEntry {
                    type_id: 35,
                    item_name: "Pyerite".to_string(),
                    tier: "Raw".to_string(),
                    quantity_required: 0,
                    quantity_supplied: 0,
                    quantity_on_hand: 500,
                    quantity_missing: 0,
                    buy_cost_isk: None,
                    liquidate_value_isk: None,
                    build_savings_isk: None,
                },
                SnapshotEntry {
                    type_id: 34,
                    item_name: "Tritanium".to_string(),
                    tier: "Raw".to_string(),
                    quantity_required: 1_000,
                    quantity_supplied: 0,
                    quantity_on_hand: 10,
                    quantity_missing: 990,
                    // 990 missing at 5.0 ISK (NOT the
                    // 1,000-unit batch), 10 on hand bid at 4.0.
                    buy_cost_isk: Some(4_950),
                    liquidate_value_isk: Some(40),
                    build_savings_isk: None,
                },
            ],
            edges: vec![SnapshotEdge {
                from_type_id: 34,
                to_type_id: 35,
                quantity: 2,
            }],
        }
    }

    pub(super) fn raw_action(
        action: &str,
        item_name: &str,
        quantity: i64,
        isk_value: Option<i64>,
    ) -> RawAdvisorAction {
        RawAdvisorAction {
            action: action.to_string(),
            item_name: item_name.to_string(),
            type_id: None,
            quantity,
            isk_value,
            rationale: "because".to_string(),
            bottleneck_names: Vec::new(),
        }
    }

    struct CountingTransport {
        calls: AtomicUsize,
        bodies: Mutex<Vec<String>>,
        response: String,
    }

    impl ChatTransport for CountingTransport {
        async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.bodies
                .lock()
                .expect("bodies lock")
                .push(request.body_json.clone());
            Ok(self.response.clone())
        }
    }

    fn envelope(payload: &str) -> String {
        serde_json::json!({ "choices": [{ "message": { "content": payload } }] }).to_string()
    }

    fn valid_payload() -> String {
        serde_json::json!({
            "summary": "Tritanium gates the build.",
            "actions": [{
                "action": "buy",
                "item_name": "Tritanium",
                "quantity": 990,
                "isk_value": 4_950,
                "rationale": "Stock is almost empty.",
                "bottleneck_names": ["Tritanium"]
            }]
        })
        .to_string()
    }

    fn config() -> AiConfig {
        AiConfig {
            mode: AiMode::Local,
            base_url: DEFAULT_LOCAL_BASE_URL.to_string(),
            model: "test-model".to_string(),
            timeout_seconds: 5,
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn equivalent_builds_hash_equal_after_normalization() {
        let a = snapshot();
        let mut b = snapshot();
        b.entries.reverse();
        assert_eq!(a.sha256_hex(), b.sha256_hex());
        assert_eq!(a.clone().normalized(), b.normalized());
        assert_eq!(a.sha256_hex().len(), 64);
        // Any figure change changes the fingerprint.
        let mut c = snapshot();
        c.entries[0].quantity_on_hand += 1;
        assert_ne!(a.sha256_hex(), c.sha256_hex());
    }

    #[test]
    fn prompt_carries_names_and_counts_only_no_ids_or_secrets() {
        // Sentinel ids that cannot collide with counts.
        let snap = PantryDagSnapshot {
            product_name: Some("Sentinel Product".to_string()),
            entries: vec![SnapshotEntry {
                type_id: 987_654_321,
                item_name: "Sentinel Mineral".to_string(),
                tier: "Raw".to_string(),
                quantity_required: 7,
                quantity_supplied: 0,
                quantity_on_hand: 3,
                quantity_missing: 4,
                buy_cost_isk: Some(11),
                liquidate_value_isk: None,
                build_savings_isk: None,
            }],
            edges: Vec::new(),
        };
        let prompt = snap.prompt_json();
        assert!(prompt.contains("Sentinel Mineral"));
        for forbidden in [
            "987654321",
            "987_654_321",
            "type_id",
            "character_id",
            "corporation",
            "token",
            "oauth",
            "scope",
            "account",
        ] {
            assert!(
                !prompt.to_ascii_lowercase().contains(forbidden),
                "prompt leaked {forbidden:?}: {prompt}"
            );
        }
        let body = build_advisor_request_body(&config(), &snap).expect("body builds");
        assert!(!body.contains("987654321"), "request body leaked a raw id");
    }

    #[test]
    fn zero_transport_calls_until_explicit_generate_then_guarded_result() {
        let snap = snapshot();
        let transport = CountingTransport {
            calls: AtomicUsize::new(0),
            bodies: Mutex::new(Vec::new()),
            response: envelope(&valid_payload()),
        };
        // Everything a view does on tab open / render:
        // snapshot, fingerprint, prompt, parse, validate.
        let _ = snap.sha256_hex();
        let _ = build_advisor_request_body(&config(), &snap).expect("body");
        let raw = parse_advisor_response(&envelope(&valid_payload())).expect("parse");
        let _ = hallucination_guard::validate_report(&raw, &snap, "m").expect("guard");
        let _ = demo_report(&snap);
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            0,
            "no HTTP before the explicit Generate action"
        );

        let secrets = MemorySecretStore::default();
        let report = block_on(generate_advice(&config(), &transport, &secrets, &snap))
            .expect("generation succeeds");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.actions.len(), 1);
        assert_eq!(report.actions[0].type_id, 34);
        assert_eq!(report.snapshot_sha256, snap.cache_key("test-model"));
        assert_eq!(report.model_id, "test-model");
    }

    #[test]
    fn hallucinated_response_is_typed_error_never_a_report() {
        let snap = snapshot();
        let transport = CountingTransport {
            calls: AtomicUsize::new(0),
            bodies: Mutex::new(Vec::new()),
            response: envelope(
                &serde_json::json!({
                    "summary": "trust me",
                    "actions": [{
                        "action": "buy",
                        "item_name": "Tritanium",
                        "quantity": 990,
                        "isk_value": 1,
                        "rationale": "",
                        "bottleneck_names": []
                    }]
                })
                .to_string(),
            ),
        };
        let secrets = MemorySecretStore::default();
        let error = block_on(generate_advice(&config(), &transport, &secrets, &snap))
            .expect_err("hallucination must fail");
        assert!(matches!(error, AiError::MalformedResponse(_)), "{error}");
    }

    #[test]
    fn demo_report_is_grounded_and_needs_no_model() {
        let snap = snapshot();
        let report = demo_report(&snap);
        assert_eq!(report.model_id, DEMO_MODEL_ID);
        assert_eq!(report.actions.len(), 1);
        assert_eq!(report.actions[0].item_name, "Tritanium");
        assert_eq!(report.actions[0].quantity, 990);
        assert_eq!(report.snapshot_sha256, snap.cache_key(DEMO_MODEL_ID));
    }

    #[test]
    fn cache_key_varies_with_model_and_stays_stable_per_model() {
        let snap = snapshot();
        assert_eq!(snap.cache_key("model-a"), snap.cache_key("model-a"));
        assert_ne!(snap.cache_key("model-a"), snap.cache_key("model-b"));
        assert_ne!(snap.cache_key("model-a"), snap.sha256_hex());
    }

    #[test]
    fn pantry_only_projection_is_bounded_and_fits_request_cap() {
        // P2-3 boundary: 2,000 distinct stacks with
        // realistic ~40-char names must stay far inside
        // the 256 KiB request cap after truncation.
        let items: Vec<PantryItem> = (0..2_000i64)
            .map(|i| PantryItem {
                character_id: 7,
                item_id: i + 1,
                type_id: 10_000 + i,
                location_id: 60003760,
                location_flag: "Hangar".to_string(),
                location_type: "station".to_string(),
                quantity: 2_000 - i,
                is_singleton: false,
                is_blueprint_copy: false,
                is_blueprint: false,
            })
            .collect();
        let snap = PantryDagSnapshot::from_pantry_items(&items, &|type_id| {
            format!("Very Long Named Industrial Component {type_id}")
        });
        assert_eq!(snap.entries.len(), PANTRY_ONLY_MAX_ITEMS);
        // Largest stacks win the bound.
        assert!(snap.entry(10_000).is_some());
        assert!(snap.entry(10_199).is_some());
        assert!(snap.entry(11_999).is_none());
        let body = build_advisor_request_body(&config(), &snap).expect("body builds");
        assert!(
            body.len() < MAX_REQUEST_BYTES / 2,
            "bounded prompt must sit well under the cap: {}",
            body.len()
        );
    }

    #[test]
    fn advisor_configured_matrix() {
        assert!(advisor_configured(AiMode::Local, "http://x", "m", false));
        assert!(!advisor_configured(AiMode::Local, "http://x", " ", false));
        assert!(!advisor_configured(AiMode::Local, "", "m", false));
        assert!(!advisor_configured(AiMode::Byok, "https://x", "m", false));
        assert!(advisor_configured(AiMode::Byok, "https://x", "m", true));
    }

    #[test]
    fn pantry_only_snapshot_aggregates_available_stock_by_name() {
        let items = vec![
            PantryItem {
                character_id: 7,
                item_id: 1,
                type_id: 34,
                location_id: 60003760,
                location_flag: "Hangar".to_string(),
                location_type: "station".to_string(),
                quantity: 40,
                is_singleton: false,
                is_blueprint_copy: false,
                is_blueprint: false,
            },
            PantryItem {
                character_id: 8,
                item_id: 2,
                type_id: 34,
                location_id: 60003760,
                location_flag: "Hangar".to_string(),
                location_type: "station".to_string(),
                quantity: 2,
                is_singleton: false,
                is_blueprint_copy: false,
                is_blueprint: false,
            },
        ];
        let snap = PantryDagSnapshot::from_pantry_items(&items, &|type_id| match type_id {
            34 => "Tritanium".to_string(),
            _ => "Unknown Item".to_string(),
        });
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].quantity_on_hand, 42);
        assert!(!snap.prompt_json().contains("60003760"));
        assert!(!snap.prompt_json().contains("987"));
    }
}
