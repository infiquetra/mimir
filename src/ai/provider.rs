//! OpenAI-compatible chat provider with keyring BYOK and
//! deterministic candidate validation (#641).
//!
//! Privacy contract: BYOK keys live only in the OS
//! keyring under service `com.infiquetra.alidade.ai`
//! (the `src/auth/token_store.rs` pattern) — never in
//! SQLite, never in `~/.codex/auth.json`, never in logs
//! or `Debug`. The transport sits behind [`ChatTransport`]
//! so tests inject a counting fake and prove the gating
//! rule (zero HTTP until the explicit Generate action)
//! with no live network.

use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

use crate::combat_aar::FitInventory;
use crate::fitting::eft::{EftImportOutcome, ImportedFitting};
use crate::fitting::resources::fitting_resources;
use crate::fitting::slot_layout::slot_layout;
use crate::names::fitting_types::FittingTypes;

/// OS keyring service for BYOK secrets (ADR-012).
pub const AI_KEYRING_SERVICE: &str = "com.infiquetra.alidade.ai";
/// Keyring account holding the single BYOK key slot.
pub const AI_KEYRING_USER: &str = "byok-openai-compatible";
/// Default local OpenAI-compatible base URL (Ollama shape).
pub const DEFAULT_LOCAL_BASE_URL: &str = "http://localhost:11434/v1";
/// Hard ceiling on one coaching request body.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Hard ceiling on candidates accepted from one response.
pub const MAX_CANDIDATES: usize = 4;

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

/// Provider failures. Messages never embed keys, headers,
/// or response bodies beyond a byte count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiError {
    MissingModel,
    MissingKey,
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
            AiError::Transport(message) => write!(f, "AI endpoint request failed: {message}"),
            AiError::TimedOut => write!(f, "AI endpoint did not answer in time."),
            AiError::MalformedResponse(message) => {
                write!(f, "AI response could not be used: {message}")
            }
        }
    }
}

impl std::error::Error for AiError {}

/// Secret storage seam. Production is the OS keyring;
/// tests use memory. `get` returns the key only to the
/// provider call that immediately spends it.
pub trait SecretStore: Send + Sync {
    fn has_key(&self) -> bool;
    fn get_key(&self) -> Option<String>;
    fn set_key(&self, key: &str) -> Result<(), String>;
    fn delete_key(&self) -> Result<(), String>;
}

/// OS-keyring secret store (service
/// `com.infiquetra.alidade.ai`). No file fallback: a host
/// without a keyring reports "no key" rather than writing
/// a secret to disk.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyringSecretStore;

impl KeyringSecretStore {
    fn entry() -> Result<keyring::Entry, String> {
        keyring::Entry::new(AI_KEYRING_SERVICE, AI_KEYRING_USER)
            .map_err(|error| format!("keyring unavailable: {error}"))
    }
}

impl SecretStore for KeyringSecretStore {
    fn has_key(&self) -> bool {
        self.get_key().is_some()
    }

    fn get_key(&self) -> Option<String> {
        let entry = Self::entry().ok()?;
        match entry.get_password() {
            Ok(value) if !value.is_empty() => Some(value),
            _ => None,
        }
    }

    fn set_key(&self, key: &str) -> Result<(), String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err("key is empty".to_string());
        }
        Self::entry()?
            .set_password(trimmed)
            .map_err(|error| format!("keyring save failed: {error}"))?;
        tracing::info!("[AI] byok key saved to keyring present=true");
        Ok(())
    }

    fn delete_key(&self) -> Result<(), String> {
        match Self::entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {
                tracing::info!("[AI] byok key removed present=false");
                Ok(())
            }
            Err(error) => Err(format!("keyring delete failed: {error}")),
        }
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

/// Production reqwest transport (rustls, JSON).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReqwestTransport;

