//! Optional local Voice Forge synthesis for the spotter's canned callouts.
//! The worker owns playback and checks for mute or cancellation before fallback.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

// Leave time in the 150 ms fallback budget to start native speech.
const DEADLINE: Duration = Duration::from_millis(110);
const MAX_HEADER_BYTES: u64 = 8192;
const MAX_PCM_BYTES: usize = 8 * 24_000 * 2; // Eight seconds of 16-bit mono.
const WAVE_HEADER_BYTES: usize = 44;

/// Offline speech owned by the audio worker.
pub trait SpeechSynthesizer {
    fn speak(&mut self, text: &str, gain: f32);
    fn stop(&mut self);
    fn busy(&self) -> bool;
}

enum Endpoint {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(std::path::PathBuf),
}

impl Endpoint {
    // Parse the exact allowed spelling before any URL normalization. No configured
    // host, path or headers are ever passed through to an HTTP library or resolver.
    fn parse(endpoint: &str) -> Option<Self> {
        // macOS sun_path has 104 bytes including the trailing NUL.
        if endpoint.len() > "unix://".len() + 103 {
            return None;
        }
        #[cfg(unix)]
        if let Some(path) = endpoint.strip_prefix("unix://") {
            let relative = path.strip_prefix('/')?;
            if !relative
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..") && part.bytes().all(name_byte))
            {
                return None;
            }
            return Some(Self::Unix(path.into()));
        }
        let address = endpoint.strip_prefix("http://")?;
        let (authority, path) = address.split_once('/').unwrap_or((address, ""));
        if !matches!(path, "" | "v1/audio/speech") {
            return None;
        }
        let (host, port) = authority.rsplit_once(':')?;
        let ip = match host {
            "127.0.0.1" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
            "[::1]" => IpAddr::V6(Ipv6Addr::LOCALHOST),
            _ => return None,
        };
        if port.starts_with('0') || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self::Tcp(SocketAddr::new(ip, port.parse().ok()?)))
    }
}

