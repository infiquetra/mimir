//! Limit the bytes on the wire and after gzip decompression independently.
//! A downloaded table stays private and disappears when its file handle closes.

use super::{error, SdeSync};
use crate::error::AppResult;
use reqwest::{header, StatusCode, Url};
use std::io::{self, BufReader, Read, Seek, Write};

pub(super) const INDEX_LIMIT: usize = 2 * 1024 * 1024;
pub(super) const TABLE_LIMIT: usize = 256 * 1024 * 1024;
pub(super) const RELEASE_LIMIT: usize = 768 * 1024 * 1024;

pub(super) enum Redirect<'a> {
    None,
    Latest(&'a str),
    Table(&'a str),
}

impl Redirect<'_> {
    fn allows(&self, from: &Url, to: &Url) -> bool {
        if from.origin() != to.origin() || !safe_link(to) {
            return false;
        }
        match self {
            Self::None => false,
            Self::Latest(_) => super::official::release_path(from, to),
            // CCP serves immutable files by the table version in the index.
            Self::Table(version) => {
                version.len() == 64
                    && version.bytes().all(|b| b.is_ascii_hexdigit())
                    && to.path() == format!("/blobs/{version}.jsonl")
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Body {
    file: std::fs::File,
    gzip: bool,
    pub wire_bytes: usize,
}

impl Body {
    pub fn reader(mut self) -> AppResult<Box<dyn Read>> {
        self.file.rewind()?;
        let reader = BufReader::new(self.file);
        if self.gzip {
            Ok(Box::new(flate2::read::MultiGzDecoder::new(reader)))
        } else {
            Ok(Box::new(reader))
        }
    }

    pub fn text(self, limit: usize) -> AppResult<String> {
        let mut text = String::new();
        self.reader()?
            .take(limit as u64 + 1)
            .read_to_string(&mut text)
            .map_err(|_| error("invalid or incomplete text response"))?;
        if text.len() > limit {
            return Err(error("decoded response too large"));
        }
        Ok(text)
    }
}

pub(super) struct Response {
    pub status: StatusCode,
    pub url: Url,
    pub etag: Option<String>,
    pub body: Option<Body>,
}

impl Response {
    pub fn success(self, label: &str) -> AppResult<Body> {
        self.body.ok_or_else(|| {
            error(&format!(
                "{label} request failed with status {}",
                self.status.as_u16()
            ))
        })
    }
}

impl SdeSync {
    pub(super) async fn download(
        &self,
        mut url: Url,
        etag: Option<&str>,
        limit: usize,
        redirect: Redirect<'_>,
    ) -> AppResult<Response> {
        let trusted = url.clone();
        for hop in 0..=1 {
            let mut request = self
                .http
                .get(url.clone())
                .header(header::ACCEPT_ENCODING, "gzip");
            // Validators belong to one resource. Never let a same-build
            // validator hide a new redirect or a different dated index.
            let validator = match redirect {
                Redirect::Latest(release) if !url.path().ends_with(&format!("/{release}/")) => None,
                _ => etag,
            };
            if let Some(tag) = validator {
                request = request.header(header::IF_NONE_MATCH, tag);
            }
            let mut response = request
                .send()
                .await
                .map_err(|_| error("request failed or timed out"))?;
            let status = response.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                let next = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|value| url.join(value).ok())
                    .ok_or_else(|| error("invalid redirect"))?;
                if hop != 0 || !redirect.allows(&trusted, &next) {
                    return Err(error("untrusted or unpinned redirect"));
                }
                url = next;
                continue;
            }
            let etag = response
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .filter(|s| s.len() <= 512)
                .map(str::to_owned);
            if status != StatusCode::OK {
                return Ok(Response {
                    status,
                    url,
                    etag,
                    body: None,
                });
            }
            if response.content_length().is_some_and(|n| n > limit as u64) {
                return Err(error("response body too large"));
            }
            let gzip = match response.headers().get(header::CONTENT_ENCODING) {
                None => false,
                Some(v) if v.as_bytes().eq_ignore_ascii_case(b"identity") => false,
                Some(v) if v.as_bytes().eq_ignore_ascii_case(b"gzip") => true,
                _ => return Err(error("unsupported response encoding")),
            };
            let mut file = io::BufWriter::new(tempfile::tempfile()?);
            let mut wire_bytes = 0usize;
            while let Some(bytes) = response
                .chunk()
                .await
                .map_err(|_| error("incomplete response body"))?
            {
                if bytes.len() > limit - wire_bytes {
                    return Err(error("streamed response too large"));
                }
                wire_bytes += bytes.len();
                file.write_all(&bytes)?;
            }
            let file = file.into_inner().map_err(|e| e.into_error())?;
            return Ok(Response {
                status,
                url,
                etag,
                body: Some(Body {
                    file,
                    gzip,
                    wire_bytes,
                }),
            });
        }
        Err(error("too many redirects"))
    }
}

pub(super) fn safe_link(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && !url.path().contains('%')
}

#[test]
fn same_build_release_redirect_requires_origin_and_dated_path() {
    let url = |s: &str| Url::parse(s).unwrap();
    let latest = url("https://example.org/tranquility/latest/");
    let policy = Redirect::Latest("");
    assert!(policy.allows(
        &latest,
        &url("https://example.org/tranquility/20261210T120000Z/")
    ));
    for target in [
        "http://example.org/tranquility/20261210T120000Z/",
        "https://example.org:8443/tranquility/20261210T120000Z/",
        "https://example.org/another/20261210T120000Z/",
        "https://example.org/tranquility/20261210T120000Z/?query",
    ] {
        assert!(!policy.allows(&latest, &url(target)));
    }
}