impl ChatTransport for ReqwestTransport {
    async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
        let client = reqwest::Client::builder()
            .timeout(request.timeout)
            .user_agent(concat!("Alidade/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| AiError::Transport(error.to_string()))?;
        let mut builder = client
            .post(&request.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(request.body_json.clone());
        if let Some(key) = &request.bearer_key {
            builder = builder.bearer_auth(key);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| AiError::Transport(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| AiError::Transport(error.to_string()))?;
        if !status.is_success() {
            return Err(AiError::Transport(format!(
                "endpoint answered HTTP {}",
                status.as_u16()
            )));
        }
        Ok(text)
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
pub fn build_request_body(config: &AiConfig, request: &CoachingRequest) -> String {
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
    let mut text = body.to_string();
    if text.len() > MAX_REQUEST_BYTES {
        text.truncate(MAX_REQUEST_BYTES);
    }
    text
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
    /// Non-fatal budget warnings (over CPU/PG/slots): the
    /// fit stays inspectable but is never "ready to fit".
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
/// the parse report), then slot-layout and CPU/PG budget
/// checks. Structural failures reject; budget overruns
/// warn. Nothing here trusts model-supplied numbers.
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
        let mut warnings = Vec::new();
        let layout = slot_layout(&character_fitting, types);
        if let crate::fitting::slot_layout::SlotLayoutOutcome::Available(layout) = &layout {
            for (label, budget) in [
                ("High", &layout.high),
                ("Mid", &layout.medium),
                ("Low", &layout.low),
                ("Rig", &layout.rig),
                ("Subsystem", &layout.subsystem),
            ] {
                if let Some(budget) = budget {
                    if budget.is_over() {
                        warnings.push(format!(
                            "{label} slots over capacity ({} used, {} available)",
                            budget.used, budget.capacity
                        ));
                    }
                }
            }
        }
        if let crate::fitting::resources::FittingResources::Available { cpu, power } =
            fitting_resources(&character_fitting, types)
        {
            if cpu.is_over() {
                warnings.push(format!(
                    "CPU over budget ({:.0} used, {:.0} available)",
                    cpu.used, cpu.output
                ));
            }
            if power.is_over() {
                warnings.push(format!(
                    "Powergrid over budget ({:.0} used, {:.0} available)",
                    power.used, power.output
                ));
            }
        }
        let inventory = FitInventory::from_imported(&fitting, true);
        tracing::info!(
            "[AI] candidate validated name={} warnings={}",
            display_name,
            warnings.len()
        );
        valid.push(ValidatedCandidate {
            name: display_name,
            rationale: candidate.rationale.trim().to_string(),
            fitting,
            inventory,
            warnings,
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
    let bearer_key = match config.mode {
        AiMode::Local => None,
        AiMode::Byok => Some(secrets.get_key().ok_or(AiError::MissingKey)?),
    };
    let timeout = Duration::from_secs(config.timeout_seconds.max(1));
    let chat_request = ChatRequest {
        url: config.chat_url(),
        body_json: build_request_body(config, request),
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

    const VALID_EFT: &str = "[Rifter, Candidate]\n\
        Damage Control II\n\
        1MN Afterburner II\n\
        200mm AutoCannon II\n";

    struct CountingTransport {
        calls: AtomicUsize,
        saw_bearer: AtomicBool,
        response: String,
        hang: bool,
    }

    impl CountingTransport {
        fn answering(response: String) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                saw_bearer: AtomicBool::new(false),
                response,
                hang: false,
            }
        }
    }

    impl ChatTransport for CountingTransport {
        async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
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
        let body = build_request_body(&config(AiMode::Local), &request);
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
    fn over_slot_candidate_warns_instead_of_passing_clean() {
        let types = FittingTypes::load_bundled().expect("catalogue");
        // A Rifter has 3 low slots; five lows must warn.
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
        assert!(rejected.is_empty(), "{rejected:?}");
        assert_eq!(valid.len(), 1);
        assert!(
            valid[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("Low slots over capacity")),
            "warnings: {:?}",
            valid[0].warnings
        );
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
        assert_eq!(AI_KEYRING_SERVICE, "com.infiquetra.alidade.ai");
    }
}
