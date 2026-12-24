//! OpenAI-compatible chat provider with keyring BYOK and
//! deterministic candidate validation (#641).
//!
//! Privacy contract: BYOK keys live only in the OS
//! keyring under service `com.infiquetra.vardis.ai`
//! (the `src/auth/token_store.rs` pattern) — never in
//! SQLite, never in `~/.codex/auth.json`, never in logs
//! or `Debug`. The transport sits behind [`ChatTransport`]
//! so tests inject a counting fake and prove the gating
//! rule (zero HTTP until the explicit Generate action)
//! with no live network.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

use crate::combat_aar::FitInventory;
use crate::fitting::eft::{EftImportOutcome, ImportedFitting};
use crate::fitting::live;
use crate::fitting::slot_layout::slot_layout;
use crate::names::fitting_types::FittingTypes;

/// OS keyring service for BYOK secrets (ADR-012).
pub const AI_KEYRING_SERVICE: &str = "com.infiquetra.vardis.ai";
const LEGACY_AI_KEYRING_SERVICE: &str = "com.infiquetra.alidade.ai";
/// Keyring account holding the single BYOK key slot.
pub const AI_KEYRING_USER: &str = "byok-openai-compatible";
/// Default local OpenAI-compatible base URL (Ollama shape).
pub const DEFAULT_LOCAL_BASE_URL: &str = "http://localhost:11434/v1";
/// Hard ceiling on one coaching request body.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Hard ceiling on candidates accepted from one response.
pub const MAX_CANDIDATES: usize = 4;
/// Dogma attribute carrying the per-group fitted limit
/// (maxGroupFitted) in the bundled dogma extract:
/// present on the 185 group-limited types (Damage
/// Control, siege/triage, probe launchers, …) with
/// values 1 or 3, e.g. Damage Control II = 1.0 ("Only
/// one Damage Control can be fit at a given time").
pub const DOGMA_MAX_GROUP_FITTED_ATTRIBUTE: i64 = 1544;

/// Which endpoint family the provider talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiMode {
    /// Home Lab / local server; no key required.
    #[default]
    Local,
    /// User-supplied key from the OS keyring.
    Byok,
}

impl AiMode {
    pub fn label(&self) -> &'static str {
        match self {
            AiMode::Local => "Local endpoint",
            AiMode::Byok => "BYOK endpoint",
        }
    }
}

/// A saved key stays unknown until an explicit request reads it or the
/// pilot saves or removes it. Rendering never probes the keychain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStatus {
    Unknown,
    Present,
    Absent,
}

impl KeyStatus {
    pub fn from_flags(checked: bool, present: bool) -> Self {
        match (checked, present) {
            (_, true) => Self::Present,
            (true, false) => Self::Absent,
            (false, false) => Self::Unknown,
        }
    }
}

pub fn provider_status_text(mode: AiMode, key: KeyStatus) -> &'static str {
    match (mode, key) {
        (AiMode::Local, _) => "Local endpoint: no key required.",
        (AiMode::Byok, KeyStatus::Present) => "BYOK key stored in the OS keychain.",
        (AiMode::Byok, KeyStatus::Unknown) => {
            "Keychain not yet checked (checked on first BYOK request or save)."
        }
        (AiMode::Byok, KeyStatus::Absent) => "BYOK key missing: save one to the OS keychain.",
    }
}

/// Provider configuration. Carries no secret material:
/// the BYOK key is fetched from the [`SecretStore`] at
/// call time and dropped with the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiConfig {
    pub mode: AiMode,
    pub base_url: String,
    pub model: String,
    pub timeout_seconds: u64,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            mode: AiMode::Local,
            base_url: DEFAULT_LOCAL_BASE_URL.to_string(),
            model: String::new(),
            timeout_seconds: 60,
        }
    }
}

impl AiConfig {
    /// Chat-completions URL for this config.
    pub fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

/// Validate an endpoint base URL before any key fetch or
/// HTTP (#641 repair, the #654 HTTPS-loopback rule): a
/// BYOK key must never travel in cleartext, so BYOK
/// requires `https://` unless the host is loopback
/// (`localhost`, `127.0.0.1`, `::1`), where `http://`
/// stays legal for local servers and tests. Local mode
/// sends no key and allows `http`/`https`. Other
/// schemes and hostless URLs fail closed. Returns the
/// normalized base (trailing slashes trimmed); errors
/// never echo the URL's userinfo, path, or query.
pub fn validate_endpoint_url(mode: AiMode, base_url: &str) -> Result<String, AiError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| AiError::InvalidEndpoint("base URL is not a valid URL".to_string()))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| AiError::InvalidEndpoint("base URL has no host".to_string()))?;
    // `host_str()` keeps the brackets on IPv6 literals.
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" if mode == AiMode::Local || loopback => Ok(trimmed.to_string()),
        "http" => Err(AiError::InvalidEndpoint(
            "BYOK endpoint must use https (http is allowed only for loopback)".to_string(),
        )),
        _ => Err(AiError::InvalidEndpoint(
            "endpoint scheme is not allowed; use https".to_string(),
        )),
    }
}

/// Provider failures. Messages never embed keys, headers,
/// or response bodies beyond a byte count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiError {
    MissingModel,
    MissingKey,
    InvalidEndpoint(String),
    RequestTooLarge,
    Transport(String),
    TimedOut,
    MalformedResponse(String),
}

impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AiError::MissingModel => write!(f, "Set a model name before generating coaching."),
            AiError::MissingKey => {
                write!(f, "No BYOK key is stored. Save one to the keychain first.")
            }
            AiError::InvalidEndpoint(message) => {
                write!(f, "AI endpoint URL is not usable: {message}")
            }
            AiError::RequestTooLarge => {
                write!(
                    f,
                    "AI request exceeds the {} byte limit and was not sent.",
                    MAX_REQUEST_BYTES
                )
            }
            AiError::Transport(message) => write!(f, "AI endpoint request failed: {message}"),
            AiError::TimedOut => write!(f, "AI endpoint did not answer in time."),
            AiError::MalformedResponse(message) => {
                write!(f, "AI response could not be used: {message}")
            }
        }
    }
}

impl std::error::Error for AiError {}

