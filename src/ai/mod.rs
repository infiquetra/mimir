//! Solver-grounded hybrid AI provider (#641, ADR-012).
//!
//! One explicit-CTA client for OpenAI-compatible chat
//! endpoints: a Home Lab / local endpoint by default, or a
//! bring-your-own-key (BYOK) endpoint whose key lives only
//! in the OS keyring. Nothing in this module runs on log
//! scan, encounter-list open, or view render — the single
//! network path is `provider::generate_coaching`, called
//! only from the shell drain of the view's explicit
//! Generate action. Candidate fits in a response are
//! validated through the deterministic fitting parsers
//! and resource/slot rules before anything renders them
//! as usable. Logs with `[AI]`; key values are never
//! logged (presence booleans only).

pub mod provider;
pub mod session_briefing;

pub use provider::{
    build_request_body, byok_key_found, generate_coaching, parse_coaching_response,
    provider_status_text, validate_candidates, validate_endpoint_url, AiConfig, AiError, AiMode,
    CandidateRejection, ChatRequest, ChatTransport, CoachingOutcome, CoachingRequest, KeyStatus,
    KeyringSecretStore, MemorySecretStore, RawCandidate, ReqwestTransport, SecretStore,
    ValidatedCandidate, AI_KEYRING_SERVICE, DEFAULT_LOCAL_BASE_URL,
};
