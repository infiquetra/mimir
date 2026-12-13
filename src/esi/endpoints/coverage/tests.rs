use super::*;
use crate::auth::token_store::{AccessToken, RefreshToken, StoredTokens, TokenStore};
use crate::error::{AppError, EsiError};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

type Reply<'a> = (u16, &'static str, &'a str);
const EMPTY: Reply<'static> = (200, "X-Pages: 1\r\n", "[]");
const FIRST: Reply<'static> = (
    200,
    "X-Pages: 2\r\nETag: \"one\"\r\nLast-Modified: Thu, 01 Jan 1970 00:00:00 GMT\r\nExpires: Thu, 01 Jan 1970 00:01:00 GMT\r\n",
    r#"[{"item_id":1}]"#,
);
const LAST: Reply<'static> = (
    200,
    "X-Pages: 2\r\nETag: \"two\"\r\nLast-Modified: Thu, 01 Jan 1970 00:00:00 GMT\r\nExpires: Thu, 01 Jan 1970 00:00:50 GMT\r\n",
    r#"[{"item_id":2}]"#,
);

pub(crate) async fn server(
    replies: Vec<Reply<'_>>,
) -> (
    EsiClient,
    tempfile::TempDir,
    tokio::task::JoinHandle<Vec<String>>,
) {
    let replies: Vec<_> = replies
        .into_iter()
        .map(|(status, headers, body)| (status, headers, body.to_owned()))
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = tokio::spawn(async move {
        let mut requests = vec![];
        for (status, headers, body) in replies {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            let mut request = String::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                if line.starts_with("GET ") || line.to_lowercase().starts_with("if-none-match:") {
                    request.push_str(&line.to_lowercase());
                }
            }
            requests.push(request);
            let response = format!("HTTP/1.1 {status} Test\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(TokenStore::file_only(dir.path().join("tokens.json")));
    for character_id in 1..=3 {
        store
            .save(&StoredTokens {
                character_id,
                access: AccessToken(format!("fixture-{character_id}")),
                refresh: RefreshToken("unused".into()),
                expires_at_unix: i64::MAX,
            })
            .unwrap();
    }
    let client = EsiClient::with_http(reqwest::Client::new(), base).with_token_store(store);
    (client, dir, requests)
}

#[tokio::test]
async fn decision_coverage_three_pilots_empty_partial_denied_throttle_and_recovery() {
    let (client, _dir, requests) = server(vec![
        EMPTY,
        FIRST,
        LAST,
        EMPTY,
        EMPTY,
        FIRST,
        (500, "", r#"{"error":"private-value"}"#),
        (403, "", ""),
        (429, "Retry-After: 32\r\n", ""),
        EMPTY,
        FIRST,
        LAST,
        EMPTY,
    ])
    .await;
    for id in 1..=3 {
        let before = assets(&client, id).await;
        assert_eq!(before.result.unwrap().len(), if id == 2 { 2 } else { 0 });
    }
    assert!(assets(&client, 1).await.result.unwrap().is_empty());
    let partial = assets(&client, 2).await;
    assert_eq!((partial.pages, partial.expected), (1, Some(2)));
    assert!(matches!(
        partial.result,
        Err(AppError::Esi(EsiError::Status(500)))
    ));
    assert!(matches!(
        assets(&client, 3).await.result,
        Err(AppError::Esi(EsiError::Reauthorize))
    ));
    assert!(matches!(
        assets(&client, 2).await.result,
        Err(AppError::Esi(EsiError::RateLimited { reset_secs: 32 }))
    ));
    for id in 1..=3 {
        let after = assets(&client, id).await;
        assert_eq!(after.result.unwrap().len(), if id == 2 { 2 } else { 0 });
    }
    let requests = requests.await.unwrap();
    assert_eq!(requests.len(), 13);
    assert!(requests[6].contains("page=2"));
    assert!(requests[7].contains("/characters/3/assets/"));
}

#[tokio::test]
async fn decision_coverage_conditional_replay_restores_each_page_and_renews_expiry() {
    let unchanged = (304, "Expires: Thu, 01 Jan 1970 00:02:00 GMT\r\n", "");
    let (client, _dir, requests) = server(vec![FIRST, LAST, unchanged, unchanged]).await;
    let before = assets(&client, 1).await;
    assert_eq!(before.expires_at, Some(50));
    assert_eq!(before.etag.as_deref(), Some("\"one\""));
    let after = assets(&client, 1).await;
    assert_eq!(after.expires_at, Some(120));
    assert_eq!(after.etag, before.etag);
    assert_eq!((after.pages, after.expected), (2, Some(2)));
    assert_eq!(after.result.unwrap()[1].item_id, 2);
    let requests = requests.await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].contains("if-none-match: \"one\""));
    assert!(requests[3].contains("if-none-match: \"two\""));
}

#[tokio::test]
async fn decision_coverage_rejects_mixed_pages() {
    for last in [
        (200, "X-Pages: 3\r\n", LAST.2),
        (
            200,
            "X-Pages: 2\r\nLast-Modified: Thu, 01 Jan 1970 00:00:01 GMT\r\n",
            LAST.2,
        ),
        FIRST,
        (200, LAST.1, "[]"),
    ] {
        let (client, _dir, _) = server(vec![FIRST, last]).await;
        let read = assets(&client, 1).await;
        assert!(read.result.is_err());
        assert_eq!((read.pages, read.expected), (1, Some(2)));
    }
}

#[tokio::test]
async fn decision_coverage_missing_page_headers_require_an_empty_terminator() {
    let (client, _dir, requests) = server(vec![
        (200, "", FIRST.2),
        (200, "", "[]"),
        (200, "X-Pages: invalid\r\n", "[]"),
        (503, "Retry-After: 19\r\n", ""),
        (401, "", ""),
    ])
    .await;
    let complete = assets(&client, 1).await;
    assert_eq!((complete.pages, complete.expected), (2, None));
    assert_eq!(complete.result.unwrap().len(), 1);
    assert!(assets(&client, 1).await.result.is_err());
    assert!(matches!(
        jobs(&client, 2).await.result,
        Err(AppError::Esi(EsiError::RateLimited { reset_secs: 19 }))
    ));
    assert!(matches!(
        skills(&client, 3).await.result,
        Err(AppError::Esi(EsiError::Unauthorized))
    ));
    assert_eq!(requests.await.unwrap().len(), 5);
}

#[tokio::test]
async fn decision_coverage_single_reads_and_public_order_cap() {
    let mut replies = vec![(200, "", r#"{"skills":[],"total_sp":0}"#), EMPTY];
    let bodies: Vec<_> = (1..=10)
        .map(|id| format!("[{{\"type_id\":34,\"order_id\":{id}}}]"))
        .collect();
    replies.extend(
        bodies
            .iter()
            .map(|body| (200, "X-Pages: 11\r\n", body.as_str())),
    );
    let (client, _dir, requests) = server(replies).await;
    let read = skills(&client, 1).await;
    assert_eq!((read.pages, read.expected), (1, Some(1)));
    assert!(read.result.unwrap().skills.is_empty());
    assert!(jobs(&client, 1).await.result.unwrap().is_empty());
    let read = orders(&client, 7, 34).await;
    assert!(read.result.is_err());
    assert_eq!((read.pages, read.expected), (10, Some(11)));
    let requests = requests.await.unwrap();
    assert_eq!(requests.len(), 12);
    assert!(!requests[0].contains("page="));
    assert!(requests[1].contains("include_completed=true"));
    assert!(requests[2..]
        .iter()
        .all(|r| r.contains("type_id=34") && r.contains("order_type=all")));
}
