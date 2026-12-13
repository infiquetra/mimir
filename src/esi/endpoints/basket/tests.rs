use super::*;
use std::sync::Mutex as Capture;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn response(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Mock\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn page(pages: usize, body: &str, extra: &str) -> String {
    response(200, &format!("Content-Type: application/json; charset=utf-8\r\nX-Pages: {pages}\r\nCache-Control: public, max-age=120\r\n{extra}"), body)
}

fn order(type_id: i64, id: i64) -> String {
    let issued = chrono::Utc::now().to_rfc3339();
    format!(
        r#"[{{"order_id":{id},"type_id":{type_id},"location_id":500,"system_id":600,
        "price":10.0,"volume_remain":2,"volume_total":3,"min_volume":1,"is_buy_order":false,
        "issued":"{issued}","duration":90,"range":"station"}}]"#
    )
}

async fn mock(replies: Vec<String>) -> (BasketClient, Arc<Capture<Vec<String>>>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let calls = Arc::new(Capture::new(Vec::new()));
    let capture = calls.clone();
    tokio::spawn(async move {
        let mut responses = replies.into_iter();
        while let Ok((socket, _)) = server.accept().await {
            let mut reader = BufReader::new(socket);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                if reader.read_line(&mut request).await.unwrap() == 0 {
                    break;
                }
            }
            capture.lock().unwrap().push(request);
            let reply = responses.next().unwrap_or_else(|| response(500, "", ""));
            let _ = reader.get_mut().write_all(reply.as_bytes()).await;
        }
    });
    (
        BasketClient::with_http(reqwest::Client::builder().no_proxy().build().unwrap(), base),
        calls,
    )
}

#[tokio::test]
async fn plan_quote_basket_three_types_share_components_and_valid_pages() {
    let mut replies = Vec::new();
    for item in [1, 2, 3] {
        replies.push(page(2, &order(item, item * 10), ""));
        replies.push(page(2, &order(item, item * 10 + 1), ""));
    }
    replies.push(page(1, &order(1, 30), ""));
    let (client, calls) = mock(replies).await;
    let books = client.fetch(10, &[1, 2, 1, 3, 2]).await;
    assert_eq!(books.len(), 3);
    for book in books.values() {
        assert_eq!(book.issue, None);
        assert_eq!((book.pages, book.expected, book.orders.len()), (2, 2, 2));
        assert!(book.observed_at > 0 && book.expires_at > book.observed_at);
    }
    assert_eq!(client.clone().fetch(10, &[3, 2, 1]).await, books);
    assert_eq!(client.fetch(11, &[1]).await[&1].pages, 1);
    let requests = calls.lock().unwrap();
    assert_eq!(requests.len(), 7);
    for (index, request) in requests.iter().enumerate().take(6) {
        assert!(request.starts_with("GET /markets/10/orders/?"));
        assert!(request.contains(&format!("type_id={}", index / 2 + 1)));
        assert!(request.contains(&format!("page={}", index % 2 + 1)));
        assert!(request.contains("order_type=all"));
        assert!(request.to_lowercase().contains(&format!(
            "x-compatibility-date: {}",
            EveConfig::esi_compatibility_date()
        )));
        assert!(!request.to_lowercase().contains("authorization"));
    }
}

