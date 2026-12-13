//! Decision inputs. Only a complete, consistent read carries rows. On
//! failure the caller can still report progress and retain its last snapshot.

use super::{
    AssetItem, CharacterSkills, EsiClient, IndustryJob, RegionalOrder, MARKET_MAX_PAGES,
    UNBOUNDED_PAGE_CAP,
};
use crate::auth::token_store::AccessToken;
use crate::error::{AppError, AppResult, EsiError};
use serde::de::DeserializeOwned;
use std::collections::HashSet;

pub struct Read<T> {
    pub result: AppResult<T>,
    pub pages: u32,
    pub expected: Option<u32>,
    /// Earliest known validity limit, only when every page has an expiry.
    pub expires_at: Option<i64>,
    /// First page's validator. The client revalidates each page separately.
    pub etag: Option<String>,
}

impl<T> Read<T> {
    fn failed(error: AppError, pages: u32, expected: Option<u32>) -> Self {
        tracing::debug!(pages, ?expected, "[ESI] decision source incomplete");
        // Neither a server-supplied error string nor a local token-store
        // diagnostic belongs in a persisted result or a pilot's status.
        let error = match error {
            AppError::Esi(EsiError::StatusMessage(code, _)) => EsiError::Status(code),
            AppError::Esi(EsiError::NotFound(_)) => EsiError::Status(404),
            AppError::Esi(EsiError::NoTokens(_)) => EsiError::Unauthorized,
            AppError::Esi(error) => error,
            _ => EsiError::Message("source unavailable".into()),
        };
        Self {
            result: Err(error.into()),
            pages,
            expected,
            expires_at: None,
            etag: None,
        }
    }
}

pub async fn skills(client: &EsiClient, id: i64) -> Read<CharacterSkills> {
    single(client, id, &format!("/characters/{id}/skills/")).await
}

pub async fn jobs(client: &EsiClient, id: i64) -> Read<Vec<IndustryJob>> {
    single(
        client,
        id,
        &format!("/characters/{id}/industry/jobs/?include_completed=true"),
    )
    .await
}

async fn single<T: DeserializeOwned>(client: &EsiClient, id: i64, path: &str) -> Read<T> {
    match client.auth_get_page(path, id, None).await {
        Ok((value, meta)) => {
            tracing::debug!("[ESI] decision source read");
            Read {
                result: Ok(value),
                pages: 1,
                expected: Some(1),
                expires_at: meta.expires_at,
                etag: meta.etag,
            }
        }
        Err(error) => Read::failed(error, 0, Some(1)),
    }
}

pub async fn assets(client: &EsiClient, id: i64) -> Read<Vec<AssetItem>> {
    let token = match client.valid_access_token(id).await {
        Ok(token) => token,
        Err(error) => return Read::failed(error, 0, None),
    };
    paged(
        client,
        &format!("/characters/{id}/assets/"),
        Some(&token),
        UNBOUNDED_PAGE_CAP,
        |item: &AssetItem| item.item_id,
    )
    .await
}

pub async fn orders(client: &EsiClient, region: i64, type_id: i64) -> Read<Vec<RegionalOrder>> {
    let path = format!("/markets/{region}/orders/?type_id={type_id}&order_type=all");
    paged(
        client,
        &path,
        None,
        MARKET_MAX_PAGES,
        |order: &RegionalOrder| order.order_id,
    )
    .await
}

async fn paged<T: DeserializeOwned>(
    client: &EsiClient,
    path: &str,
    token: Option<&AccessToken>,
    cap: u32,
    identity: impl Fn(&T) -> i64,
) -> Read<Vec<T>> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut expected = None;
    let mut modified = None;
    let mut expires_at = None;
    let mut etag = None;
    for page in 1..=cap {
        let (items, meta) = match client.get_page::<Vec<T>>(path, token, Some(page)).await {
            Ok(response) => response,
            Err(error) => return Read::failed(error, page - 1, expected),
        };
        if page == 1 {
            expected = meta.pages;
            modified = meta.last_modified.clone();
            etag = meta.etag;
            expires_at = meta.expires_at;
        } else {
            expires_at = expires_at.zip(meta.expires_at).map(|(a, b)| a.min(b));
        }
        // Last-Modified identifies a snapshot across pages. ETags identify
        // individual pages and can legitimately differ within that snapshot.
        let empty = items.is_empty();
        if meta.pages != expected
            || meta.last_modified != modified
            || expected == Some(0)
            || (empty && expected.is_some_and(|total| total > 1))
            || items.iter().any(|item| !seen.insert(identity(item)))
        {
            let error = EsiError::Message("inconsistent pages".into());
            return Read::failed(error.into(), page - 1, expected);
        }
        rows.extend(items);
        tracing::debug!(page, ?expected, "[ESI] decision source page checked");
        if expected == Some(page) || empty {
            return Read {
                result: Ok(rows),
                pages: page,
                expected,
                expires_at,
                etag,
            };
        }
    }
    Read::failed(
        EsiError::Message("page limit reached".into()).into(),
        cap,
        expected,
    )
}

#[cfg(test)]
pub(crate) mod tests;