/// Whether the configured destination can be used without a network lookup.
pub fn valid_endpoint(endpoint: &str) -> bool {
    Endpoint::parse(endpoint).is_some()
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// Voice Forge registry names must fit in a single path component.
pub fn valid_voice(voice: &str) -> bool {
    voice.len() <= 255
        && voice
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && voice.bytes().all(name_byte)
}

/// One direct local socket per call. No background requests, redirects, or proxies.
pub struct VoiceForgeClient;

impl VoiceForgeClient {
    /// Return 24 kHz signed mono samples, or None to use the native synthesizer.
    pub async fn synthesize(endpoint: &str, voice: &str, text: &str) -> Option<Vec<i16>> {
        // Dropping this future also drops the only socket, even during a partial body.
        timeout(DEADLINE, async {
            if !valid_voice(voice)
                || text.len() > 256
                || text.chars().any(char::is_control)
                || !(1..=6).contains(&text.split_whitespace().count())
            {
                return None;
            }
            let body = serde_json::json!({
                "model": "voice-forge",
                "voice": voice,
                "input": text,
                "response_format": "pcm",
                "stream": false,
            })
            .to_string();
            match Endpoint::parse(endpoint)? {
                Endpoint::Tcp(addr) => {
                    let socket = TcpStream::connect(addr).await.ok()?;
                    exchange(socket, &addr.to_string(), &body).await
                }
                #[cfg(unix)]
                Endpoint::Unix(path) => {
                    let socket = tokio::net::UnixStream::connect(path).await.ok()?;
                    exchange(socket, "localhost", &body).await
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

async fn exchange(
    mut socket: impl AsyncRead + AsyncWrite + Unpin,
    host: &str,
    body: &str,
) -> Option<Vec<i16>> {
    let request = format!(
        "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).await.ok()?;
    let mut reader = BufReader::new(socket);
    let (length, wave) = read_headers(&mut reader).await?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.ok()?;
    let pcm = if wave || bytes.starts_with(b"RIFF") {
        wave_samples(&bytes)?
    } else {
        &bytes
    };
    Some(
        pcm.as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect(),
    )
}

// Only the uncompressed, fixed-length batch response is supported. Limit all
// headers together, including a listener that never sends a newline.
async fn read_headers(reader: &mut BufReader<impl AsyncRead + Unpin>) -> Option<(usize, bool)> {
    let mut headers = reader.take(MAX_HEADER_BYTES);
    let mut line = String::new();
    headers.read_line(&mut line).await.ok()?;
    if !matches!(line.as_str(), "HTTP/1.1 200 OK\r\n" | "HTTP/1.0 200 OK\r\n") {
        return None;
    }
    let mut wave = None;
    let mut length = None;
    loop {
        line.clear();
        headers.read_line(&mut line).await.ok()?;
        let field = line.strip_suffix("\r\n")?;
        if field.is_empty() {
            break;
        }
        let (name, value) = field.split_once(':')?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.chars().any(char::is_control)
        {
            return None;
        }
        let value = value.trim_matches(' ');
        match name.to_ascii_lowercase().as_str() {
            "content-type" if wave.is_none() => {
                wave = Some(match value.to_ascii_lowercase().as_str() {
                    "audio/pcm" => false,
                    "audio/l16" => true,
                    _ => return None,
                });
            }
            "content-length" if length.is_none() && value.bytes().all(|b| b.is_ascii_digit()) => {
                length = Some(value.parse::<usize>().ok()?);
            }
            "content-type" | "content-length" | "transfer-encoding" | "content-encoding" => {
                return None
            }
            _ => {}
        }
    }
    let length = length?;
    let wave = wave?;
    let limit = MAX_PCM_BYTES + if wave { WAVE_HEADER_BYTES } else { 0 };
    (length > 0 && length <= limit && length.is_multiple_of(2)).then_some((length, wave))
}

// Voice Forge's batch pcm route currently returns audio/L16 with Python wave's
// canonical header. Check its layout and rate before stripping it from the samples.
fn wave_samples(bytes: &[u8]) -> Option<&[u8]> {
    let (header, samples) = bytes.split_at_checked(WAVE_HEADER_BYTES)?;
    if samples.is_empty()
        || &header[..4] != b"RIFF"
        || header[4..8] != ((bytes.len() - 8) as u32).to_le_bytes()
        || &header[8..16] != b"WAVEfmt "
        || header[16..20] != 16_u32.to_le_bytes()
        || header[20..22] != 1_u16.to_le_bytes() // Linear PCM
        || header[22..24] != 1_u16.to_le_bytes() // Mono
        || header[24..28] != 24_000_u32.to_le_bytes()
        || header[28..32] != 48_000_u32.to_le_bytes()
        || header[32..34] != 2_u16.to_le_bytes()
        || header[34..36] != 16_u16.to_le_bytes()
        || &header[36..40] != b"data"
        || header[40..44] != (samples.len() as u32).to_le_bytes()
    {
        return None;
    }
    Some(samples)
}

/// Pass through successful synthesis or start offline speech immediately.
pub fn speech_or_fallback(
    samples: Option<Vec<i16>>,
    synth: &mut impl SpeechSynthesizer,
    text: &str,
    gain: f32,
) -> Option<Vec<i16>> {
    if samples.is_none() {
        synth.speak(text, gain);
        tracing::debug!("[DAEMON] Requested native tactical speech");
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    const VOICE: &str = "saga-comms";
    const CALLOUT: &str = "Hostiles one jump";
    // Python wave output for two samples, as returned by Voice Forge's batch router.
    const WAVE: &[u8] = b"RIFF(\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\xc0]\0\0\
        \x80\xbb\0\0\x02\0\x10\0data\x04\0\0\0\x01\0\xfe\xff";

    #[derive(Default)]
    struct Recorder(Vec<(String, f32)>);

    impl SpeechSynthesizer for Recorder {
        fn speak(&mut self, text: &str, gain: f32) {
            self.0.push((text.to_owned(), gain));
        }
        fn stop(&mut self) {}
        fn busy(&self) -> bool {
            false
        }
    }

    #[test]
    fn audio_spotter_accepts_only_explicit_local_destinations() {
        for endpoint in [
            "http://localhost:1",
            "http://127.0.0.1:8000/",
            "http://[::1]:65535/v1/audio/speech",
        ] {
            assert!(valid_endpoint(endpoint), "{endpoint}");
        }
        #[cfg(unix)]
        assert!(valid_endpoint("unix:///tmp/voice-forge.sock"));
        for endpoint in [
            "",
            "127.0.0.1:8000",
            "https://localhost:8000",
            "http://localhost",
            "http://localhost:0",
            "http://localhost:65536",
            "http://localhost:+80",
            "http://localhost:080",
            "http://localhost:80:80",
            "http://0.0.0.0:80",
            "http://example.org:80",
            "http://localhost.example.org:80",
            "http://localhost.:80",
            "http://127.1:80",
            "http://127.0.0.2:80",
            "http://2130706433:80",
            "http://[::ffff:127.0.0.1]:80",
            "http://::1:80",
            "http://[::1%25lo]:80",
            "http://localhost@remote:80",
            "http://user:pass@localhost:80",
            "http://localhost:80\\@remote",
            "http://localhost:80/?x",
            "http://localhost:80/#fragment",
            "http://localhost:80/../v1/audio/speech",
            "http://localhost:80/%2f",
            "http://localhost:80\r\nHost: remote",
            "unix://remote/tmp/voice.sock",
            "unix:////remote/share",
            "unix:///",
            "unix:///tmp/../voice.sock",
            "unix:///tmp/./voice.sock",
            "unix:///tmp/%2e%2e/voice.sock",
            "unix:///tmp/voice.sock?x",
            "unix:///tmp/x\0",
            "/tmp/voice.sock",
        ] {
            assert!(!valid_endpoint(endpoint), "{endpoint:?}");
        }
    }

    #[test]
    fn audio_spotter_voice_is_a_single_registry_name() {
        assert!(valid_voice("Saga.v1_en-US"));
        for voice in [
            "",
            ".voice",
            "../name",
            "some/voice",
            "a b",
            "a\r\n",
            &"a".repeat(256),
        ] {
            assert!(!valid_voice(voice));
        }
    }

    async fn check_request(socket: impl AsyncRead + Unpin) {
        let mut input = BufReader::new(socket);
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        assert_eq!(line, "POST /v1/audio/speech HTTP/1.1\r\n");
        let mut len = None;
        loop {
            line.clear();
            assert_ne!(input.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.trim_end().split_once(": ").unwrap();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => len = Some(value.parse::<usize>().unwrap()),
                "content-type" => assert_eq!(value, "application/json"),
                "host" => assert!(value == "localhost" || value.starts_with("127.0.0.1:")),
                "connection" => assert_eq!(value, "close"),
                _ => panic!("unexpected header {name}"),
            }
        }
        let mut body = vec![0; len.unwrap()];
        input.read_exact(&mut body).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({
                "model":"voice-forge", "input":CALLOUT, "voice":VOICE,
                "stream":false, "response_format":"pcm"
            })
        );
    }

    async fn with_response(headers: &str, body: &[u8]) -> Option<Vec<i16>> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://localhost:{}", listener.local_addr().unwrap().port());
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            check_request(&mut socket).await;
            let mut response = format!("HTTP/1.1 {headers}\r\n\r\n").into_bytes();
            response.extend_from_slice(body);
            socket.write_all(&response).await.unwrap();
        };
        timeout(Duration::from_secs(1), async {
            tokio::join!(
                VoiceForgeClient::synthesize(&endpoint, VOICE, CALLOUT),
                server
            )
            .0
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn audio_spotter_decodes_batch_wave_and_documented_raw_samples() {
        let samples = with_response(
            "200 OK\r\ncontent-type: audio/L16\r\ncontent-length: 48",
            WAVE,
        )
        .await;
        let mut synth = Recorder::default();
        assert_eq!(
            speech_or_fallback(samples, &mut synth, CALLOUT, 0.4),
            Some(vec![1, -2])
        );
        assert!(synth.0.is_empty());
        let raw = with_response(
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 4",
            &WAVE[44..],
        )
        .await;
        assert_eq!(raw, Some(vec![1, -2]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audio_spotter_connects_directly_to_a_unix_socket() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("voice.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let endpoint = format!("unix://{}", path.display());
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            check_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\n\
                             Content-Length: 2\r\n\r\n\x00\x80",
                )
                .await
                .unwrap();
        };
        timeout(Duration::from_secs(1), async {
            let (samples, _) = tokio::join!(
                VoiceForgeClient::synthesize(&endpoint, VOICE, CALLOUT),
                server
            );
            assert_eq!(samples, Some(vec![i16::MIN]));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn audio_spotter_rejects_redirects_and_invalid_audio() {
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let redirect = format!(
            "307 Temporary Redirect\r\nLocation: http://{}/v1/audio/speech\r\nContent-Length: 0",
            target.local_addr().unwrap()
        );
        assert_eq!(with_response(&redirect, &[]).await, None);
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        for headers in [
            "200 OK\r\nContent-Type: text/html\r\nContent-Length: 2",
            "200 OK\r\nContent-Type: audio/L16\r\nContent-Length: 2",
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 0",
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 1",
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 6",
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 2\r\nContent-Length: 2",
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 2\r\nTransfer-Encoding: chunked",
            "200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 2\r\nContent-Encoding: gzip",
        ] {
            assert_eq!(with_response(headers, &[1, 0]).await, None, "{headers}");
        }
        let mut invalid_rate = WAVE.to_vec();
        invalid_rate[24] = 0;
        assert_eq!(
            with_response(
                "200 OK\r\nContent-Type: audio/L16\r\nContent-Length: 48",
                &invalid_rate
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn audio_spotter_bounds_headers_and_audio_before_allocating_the_body() {
        for (padding, length, valid) in [
            (0, MAX_PCM_BYTES, true),
            (0, MAX_PCM_BYTES + 2, false),
            (MAX_HEADER_BYTES as usize, 2, false),
        ] {
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nX-Padding: {}\r\n\
                 Content-Length: {length}\r\n\r\n",
                "a".repeat(padding),
            );
            let parsed = read_headers(&mut BufReader::new(headers.as_bytes())).await;
            assert_eq!(parsed, valid.then_some((length, false)));
        }
    }

    #[tokio::test]
    async fn audio_spotter_invalid_configuration_never_opens_a_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        for (url, voice, text) in [
            (&format!("{endpoint}/other"), VOICE, CALLOUT),
            (&endpoint, "../invalid", CALLOUT),
            (&endpoint, VOICE, "one two three four five six seven"),
        ] {
            assert_eq!(VoiceForgeClient::synthesize(url, voice, text).await, None);
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn audio_spotter_cancelling_a_request_closes_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            check_request(&mut socket).await;
            socket
        };
        // Simulate a mute arriving after the request but before any response.
        let mut socket = tokio::select! {
            socket = server => socket,
            _ = VoiceForgeClient::synthesize(&endpoint, VOICE, CALLOUT) => panic!("request ended before cancellation"),
        };
        let eof = timeout(Duration::from_secs(1), socket.read(&mut [0]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eof, 0);
    }

    #[tokio::test]
    async fn audio_spotter_hung_listener_closes_and_falls_back_within_150ms() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let hung_server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            check_request(&mut socket).await;
            // No response. EOF proves the request was cancelled, not left running.
            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        };
        let client = async {
            let mut synth = Recorder::default();
            let start = Instant::now();
            let samples = VoiceForgeClient::synthesize(&endpoint, VOICE, CALLOUT).await;
            assert!(speech_or_fallback(samples, &mut synth, CALLOUT, 0.4).is_none());
            let elapsed = start.elapsed();
            assert_eq!(synth.0, [(CALLOUT.to_owned(), 0.4)]);
            eprintln!("[DAEMON] Voice Forge hung listener fallback in {elapsed:?}");
            assert!(elapsed <= Duration::from_millis(150));
        };
        timeout(Duration::from_secs(1), async {
            tokio::join!(client, hung_server);
        })
        .await
        .unwrap();
    }
}
