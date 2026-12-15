//! Solver-grounded session and fleet readiness briefing (#712,
//! ADR-012).
//!
//! [`SessionDigest`] is the deterministic scorecard: ranked
//! actions for the next 20, 60 or 120 minutes, compiled offline
//! by `app::session` from evidence coverage, the session planner,
//! reminder clocks, station stock and structure fuel clocks. It
//! carries names, clocks and counts only. No field of it can hold
//! a numeric EVE identifier, a token or an account, so the prompt
//! is built from it and nothing else.
//!
//! The one network path is [`generate_briefing`], which the shell
//! calls only from the explicit "Generate briefing" action. Before
//! it reads a key or opens a socket it rejects a plaintext `http`
//! endpoint that is not loopback and a request over
//! [`MAX_REQUEST_BYTES`]. The answer is used only if every cited
//! action, time, duration, ISK figure and shortage equals the
//! digest; otherwise the whole narrative is withheld with itemized
//! reasons and the deterministic cards stand unchanged. Logs with
//! `[AI]`; key values, endpoint URLs and identifiers are never
//! logged.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::ai::provider::{
    validate_endpoint_url, AiConfig, AiError, AiMode, ChatRequest, ChatTransport, SecretStore,
    MAX_REQUEST_BYTES,
};

/// The session windows a pilot can choose, in minutes.
pub const WINDOWS: [u16; 3] = [20, 60, 120];
/// The window shown before the pilot chooses one.
pub const DEFAULT_WINDOW: u16 = 60;
/// Most actions one digest ranks. The rest are counted, not sent.
pub const MAX_ACTIONS: usize = 24;
/// Most bullets accepted from one response.
pub const MAX_BULLETS: usize = 8;
/// Largest response body that is parsed at all.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Longest summary and rationale that can render, in characters.
pub const MAX_SUMMARY_CHARS: usize = 600;
pub const MAX_RATIONALE_CHARS: usize = 240;
/// Most rejection reasons kept for display.
pub const MAX_REASONS: usize = 12;
/// A whole-ISK figure may arrive as `1250000.0`; anything that
/// rounds to a different whole ISK is a different figure.
pub const ISK_TOLERANCE: f64 = 0.5;
/// Model id stamped on the offline demo briefing.
pub const DEMO_MODEL_ID: &str = "demo-offline";
/// Prompt and validator contract version.
pub const PROMPT_VERSION: &str = "session-briefing-v1";

/// The fields one action may send to a model. A test pins the
/// prompt to exactly this list.
pub const PROMPT_ACTION_FIELDS: [&str; 10] = [
    "key",
    "kind",
    "pilot",
    "subject",
    "due_utc",
    "minutes",
    "isk",
    "shortage_units",
    "provenance",
    "notes",
];

/// What an action is about. Declaration order breaks ranking ties.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ActionKind {
    FuelReported,
    FuelModeled,
    IndustryJob,
    ExtractorExpiry,
    ColonyVisit,
    SkillFinish,
    QueueEnd,
    PrepareFit,
    FitReadiness,
    EvidenceGap,
    SavedGoal,
}

impl ActionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::FuelReported => "Reported fuel expiry",
            Self::FuelModeled => "Modeled fuel estimate",
            Self::IndustryJob => "Industry job",
            Self::ExtractorExpiry => "Extractor expiry",
            Self::ColonyVisit => "Colony visit",
            Self::SkillFinish => "Skill finish",
            Self::QueueEnd => "Queue ends",
            Self::PrepareFit => "Prepare fit",
            Self::FitReadiness => "Fit readiness",
            Self::EvidenceGap => "Evidence gap",
            Self::SavedGoal => "Saved goal",
        }
    }
}

/// How far a figure can be trusted (the ADR-012 tags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Provenance {
    /// A dated, authorized observation.
    Confirmed,
    /// A projection from observations and stated assumptions.
    Probable,
    /// The evidence is missing, stale or blocked.
    Unavailable,
}

impl Provenance {
    pub fn label(self) -> &'static str {
        match self {
            Self::Confirmed => "Confirmed",
            Self::Probable => "Probable",
            Self::Unavailable => "Unavailable",
        }
    }
}

/// One ranked action. Every field is safe to show and to send:
/// names are resolved, and there is no identifier field at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    /// Position key (`A01`, `A02`, …) assigned by
    /// [`SessionDigest::compile`]. A model cites this key.
    pub key: String,
    pub kind: ActionKind,
    pub pilot: String,
    /// What the action concerns, in words. May be empty.
    pub subject: String,
    /// The clock, in Unix seconds.
    pub due_at: Option<i64>,
    /// Minutes the step needs, as the session planner counts them.
    pub minutes: Option<u32>,
    /// Whole ISK.
    pub isk: Option<i64>,
    /// Units still missing at the destination.
    pub shortage_units: Option<i64>,
    pub provenance: Provenance,
    /// Blockers and evidence notes.
    pub notes: Vec<String>,
}

impl Action {
    /// An action before ranking. The key is assigned later.
    pub fn new(kind: ActionKind, pilot: impl Into<String>, subject: impl Into<String>) -> Self {
        Self {
            key: String::new(),
            kind,
            pilot: pilot.into(),
            subject: subject.into(),
            due_at: None,
            minutes: None,
            isk: None,
            shortage_units: None,
            provenance: Provenance::Confirmed,
            notes: Vec::new(),
        }
    }

    /// The clock as the prompt and the validator spell it.
    pub fn due_utc(&self) -> Option<String> {
        self.due_at.and_then(utc_text)
    }

    /// "Skill finish · Caldari Frigate IV".
    pub fn title(&self) -> String {
        if self.subject.is_empty() {
            self.kind.label().to_string()
        } else {
            format!("{} \u{00b7} {}", self.kind.label(), self.subject)
        }
    }

    fn rank(&self, now: i64) -> (u8, i64, u32) {
        let class = match (self.provenance, self.kind, self.due_at) {
            (_, ActionKind::SavedGoal, _) => 4,
            (Provenance::Unavailable, _, _) => 3,
            (_, _, Some(at)) if at <= now => 0,
            (_, _, Some(_)) => 1,
            _ => 2,
        };
        (
            class,
            self.due_at.unwrap_or(i64::MAX),
            self.minutes.unwrap_or(u32::MAX),
        )
    }
}

fn utc_text(at: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// How current one pilot's evidence is, in words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PilotEvidence {
    pub pilot: String,
    pub skills: String,
    pub assets: String,
    pub jobs: String,
}

