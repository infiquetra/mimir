//! Public regional orders for one explicit Industry refresh. A valid prefix
//! is useful for display, but only an unexpired book without an issue is complete.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::HeaderMap;
use tokio::sync::Mutex;
use tokio::time::{timeout_at, Instant};

use crate::config::{now_unix, EveConfig};
use crate::esi::{models::RegionalOrder, EsiClient};

pub const MAX_TYPES: usize = 32;
const MAX_PAGES: usize = 64; // across all types, including cache hits
const MAX_BYTES: usize = 512 * 1024;
const MAX_ORDERS: usize = 1_000;
const MAX_AGE_SECS: i64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookIssue {
    RateLimited,
    Unavailable,
    Invalid,
    Expired,
    Limit,
}

impl BookIssue {
    pub fn label(self) -> &'static str {
        match self {
            Self::RateLimited => "Market rate limit",
            Self::Unavailable => "Page unavailable",
            Self::Invalid => "Invalid market page",
            Self::Expired => "Expired quote",
            Self::Limit => "Refresh limit reached",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Book {
    pub orders: Vec<RegionalOrder>,
    pub observed_at: i64,
    pub expires_at: i64,
    pub pages: usize,
    pub expected: usize,
    pub issue: Option<BookIssue>,
}

#[derive(Clone)]
struct Page {
    orders: Vec<RegionalOrder>,
    observed_at: i64,
    expires_at: i64,
    expected: usize,
    modified: Option<i64>,
}

type Cache = BTreeMap<(i64, i64, usize), Page>;

#[derive(Clone)]
pub struct BasketClient {
    esi: Arc<EsiClient>,
    // Serialize walks across clones. A response's cooldown applies before
    // another request can start, even when the destination changes.
    cache: Arc<Mutex<Cache>>,
}

impl BasketClient {
    pub fn new() -> Option<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(10))
            .user_agent(EveConfig::USER_AGENT)
            .build()
            .ok()?;
        Some(Self::with_http(http, EveConfig::ESI_BASE_URL.to_owned()))
    }

    fn with_http(http: reqwest::Client, base: String) -> Self {
        Self {
            esi: Arc::new(EsiClient::with_http(http, base)),
            cache: Arc::default(),
        }
    }

    /// Only the first MAX_TYPES distinct entries are attempted. Callers must
    /// account for absent types as missing quotes, never zero-cost items.
    pub async fn fetch(&self, region_id: i64, types: &[i64]) -> BTreeMap<i64, Book> {
        let mut cache = self.cache.lock().await;
        let deadline = Instant::now() + Duration::from_millis(EveConfig::DEFAULT_TIMEOUT_MS);
        let mut budget = MAX_PAGES;
        let mut books = BTreeMap::new();
        let now = now_unix();
        cache.retain(|_, page| page.expires_at > now);
        for &item in types {
            if books.len() == MAX_TYPES {
                break;
            }
            if books.contains_key(&item) {
                continue;
            }
            let mut book = Book::default();
            let mut ids = HashSet::new();
            let mut modified = None;
            loop {
                if budget == 0 || book.pages == super::MARKET_MAX_PAGES as usize {
                    book.issue = Some(BookIssue::Limit);
                    break;
                }
                budget -= 1;
                let key = (region_id, item, book.pages + 1);
                let cached = cache.get(&key).filter(|p| p.expires_at > now_unix());
                let page = if let Some(page) = cached {
                    page.clone()
                } else {
                    if Instant::now() >= deadline {
                        book.issue = Some(BookIssue::Limit);
                        break;
                    }
                    match timeout_at(deadline, self.page(region_id, item, key.2))
                        .await
                        .unwrap_or(Err(BookIssue::Limit))
                    {
                        Ok(page) => page,
                        Err(issue) => {
                            book.issue = Some(issue);
                            break;
                        }
                    }
                };
                if (book.pages > 0 && (book.expected != page.expected || modified != page.modified))
                    || page.orders.iter().any(|row| !ids.insert(row.order_id))
                {
                    cache.remove(&key);
                    book.issue = Some(BookIssue::Invalid);
                    break;
                }
                if cached.is_none() {
                    if book.pages == 0 {
                        // Never attach an older tail to a newly fetched first page.
                        cache.retain(|&(r, t, _), _| (r, t) != (region_id, item));
                    }
                    if cache.len() == MAX_PAGES {
                        if let Some(oldest) = cache
                            .iter()
                            .min_by_key(|(_, p)| p.expires_at)
                            .map(|(k, _)| *k)
                        {
                            cache.remove(&oldest);
                        }
                    }
                    cache.insert(key, page.clone());
                }
                if book.pages == 0 {
                    book.expected = page.expected;
                    modified = page.modified;
                    book.observed_at = page.observed_at;
                    book.expires_at = page.expires_at;
                } else {
                    book.observed_at = book.observed_at.min(page.observed_at);
                    book.expires_at = book.expires_at.min(page.expires_at);
                }
                book.orders.extend(page.orders);
                book.pages += 1;
                if book.pages == book.expected {
                    break;
                }
            }
            books.insert(item, book);
        }
        let now = now_unix();
        for book in books.values_mut() {
            if book.pages > 0 && book.expires_at <= now {
                book.issue = Some(BookIssue::Expired);
            }
        }
        tracing::debug!(
            types = books.len(),
            incomplete = books.values().filter(|b| b.issue.is_some()).count(),
            "[INDUSTRY] basket market refresh finished"
        );
        books
    }