/// Coaching and Pantry validate the model, endpoint and body before reading
/// a key. Only a request that reached the keychain can update its status.
pub fn byok_key_found<T>(mode: AiMode, outcome: &Result<T, AiError>) -> Option<bool> {
    if mode == AiMode::Local {
        return None;
    }
    match outcome {
        Err(AiError::MissingModel | AiError::InvalidEndpoint(_) | AiError::RequestTooLarge) => None,
        Err(AiError::MissingKey) => Some(false),
        Ok(_) | Err(AiError::Transport(_) | AiError::TimedOut | AiError::MalformedResponse(_)) => {
            Some(true)
        }
    }
}

/// Secret storage seam. Production is the OS keyring;
/// tests use memory. `get` returns the key only to the
/// provider call that immediately spends it.
pub trait SecretStore: Send + Sync {
    fn has_key(&self) -> bool;
    fn get_key(&self) -> Option<String>;
    fn set_key(&self, key: &str) -> Result<(), String>;
    fn delete_key(&self) -> Result<(), String>;
}

/// A shared store is a store, so an app can hold one store and
/// hand it to each request (#712 repair).
impl<T: SecretStore + ?Sized> SecretStore for std::sync::Arc<T> {
    fn has_key(&self) -> bool {
        (**self).has_key()
    }
    fn get_key(&self) -> Option<String> {
        (**self).get_key()
    }
    fn set_key(&self, key: &str) -> Result<(), String> {
        (**self).set_key(key)
    }
    fn delete_key(&self) -> Result<(), String> {
        (**self).delete_key()
    }
}

/// OS-keyring secret store. No file fallback: a host
/// without a keyring reports "no key" rather than writing
/// a secret to disk.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyringSecretStore;

impl SecretStore for KeyringSecretStore {
    fn has_key(&self) -> bool {
        self.get_key().is_some()
    }

    fn get_key(&self) -> Option<String> {
        for service in [AI_KEYRING_SERVICE, LEGACY_AI_KEYRING_SERVICE] {
            match crate::auth::keyring_entry(service, AI_KEYRING_USER)
                .and_then(|e| e.get_password())
            {
                Ok(value) if !value.is_empty() => {
                    tracing::debug!(
                        "[AI] provider key found legacy={}",
                        service == LEGACY_AI_KEYRING_SERVICE
                    );
                    return Some(value);
                }
                Ok(_) | Err(keyring::Error::NoEntry) => continue,
                Err(_) => return None,
            }
        }
        None
    }

    fn set_key(&self, key: &str) -> Result<(), String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err("key is empty".to_string());
        }
        crate::auth::keyring_entry(AI_KEYRING_SERVICE, AI_KEYRING_USER)
            .map_err(|_| "keyring unavailable".to_owned())?
            .set_password(trimmed)
            .map_err(|_| "keyring save failed".to_owned())?;
        tracing::info!("[AI] byok key saved to keyring present=true");
        Ok(())
    }

    fn delete_key(&self) -> Result<(), String> {
        tracing::debug!("[AI] clearing current and legacy provider keys");
        let mut first_error = None;
        for service in [LEGACY_AI_KEYRING_SERVICE, AI_KEYRING_SERVICE] {
            match crate::auth::keyring_entry(service, AI_KEYRING_USER)
                .and_then(|e| e.delete_credential())
            {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(_) => {
                    first_error.get_or_insert("keyring delete failed");
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error.to_owned());
        }
        tracing::info!("[AI] byok key removed present=false");
        Ok(())
    }
}

/// In-memory secret store for tests. The stored value is
/// never printed; `Debug` shows presence only.
#[derive(Default)]
pub struct MemorySecretStore {
    key: Mutex<Option<String>>,
}

impl std::fmt::Debug for MemorySecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySecretStore")
            .field("present", &self.has_key())
            .finish()
    }
}

impl MemorySecretStore {
    pub fn with_key(key: &str) -> Self {
        Self {
            key: Mutex::new(Some(key.to_string())),
        }
    }
}

impl SecretStore for MemorySecretStore {
    fn has_key(&self) -> bool {
        self.key.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }

    fn get_key(&self) -> Option<String> {
        self.key.lock().ok().and_then(|slot| slot.clone())
    }

    fn set_key(&self, key: &str) -> Result<(), String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err("key is empty".to_string());
        }
        let mut slot = self.key.lock().map_err(|_| "store poisoned".to_string())?;
        *slot = Some(trimmed.to_string());
        Ok(())
    }

    fn delete_key(&self) -> Result<(), String> {
        let mut slot = self.key.lock().map_err(|_| "store poisoned".to_string())?;
        *slot = None;
        Ok(())
    }
}

/// One chat request as the transport sees it. `bearer_key`
/// is present only for BYOK calls; it is never logged.
pub struct ChatRequest {
    pub url: String,
    pub body_json: String,
    pub bearer_key: Option<String>,
    pub timeout: Duration,
}

impl std::fmt::Debug for ChatRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatRequest")
            .field("url", &self.url)
            .field("body_bytes", &self.body_json.len())
            .field("bearer_present", &self.bearer_key.is_some())
            .finish()
    }
}

/// HTTP seam: one POST, response body text back. Tests
/// inject counting fakes; production uses reqwest.
pub trait ChatTransport: Send + Sync {
    fn post_chat(
        &self,
        request: ChatRequest,
    ) -> impl Future<Output = Result<String, AiError>> + Send;
}

/// Largest response body the production transport hands back.
/// The read stops at this size; nothing larger is ever buffered.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// How an endpoint host relates to this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Loopback {
    /// Any other host.
    Remote,
    /// A literal loopback address.
    Address,
    /// The name `localhost`, which the client pins to loopback.
    Localhost,
}

/// Classify the host of an endpoint URL. A URL that does not
/// parse is treated as remote.
pub(crate) fn loopback_kind(url: &str) -> Loopback {
    match url::Url::parse(url).ok().as_ref().and_then(url::Url::host) {
        Some(url::Host::Domain(name)) if name.eq_ignore_ascii_case("localhost") => {
            Loopback::Localhost
        }
        Some(url::Host::Ipv4(address)) if address.is_loopback() => Loopback::Address,
        Some(url::Host::Ipv6(address)) if address.is_loopback() => Loopback::Address,
        _ => Loopback::Remote,
    }
}