/// The deterministic scorecard for one window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDigest {
    pub window_minutes: u16,
    pub pilots: Vec<PilotEvidence>,
    pub actions: Vec<Action>,
    /// Actions ranked below [`MAX_ACTIONS`] and left out.
    pub omitted: usize,
}

impl SessionDigest {
    /// Rank `actions` and give each its position key. Already
    /// due comes first, then clocks inside the window by time,
    /// then ready steps by duration, then anything whose evidence
    /// is unavailable, then saved goals.
    pub fn compile(
        window_minutes: u16,
        now: i64,
        pilots: Vec<PilotEvidence>,
        mut actions: Vec<Action>,
    ) -> Self {
        actions.sort_by(|a, b| {
            a.rank(now)
                .cmp(&b.rank(now))
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.pilot.cmp(&b.pilot))
                .then_with(|| a.subject.cmp(&b.subject))
                .then_with(|| a.isk.cmp(&b.isk))
                .then_with(|| a.shortage_units.cmp(&b.shortage_units))
                .then_with(|| a.notes.cmp(&b.notes))
        });
        let omitted = actions.len().saturating_sub(MAX_ACTIONS);
        actions.truncate(MAX_ACTIONS);
        for (index, action) in actions.iter_mut().enumerate() {
            action.key = format!("A{:02}", index + 1);
        }
        Self {
            window_minutes,
            pilots,
            actions,
            omitted,
        }
    }

    pub fn action(&self, key: &str) -> Option<&Action> {
        self.actions.iter().find(|action| action.key == key)
    }

    /// Canonical JSON (serde field order is declaration order).
    pub fn canonical_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The landing fence: SHA-256 hex over the canonical JSON
    /// and the prompt contract version.
    pub fn sha256_hex(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.canonical_json().as_bytes());
        hasher.update(b"\n");
        hasher.update(PROMPT_VERSION.as_bytes());
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The only projection a model sees. Each field is named
    /// here, so a field added to [`Action`] later is not sent
    /// until someone lists it.
    pub fn prompt_json(&self) -> String {
        serde_json::json!({
            "window_minutes": self.window_minutes,
            "pilots": self.pilots.iter().map(|pilot| serde_json::json!({
                "pilot": pilot.pilot,
                "skills": pilot.skills,
                "assets": pilot.assets,
                "jobs": pilot.jobs,
            })).collect::<Vec<_>>(),
            "actions": self.actions.iter().map(|action| serde_json::json!({
                "key": action.key,
                "kind": action.kind.label(),
                "pilot": action.pilot,
                "subject": action.subject,
                "due_utc": action.due_utc(),
                "minutes": action.minutes,
                "isk": action.isk,
                "shortage_units": action.shortage_units,
                "provenance": action.provenance.label(),
                "notes": action.notes,
            })).collect::<Vec<_>>(),
            "omitted": self.omitted,
        })
        .to_string()
    }
}

/// Whether the shared provider settings can answer right now:
/// endpoint and model present, and a keychain key when the route
/// is bring-your-own-key. Pure; reads no secret.
pub fn briefing_configured(mode: AiMode, base_url: &str, model: &str, key_present: bool) -> bool {
    !base_url.trim().is_empty()
        && !model.trim().is_empty()
        && (mode == AiMode::Local || key_present)
}

/// The endpoint rule for a briefing, checked before any key read
/// or socket. It is stricter than the shared rule: plaintext
/// `http` is refused for every host except true loopback
/// (`localhost`, `127.0.0.1`, `[::1]`) in both modes, because the
/// digest names pilots and their clocks. A URL that embeds
/// credentials is refused as well. Errors never echo the URL.
pub fn validate_briefing_endpoint(mode: AiMode, base_url: &str) -> Result<String, AiError> {
    let base = validate_endpoint_url(mode, base_url)?;
    let parsed = url::Url::parse(&base)
        .map_err(|_| AiError::InvalidEndpoint("base URL is not a valid URL".to_string()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AiError::InvalidEndpoint(
            "endpoint URL must not embed credentials".to_string(),
        ));
    }
    let loopback = match parsed.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address == Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(address)) => address == Ipv6Addr::LOCALHOST,
        None => false,
    };
    if parsed.scheme() != "https" && !loopback {
        tracing::warn!("[AI] session briefing endpoint refused plaintext_non_loopback=true");
        return Err(AiError::InvalidEndpoint(
            "plaintext http is allowed only for localhost, 127.0.0.1 or [::1]; use https"
                .to_string(),
        ));
    }
    Ok(base)
}

/// Build the request body for one digest. An oversize body is
/// rejected, never truncated, before any key read.
pub fn build_briefing_request_body(
    config: &AiConfig,
    digest: &SessionDigest,
) -> Result<String, AiError> {
    let system = format!(
        "You are a session planner for an EVE Online pilot. Answer with JSON only, no markdown. \
Schema: {{\"summary\": string, \"bullets\": [{{\"action_key\": string, \"rationale\": string, \
\"due_utc\": string or null, \"minutes\": integer or null, \"isk\": integer or null, \
\"shortage_units\": integer or null}}]}}. Rank at most {MAX_BULLETS} actions from the digest, \
most valuable first. Every bullet must cite one action key from the digest, once, and copy \
that action's due_utc, minutes, isk and shortage_units exactly, null included. Never invent \
actions, pilots, items, stations, times or prices. IMPORTANT: summary and rationale must hold \
no numbers at all, neither digits nor number words. Figures render separately from the digest, \
and any number in prose rejects the whole briefing."
    );
    let user = format!(
        "Deterministic session digest (computed locally; names, clocks and counts only):\n{}",
        digest.prompt_json()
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
            "[AI] session briefing request rejected bytes={} limit={}",
            text.len(),
            MAX_REQUEST_BYTES
        );
        return Err(AiError::RequestTooLarge);
    }
    tracing::debug!(
        "[AI] session briefing prompt assembled actions={} bytes={}",
        digest.actions.len(),
        text.len()
    );
    Ok(text)
}

/// One bullet exactly as the model sent it. Figures stay raw JSON
/// so a wrong type is an itemized reason, not a parse failure.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RawBullet {
    #[serde(default)]
    pub action_key: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub due_utc: serde_json::Value,
    #[serde(default)]
    pub minutes: serde_json::Value,
    #[serde(default)]
    pub isk: serde_json::Value,
    #[serde(default)]
    pub shortage_units: serde_json::Value,
}

/// One briefing exactly as the model sent it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RawBriefing {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub bullets: Vec<RawBullet>,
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