    // The general ESI page helper buffers the response before decoding.
    // Inspect headers and bound each chunk here, including chunked responses.
    async fn page(&self, region: i64, item: i64, number: usize) -> Result<Page, BookIssue> {
        if region <= 0 || item <= 0 || region > i64::from(i32::MAX) || item > i64::from(i32::MAX) {
            return Err(BookIssue::Invalid);
        }
        if self.esi.is_near_error_limit() {
            return Err(BookIssue::RateLimited);
        }
        let url = self.esi.build_url(&format!(
            "/markets/{region}/orders/?type_id={item}&order_type=all&page={number}"
        ));
        let mut response = self
            .esi
            .http()
            .get(url)
            .header("X-Compatibility-Date", EveConfig::esi_compatibility_date())
            .header("User-Agent", EveConfig::USER_AGENT)
            .send()
            .await
            .map_err(|_| BookIssue::Unavailable)?;
        let headers = response.headers();
        let now = now_unix();
        let status = response.status().as_u16();
        let limited = matches!(status, 420 | 429);
        let retry = header(headers, "retry-after");
        let low = number_header(headers, "x-esi-error-limit-remain")
            .is_some_and(|n| n <= EveConfig::ERROR_LIMIT_WARN_REMAIN)
            || number_header(headers, "x-ratelimit-remaining") == Some(0);
        if limited || low || retry.is_some() {
            let after = retry.and_then(|s| {
                s.parse()
                    .ok()
                    .or_else(|| u32::try_from(http_date(s)?.saturating_sub(now)).ok())
            });
            let reset = number_header(headers, "x-esi-error-limit-reset");
            self.esi
                .update_error_limit(0, after.into_iter().chain(reset).max().unwrap_or(60).max(1));
        }
        if status != 200 {
            return Err(if limited || retry.is_some() {
                BookIssue::RateLimited
            } else {
                BookIssue::Unavailable
            });
        }
        if !header(headers, "content-type").is_some_and(|s| {
            s.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        }) {
            return Err(BookIssue::Invalid);
        }
        let expected = number_header(headers, "x-pages")
            .filter(|&n| n as usize >= number)
            .ok_or(BookIssue::Invalid)? as usize;
        let (observed_at, mut expires_at) = freshness(headers, now)?;
        let modified = header(headers, "last-modified")
            .map(|s| http_date(s).ok_or(BookIssue::Invalid))
            .transpose()?;
        let observed_at = observed_at.min(modified.unwrap_or(observed_at));
        expires_at = expires_at.min(observed_at.saturating_add(MAX_AGE_SECS));
        if response
            .content_length()
            .is_some_and(|bytes| bytes > MAX_BYTES as u64)
        {
            return Err(BookIssue::Limit);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| BookIssue::Unavailable)? {
            if chunk.len() > MAX_BYTES - body.len() {
                return Err(BookIssue::Limit);
            }
            body.extend_from_slice(&chunk);
        }
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&body).map_err(|_| BookIssue::Invalid)?;
        if rows.len() > MAX_ORDERS {
            return Err(BookIssue::Limit);
        }
        if rows.is_empty() && expected > 1 {
            return Err(BookIssue::Invalid);
        }
        let mut orders = Vec::with_capacity(rows.len());
        for row in rows {
            // The general model defaults a missing side to sell. Never price
            // an ambiguous row as executable supply.
            if !row["is_buy_order"].is_boolean() {
                return Err(BookIssue::Invalid);
            }
            let order: RegionalOrder =
                serde_json::from_value(row).map_err(|_| BookIssue::Invalid)?;
            if order.type_id != item
                || order.order_id <= 0
                || order.location_id <= 0
                || order.system_id <= 0
                || !order.price.is_finite()
                || order.price > 1e18
                || order.volume_total > i64::from(i32::MAX)
                || order.price <= 0.0
                || order.volume_remain <= 0
                || order.volume_total < order.volume_remain
                || order.min_volume <= 0
                || order.min_volume > order.volume_total
                || order.duration <= 0
                || !matches!(
                    order.range.as_str(),
                    "station"
                        | "solarsystem"
                        | "region"
                        | "1"
                        | "2"
                        | "3"
                        | "4"
                        | "5"
                        | "10"
                        | "20"
                        | "30"
                        | "40"
                )
            {
                return Err(BookIssue::Invalid);
            }
            let issued = chrono::DateTime::parse_from_rfc3339(&order.issued)
                .map_err(|_| BookIssue::Invalid)?
                .timestamp();
            if issued > now + MAX_AGE_SECS {
                return Err(BookIssue::Invalid);
            }
            let ends = order
                .duration
                .checked_mul(86_400)
                .and_then(|d| issued.checked_add(d))
                .ok_or(BookIssue::Invalid)?;
            expires_at = expires_at.min(ends);
            orders.push(order);
        }
        if expires_at <= now_unix() {
            return Err(BookIssue::Expired);
        }
        Ok(Page {
            orders,
            observed_at,
            expires_at,
            expected,
            modified,
        })
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    Some(headers.get(name)?.to_str().ok()?.trim())
}