/// The rules every chat request's client carries (#712 repair). It
/// follows no redirect, because a redirect could carry the request
/// and its bearer key to another host or down to plaintext. A
/// loopback endpoint ignores every proxy setting, and the name
/// `localhost` is pinned to the loopback addresses instead of being
/// resolved. Taking the builder lets a test add a counting resolver
/// and still exercise exactly these rules.
pub(crate) fn harden(builder: reqwest::ClientBuilder, url: &str) -> reqwest::ClientBuilder {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    let mut builder = builder.redirect(reqwest::redirect::Policy::none());
    let kind = loopback_kind(url);
    if kind != Loopback::Remote {
        builder = builder.no_proxy();
    }
    if kind == Loopback::Localhost {
        // The port in a pinned address is ignored; the URL's port is used.
        builder = builder.resolve_to_addrs(
            "localhost",
            &[
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
            ],
        );
    }
    tracing::debug!(
        "[AI] chat client built redirects=false proxy_bypassed={} localhost_pinned={}",
        kind != Loopback::Remote,
        kind == Loopback::Localhost
    );
    builder
}

/// The client for one chat request, built under [`harden`].
pub(crate) fn chat_client(url: &str, timeout: Duration) -> Result<reqwest::Client, AiError> {
    let builder = reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(crate::config::EveConfig::USER_AGENT);
    harden(builder, url)
        .build()
        .map_err(|error| AiError::Transport(error.without_url().to_string()))
}

fn response_too_large() -> AiError {
    tracing::warn!("[AI] response refused over_limit=true limit={MAX_RESPONSE_BYTES}");
    AiError::MalformedResponse(format!(
        "response is larger than the {MAX_RESPONSE_BYTES} byte limit"
    ))
}

/// Production reqwest transport (rustls, JSON).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReqwestTransport;

impl ChatTransport for ReqwestTransport {
    async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
        let client = chat_client(&request.url, request.timeout)?;
        let mut builder = client
            .post(&request.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(request.body_json.clone());
        if let Some(key) = &request.bearer_key {
            builder = builder.bearer_auth(key);
        }
        let mut response = builder
            .send()
            .await
            .map_err(|error| AiError::Transport(error.to_string()))?;
        let status = response.status();
        // A refusal, a redirect or a server error is reported by its
        // status alone; its body is never read.
        if !status.is_success() {
            return Err(AiError::Transport(format!(
                "endpoint answered HTTP {}",
                status.as_u16()
            )));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(response_too_large());
        }
        // Read piece by piece and stop at the limit, so a body with
        // no stated length cannot grow without bound.
        let mut body: Vec<u8> = Vec::new();
        while let Some(piece) = response
            .chunk()
            .await
            .map_err(|error| AiError::Transport(error.to_string()))?
        {
            if body.len() + piece.len() > MAX_RESPONSE_BYTES {
                return Err(response_too_large());
            }
            body.extend_from_slice(&piece);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

/// Evidence summary handed to the model. Built by the UI
/// from deterministic AAR facts (names and totals only —
/// no raw ids, no log bodies, no chat content).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CoachingRequest {
    pub encounter_label: String,
    pub evidence_summary: String,
    pub baseline_eft: Option<String>,
}

/// Build the OpenAI-compatible request body. The system
/// prompt demands JSON-only output with full EFT fits so
/// every candidate can be machine-validated locally;
/// prose-only advice stays prose and yields no candidate.
/// Oversize payloads are REJECTED with
/// [`AiError::RequestTooLarge`] (#641 repair): the old
/// `String::truncate` cut mid-JSON (invalid body) and
/// panicked when the cut landed inside a multi-byte
/// character.
pub fn build_request_body(config: &AiConfig, request: &CoachingRequest) -> Result<String, AiError> {
    let system = "You are an EVE Online fitting coach. Answer with JSON only, no markdown. \
Schema: {\"summary\": string, \"candidates\": [{\"name\": string, \"eft\": string, \
\"rationale\": string}]}. Each candidate eft must be a complete EFT fitting whose first \
line is [ShipName, Fit Name]. Omit candidates you cannot specify exactly. Never invent \
module names; use only real EVE item names.";
    let mut user = format!(
        "Encounter: {}\nEvidence (deterministic, from the combat log):\n{}",
        request.encounter_label, request.evidence_summary
    );
    if let Some(eft) = &request.baseline_eft {
        user.push_str("\nPilot baseline fit (EFT):\n");
        user.push_str(eft);
    }
    user.push_str("\nSuggest at most 2 concrete fitting changes as full candidate fits.");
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
            "[AI] coaching request rejected bytes={} limit={}",
            text.len(),
            MAX_REQUEST_BYTES
        );
        return Err(AiError::RequestTooLarge);
    }
    Ok(text)
}

/// One unvalidated candidate exactly as the model sent it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RawCandidate {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub eft: String,
    #[serde(default)]
    pub rationale: String,
}

#[derive(Debug, Deserialize)]
struct CoachingPayload {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    candidates: Vec<RawCandidate>,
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

/// Parse a chat-completion response into summary +
/// candidates. Accepts the OpenAI envelope or a bare
/// payload object. Any shape failure is a typed
/// `MalformedResponse` — the UI degrades to an error
/// state and deterministic stats stay untouched.
pub fn parse_coaching_response(text: &str) -> Result<(String, Vec<RawCandidate>), AiError> {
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
    // Models sometimes fence JSON despite instructions;
    // strip one fence pair, then require real JSON.
    let trimmed = payload_text.trim();
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let payload: CoachingPayload = serde_json::from_str(unfenced).map_err(|error| {
        AiError::MalformedResponse(format!("structured output did not parse: {error}"))
    })?;
    let mut candidates = payload.candidates;
    candidates.truncate(MAX_CANDIDATES);
    Ok((payload.summary, candidates))
}

/// A candidate that passed every deterministic check.
#[derive(Debug, Clone)]
pub struct ValidatedCandidate {
    pub name: String,
    pub rationale: String,
    pub fitting: ImportedFitting,
    pub inventory: FitInventory,
    /// Constraint notes for display/persistence. Budget
    /// failures REJECT (#641 repair), so a validated
    /// candidate carries none; the field stays for the
    /// persisted/displayed record shape.
    pub warnings: Vec<String>,
}

/// Why one candidate was rejected locally, itemized so
/// the UI can name the failure instead of hiding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRejection {
    pub name: String,
    pub reasons: Vec<String>,
}