/// Parse a chat-completion response into the raw briefing.
/// Accepts the OpenAI envelope or a bare object, with one
/// optional markdown fence. Grounding is [`validate`]'s job.
pub fn parse_briefing_response(text: &str) -> Result<RawBriefing, AiError> {
    if text.len() > MAX_RESPONSE_BYTES {
        return Err(AiError::MalformedResponse(
            "response is larger than the briefing limit".to_string(),
        ));
    }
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
    // The parser error can quote the model's text, so it is not
    // carried into the message.
    serde_json::from_str(unfenced).map_err(|_| {
        AiError::MalformedResponse("structured briefing output did not parse".to_string())
    })
}

/// One validated bullet. It carries no figure: the view reads
/// every figure from the digest action the key names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bullet {
    pub key: String,
    pub rationale: String,
}

/// One validated briefing, bound to the digest it was checked
/// against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Briefing {
    pub summary: String,
    pub bullets: Vec<Bullet>,
    pub digest_sha256: String,
    pub model_id: String,
}

const NUMBER_WORDS: &[&str] = &[
    "zero",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
    "thirty",
    "forty",
    "fifty",
    "sixty",
    "seventy",
    "eighty",
    "ninety",
    "hundred",
    "thousand",
    "million",
    "billion",
    "trillion",
    "dozen",
    "half",
    "twice",
];

/// Why prose cannot render, if it cannot. Prose is graded like a
/// figure: any digit or number word is a number nobody checked.
/// "One" is allowed, since "no one" and "one of" are not counts.
fn prose_fault(text: &str, limit: usize) -> Option<&'static str> {
    if text.chars().count() > limit {
        return Some("is longer than the briefing allows");
    }
    if text.chars().any(char::is_numeric) {
        return Some("states a number in digits");
    }
    let lowered = text.to_lowercase();
    if lowered
        .split(|ch: char| !ch.is_alphabetic())
        .any(|word| NUMBER_WORDS.contains(&word))
    {
        return Some("spells out a number");
    }
    None
}

/// Collapse whitespace and drop control characters before prose
/// can reach a label.
fn tidy(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|ch| !ch.is_control())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A model figure as a number, `None` for JSON null.
fn figure(value: &serde_json::Value) -> Result<Option<f64>, ()> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(number) => number
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    }
}

fn whole_matches(value: &serde_json::Value, expected: Option<i64>) -> bool {
    match (figure(value), expected) {
        (Ok(None), None) => true,
        (Ok(Some(claimed)), Some(expected)) => claimed == expected as f64,
        _ => false,
    }
}

fn isk_matches(value: &serde_json::Value, expected: Option<i64>) -> bool {
    match (figure(value), expected) {
        (Ok(None), None) => true,
        (Ok(Some(claimed)), Some(expected)) => (claimed - expected as f64).abs() < ISK_TOLERANCE,
        _ => false,
    }
}

fn due_matches(value: &serde_json::Value, expected: Option<i64>) -> bool {
    match (value, expected) {
        (serde_json::Value::Null, None) => true,
        (serde_json::Value::String(text), Some(expected)) => {
            chrono::DateTime::parse_from_rfc3339(text.trim())
                .is_ok_and(|claimed| claimed.timestamp() == expected)
        }
        _ => false,
    }
}

/// Check a raw briefing against the digest. It becomes a
/// [`Briefing`] only when the summary and every bullet pass:
/// each bullet cites one digest action once, repeats that
/// action's time, minutes, ISK and shortage exactly, and its
/// prose states no number. Any failure withholds the whole
/// narrative and returns the itemized reasons. The reasons name
/// digest actions and bullet positions and never echo model text,
/// so a hostile answer cannot put an identifier on screen.
pub fn validate(
    raw: &RawBriefing,
    digest: &SessionDigest,
    model_id: &str,
) -> Result<Briefing, Vec<String>> {
    let mut reasons: Vec<String> = Vec::new();
    if let Some(fault) = prose_fault(&raw.summary, MAX_SUMMARY_CHARS) {
        reasons.push(format!("Summary {fault}."));
    }
    if raw.bullets.is_empty() {
        reasons.push("The answer ranked no action from the digest.".to_string());
    }
    if raw.bullets.len() > MAX_BULLETS {
        reasons.push(format!(
            "The answer ranked more than {MAX_BULLETS} actions."
        ));
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut bullets = Vec::new();
    for (index, bullet) in raw.bullets.iter().take(MAX_BULLETS).enumerate() {
        let place = index + 1;
        let Some(action) = digest.action(bullet.action_key.trim()) else {
            reasons.push(format!(
                "Bullet {place} cites an action that is not in the digest."
            ));
            continue;
        };
        let label = format!("{} ({})", action.key, action.title());
        if !seen.insert(action.key.as_str()) {
            reasons.push(format!("{label} is cited more than once."));
            continue;
        }
        let before = reasons.len();
        if !due_matches(&bullet.due_utc, action.due_at) {
            reasons.push(format!("{label}: the time does not match the digest."));
        }
        if !whole_matches(&bullet.minutes, action.minutes.map(i64::from)) {
            reasons.push(format!("{label}: the minutes do not match the digest."));
        }
        if !isk_matches(&bullet.isk, action.isk) {
            reasons.push(format!(
                "{label}: the ISK figure does not match the digest."
            ));
        }
        if !whole_matches(&bullet.shortage_units, action.shortage_units) {
            reasons.push(format!("{label}: the shortage does not match the digest."));
        }
        if let Some(fault) = prose_fault(&bullet.rationale, MAX_RATIONALE_CHARS) {
            reasons.push(format!("{label}: the rationale {fault}."));
        }
        if reasons.len() == before {
            bullets.push(Bullet {
                key: action.key.clone(),
                rationale: tidy(&bullet.rationale),
            });
        }
    }
    if !reasons.is_empty() {
        tracing::warn!(
            "[AI] session briefing rejected by the digest check reasons={}",
            reasons.len()
        );
        reasons.truncate(MAX_REASONS);
        return Err(reasons);
    }
    tracing::info!("[AI] session briefing validated bullets={}", bullets.len());
    Ok(Briefing {
        summary: tidy(&raw.summary),
        bullets,
        digest_sha256: digest.sha256_hex(),
        model_id: model_id.to_string(),
    })
}

/// Why a briefing did not arrive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BriefingError {
    /// The digest has no action, so nothing was sent.
    NothingToBrief,
    /// Configuration, transport or response shape.
    Provider(AiError),
    /// The answer failed the digest check.
    Rejected(Vec<String>),
}

