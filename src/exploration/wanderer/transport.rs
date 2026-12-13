//! Wanderer's combined snapshot, signatures and legacy event stream, checked against
//! wanderer-industries/wanderer at 9e36a42a880fe197e9af57a51945b5b97e56cb8b.
//! Events invalidate a snapshot. They never supply edges or extend trust.

use reqwest::{header, redirect, Response, StatusCode};
use serde::Deserialize;
use std::time::Duration;

const ORIGIN: &str = "https://wanderer.ltd";
const EVENTS: [&str; 3] = [
    "connection_added",
    "connection_removed",
    "connection_updated",
];
const MAX_SNAPSHOT: usize = 2 * 1024 * 1024;
const MAX_STREAM: usize = 64 * 1024;
const MAX_FRAME: usize = 16 * 1024;
const MAX_LINE: usize = 8 * 1024;
const MAX_FRAMES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Revoked,
    Unavailable,
    Unsupported,
    Timeout,
    Throttled,
}

/// The snapshot controller compares the literal path to the token's map UUID.
pub fn valid_map(map: &str) -> bool {
    map.len() == 36
        && map.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

pub struct Client {
    http: reqwest::Client,
    auth: header::HeaderValue,
    origin: String,
    map: String,
}

impl Client {
    pub fn new(map: &str, token: &str) -> Result<Self, Error> {
        Self::build(ORIGIN, map, token)
    }

    #[cfg(test)]
    pub fn test(base: &str, map: &str, token: &str) -> Result<Self, Error> {
        let addr = base
            .strip_prefix("http://")
            .and_then(|s| s.trim_end_matches('/').parse::<std::net::SocketAddr>().ok())
            .filter(|addr| addr.ip().is_loopback())
            .ok_or(Error::Unsupported)?;
        Self::build(&format!("http://{addr}"), map, token)
    }

    fn build(origin: &str, map: &str, token: &str) -> Result<Self, Error> {
        if !valid_map(map)
            || token.is_empty()
            || token.len() > 2048
            || !token.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(Error::Unsupported);
        }
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Unsupported)?;
        auth.set_sensitive(true);
        let builder = reqwest::Client::builder();
        #[cfg(test)]
        let builder = if origin != ORIGIN {
            builder.local_address(std::net::IpAddr::V4(
                crate::exploration::feed_fixture::CLIENT,
            ))
        } else {
            builder
        };
        let http = builder
            .https_only(origin == ORIGIN)
            .no_proxy()
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| Error::Unavailable)?;
        Ok(Self {
            http,
            auth,
            origin: origin.to_owned(),
            map: map.to_owned(),
        })
    }

    async fn get(
        &self,
        path: String,
        mime: &str,
        seconds: u64,
        limit: usize,
    ) -> Result<Response, Error> {
        let response = self
            .http
            .get(format!("{}{path}", self.origin))
            .header(header::AUTHORIZATION, self.auth.clone())
            .header(header::ACCEPT, mime)
            .header(header::CACHE_CONTROL, "no-cache, no-store")
            .timeout(Duration::from_secs(seconds))
            .send()
            .await
            .map_err(|_| Error::Unavailable)?;
        match response.status() {
            StatusCode::OK => {}
            // The snapshot endpoint hides a map/token mismatch behind a 404.
            StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::PAYMENT_REQUIRED => return Err(Error::Revoked),
            StatusCode::TOO_MANY_REQUESTS => return Err(Error::Throttled),
            status if status.is_server_error() => return Err(Error::Unavailable),
            _ => return Err(Error::Unsupported),
        }
        let headers = response.headers();
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|s| s.split(';').next());
        if !content_type.is_some_and(|s| s.trim().eq_ignore_ascii_case(mime))
            || headers.contains_key(header::CONTENT_RANGE)
            || headers.contains_key(header::LINK)
            || response.content_length().is_some_and(|n| n > limit as u64)
        {
            return Err(Error::Unsupported);
        }
        Ok(response)
    }

    pub async fn snapshot(&self) -> Result<Vec<u8>, Error> {
        tracing::debug!("[EXPLORE] Requesting shared Wanderer snapshot");
        let path = format!("/api/v1/maps/{}/systems_and_connections", self.map);
        self.json(path).await
    }

    pub async fn signatures(&self) -> Result<Vec<u8>, Error> {
        tracing::debug!("[EXPLORE] Requesting shared Wanderer signatures");
        self.json(format!("/api/maps/{}/signatures", self.map))
            .await
    }

    async fn json(&self, path: String) -> Result<Vec<u8>, Error> {
        let mut response = self.get(path, "application/json", 15, MAX_SNAPSHOT).await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
            if chunk.len() > MAX_SNAPSHOT - body.len() {
                return Err(Error::Unsupported);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    pub async fn changed(&self) -> Result<(), Error> {
        tracing::debug!("[EXPLORE] Listening for Wanderer connection changes");
        let path = format!(
            "/api/maps/{}/events/stream?events={}",
            self.map,
            EVENTS.join(",")
        );
        let mut response = self.get(path, "text/event-stream", 45, MAX_STREAM).await?;
        let mut remaining = MAX_STREAM;
        let mut frame = Vec::new();
        let mut frames = 0;
        let mut line_len = 0;
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            if e.is_timeout() {
                Error::Timeout
            } else {
                Error::Unavailable
            }
        })? {
            remaining = remaining
                .checked_sub(chunk.len())
                .ok_or(Error::Unsupported)?;
            for byte in chunk {
                line_len += 1;
                if frame.len() == MAX_FRAME || line_len > MAX_LINE {
                    return Err(Error::Unsupported);
                }
                frame.push(byte);
                if byte == b'\n' {
                    line_len = 0;
                    if frame.ends_with(b"\n\n") || frame.ends_with(b"\n\r\n") {
                        frames += 1;
                        if frames > MAX_FRAMES {
                            return Err(Error::Unsupported);
                        }
                        if frame_changed(&frame, &self.map)? {
                            return Ok(());
                        }
                        frame.clear();
                    }
                }
            }
        }
        Err(Error::Unavailable)
    }
}