/// Validate raw candidates through the deterministic
/// fitting stack: EFT/DNA parse against the bundled
/// catalogue (unresolved or hallucinated item names fail
/// the parse report), then slot-layout, CPU/PG budget,
/// and per-group fitted-limit checks. EVERY failure
/// rejects with itemized reasons (#641 repair) —
/// over-slot, over-CPU, over-powergrid, and
/// over-group-limit candidates never stay "Validated",
/// and a candidate whose hull budgets cannot be loaded
/// (`Unavailable`/`ShipNoOutput`) is "could not
/// validate", which also rejects. Nothing here trusts
/// model-supplied numbers.
pub fn validate_candidates(
    raw: &[RawCandidate],
    types: &FittingTypes,
) -> (Vec<ValidatedCandidate>, Vec<CandidateRejection>) {
    let mut valid = Vec::new();
    let mut rejected = Vec::new();
    for candidate in raw {
        let display_name = if candidate.name.trim().is_empty() {
            "Unnamed candidate".to_string()
        } else {
            candidate.name.trim().to_string()
        };
        if candidate.eft.trim().is_empty() {
            rejected.push(CandidateRejection {
                name: display_name,
                reasons: vec!["candidate carried no fitting text".to_string()],
            });
            continue;
        }
        let outcome = crate::fitting::dna::parse_import(&candidate.eft, types);
        let fitting = match outcome {
            EftImportOutcome::Imported(fitting) => fitting,
            EftImportOutcome::Failed(fatal) => {
                rejected.push(CandidateRejection {
                    name: display_name,
                    reasons: vec![format!("fitting text rejected: {fatal:?}")],
                });
                continue;
            }
        };
        // Any per-line issue means at least one named item
        // did not resolve exactly — a hallucinated module
        // must never render as a valid fit.
        if !fitting.report.issues.is_empty() {
            let reasons = fitting
                .report
                .issues
                .iter()
                .take(4)
                .map(|issue| format!("line {}: {}", issue.line, issue.kind.reason()))
                .collect();
            rejected.push(CandidateRejection {
                name: display_name,
                reasons,
            });
            continue;
        }
        let character_fitting = fitting.to_character_fitting();
        let mut reasons: Vec<String> = Vec::new();
        let uses_dimension = |prefix: &str| {
            character_fitting
                .items
                .iter()
                .any(|item| item.flag.starts_with(prefix))
        };
        match slot_layout(&character_fitting, types) {
            crate::fitting::slot_layout::SlotLayoutOutcome::Unavailable => {
                reasons.push(
                    "could not validate: no slot layout data for this hull in the bundled catalogue"
                        .to_string(),
                );
            }
            crate::fitting::slot_layout::SlotLayoutOutcome::Available(layout) => {
                for (label, budget, prefix) in [
                    ("High", &layout.high, "HiSlot"),
                    ("Mid", &layout.medium, "MedSlot"),
                    ("Low", &layout.low, "LoSlot"),
                    ("Rig", &layout.rig, "RigSlot"),
                    ("Subsystem", &layout.subsystem, "SubSystemSlot"),
                ] {
                    match budget {
                        Some(budget) if budget.is_over() => reasons.push(format!(
                            "{label} slots over capacity ({} used, {} available)",
                            budget.used, budget.capacity
                        )),
                        // A used dimension with no budget is
                        // unverifiable and rejects — except on
                        // subsystem-layout hulls, where the
                        // shipped layout deliberately
                        // suppresses subsystem-defined counts.
                        None if uses_dimension(prefix) && !layout.subsystem_layout => {
                            reasons.push(format!(
                                "could not validate {label} slot count for this hull"
                            ));
                        }
                        _ => {}
                    }
                }
                for (label, budget) in [("Turret", &layout.turret), ("Launcher", &layout.launcher)]
                {
                    if let Some(budget) = budget {
                        if budget.is_over() {
                            reasons.push(format!(
                                "{label} hardpoints over capacity ({} used, {} available)",
                                budget.used, budget.capacity
                            ));
                        }
                    }
                }
            }
        }
        // Judge the budgets with every skill at V: a fit that is over even
        // then cannot be flown by anyone. The pilot's own numbers show on
        // the fitting screen.
        let numbers = live::numbers(
            &character_fitting,
            Some(&fitting),
            None,
            live::Running::Fight,
            &live::Pilot::all_five(),
        );
        match numbers.map(|n| n.stats.ship) {
            Some(ship) => {
                for (label, used, available) in [
                    ("CPU", ship.cpu_used, ship.cpu_output),
                    ("Powergrid", ship.power_used, ship.power_output),
                    (
                        "Calibration",
                        ship.calibration_used,
                        ship.calibration_output,
                    ),
                ] {
                    if used > available + 1e-6 {
                        reasons.push(format!(
                            "{label} over budget ({used:.0} used, {available:.0} available with every skill at V)"
                        ));
                    }
                }
            }
            None => {
                reasons.push(
                    "could not validate: no CPU/powergrid output data for this hull in the bundled catalogue"
                        .to_string(),
                );
            }
        }
        // Per-group fitted limits (maxGroupFitted): count
        // fitted copies per catalogue group and reject any
        // group over its dogma limit (e.g. 5x Damage
        // Control II in group 60, limit 1). The shared
        // dogma catalogue is the same OnceLock bundle the
        // fitting solvers use; unavailable dogma is
        // could-not-validate, never a silent pass.
        match crate::fitting::dogma_catalogue::shared_bundled_dogma() {
            Some(dogma) => {
                let fitted_prefix = |flag: &str| {
                    ["HiSlot", "MedSlot", "LoSlot", "RigSlot", "SubSystemSlot"]
                        .iter()
                        .any(|prefix| flag.starts_with(prefix))
                };
                let mut per_group: HashMap<i64, i64> = HashMap::new();
                let mut limited: Vec<(i64, String, i64, i64)> = Vec::new();
                for item in character_fitting
                    .items
                    .iter()
                    .filter(|item| fitted_prefix(&item.flag))
                {
                    let Some(row) = types.lookup_by_id(item.type_id) else {
                        continue;
                    };
                    let Some(group_id) = row.group_id else {
                        continue;
                    };
                    *per_group.entry(group_id).or_insert(0) += item.quantity.max(0);
                    if let Some(limit) = dogma
                        .attribute(item.type_id, DOGMA_MAX_GROUP_FITTED_ATTRIBUTE)
                        .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
                    {
                        let limit = limit as i64;
                        if !limited
                            .iter()
                            .any(|(type_id, _, _, _)| *type_id == item.type_id)
                        {
                            limited.push((item.type_id, row.name.clone(), group_id, limit));
                        }
                    }
                }
                for (_, name, group_id, limit) in &limited {
                    let fitted = per_group.get(group_id).copied().unwrap_or(0);
                    if fitted > *limit {
                        reasons.push(format!(
                            "{name} exceeds its per-group fitted limit ({fitted} fitted, max {limit})"
                        ));
                    }
                }
            }
            None => reasons.push(
                "could not validate per-group fitted limits (dogma catalogue unavailable)"
                    .to_string(),
            ),
        }
        if !reasons.is_empty() {
            tracing::info!(
                "[AI] candidate rejected name={} reasons={}",
                display_name,
                reasons.len()
            );
            rejected.push(CandidateRejection {
                name: display_name,
                reasons,
            });
            continue;
        }
        let inventory = FitInventory::from_imported(&fitting, true);
        tracing::info!("[AI] candidate validated name={} warnings=0", display_name);
        valid.push(ValidatedCandidate {
            name: display_name,
            rationale: candidate.rationale.trim().to_string(),
            fitting,
            inventory,
            warnings: Vec::new(),
        });
    }
    (valid, rejected)
}