impl From<AiError> for BriefingError {
    fn from(error: AiError) -> Self {
        Self::Provider(error)
    }
}

impl std::fmt::Display for BriefingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NothingToBrief => write!(f, "No action in this window to brief."),
            Self::Provider(error) => write!(f, "{error}"),
            Self::Rejected(reasons) => write!(
                f,
                "The answer failed {} digest checks and was withheld.",
                reasons.len()
            ),
        }
    }
}

impl std::error::Error for BriefingError {}

/// Run one briefing request end to end. Beside the coaching and
/// Pantry advisor calls this is the only AI network path, and the
/// shell reaches it only from the explicit "Generate briefing"
/// action. The model name, the endpoint rule and the size limit
/// are all checked before the key is read; the key is read before
/// nothing else.
pub async fn generate_briefing<T: ChatTransport, S: SecretStore>(
    config: &AiConfig,
    transport: &T,
    secrets: &S,
    digest: &SessionDigest,
) -> Result<Briefing, BriefingError> {
    if digest.actions.is_empty() {
        return Err(BriefingError::NothingToBrief);
    }
    if config.model.trim().is_empty() {
        return Err(AiError::MissingModel.into());
    }
    let validated_base = validate_briefing_endpoint(config.mode, &config.base_url)?;
    let body_json = build_briefing_request_body(config, digest)?;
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
        "[AI] session briefing requested mode={} window={} actions={} key_present={}",
        config.mode.label(),
        digest.window_minutes,
        digest.actions.len(),
        chat_request.bearer_key.is_some()
    );
    let response = tokio::time::timeout(timeout, transport.post_chat(chat_request))
        .await
        .map_err(|_| AiError::TimedOut)?
        .map_err(without_urls)?;
    let raw = parse_briefing_response(&response)?;
    let briefing = validate(&raw, digest, &config.model).map_err(BriefingError::Rejected)?;
    tracing::info!(
        "[AI] session briefing finished bullets={}",
        briefing.bullets.len()
    );
    Ok(briefing)
}