/// Wanderer's EventsController emits event, id and one JSON data line.
/// Deserialize just the envelope and discard all payload fields.
fn frame_changed(frame: &[u8], map: &str) -> Result<bool, Error> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        map_id: &'a str,
        id: Option<&'a str>,
        #[serde(rename = "type")]
        kind: Option<&'a str>,
    }
    let text = std::str::from_utf8(frame).map_err(|_| Error::Unsupported)?;
    if matches!(text, ": keepalive\n\n" | ": keepalive\r\n\r\n") {
        return Ok(false);
    }
    let mut lines = text.lines();
    let first = lines.next().ok_or(Error::Unsupported)?;
    let kind = first.strip_prefix("event: ").ok_or(Error::Unsupported)?;
    let id = lines
        .next()
        .and_then(|s| s.strip_prefix("id: "))
        .filter(|s| !s.is_empty())
        .ok_or(Error::Unsupported)?;
    let data = lines
        .next()
        .and_then(|s| s.strip_prefix("data: "))
        .ok_or(Error::Unsupported)?;
    let event: Envelope<'_> = serde_json::from_str(data).map_err(|_| Error::Unsupported)?;
    if event.map_id != map || !lines.eq([""]) {
        return Err(Error::Unsupported);
    }
    if kind == "connected" && event.kind.is_none() && event.id.is_none() {
        return Ok(false);
    }
    if EVENTS.contains(&kind) && event.kind == Some(kind) && event.id == Some(id) {
        return Ok(true);
    }
    Err(Error::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MAP: &str = "abcdef01-2345-4678-91ab-cdef01234567";
    const STREAM: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\r\n";
    const JSON: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n";

    #[test]
    fn shared_chain_overlay_limits_destinations_and_redacts_credentials() {
        let client = Client::new(MAP, "fictional").unwrap();
        assert!(client.auth.is_sensitive());
        for map in [
            "",
            "../other",
            "abcdef01-2345-4678-91ab-cdef0123456?",
            &MAP.to_uppercase(),
        ] {
            assert!(!valid_map(map));
            assert!(Client::new(map, "fictional").is_err());
        }
        for token in ["", "contains space", "key\r\nX-Header: value"] {
            assert!(Client::new(MAP, token).is_err());
        }
        for origin in [
            "http://example.org:80",
            "http://user@127.0.0.1:80",
            "http://127.0.0.1:80/?key",
        ] {
            assert!(Client::test(origin, MAP, "fictional").is_err());
        }
    }

    async fn mock(response: String) -> Client {
        let listener = tokio::net::TcpListener::bind(crate::exploration::feed_fixture::BIND)
            .await
            .unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut stream = crate::exploration::feed_fixture::accept(&listener).await;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            // Rejected headers or oversized bodies can close the socket early.
            let _ = stream.write_all(response.as_bytes()).await;
        });
        Client::test(&origin, MAP, "fictional").unwrap()
    }

    #[tokio::test]
    async fn shared_chain_overlay_denials_redirects_and_partial_responses() {
        for (status, error) in [
            ("401 Unauthorized", Error::Revoked),
            ("402 Payment Required", Error::Revoked),
            ("403 Forbidden", Error::Revoked),
            ("404 Not Found", Error::Revoked),
            ("429 Too Many Requests", Error::Throttled),
            ("503 Unavailable", Error::Unavailable),
            ("302 Found\r\nLocation: /elsewhere", Error::Unsupported),
            ("206 Partial Content", Error::Unsupported),
        ] {
            let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            assert_eq!(mock(response.clone()).await.snapshot().await, Err(error));
            assert_eq!(mock(response).await.changed().await, Err(error));
        }
        let partial = format!("{JSON}Link: </next>; rel=\"next\"\r\n\r\n[]");
        assert_eq!(
            mock(partial).await.signatures().await,
            Err(Error::Unsupported)
        );
    }

    #[tokio::test]
    async fn shared_chain_overlay_bounds_chunked_bodies_and_stream_frames() {
        let body = " ".repeat(MAX_SNAPSHOT + 1);
        let response = format!(
            "{JSON}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        );
        assert_eq!(
            mock(response).await.snapshot().await,
            Err(Error::Unsupported)
        );
        for body in [
            "x".repeat(MAX_LINE + 1),
            "small line\n".repeat(MAX_FRAME / 10),
            ": keepalive\n\n".repeat(MAX_FRAMES + 1),
        ] {
            assert_eq!(
                mock(format!("{STREAM}{body}")).await.changed().await,
                Err(Error::Unsupported)
            );
        }
    }

    fn event(kind: &str, map: &str) -> String {
        format!("event: {kind}\nid: example\ndata: {{\"map_id\":\"{map}\",\"id\":\"example\",\"type\":\"{kind}\",\"payload\":{{}}}}\n\n")
    }

    #[tokio::test]
    async fn shared_chain_overlay_only_complete_connection_events_invalidate() {
        let greeting = format!("{STREAM}event: connected\r\nid: hello\r\ndata: {{\"map_id\":\"{MAP}\"}}\r\n\r\n: keepalive\n\n");
        assert_eq!(
            mock(greeting.clone()).await.changed().await,
            Err(Error::Unavailable)
        );
        for kind in EVENTS {
            let frame = event(kind, MAP);
            assert_eq!(
                mock(format!("{greeting}{frame}")).await.changed().await,
                Ok(())
            );
            assert_eq!(
                mock(format!("{STREAM}{}", frame.trim_end()))
                    .await
                    .changed()
                    .await,
                Err(Error::Unavailable)
            );
        }
        for frame in [
            event("character_location_changed", MAP),
            event("connection_added", "other"),
            event("connection_added", MAP).replacen("added", "removed", 1),
            "event: connection_added\nid: example\ndata: not-json\n\n".to_owned(),
        ] {
            assert_eq!(
                mock(format!("{STREAM}{frame}")).await.changed().await,
                Err(Error::Unsupported)
            );
        }
    }
}
