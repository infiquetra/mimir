use super::*;
use serde_json::{json, Value};

const FIXTURE: &[u8] = include_bytes!("../public_signatures.json");
const REPORTED: i64 = 1_797_120_000;
const NOW: i64 = REPORTED + 90;

fn rows() -> Vec<Value> {
    serde_json::from_slice(FIXTURE).unwrap()
}

fn parse(values: &[Value]) -> Result<EveScoutSnapshot, FeedError> {
    parse_live(&serde_json::to_vec(values).unwrap(), NOW)
}

#[test]
fn public_connection_feed_provider_shape() {
    let snapshot = parse_live(FIXTURE, NOW).unwrap();
    assert_eq!(snapshot.fetched_at, NOW);
    assert_eq!(snapshot.connections.len(), 3);
    let first = &snapshot.connections[0];
    assert_eq!(first.reported_at, REPORTED);
    assert_eq!(first.record_key, "evescout:101");
    assert_eq!(first.hub_signature.as_deref(), Some("ABC-123"));
    assert_eq!(first.far_signature.as_deref(), Some("DEF-456"));
    assert_eq!(first.wh_exits_outward, Some(true));
    assert_eq!(first.max_ship_size.as_ref().unwrap().label(), "medium");
    assert_eq!(first.expires_at, Some(REPORTED + 16 * 3600));
    assert_eq!(snapshot.connections[1].wh_exits_outward, Some(false));
    assert_eq!(
        snapshot.connections[2].hub_system_id,
        super::super::TURNUR_SYSTEM_ID
    );
}

#[test]
fn public_connection_feed_original_date_is_the_only_fallback() {
    let mut values = rows();
    values[0].as_object_mut().unwrap().remove("completed_at");
    values[0]["id"] = json!(101);
    let snapshot = parse(&values).unwrap();
    assert_eq!(snapshot.connections[0].reported_at, REPORTED - 120);
    assert_eq!(snapshot.connections[0].record_key, "evescout:101");
}

async fn respond(response: String) -> Result<EveScoutSnapshot, FeedError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v2/public/signatures",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /v2/public/signatures http/1.1\r\n"));
        assert!(!request.contains("authorization:") && !request.contains("cookie:"));
        // Client may close as soon as the body exceeds its limit.
        let _ = stream.write_all(response.as_bytes()).await;
    });
    let result = fetch_test(&url, NOW).await;
    server.await.unwrap();
    result
}

#[tokio::test]
async fn public_connection_feed_anonymous_and_bounded() {
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n";
    assert_eq!(
        respond(format!("{ok}Content-Length: 2\r\n\r\n[]")).await,
        parse(&[])
    );
    let body = format!("[]{}", " ".repeat(MAX_BYTES));
    let chunked = format!(
        "{ok}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
        body.len()
    );
    assert_eq!(respond(chunked).await, Err(FeedError::Unsupported));
    for url in [
        "http://example.com",
        "http://user@127.0.0.1",
        "http://127.0.0.1/?data=1",
    ] {
        assert_eq!(fetch_test(url, NOW).await, Err(FeedError::Permission));
    }
}

#[tokio::test]
async fn public_connection_feed_request_errors() {
    for (status, error) in [
        (
            "429 Throttled\r\nRetry-After: 600",
            FeedError::Throttled(600),
        ),
        ("403 Forbidden", FeedError::Permission),
        ("302 Found\r\nLocation: /another", FeedError::Permission),
        ("503 Unavailable", FeedError::Unavailable),
        ("206 Partial Content", FeedError::Unsupported),
    ] {
        let response = format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\n[]");
        assert_eq!(respond(response).await, Err(error), "{status}");
    }
}

#[test]
fn public_connection_feed_removed_expired_or_unscanned() {
    assert!(parse(&[]).unwrap().connections.is_empty());
    let mut values = rows();
    values[0]["completed"] = json!(false);
    values[0]["in_signature"] = Value::Null;
    values[1]["signature_type"] = json!("data");
    values[2]["expires_at"] = json!("2026-12-13T00:01:30.000Z");
    assert!(parse(&values).unwrap().connections.is_empty());
}

#[test]
fn public_connection_feed_rejects_unknown_shape_even_with_valid_siblings() {
    assert_eq!(
        parse_live(br#"{"data":[]}"#, NOW),
        Err(FeedError::Unsupported)
    );
    for (field, value) in [
        ("id", json!("-1")),
        ("completed", json!("true")),
        ("signature_type", json!("jump")),
        ("created_at", Value::Null),
        ("completed_at", json!("2027-01-01T00:00:00Z")),
        ("expires_at", json!("unknown")),
        ("out_system_id", json!(30000142)),
        ("in_system_id", json!(31000005)),
        ("out_signature", json!("ABC-12")),
        ("in_signature", Value::Null),
        ("wh_type", json!("K162")),
        ("wh_exits_outward", Value::Null),
        ("max_ship_size", json!("untrusted label")),
    ] {
        let mut values = rows();
        values[0][field] = value;
        assert_eq!(parse(&values), Err(FeedError::Unsupported), "{field}");
    }
}

#[test]
fn public_connection_feed_ambiguous_signatures_fail_closed() {
    let mut values = rows();
    values.push(values[0].clone());
    assert_eq!(parse(&values).unwrap().connections.len(), 3);
    values[3]["in_signature"] = json!("XYZ-123");
    assert_eq!(parse(&values), Err(FeedError::Unsupported));
    values[3]["id"] = json!(104);
    assert_eq!(parse(&values), Err(FeedError::Unsupported));
    values[3]["out_signature"] = json!("OPQ-123");
    values[3]["in_signature"] = json!("DEF-456");
    assert_eq!(parse(&values), Err(FeedError::Unsupported));
}