/// A transport error can quote the request URL, and a URL can
/// carry a path or query the pilot treats as private. The message
/// keeps its words and loses every URL.
fn without_urls(error: AiError) -> AiError {
    match error {
        AiError::Transport(message) => AiError::Transport(
            message
                .split_whitespace()
                .map(|word| {
                    if word.contains("://") {
                        "(endpoint)"
                    } else {
                        word
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        ),
        other => other,
    }
}

fn demo_rationale(kind: ActionKind) -> &'static str {
    match kind {
        ActionKind::FuelReported | ActionKind::FuelModeled => {
            "Structure fuel is the clock that costs the most to miss."
        }
        ActionKind::IndustryJob => "A finished job holds its slot until it is delivered.",
        ActionKind::ExtractorExpiry | ActionKind::ColonyVisit => {
            "The colony stops producing until it is visited."
        }
        ActionKind::SkillFinish | ActionKind::QueueEnd => {
            "An empty queue trains nothing, so refill it first."
        }
        ActionKind::PrepareFit => "The planner's step fits this window.",
        ActionKind::FitReadiness => "Stock on hand decides what can undock tonight.",
        ActionKind::EvidenceGap => "Refresh this evidence before relying on the rest.",
        ActionKind::SavedGoal => "Reopen the saved goal to recheck it.",
    }
}

/// The offline briefing for demo mode: the digest's first actions
/// with fixed rationales, pushed through the same [`validate`] a
/// live answer faces. No network, no key, no storage.
pub fn demo_briefing(digest: &SessionDigest) -> Result<Briefing, BriefingError> {
    if digest.actions.is_empty() {
        return Err(BriefingError::NothingToBrief);
    }
    let bullets = digest
        .actions
        .iter()
        .take(3)
        .map(|action| RawBullet {
            action_key: action.key.clone(),
            rationale: demo_rationale(action.kind).to_string(),
            due_utc: serde_json::json!(action.due_utc()),
            minutes: serde_json::json!(action.minutes),
            isk: serde_json::json!(action.isk),
            shortage_units: serde_json::json!(action.shortage_units),
        })
        .collect();
    let raw = RawBriefing {
        summary: "Demo briefing: the first actions of the digest, in digest order (offline, no \
                  model contacted)."
            .to_string(),
        bullets,
    };
    validate(&raw, digest, DEMO_MODEL_ID).map_err(BriefingError::Rejected)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::ai::provider::DEFAULT_LOCAL_BASE_URL;

    const NOW: i64 = 1_797_364_800;
    const KEY: &str = "test-bearer-key-not-a-secret";

    /// Local transport double: counts calls and keeps what it saw.
    struct CountingTransport {
        calls: AtomicUsize,
        bodies: Mutex<Vec<String>>,
        bearers: Mutex<Vec<Option<String>>>,
        response: String,
    }

    impl CountingTransport {
        fn answering(response: String) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                bodies: Mutex::new(Vec::new()),
                bearers: Mutex::new(Vec::new()),
                response,
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ChatTransport for CountingTransport {
        async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.bodies.lock().unwrap().push(request.body_json.clone());
            self.bearers
                .lock()
                .unwrap()
                .push(request.bearer_key.clone());
            Ok(self.response.clone())
        }
    }

    /// Local secret store double: counts every read of any kind.
    struct CountingSecrets {
        reads: AtomicUsize,
        key: Option<&'static str>,
    }

    impl CountingSecrets {
        fn holding(key: Option<&'static str>) -> Self {
            Self {
                reads: AtomicUsize::new(0),
                key,
            }
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    impl SecretStore for CountingSecrets {
        fn has_key(&self) -> bool {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.key.is_some()
        }
        fn get_key(&self) -> Option<String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.key.map(str::to_string)
        }
        fn set_key(&self, _: &str) -> Result<(), String> {
            Err("read-only double".to_string())
        }
        fn delete_key(&self) -> Result<(), String> {
            Err("read-only double".to_string())
        }
    }

    #[derive(Clone)]
    struct CaptureMakeWriter(Arc<Mutex<Vec<u8>>>);
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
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

    /// Run `work` and return its result with every log line it
    /// wrote on this thread.
    fn with_logs<R>(work: impl FnOnce() -> R) -> (R, String) {
        // While one logger exists, each log line asks only the thread
        // that reaches it first whether anyone listens, and keeps the
        // answer. A second logger held here makes it ask every one.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(CaptureMakeWriter(captured.clone()))
            .finish();
        let result = tracing::subscriber::with_default(subscriber, work);
        let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        (result, logs)
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn config(mode: AiMode, base_url: &str) -> AiConfig {
        AiConfig {
            mode,
            base_url: base_url.to_string(),
            model: "test-model".to_string(),
            timeout_seconds: 5,
        }
    }

    fn local() -> AiConfig {
        config(AiMode::Local, DEFAULT_LOCAL_BASE_URL)
    }

    /// A01 a job already due, A02 a skill inside the window, A03
    /// a ready fit with a cost and a shortage, A04 an evidence
    /// gap, A05 a saved goal.
    fn digest() -> SessionDigest {
        let mut job = Action::new(ActionKind::IndustryJob, "Nova Lyra", "");
        job.due_at = Some(NOW - 60);
        let mut skill = Action::new(ActionKind::SkillFinish, "Nova Lyra", "Caldari Frigate IV");
        skill.due_at = Some(NOW + 600);
        let mut fit = Action::new(ActionKind::PrepareFit, "Nova Lyra", "Rifter at Jita");
        fit.minutes = Some(12);
        fit.isk = Some(1_250_000);
        fit.shortage_units = Some(3);
        let mut gap = Action::new(ActionKind::EvidenceGap, "Sol Vale", "Assets evidence");
        gap.provenance = Provenance::Unavailable;
        gap.notes = vec!["Stale".to_string()];
        let mut saved = Action::new(ActionKind::SavedGoal, "Sol Vale", "Rifter at Jita");
        saved.provenance = Provenance::Unavailable;
        SessionDigest::compile(
            60,
            NOW,
            vec![PilotEvidence {
                pilot: "Nova Lyra".to_string(),
                skills: "Complete".to_string(),
                assets: "Complete".to_string(),
                jobs: "Stale".to_string(),
            }],
            // Deliberately out of rank order.
            vec![saved, gap, fit, skill, job],
        )
    }

    fn bullet(digest: &SessionDigest, key: &str) -> serde_json::Value {
        let action = digest.action(key).unwrap();
        serde_json::json!({
            "action_key": key,
            "rationale": "It unblocks the rest of the evening.",
            "due_utc": action.due_utc(),
            "minutes": action.minutes,
            "isk": action.isk,
            "shortage_units": action.shortage_units,
        })
    }

    fn payload(bullets: Vec<serde_json::Value>) -> String {
        serde_json::json!({
            "summary": "Deliver the finished job, then prepare the fit.",
            "bullets": bullets,
        })
        .to_string()
    }

    fn envelope(payload: &str) -> String {
        serde_json::json!({ "choices": [{ "message": { "content": payload } }] }).to_string()
    }

    fn raw(payload: &str) -> RawBriefing {
        parse_briefing_response(payload).unwrap()
    }

    fn reasons(payload: &str) -> Vec<String> {
        validate(&raw(payload), &digest(), "test-model").unwrap_err()
    }

    #[test]
    fn digest_ranks_due_then_clocks_then_steps_and_keys_follow_the_rank() {
        let digest = digest();
        let order: Vec<(&str, ActionKind)> = digest
            .actions
            .iter()
            .map(|action| (action.key.as_str(), action.kind))
            .collect();
        assert_eq!(
            order,
            vec![
                ("A01", ActionKind::IndustryJob),
                ("A02", ActionKind::SkillFinish),
                ("A03", ActionKind::PrepareFit),
                ("A04", ActionKind::EvidenceGap),
                ("A05", ActionKind::SavedGoal),
            ]
        );
        assert_eq!(digest.omitted, 0);
        assert_eq!(
            digest.action("A02").unwrap().title(),
            "Skill finish \u{00b7} Caldari Frigate IV"
        );
        assert_eq!(digest.action("A01").unwrap().title(), "Industry job");
    }

    #[test]
    fn digest_keeps_the_first_actions_and_counts_the_rest() {
        let actions = (0..MAX_ACTIONS as i64 + 5)
            .map(|index| {
                let mut action = Action::new(ActionKind::SkillFinish, "Nova Lyra", "");
                action.due_at = Some(NOW + 60 + index);
                action
            })
            .collect();
        let digest = SessionDigest::compile(120, NOW, Vec::new(), actions);
        assert_eq!(digest.actions.len(), MAX_ACTIONS);
        assert_eq!(digest.omitted, 5);
        assert_eq!(digest.actions[0].due_at, Some(NOW + 60));
        assert_eq!(digest.actions.last().unwrap().key, "A24");
    }

    #[test]
    fn digest_hash_is_stable_and_moves_with_any_figure() {
        let base = digest();
        assert_eq!(base.sha256_hex(), digest().sha256_hex());
        assert_eq!(base.sha256_hex().len(), 64);
        let mut isk = digest();
        isk.actions[2].isk = Some(1_250_001);
        let mut time = digest();
        time.actions[1].due_at = Some(NOW + 601);
        let mut window = digest();
        window.window_minutes = 20;
        let mut evidence = digest();
        evidence.pilots[0].jobs = "Complete".to_string();
        for changed in [isk, time, window, evidence] {
            assert_ne!(base.sha256_hex(), changed.sha256_hex());
        }
    }

    #[test]
    fn prompt_carries_only_the_allowlisted_fields() {
        let digest = digest();
        let prompt: serde_json::Value = serde_json::from_str(&digest.prompt_json()).unwrap();
        let keys = |value: &serde_json::Value| -> BTreeSet<String> {
            value.as_object().unwrap().keys().cloned().collect()
        };
        let set = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| name.to_string()).collect()
        };
        assert_eq!(
            keys(&prompt),
            set(&["window_minutes", "pilots", "actions", "omitted"])
        );
        for pilot in prompt["pilots"].as_array().unwrap() {
            assert_eq!(keys(pilot), set(&["pilot", "skills", "assets", "jobs"]));
        }
        let actions = prompt["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 5);
        for action in actions {
            assert_eq!(keys(action), set(&PROMPT_ACTION_FIELDS));
        }
        assert_eq!(actions[2]["isk"], 1_250_000);
        assert_eq!(actions[2]["minutes"], 12);
        assert_eq!(actions[2]["shortage_units"], 3);
        assert_eq!(actions[1]["due_utc"], digest.actions[1].due_utc().unwrap());
        assert!(actions[0]["minutes"].is_null() && actions[0]["isk"].is_null());
    }

    #[test]
    fn endpoint_refuses_plaintext_everywhere_but_true_loopback() {
        for mode in [AiMode::Local, AiMode::Byok] {
            for allowed in [
                "http://localhost:11434/v1",
                "http://LOCALHOST:11434/v1/",
                "http://127.0.0.1:8080/v1",
                "http://[::1]:8080/v1",
                "https://api.example.com/v1",
                "https://192.168.1.20/v1",
            ] {
                assert!(
                    validate_briefing_endpoint(mode, allowed).is_ok(),
                    "{mode:?} {allowed}"
                );
            }
            for refused in [
                "http://192.168.1.20:11434/v1",
                "http://homelab.lan:11434/v1",
                "http://api.example.com/v1",
                "http://localhost.example.com/v1",
                "http://127.0.0.1.example.com/v1",
                "http://localhost@example.com/v1",
                "http://127.0.0.2:8080/v1",
                "http://0.0.0.0:8080/v1",
                "http://[::2]:8080/v1",
                "http://[::ffff:192.168.1.20]:8080/v1",
                "https://user:secret@api.example.com/v1",
                "http://user@localhost:11434/v1",
                "ftp://localhost/v1",
                "file:///tmp/socket",
                "localhost:11434/v1",
                "",
            ] {
                let error = validate_briefing_endpoint(mode, refused).unwrap_err();
                assert!(
                    matches!(error, AiError::InvalidEndpoint(_)),
                    "{mode:?} {refused}"
                );
                // The message never repeats the URL.
                assert!(!error.to_string().contains("secret"));
                assert!(!error.to_string().contains("example.com"));
            }
        }
    }

    #[test]
    fn rejected_requests_never_read_the_key_or_call_the_transport() {
        let good = digest();
        let mut oversize = digest();
        oversize.actions[0].notes = vec!["n".repeat(MAX_REQUEST_BYTES)];
        let empty = SessionDigest::compile(60, NOW, Vec::new(), Vec::new());
        let mut no_model = config(AiMode::Byok, "https://api.example.com/v1");
        no_model.model = "  ".to_string();
        let cases: Vec<(&str, AiConfig, &SessionDigest)> = vec![
            (
                "byok plaintext",
                config(AiMode::Byok, "http://api.example.com/v1"),
                &good,
            ),
            (
                "local plaintext on the network",
                config(AiMode::Local, "http://192.168.1.20:11434/v1"),
                &good,
            ),
            (
                "lookalike loopback",
                config(AiMode::Byok, "http://localhost.example.com/v1"),
                &good,
            ),
            (
                "oversize byok",
                config(AiMode::Byok, "https://api.example.com/v1"),
                &oversize,
            ),
            ("oversize local", local(), &oversize),
            ("no model", no_model, &good),
            (
                "nothing to brief",
                config(AiMode::Byok, "https://api.example.com/v1"),
                &empty,
            ),
        ];
        for (name, config, digest) in cases {
            let transport = CountingTransport::answering(String::new());
            let secrets = CountingSecrets::holding(Some(KEY));
            let outcome = block_on(generate_briefing(&config, &transport, &secrets, digest));
            assert!(outcome.is_err(), "{name}");
            assert_eq!(secrets.reads(), 0, "{name}: the key store was read");
            assert_eq!(transport.calls(), 0, "{name}: the transport was called");
        }
        // The gates are the cause: the same digest and key go
        // through on an https endpoint.
        let transport =
            CountingTransport::answering(envelope(&payload(vec![bullet(&good, "A01")])));
        let secrets = CountingSecrets::holding(Some(KEY));
        block_on(generate_briefing(
            &config(AiMode::Byok, "https://api.example.com/v1"),
            &transport,
            &secrets,
            &good,
        ))
        .unwrap();
        assert_eq!((secrets.reads(), transport.calls()), (1, 1));
    }

    #[test]
    fn oversize_request_is_rejected_whole_and_names_the_limit() {
        let mut digest = digest();
        digest.actions[0].notes = vec!["é".repeat(MAX_REQUEST_BYTES / 2 + 1)];
        assert_eq!(
            build_briefing_request_body(&local(), &digest),
            Err(AiError::RequestTooLarge)
        );
        // Just under the limit is sent as it is, not trimmed.
        let mut near = self::digest();
        let room = MAX_REQUEST_BYTES - build_briefing_request_body(&local(), &near).unwrap().len();
        near.actions[0].notes = vec!["n".repeat(room - 16)];
        let body = build_briefing_request_body(&local(), &near).unwrap();
        assert!(body.len() <= MAX_REQUEST_BYTES && body.len() > MAX_REQUEST_BYTES - 64);
        assert!(body.contains(&"n".repeat(room - 16)));
    }

    #[test]
    fn missing_byok_key_stops_before_the_transport() {
        let transport = CountingTransport::answering(String::new());
        let secrets = CountingSecrets::holding(None);
        let outcome = block_on(generate_briefing(
            &config(AiMode::Byok, "https://api.example.com/v1"),
            &transport,
            &secrets,
            &digest(),
        ));
        assert_eq!(outcome, Err(BriefingError::Provider(AiError::MissingKey)));
        assert_eq!(transport.calls(), 0);
    }

    #[test]
    fn local_mode_never_reads_the_key_store() {
        let digest = digest();
        let transport =
            CountingTransport::answering(envelope(&payload(vec![bullet(&digest, "A01")])));
        let secrets = CountingSecrets::holding(Some(KEY));
        block_on(generate_briefing(&local(), &transport, &secrets, &digest)).unwrap();
        assert_eq!(secrets.reads(), 0);
        assert_eq!(*transport.bearers.lock().unwrap(), vec![None]);
    }

    #[test]
    fn grounded_answer_validates_and_binds_to_the_digest() {
        let digest = digest();
        let answer = payload(vec![
            bullet(&digest, "A01"),
            bullet(&digest, "A03"),
            bullet(&digest, "A02"),
        ]);
        let transport = CountingTransport::answering(envelope(&answer));
        let secrets = CountingSecrets::holding(None);
        let briefing =
            block_on(generate_briefing(&local(), &transport, &secrets, &digest)).unwrap();
        assert_eq!(
            briefing
                .bullets
                .iter()
                .map(|bullet| bullet.key.as_str())
                .collect::<Vec<_>>(),
            vec!["A01", "A03", "A02"]
        );
        assert_eq!(briefing.digest_sha256, digest.sha256_hex());
        assert_eq!(briefing.model_id, "test-model");
        assert_eq!(
            briefing.summary,
            "Deliver the finished job, then prepare the fit."
        );
        // A bare object and a fenced object parse the same way.
        assert_eq!(raw(&answer), raw(&format!("```json\n{answer}\n```")));
        // ISK written as a float is the same whole figure.
        let mut float = bullet(&digest, "A03");
        float["isk"] = serde_json::json!(1_250_000.0);
        float["minutes"] = serde_json::json!(12.0);
        assert!(validate(&raw(&payload(vec![float])), &digest, "m").is_ok());
    }

    #[test]
    fn hallucinated_action_is_rejected_and_the_digest_stays_whole() {
        let digest = digest();
        let before = digest.clone();
        let mut invented = bullet(&digest, "A01");
        invented["action_key"] = serde_json::json!("job:1034567890");
        let reasons = validate(
            &raw(&payload(vec![bullet(&digest, "A03"), invented])),
            &digest,
            "test-model",
        )
        .unwrap_err();
        assert_eq!(
            reasons,
            vec!["Bullet 2 cites an action that is not in the digest.".to_string()]
        );
        // The model's own text is never repeated in a reason.
        assert!(!reasons.join(" ").contains("1034567890"));
        assert_eq!(digest, before);
        assert_eq!(digest.actions.len(), 5);
        // A position that does not exist is as invented as a name.
        for key in ["A06", "A00", "a01", "", "A1"] {
            let mut wrong = bullet(&digest, "A01");
            wrong["action_key"] = serde_json::json!(key);
            assert!(
                validate(&raw(&payload(vec![wrong])), &digest, "m").is_err(),
                "{key:?}"
            );
        }
    }

    #[test]
    fn mismatched_isk_time_minutes_and_shortage_each_get_their_own_reason() {
        let digest = digest();
        let fit = "A03 (Prepare fit \u{00b7} Rifter at Jita)";
        let skill = "A02 (Skill finish \u{00b7} Caldari Frigate IV)";
        let cases: Vec<(&str, &str, serde_json::Value, String)> = vec![
            (
                "A03",
                "isk",
                serde_json::json!(1_250_001),
                format!("{fit}: the ISK figure does not match the digest."),
            ),
            (
                "A03",
                "isk",
                serde_json::json!(1_250_000.6),
                format!("{fit}: the ISK figure does not match the digest."),
            ),
            (
                "A03",
                "isk",
                serde_json::Value::Null,
                format!("{fit}: the ISK figure does not match the digest."),
            ),
            (
                "A03",
                "isk",
                serde_json::json!("1,250,000"),
                format!("{fit}: the ISK figure does not match the digest."),
            ),
            (
                "A03",
                "minutes",
                serde_json::json!(11),
                format!("{fit}: the minutes do not match the digest."),
            ),
            (
                "A03",
                "minutes",
                serde_json::json!(12.5),
                format!("{fit}: the minutes do not match the digest."),
            ),
            (
                "A03",
                "shortage_units",
                serde_json::json!(2),
                format!("{fit}: the shortage does not match the digest."),
            ),
            (
                "A03",
                "due_utc",
                serde_json::json!("2026-12-15T20:00:00Z"),
                format!("{fit}: the time does not match the digest."),
            ),
            (
                "A02",
                "due_utc",
                serde_json::json!(utc_text(NOW + 601).unwrap()),
                format!("{skill}: the time does not match the digest."),
            ),
            (
                "A02",
                "due_utc",
                serde_json::Value::Null,
                format!("{skill}: the time does not match the digest."),
            ),
            (
                "A02",
                "due_utc",
                serde_json::json!(NOW + 600),
                format!("{skill}: the time does not match the digest."),
            ),
            (
                "A02",
                "isk",
                serde_json::json!(5_000_000),
                format!("{skill}: the ISK figure does not match the digest."),
            ),
            (
                "A02",
                "minutes",
                serde_json::json!(10),
                format!("{skill}: the minutes do not match the digest."),
            ),
        ];
        for (key, field, value, expected) in cases {
            let mut wrong = bullet(&digest, key);
            wrong[field] = value.clone();
            let reasons = validate(&raw(&payload(vec![wrong])), &digest, "m").unwrap_err();
            assert_eq!(reasons, vec![expected], "{key} {field} {value}");
        }
        // The same instant in another offset is the same time.
        let mut offset = bullet(&digest, "A02");
        let shifted = chrono::DateTime::from_timestamp(NOW + 600, 0)
            .unwrap()
            .with_timezone(&chrono::FixedOffset::east_opt(3_600).unwrap())
            .to_rfc3339();
        offset["due_utc"] = serde_json::json!(shifted);
        assert!(validate(&raw(&payload(vec![offset])), &digest, "m").is_ok());
        // One bad bullet withholds the good ones too.
        let mut wrong = bullet(&digest, "A03");
        wrong["isk"] = serde_json::json!(9);
        assert!(validate(
            &raw(&payload(vec![bullet(&digest, "A01"), wrong])),
            &digest,
            "m"
        )
        .is_err());
    }

    #[test]
    fn numbers_in_prose_reject_the_briefing() {
        let digest = digest();
        for prose in [
            "Buy now and net 12.4B ISK.",
            "Done in ２０ minutes.",
            "Worth a million ISK tonight.",
            "Two pilots are ready.",
            "It takes half an hour.",
            "Finish in TWENTY minutes.",
        ] {
            let mut bad = bullet(&digest, "A01");
            bad["rationale"] = serde_json::json!(prose);
            let reasons = validate(&raw(&payload(vec![bad])), &digest, "m").unwrap_err();
            assert_eq!(reasons.len(), 1, "{prose}");
            assert!(reasons[0].contains("the rationale"), "{prose}");
            let summary = serde_json::json!({
                "summary": prose,
                "bullets": [bullet(&digest, "A01")],
            })
            .to_string();
            let reasons = validate(&raw(&summary), &digest, "m").unwrap_err();
            assert!(reasons[0].starts_with("Summary "), "{prose}");
        }
        // Ordinary words that only look like counts stay legal.
        let mut fine = bullet(&digest, "A01");
        fine["rationale"] = serde_json::json!(
            "No one else can deliver it, and it frees one slot on behalf of the fit."
        );
        assert!(validate(&raw(&payload(vec![fine])), &digest, "m").is_ok());
        let mut long = bullet(&digest, "A01");
        long["rationale"] = serde_json::json!("a".repeat(MAX_RATIONALE_CHARS + 1));
        assert!(validate(&raw(&payload(vec![long])), &digest, "m").is_err());
    }

    #[test]
    fn repeats_floods_and_empty_answers_are_rejected() {
        let digest = digest();
        assert_eq!(
            reasons(&payload(vec![
                bullet(&digest, "A01"),
                bullet(&digest, "A01")
            ])),
            vec!["A01 (Industry job) is cited more than once.".to_string()]
        );
        assert_eq!(
            reasons(&payload(Vec::new())),
            vec!["The answer ranked no action from the digest.".to_string()]
        );
        let flood = payload(
            (0..MAX_BULLETS + 1)
                .map(|_| bullet(&digest, "A01"))
                .collect(),
        );
        let listed = reasons(&flood);
        assert!(listed[0].contains("more than"));
        assert!(listed.len() <= MAX_REASONS);
        // Every reason is bounded however many claims fail.
        let wrong: Vec<_> = (0..MAX_BULLETS)
            .map(|_| serde_json::json!({"action_key": "nope", "rationale": "x"}))
            .collect();
        assert!(reasons(&payload(wrong)).len() <= MAX_REASONS);
    }

    #[test]
    fn malformed_and_oversize_responses_are_typed_errors_without_model_text() {
        let digest = digest();
        for response in [
            "sorry, I cannot help with SECRET-ECHO".to_string(),
            envelope("not json SECRET-ECHO"),
            serde_json::json!({ "choices": [] }).to_string(),
        ] {
            let transport = CountingTransport::answering(response);
            let secrets = CountingSecrets::holding(None);
            let error =
                block_on(generate_briefing(&local(), &transport, &secrets, &digest)).unwrap_err();
            assert!(matches!(
                error,
                BriefingError::Provider(AiError::MalformedResponse(_))
            ));
            assert!(!error.to_string().contains("SECRET-ECHO"));
        }
        let huge = "x".repeat(MAX_RESPONSE_BYTES + 1);
        assert!(matches!(
            parse_briefing_response(&huge),
            Err(AiError::MalformedResponse(_))
        ));
    }

    #[test]
    fn byok_key_and_endpoint_stay_out_of_the_body_and_the_logs() {
        let digest = digest();
        let endpoint = "https://api.example.com/private-path/v1";
        let good = envelope(&payload(vec![bullet(&digest, "A01")]));
        let mut invented = bullet(&digest, "A01");
        invented["action_key"] = serde_json::json!("structure:1034567890123");
        let bad = envelope(&payload(vec![invented]));
        for response in [good, bad] {
            let transport = CountingTransport::answering(response);
            let secrets = CountingSecrets::holding(Some(KEY));
            let (outcome, logs) = with_logs(|| {
                block_on(generate_briefing(
                    &config(AiMode::Byok, endpoint),
                    &transport,
                    &secrets,
                    &digest,
                ))
            });
            assert_eq!(
                *transport.bearers.lock().unwrap(),
                vec![Some(KEY.to_string())],
                "the key travels only as the bearer value"
            );
            let bodies = transport.bodies.lock().unwrap().join("\n");
            assert!(bodies.contains("Caldari Frigate IV"));
            assert!(!bodies.contains(KEY));
            assert!(!bodies.contains("private-path"));
            assert!(logs.contains("[AI] session briefing requested"));
            for forbidden in [KEY, "private-path", "api.example.com", "1034567890123"] {
                assert!(!logs.contains(forbidden), "{forbidden} reached the logs");
            }
            // Names stay out of the logs as well: counts only.
            assert!(!logs.contains("Nova Lyra") && !logs.contains("Caldari Frigate"));
            if let Err(error) = outcome {
                assert!(!format!("{error:?} {error}").contains("1034567890123"));
            }
        }
    }

    #[test]
    fn transport_failure_message_loses_the_endpoint_url() {
        struct Failing;
        impl ChatTransport for Failing {
            async fn post_chat(&self, _: ChatRequest) -> Result<String, AiError> {
                Err(AiError::Transport(
                    "error sending request for url \
                     (https://api.example.com/private-path/v1/chat/completions?key=abc): refused"
                        .to_string(),
                ))
            }
        }
        let secrets = CountingSecrets::holding(None);
        let error =
            block_on(generate_briefing(&local(), &Failing, &secrets, &digest())).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("error sending request") && text.contains("refused"));
        for forbidden in ["private-path", "key=abc", "api.example.com", "https://"] {
            assert!(!text.contains(forbidden), "{forbidden} in {text}");
        }
        // A status line has no URL and is kept whole.
        assert_eq!(
            without_urls(AiError::Transport("endpoint answered HTTP 401".to_string())),
            AiError::Transport("endpoint answered HTTP 401".to_string())
        );
    }

    #[test]
    fn demo_briefing_is_offline_grounded_and_in_digest_order() {
        let digest = digest();
        let briefing = demo_briefing(&digest).unwrap();
        assert_eq!(briefing.model_id, DEMO_MODEL_ID);
        assert_eq!(briefing.digest_sha256, digest.sha256_hex());
        assert_eq!(
            briefing
                .bullets
                .iter()
                .map(|bullet| bullet.key.as_str())
                .collect::<Vec<_>>(),
            vec!["A01", "A02", "A03"]
        );
        let empty = SessionDigest::compile(20, NOW, Vec::new(), Vec::new());
        assert_eq!(demo_briefing(&empty), Err(BriefingError::NothingToBrief));
        // Every fixed rationale passes the same prose rule.
        for kind in [
            ActionKind::FuelReported,
            ActionKind::FuelModeled,
            ActionKind::IndustryJob,
            ActionKind::ExtractorExpiry,
            ActionKind::ColonyVisit,
            ActionKind::SkillFinish,
            ActionKind::QueueEnd,
            ActionKind::PrepareFit,
            ActionKind::EvidenceGap,
            ActionKind::SavedGoal,
        ] {
            assert_eq!(prose_fault(demo_rationale(kind), MAX_RATIONALE_CHARS), None);
        }
    }

    #[test]
    fn configured_needs_endpoint_model_and_a_key_only_for_byok() {
        assert!(briefing_configured(
            AiMode::Local,
            "http://localhost:1/v1",
            "m",
            false
        ));
        assert!(!briefing_configured(
            AiMode::Local,
            "http://localhost:1/v1",
            " ",
            false
        ));
        assert!(!briefing_configured(AiMode::Local, " ", "m", true));
        assert!(!briefing_configured(
            AiMode::Byok,
            "https://a.example/v1",
            "m",
            false
        ));
        assert!(briefing_configured(
            AiMode::Byok,
            "https://a.example/v1",
            "m",
            true
        ));
    }
}