fn number_header(headers: &HeaderMap, name: &str) -> Option<u32> {
    header(headers, name)?.parse().ok()
}

fn http_date(value: &str) -> Option<i64> {
    Some(
        chrono::DateTime::parse_from_rfc2822(value)
            .ok()?
            .timestamp(),
    )
}

fn freshness(headers: &HeaderMap, now: i64) -> Result<(i64, i64), BookIssue> {
    let age = header(headers, "age")
        .unwrap_or("0")
        .parse::<u32>()
        .map_err(|_| BookIssue::Invalid)?;
    let mut observed = now - i64::from(age);
    if let Some(date) = header(headers, "date") {
        observed = observed.min(http_date(date).ok_or(BookIssue::Invalid)?);
    }
    let mut until = header(headers, "expires")
        .map(|s| http_date(s).ok_or(BookIssue::Invalid))
        .transpose()?;
    for control in headers.get_all("cache-control") {
        for directive in control.to_str().map_err(|_| BookIssue::Invalid)?.split(',') {
            let directive = directive.trim().to_ascii_lowercase();
            if matches!(directive.as_str(), "no-cache" | "no-store") {
                return Err(BookIssue::Expired);
            }
            if let Some(value) = directive.strip_prefix("max-age=") {
                let age = value
                    .trim_matches('"')
                    .parse::<u32>()
                    .map_err(|_| BookIssue::Invalid)?;
                let date = observed + i64::from(age);
                until = Some(until.unwrap_or(date).min(date));
            }
        }
    }
    let expiry = until
        .ok_or(BookIssue::Invalid)?
        .min(observed + MAX_AGE_SECS);
    if expiry <= now {
        return Err(BookIssue::Expired);
    }
    Ok((observed, expiry))
}

#[cfg(test)]
mod tests;
