//! Anonymous EvE-Scout public signatures, API 2.1.55, checked 2026-12-13 UTC.
//! The Public Endpoints section of <https://api.eve-scout.com/ui/openapi.yaml>
//! permits third-party EVE tools. The endpoint and row contracts are
//! <https://api.eve-scout.com/ui/paths/public/signatures.yaml> and
//! <https://api.eve-scout.com/ui/schemas/signature_representation.yaml>.
//! `public_signatures.json` is a minimized fixture based on that day's GET.
//! It omits contributor data and substitutes deterministic signatures, system
//! pairs, dates and keys. Live keys were decimal strings, the schema says int64.

use super::{EveScoutConnection, EveScoutSnapshot, MaxShipSize, THERA_SYSTEM_ID, TURNUR_SYSTEM_ID};
use chrono::{DateTime, Utc};
use reqwest::{header, redirect, Client, StatusCode, Url};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const ENDPOINT: &str = "https://api.eve-scout.com/v2/public/signatures";
const MAX_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedError {
    Unavailable,
    Permission,
    Unsupported,
    Throttled(u64),
}

/// The only production destination. No caller-supplied headers, credentials,
/// route endpoints or account context enter this request.
pub async fn fetch() -> Result<EveScoutSnapshot, FeedError> {
    let url = Url::parse(ENDPOINT).map_err(|_| FeedError::Permission)?;
    request(url, None).await
}

#[cfg(test)]
pub(crate) async fn fetch_test(url: &str, now: i64) -> Result<EveScoutSnapshot, FeedError> {
    let url = Url::parse(url).map_err(|_| FeedError::Permission)?;
    if url.scheme() != "http"
        || !matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
            && !matches!(url.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(FeedError::Permission);
    }
    request(url, Some(now)).await
}

async fn request(url: Url, test_time: Option<i64>) -> Result<EveScoutSnapshot, FeedError> {
    let builder = Client::builder();
    #[cfg(test)]
    let builder = if test_time.is_some() {
        builder.local_address(std::net::IpAddr::V4(
            crate::exploration::feed_fixture::CLIENT,
        ))
    } else {
        builder
    };
    let client = builder
        .no_proxy()
        .https_only(test_time.is_none())
        .redirect(redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| FeedError::Unavailable)?;
    tracing::debug!("[EXPLORE] Requesting public EvE-Scout signatures");
    let mut response = client
        .get(url)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| FeedError::Unavailable)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::TOO_MANY_REQUESTS => {
            let delay = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .unwrap_or(300);
            return Err(FeedError::Throttled(delay));
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(FeedError::Permission),
        status if status.is_redirection() => return Err(FeedError::Permission),
        status if status.is_server_error() => return Err(FeedError::Unavailable),
        _ => return Err(FeedError::Unsupported),
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_BYTES as u64)
    {
        return Err(FeedError::Unsupported);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FeedError::Unavailable)? {
        if chunk.len() > MAX_BYTES - body.len() {
            return Err(FeedError::Unsupported);
        }
        body.extend_from_slice(&chunk);
    }
    parse_live(&body, test_time.unwrap_or_else(|| Utc::now().timestamp()))
}

#[derive(Deserialize, PartialEq)]
struct Signature {
    id: serde_json::Value,
    signature_type: String,
    created_at: DateTime<Utc>,
    completed: bool,
    completed_at: Option<DateTime<Utc>>,
    expires_at: DateTime<Utc>,
    out_system_id: i64,
    out_signature: String,
    in_system_id: Option<i32>,
    in_signature: Option<String>,
    wh_type: Option<String>,
    wh_exits_outward: Option<bool>,
    max_ship_size: Option<String>,
}

fn valid_signature(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7
        && bytes[3] == b'-'
        && bytes[..3].iter().all(u8::is_ascii_uppercase)
        && bytes[4..].iter().all(u8::is_ascii_digit)
}

/// Only a complete, unambiguous response can replace a snapshot. The empty
/// array is the provider's explicit signal that all connections disappeared.
pub(crate) fn parse_live(json: &[u8], fetched_at: i64) -> Result<EveScoutSnapshot, FeedError> {
    use FeedError::Unsupported;
    let rows: Vec<Signature> = serde_json::from_slice(json).map_err(|_| Unsupported)?;
    let mut records = HashMap::new();
    let mut endpoints = HashSet::new();
    let mut connections = Vec::new();
    for row in &rows {
        let id = row
            .id
            .as_i64()
            .or_else(|| {
                row.id
                    .as_str()
                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))?
                    .parse()
                    .ok()
            })
            .filter(|id| *id > 0)
            .ok_or(Unsupported)?;
        if let Some(previous) = records.insert(id, row) {
            if previous != row {
                return Err(Unsupported);
            }
            continue;
        }
        if !matches!(row.out_system_id, THERA_SYSTEM_ID | TURNUR_SYSTEM_ID)
            || !valid_signature(&row.out_signature)
            || !endpoints.insert((row.out_system_id, &row.out_signature))
        {
            return Err(Unsupported);
        }
        match row.signature_type.as_str() {
            "combat" | "data" | "gas" | "ore" | "relic" | "unknown" => continue,
            "wormhole" if !row.completed => continue,
            "wormhole" => {}
            _ => return Err(Unsupported),
        }
        // A later edit (updated_at) need not involve a new scan. Even when
        // completed_at is omitted, retain the original report's age.
        let reported = row.completed_at.unwrap_or(row.created_at);
        if reported < row.created_at
            || reported.timestamp() <= 0
            || reported.timestamp() > fetched_at
            || row.expires_at <= reported
        {
            return Err(Unsupported);
        }
        if row.expires_at.timestamp() <= fetched_at {
            continue;
        }
        let far = i64::from(row.in_system_id.ok_or(Unsupported)?);
        let signature = row.in_signature.as_ref().ok_or(Unsupported)?;
        let code = row.wh_type.as_deref().ok_or(Unsupported)?;
        if far <= 0
            || far == row.out_system_id
            || !valid_signature(signature)
            || !endpoints.insert((far, signature))
            || code.len() != 4
            || code == "K162"
            || !code.as_bytes()[0].is_ascii_uppercase()
            || !code.as_bytes()[1..].iter().all(u8::is_ascii_digit)
            || row.wh_exits_outward.is_none()
        {
            return Err(Unsupported);
        }
        let max_ship_size = match row.max_ship_size.as_deref() {
            None => None,
            Some(size @ ("small" | "medium" | "large" | "xlarge" | "capital" | "unknown")) => {
                Some(MaxShipSize::from_feed(size))
            }
            _ => return Err(Unsupported),
        };
        connections.push(EveScoutConnection {
            record_key: format!("evescout:{id}"),
            reported_at: reported.timestamp(),
            hub_system_id: row.out_system_id,
            far_system_id: far,
            hub_signature: Some(row.out_signature.clone()),
            far_signature: Some(signature.clone()),
            wh_type: row.wh_type.clone(),
            wh_exits_outward: row.wh_exits_outward,
            expires_at: Some(row.expires_at.timestamp()),
            max_ship_size,
        });
    }
    tracing::debug!(
        count = connections.len(),
        "[EXPLORE] Parsed EvE-Scout connections"
    );
    Ok(EveScoutSnapshot {
        connections,
        fetched_at,
    })
}

#[cfg(test)]
mod tests;