/// The full result of one explicit generation.
#[derive(Debug, Clone)]
pub struct CoachingOutcome {
    pub summary: String,
    pub candidates: Vec<ValidatedCandidate>,
    pub rejections: Vec<CandidateRejection>,
}

/// Run one coaching request end to end. This is the ONLY
/// function in the crate that can reach the network for
/// AI: callers invoke it solely from the explicit
/// Generate action (shell drain), never from scanning,
/// listing, or rendering. The timeout wraps the whole
/// transport future so a hung endpoint cannot wedge the
/// caller.
pub async fn generate_coaching<T: ChatTransport, S: SecretStore>(
    config: &AiConfig,
    transport: &T,
    secrets: &S,
    types: &FittingTypes,
    request: &CoachingRequest,
) -> Result<CoachingOutcome, AiError> {
    if config.model.trim().is_empty() {
        return Err(AiError::MissingModel);
    }
    // Endpoint scheme and payload size fail closed BEFORE
    // any key fetch or HTTP (#641 repair): a BYOK key is
    // never attached to a request that cannot legally fly.
    let validated_base = validate_endpoint_url(config.mode, &config.base_url)?;
    let body_json = build_request_body(config, request)?;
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
        "[AI] coaching requested mode={} model_present=true key_present={} url_host_path_only=true",
        config.mode.label(),
        chat_request.bearer_key.is_some()
    );
    let response = tokio::time::timeout(timeout, transport.post_chat(chat_request))
        .await
        .map_err(|_| AiError::TimedOut)??;
    let (summary, raw_candidates) = parse_coaching_response(&response)?;
    let (candidates, rejections) = validate_candidates(&raw_candidates, types);
    tracing::info!(
        "[AI] coaching finished candidates={} rejections={}",
        candidates.len(),
        rejections.len()
    );
    Ok(CoachingOutcome {
        summary,
        candidates,
        rejections,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn ai_key_status_from_flags_and_provider_copy() {
        for (checked, present, expected, text) in [
            (
                false,
                false,
                KeyStatus::Unknown,
                "Keychain not yet checked (checked on first BYOK request or save).",
            ),
            (
                true,
                false,
                KeyStatus::Absent,
                "BYOK key missing: save one to the OS keychain.",
            ),
            (
                false,
                true,
                KeyStatus::Present,
                "BYOK key stored in the OS keychain.",
            ),
            (
                true,
                true,
                KeyStatus::Present,
                "BYOK key stored in the OS keychain.",
            ),
        ] {
            let key = KeyStatus::from_flags(checked, present);
            assert_eq!(key, expected);
            assert_eq!(provider_status_text(AiMode::Byok, key), text);
            assert_eq!(
                provider_status_text(AiMode::Local, key),
                "Local endpoint: no key required."
            );
        }
    }

    #[test]
    fn byok_key_found_only_reports_an_actual_keychain_read() {
        for (outcome, expected) in [
            (Err(AiError::MissingModel), None),
            (Err(AiError::InvalidEndpoint(String::new())), None),
            (Err(AiError::RequestTooLarge), None),
            (Err(AiError::MissingKey), Some(false)),
            (Ok(()), Some(true)),
            (Err(AiError::Transport(String::new())), Some(true)),
            (Err(AiError::TimedOut), Some(true)),
            (Err(AiError::MalformedResponse(String::new())), Some(true)),
        ] {
            assert_eq!(byok_key_found(AiMode::Byok, &outcome), expected);
            assert_eq!(byok_key_found(AiMode::Local, &outcome), None);
        }
    }

    const VALID_EFT: &str = "[Rifter, Candidate]\n\
        Damage Control II\n\
        1MN Afterburner II\n\
        200mm AutoCannon II\n";

    struct CountingTransport {
        calls: AtomicUsize,
        saw_bearer: AtomicBool,
        bodies: Mutex<Vec<String>>,
        response: String,
        hang: bool,
    }

    impl CountingTransport {
        fn answering(response: String) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                saw_bearer: AtomicBool::new(false),
                bodies: Mutex::new(Vec::new()),
                response,
                hang: false,
            }
        }
    }

    impl ChatTransport for CountingTransport {
        async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.bodies
                .lock()
                .expect("bodies lock")
                .push(request.body_json.clone());
            self.saw_bearer
                .store(request.bearer_key.is_some(), Ordering::SeqCst);
            if self.hang {
                std::future::pending::<()>().await;
            }
            Ok(self.response.clone())
        }
    }

    fn envelope(payload: &str) -> String {
        serde_json::json!({
            "choices": [{"message": {"content": payload}}]
        })
        .to_string()
    }

    fn candidate_payload() -> String {
        serde_json::json!({
            "summary": "Thermal pressure was the hole.",
            "candidates": [{
                "name": "Tankier Rifter",
                "eft": VALID_EFT,
                "rationale": "Adds a damage control."
            }, {
                "name": "Hallucinated",
                "eft": "[Rifter, Fake]\nFlux Capacitor of Doom IX\n",
                "rationale": "Made up."
            }]
        })
        .to_string()
    }

    fn config(mode: AiMode) -> AiConfig {
        AiConfig {
            mode,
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
    fn zero_transport_calls_until_explicit_generate() {
        let transport = CountingTransport::answering(envelope(&candidate_payload()));
        let types = FittingTypes::load_bundled().expect("catalogue");
        let request = CoachingRequest {
            encounter_label: "2026.11.28 10:00:00".to_string(),
            evidence_summary: "Incoming 9800 over 96s.".to_string(),
            baseline_eft: None,
        };
        // Everything the view does while scanning, listing,
        // and rendering: config, request building, parsing,
        // validation. None of it may touch the transport.
        let body =
            build_request_body(&config(AiMode::Local), &request).expect("request body builds");
        assert!(body.contains("test-model"));
        let (summary, raw) =
            parse_coaching_response(&envelope(&candidate_payload())).expect("payload parses");
        assert_eq!(summary, "Thermal pressure was the hole.");
        let (valid, rejected) = validate_candidates(&raw, &types);
        assert_eq!(valid.len(), 1);
        assert_eq!(rejected.len(), 1);
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            0,
            "no HTTP before the explicit Generate action"
        );

        let secrets = MemorySecretStore::default();
        let outcome = block_on(generate_coaching(
            &config(AiMode::Local),
            &transport,
            &secrets,
            &types,
            &request,
        ))
        .expect("generation succeeds");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(!transport.saw_bearer.load(Ordering::SeqCst));
        assert_eq!(outcome.candidates.len(), 1);
        assert_eq!(outcome.candidates[0].name, "Tankier Rifter");
        assert_eq!(outcome.rejections.len(), 1);
        assert_eq!(outcome.rejections[0].name, "Hallucinated");
        assert!(!outcome.rejections[0].reasons.is_empty());
    }

    #[test]
    fn byok_sends_bearer_from_store_and_missing_key_fails_closed() {
        let types = FittingTypes::load_bundled().expect("catalogue");
        let request = CoachingRequest::default();
        let transport = CountingTransport::answering(envelope(&candidate_payload()));
        let secrets = MemorySecretStore::with_key("sk-test-secret-value");
        block_on(generate_coaching(
            &config(AiMode::Byok),
            &transport,
            &secrets,
            &types,
            &request,
        ))
        .expect("byok generation succeeds");
        assert!(transport.saw_bearer.load(Ordering::SeqCst));

        let empty = MemorySecretStore::default();
        let transport2 = CountingTransport::answering(envelope(&candidate_payload()));
        let error = block_on(generate_coaching(
            &config(AiMode::Byok),
            &transport2,
            &empty,
            &types,
            &request,
        ))
        .expect_err("missing key must fail");
        assert_eq!(error, AiError::MissingKey);
        assert_eq!(
            transport2.calls.load(Ordering::SeqCst),
            0,
            "missing key fails before any HTTP"
        );
    }

    #[test]
    fn secrets_never_appear_in_debug_output() {
        let store = MemorySecretStore::with_key("sk-do-not-print-me");
        let debug = format!("{store:?}");
        assert!(!debug.contains("sk-do-not-print-me"), "{debug}");
        let request = ChatRequest {
            url: "http://localhost:11434/v1/chat/completions".to_string(),
            body_json: "{}".to_string(),
            bearer_key: Some("sk-do-not-print-me".to_string()),
            timeout: Duration::from_secs(1),
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("sk-do-not-print-me"), "{debug}");
        assert!(debug.contains("bearer_present: true"));
    }

    #[test]
    fn malformed_structured_output_degrades_to_error() {
        assert!(matches!(
            parse_coaching_response("not json at all"),
            Err(AiError::MalformedResponse(_))
        ));
        assert!(matches!(
            parse_coaching_response("{\"choices\":[]}"),
            Err(AiError::MalformedResponse(_))
        ));
        // Fenced JSON is tolerated exactly once.
        let fenced = format!("```json\n{}\n```", candidate_payload());
        let (_, raw) = parse_coaching_response(&envelope(&fenced)).expect("fenced parses");
        assert_eq!(raw.len(), 2);
    }

    #[test]
    fn missing_model_and_timeout_are_typed_errors() {
        let types = FittingTypes::load_bundled().expect("catalogue");
        let request = CoachingRequest::default();
        let secrets = MemorySecretStore::default();
        let transport = CountingTransport::answering(envelope(&candidate_payload()));
        let mut no_model = config(AiMode::Local);
        no_model.model = "  ".to_string();
        let error = block_on(generate_coaching(
            &no_model, &transport, &secrets, &types, &request,
        ))
        .expect_err("missing model fails");
        assert_eq!(error, AiError::MissingModel);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);

        let mut hanging = CountingTransport::answering(String::new());
        hanging.hang = true;
        let mut impatient = config(AiMode::Local);
        impatient.timeout_seconds = 1;
        let error = block_on(generate_coaching(
            &impatient, &hanging, &secrets, &types, &request,
        ))
        .expect_err("hung endpoint times out");
        assert_eq!(error, AiError::TimedOut);
    }

    #[test]
    fn over_slot_and_group_limited_candidate_is_rejected() {
        // #641 repair (P1-2): a Rifter has 3 low slots and
        // Damage Control is limited to one fitted copy.
        // Five copies must REJECT with itemized reasons —
        // never stay "Validated" behind a warning.
        let types = FittingTypes::load_bundled().expect("catalogue");
        let eft = "[Rifter, Overstuffed]\n\
            Damage Control II\n\
            Damage Control II\n\
            Damage Control II\n\
            Damage Control II\n\
            Damage Control II\n";
        let raw = vec![RawCandidate {
            name: "Overstuffed".to_string(),
            eft: eft.to_string(),
            rationale: String::new(),
        }];
        let (valid, rejected) = validate_candidates(&raw, &types);
        assert!(valid.is_empty(), "invalid fit must not validate: {valid:?}");
        assert_eq!(rejected.len(), 1);
        assert!(
            rejected[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("Low slots over capacity")),
            "reasons: {:?}",
            rejected[0].reasons
        );
        assert!(
            rejected[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("per-group fitted limit")),
            "reasons: {:?}",
            rejected[0].reasons
        );
        // One legal copy still validates clean.
        let legal = vec![RawCandidate {
            name: "Legal".to_string(),
            eft: VALID_EFT.to_string(),
            rationale: String::new(),
        }];
        let (valid, rejected) = validate_candidates(&legal, &types);
        assert_eq!(valid.len(), 1, "rejected: {rejected:?}");
        assert!(valid[0].warnings.is_empty());
    }

    #[test]
    fn byok_remote_http_is_rejected_before_any_http() {
        // #641 repair (P2-6): a BYOK key never travels
        // over cleartext http to a remote host.
        assert!(matches!(
            validate_endpoint_url(AiMode::Byok, "http://api.example.com/v1"),
            Err(AiError::InvalidEndpoint(_))
        ));
        assert!(validate_endpoint_url(AiMode::Byok, "https://api.example.com/v1").is_ok());
        assert!(validate_endpoint_url(AiMode::Byok, "http://localhost:11434/v1").is_ok());
        assert!(validate_endpoint_url(AiMode::Byok, "http://127.0.0.1:8080/v1").is_ok());
        assert!(validate_endpoint_url(AiMode::Byok, "http://[::1]:8080/v1").is_ok());
        assert!(validate_endpoint_url(AiMode::Local, "http://192.168.1.10:11434/v1").is_ok());
        assert!(matches!(
            validate_endpoint_url(AiMode::Local, "ftp://localhost/v1"),
            Err(AiError::InvalidEndpoint(_))
        ));
        assert!(matches!(
            validate_endpoint_url(AiMode::Byok, "not a url"),
            Err(AiError::InvalidEndpoint(_))
        ));

        let types = FittingTypes::load_bundled().expect("catalogue");
        let transport = CountingTransport::answering(envelope(&candidate_payload()));
        let secrets = MemorySecretStore::with_key("test-bearer-key-not-a-secret");
        let mut remote_http = config(AiMode::Byok);
        remote_http.base_url = "http://api.example.com/v1".to_string();
        let error = block_on(generate_coaching(
            &remote_http,
            &transport,
            &secrets,
            &types,
            &CoachingRequest::default(),
        ))
        .expect_err("remote http BYOK must fail closed");
        assert!(matches!(error, AiError::InvalidEndpoint(_)), "{error:?}");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn oversize_request_payload_is_rejected_not_truncated() {
        // #641 repair (P3-2): no mid-JSON truncate, no
        // multi-byte boundary panic.
        let huge = CoachingRequest {
            encounter_label: "big".to_string(),
            evidence_summary: "\u{e9}".repeat(200_000),
            baseline_eft: None,
        };
        assert_eq!(
            build_request_body(&config(AiMode::Local), &huge),
            Err(AiError::RequestTooLarge)
        );
        let types = FittingTypes::load_bundled().expect("catalogue");
        let transport = CountingTransport::answering(envelope(&candidate_payload()));
        let secrets = MemorySecretStore::default();
        let error = block_on(generate_coaching(
            &config(AiMode::Local),
            &transport,
            &secrets,
            &types,
            &huge,
        ))
        .expect_err("oversize must fail before HTTP");
        assert_eq!(error, AiError::RequestTooLarge);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reqwest_transport_loopback_bearer_status_and_timeout() {
        // #641 repair (P2-8): exercise the REAL reqwest
        // transport against a loopback mock server —
        // bearer header on the wire, non-2xx typed error,
        // and a hung endpoint failing on timeout instead
        // of wedging.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn request_complete(data: &[u8]) -> bool {
            let text = String::from_utf8_lossy(data);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                return false;
            };
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().to_string())
                })
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            body.len() >= length
        }

        let ok_body = envelope(&candidate_payload());
        block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback mock");
            let addr = listener.local_addr().expect("mock addr");
            let captured = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
            let server_captured = captured.clone();
            let server_body = ok_body.clone();
            tokio::spawn(async move {
                for index in 0..3usize {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let store = server_captured.clone();
                    let body = server_body.clone();
                    tokio::spawn(async move {
                        if index == 2 {
                            // Hung endpoint: accept, never answer.
                            std::future::pending::<()>().await;
                        }
                        let mut data = Vec::new();
                        let mut buf = vec![0u8; 8192];
                        loop {
                            match tokio::time::timeout(
                                Duration::from_millis(300),
                                socket.read(&mut buf),
                            )
                            .await
                            {
                                Ok(Ok(count)) if count > 0 => {
                                    data.extend_from_slice(&buf[..count]);
                                    if request_complete(&data) {
                                        break;
                                    }
                                }
                                _ => {
                                    if !data.is_empty() {
                                        break;
                                    }
                                }
                            }
                        }
                        store
                            .lock()
                            .expect("captured lock")
                            .push(String::from_utf8_lossy(&data).into_owned());
                        let payload = if index == 1 {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        };
                        let _ = socket.write_all(payload.as_bytes()).await;
                        let _ = socket.flush().await;
                    });
                }
            });

            let transport = ReqwestTransport;
            let body_json = build_request_body(
                &config(AiMode::Byok),
                &CoachingRequest {
                    encounter_label: "loopback".to_string(),
                    evidence_summary: "Incoming 100 over 10s.".to_string(),
                    baseline_eft: None,
                },
            )
            .expect("body builds");
            let make_request = |timeout: Duration| ChatRequest {
                url: format!("http://{addr}/v1/chat/completions"),
                body_json: body_json.clone(),
                bearer_key: Some("test-bearer-key-not-a-secret".to_string()),
                timeout,
            };
            let ok = transport
                .post_chat(make_request(Duration::from_secs(5)))
                .await
                .expect("200 returns body");
            assert!(ok.contains("choices"), "{ok}");
            let status_error = transport
                .post_chat(make_request(Duration::from_secs(5)))
                .await
                .expect_err("500 must be a typed transport error");
            assert!(
                matches!(&status_error, AiError::Transport(message) if message.contains("HTTP 500")),
                "{status_error:?}"
            );
            let timeout_error = transport
                .post_chat(make_request(Duration::from_secs(1)))
                .await
                .expect_err("hung endpoint must time out");
            assert!(
                matches!(timeout_error, AiError::Transport(_)),
                "{timeout_error:?}"
            );
            let requests = captured.lock().expect("captured lock").clone();
            assert_eq!(requests.len(), 2, "{requests:?}");
            assert!(
                requests[0]
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-bearer-key-not-a-secret"),
                "bearer header must be on the wire: {}",
                requests[0]
            );
            assert!(requests[0].contains("test-model"));
        });
    }

    #[test]
    fn byok_key_absent_from_body_logs_and_sqlite() {
        // #641 repair (P2-8): the key exists only as the
        // Authorization header value in flight. It must
        // appear in ZERO request bodies, ZERO captured
        // tracing output, and ZERO SQLite payloads.
        #[derive(Clone)]
        struct CaptureMakeWriter(std::sync::Arc<Mutex<Vec<u8>>>);
        struct CaptureWriter(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("capture lock").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureMakeWriter {
            type Writer = CaptureWriter;
            fn make_writer(&'a self) -> Self::Writer {
                CaptureWriter(self.0.clone())
            }
        }

        const KEY: &str = "test-bearer-key-not-a-secret";
        let types = FittingTypes::load_bundled().expect("catalogue");
        let transport = CountingTransport::answering(envelope(&candidate_payload()));
        let secrets = MemorySecretStore::with_key(KEY);
        let captured = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(CaptureMakeWriter(captured.clone()))
            .finish();
        // Keep another test thread from disabling these callsites for this subscriber.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let outcome = tracing::subscriber::with_default(subscriber, || {
            block_on(generate_coaching(
                &config(AiMode::Byok),
                &transport,
                &secrets,
                &types,
                &CoachingRequest {
                    encounter_label: "leak-check".to_string(),
                    evidence_summary: "Incoming 100 over 10s.".to_string(),
                    baseline_eft: None,
                },
            ))
        })
        .expect("generation succeeds");
        assert!(
            transport.saw_bearer.load(Ordering::SeqCst),
            "key must still reach the transport as a header"
        );
        let bodies = transport.bodies.lock().expect("bodies lock").join("\n");
        assert!(!bodies.is_empty());
        assert!(!bodies.contains(KEY), "key leaked into a request body");
        let logs =
            String::from_utf8(captured.lock().expect("capture lock").clone()).expect("utf8 logs");
        assert!(
            logs.contains("[AI]"),
            "expected scoped [AI] logs to be captured, got: {logs}"
        );
        assert!(!logs.contains(KEY), "key leaked into tracing output");

        // SQLite scan over every stored AAR payload.
        let conn = crate::storage::db::open_in_memory().expect("db opens");
        let report_json = serde_json::json!({ "summary": outcome.summary }).to_string();
        let report_id = crate::storage::repositories::save_aar_report(
            &conn,
            90000001,
            "leak-check",
            "{\"evidenceSummary\":\"Incoming 100 over 10s.\"}",
            &report_json,
            1,
        )
        .expect("report saved");
        for (index, candidate) in outcome.candidates.iter().enumerate() {
            crate::storage::repositories::save_aar_candidate(
                &conn,
                report_id,
                &format!("candidate-{index}"),
                &serde_json::json!({
                    "name": candidate.name,
                    "rationale": candidate.rationale,
                    "warnings": candidate.warnings,
                    "hull": candidate.inventory.hull_name,
                })
                .to_string(),
                1,
            )
            .expect("candidate saved");
        }
        let stored = crate::storage::repositories::get_aar_report(&conn, 90000001, "leak-check")
            .expect("report loads")
            .expect("report exists");
        let candidates =
            crate::storage::repositories::list_aar_candidates(&conn, report_id).expect("list");
        let all_text = format!(
            "{} {} {}",
            stored.evidence_at_generation,
            stored.report_json,
            candidates
                .iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert!(
            !all_text.contains(KEY),
            "key leaked into SQLite: {all_text}"
        );
    }

    #[test]
    fn delete_key_clears_vardis_despite_legacy_keyring_error() {
        let old = crate::auth::keyring_entry(LEGACY_AI_KEYRING_SERVICE, AI_KEYRING_USER).unwrap();
        let active = crate::auth::keyring_entry(AI_KEYRING_SERVICE, AI_KEYRING_USER).unwrap();
        old.set_password("legacy-fixture").unwrap();
        let store = KeyringSecretStore;
        store.set_key("active-fixture").unwrap();
        old.get_credential()
            .downcast_ref::<keyring::mock::MockCredential>()
            .unwrap()
            .set_error(keyring::Error::NoStorageAccess("denied".into()));

        assert!(store.delete_key().is_err());
        assert!(matches!(
            active.get_password(),
            Err(keyring::Error::NoEntry)
        ));
        assert!(old.get_password().is_ok());
    }

    #[test]
    fn byok_reads_legacy_alidade_service_and_writes_vardis_service() {
        let old = crate::auth::keyring_entry("com.infiquetra.alidade.ai", AI_KEYRING_USER).unwrap();
        let new = crate::auth::keyring_entry("com.infiquetra.vardis.ai", AI_KEYRING_USER).unwrap();
        old.set_password("legacy-fixture").unwrap();
        let store = KeyringSecretStore;
        assert!(store.has_key());
        assert_eq!(store.get_key().as_deref(), Some("legacy-fixture"));
        assert!(matches!(new.get_password(), Err(keyring::Error::NoEntry)));
        store.set_key("updated-fixture").unwrap();
        assert_eq!(new.get_password().unwrap(), "updated-fixture");
        assert_eq!(old.get_password().unwrap(), "legacy-fixture");
        assert_eq!(store.get_key().as_deref(), Some("updated-fixture"));
        store.delete_key().unwrap();
        assert!(!store.has_key());
    }

    #[test]
    fn default_config_targets_local_endpoint() {
        let config = AiConfig::default();
        assert_eq!(config.base_url, "http://localhost:11434/v1");
        assert_eq!(
            config.chat_url(),
            "http://localhost:11434/v1/chat/completions"
        );
        assert_eq!(config.mode, AiMode::Local);
        assert_eq!(AI_KEYRING_SERVICE, "com.infiquetra.vardis.ai");
    }
}