#[tokio::test]
async fn plan_quote_basket_retries_only_missing_page_and_respects_cooldown_across_regions() {
    let (client, calls) = mock(vec![
        page(2, &order(1, 10), ""),
        response(500, "", ""),
        page(2, &order(1, 11), ""),
        response(429, "Retry-After: 120\r\n", ""),
    ])
    .await;
    let books = client.fetch(10, &[1]).await;
    assert_eq!(
        (books[&1].pages, books[&1].expected, books[&1].orders.len()),
        (1, 2, 1)
    );
    assert_eq!(books[&1].issue, Some(BookIssue::Unavailable));
    let retry = client.fetch(10, &[1, 2, 3]).await;
    assert_eq!(retry[&1].issue, None);
    assert_eq!(retry[&1].orders.len(), 2);
    for item in [2, 3] {
        assert_eq!(retry[&item].issue, Some(BookIssue::RateLimited));
    }
    assert_eq!(
        client.clone().fetch(11, &[1]).await[&1].issue,
        Some(BookIssue::RateLimited)
    );
    assert_eq!(client.fetch(10, &[1]).await[&1], retry[&1]);
    assert_eq!(calls.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn plan_quote_basket_stops_on_exhausted_rate_window_even_on_success() {
    let (client, calls) = mock(vec![page(1, &order(1, 10), "X-Ratelimit-Remaining: 0\r\n")]).await;
    let books = client.fetch(10, &[1, 2]).await;
    assert_eq!(books[&1].issue, None);
    assert_eq!(books[&2].issue, Some(BookIssue::RateLimited));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn plan_quote_basket_success_can_exhaust_server_error_budget() {
    let (client, calls) = mock(vec![page(
        2,
        &order(1, 10),
        "X-ESI-Error-Limit-Remain: 20\r\nX-ESI-Error-Limit-Reset: 45\r\n",
    )])
    .await;
    let books = client.fetch(10, &[1, 2]).await;
    assert_eq!(books[&1].pages, 1);
    assert_eq!(books[&1].issue, Some(BookIssue::RateLimited));
    assert_eq!(books[&2].issue, Some(BookIssue::RateLimited));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn plan_quote_basket_rejects_expired_overlarge_and_unsafe_pages() {
    let (client, calls) = mock(vec![
        page(
            1,
            &order(1, 10),
            "Expires: Thu, 01 Jan 1970 00:00:00 GMT\r\n",
        ),
        page(1, &" ".repeat(MAX_BYTES + 1), ""),
        page(1, &order(42, 10), ""),
        page(1, &order(4, 10).replace("\"is_buy_order\":false,", ""), ""),
        page(
            1,
            &order(5, 10).replace("\"price\":10.0", "\"price\":-1"),
            "",
        ),
        response(
            200,
            "Content-Type: text/html\r\nX-Pages: 1\r\nCache-Control: max-age=60\r\n",
            "[]",
        ),
        page(0, "[]", ""),
        page(1, "[]", "Age: 120\r\n"),
        page(1, &order(1, 11), ""),
    ])
    .await;
    let books = client.fetch(10, &[1, 2, 3, 4, 5, 6, 7, 8]).await;
    assert_eq!(books[&1].issue, Some(BookIssue::Expired));
    assert_eq!(books[&2].issue, Some(BookIssue::Limit));
    for item in 3..=7 {
        assert_eq!(books[&item].issue, Some(BookIssue::Invalid));
    }
    assert_eq!(books[&8].issue, Some(BookIssue::Expired));
    assert!(books.values().all(|b| b.orders.is_empty()));
    assert_eq!(client.fetch(10, &[1]).await[&1].issue, None);
    assert_eq!(calls.lock().unwrap().len(), 9);
}

#[tokio::test]
async fn plan_quote_basket_never_double_counts_or_trusts_a_changed_page_count() {
    let (client, _) = mock(vec![
        page(2, &order(1, 10), ""),
        page(2, &order(1, 10), ""),
        page(2, &order(2, 20), ""),
        page(3, &order(2, 21), ""),
    ])
    .await;
    for book in client.fetch(10, &[1, 2]).await.values() {
        assert_eq!(book.issue, Some(BookIssue::Invalid));
        assert_eq!(book.orders.len(), 1);
    }
}

#[tokio::test]
async fn plan_quote_basket_caps_queries_even_when_every_order_book_is_truncated() {
    let cap = super::super::MARKET_MAX_PAGES as usize;
    let replies = (0..MAX_PAGES)
        .map(|n| page(cap + 1, &order((n / cap + 1) as i64, n as i64 + 1), ""))
        .collect();
    let (client, calls) = mock(replies).await;
    let types: Vec<_> = (1..=MAX_TYPES as i64 + 1).collect();
    let books = client.fetch(10, &types).await;
    assert_eq!(books.len(), MAX_TYPES);
    assert_eq!(books[&1].pages, cap);
    assert!(books.values().all(|b| b.issue == Some(BookIssue::Limit)));
    assert_eq!(calls.lock().unwrap().len(), MAX_PAGES);
}

#[tokio::test]
async fn plan_quote_basket_obeys_retry_date_and_drops_expired_cache_entries() {
    let retry = (chrono::Utc::now() + chrono::Duration::seconds(120)).to_rfc2822();
    let (client, calls) = mock(vec![
        page(1, &order(1, 10), ""),
        response(503, &format!("Retry-After: {retry}\r\n"), ""),
    ])
    .await;
    assert_eq!(client.fetch(10, &[1]).await[&1].issue, None);
    client
        .cache
        .lock()
        .await
        .get_mut(&(10, 1, 1))
        .unwrap()
        .expires_at = now_unix();
    let books = client.fetch(10, &[1, 2]).await;
    assert!(books
        .values()
        .all(|b| b.issue == Some(BookIssue::RateLimited) && b.orders.is_empty()));
    assert!(client.esi.error_limit_reset_secs() > 60);
    assert_eq!(calls.lock().unwrap().len(), 2);
}
