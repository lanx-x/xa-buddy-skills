//! Short-lived audio owned by this skill instance. The server owns speaker-facing URLs.
use crate::AudioSource;
use anyhow::Result;
use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use tracing::warn;

const SOURCE_TTL: Duration = Duration::from_secs(310);

#[derive(Clone)]
enum StreamEntry {
    Upstream {
        url: String,
        headers: HashMap<String, String>,
        expires_at: Instant,
    },
    LivePipe {
        content_type: String,
        response: Arc<Mutex<Option<Body>>>,
        expires_at: Instant,
    },
    Buffered {
        content_type: String,
        bytes: Bytes,
        expires_at: Instant,
    },
}

impl StreamEntry {
    fn expires_at(&self) -> Instant {
        match self {
            StreamEntry::Upstream { expires_at, .. }
            | StreamEntry::LivePipe { expires_at, .. }
            | StreamEntry::Buffered { expires_at, .. } => *expires_at,
        }
    }
}

fn parse_byte_range(range_header: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let spec = range_header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if start_s.is_empty() {
        let suffix: usize = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: usize = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<usize>().ok()?.min(total - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

#[derive(Clone)]
pub struct AudioStore {
    streams: Arc<RwLock<HashMap<String, StreamEntry>>>,
    stream_http: reqwest::Client,
}

impl AudioStore {
    pub(crate) fn new() -> Result<Self> {
        let stream_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            streams: Default::default(),
            stream_http,
        })
    }

    pub fn active_streams(&self) -> usize {
        self.streams.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn bytes(
        &self,
        content_type: impl Into<String>,
        bytes: impl Into<Bytes>,
    ) -> Result<AudioSource> {
        let token = self.insert_stream(StreamEntry::Buffered {
            content_type: content_type.into(),
            bytes: bytes.into(),
            expires_at: Instant::now() + SOURCE_TTL,
        })?;
        Ok(AudioSource::stream(token))
    }

    /// GET consumes the stream exactly once. HEAD only returns metadata.
    pub fn stream(&self, content_type: impl Into<String>, body: Body) -> Result<AudioSource> {
        let token = self.insert_stream(StreamEntry::LivePipe {
            content_type: content_type.into(),
            response: Arc::new(Mutex::new(Some(body))),
            expires_at: Instant::now() + SOURCE_TTL,
        })?;
        Ok(AudioSource::stream(token))
    }

    /// Raw PCM exposed on this skill's private HTTP listener and labeled with
    /// playback parameters for the server's real-time speaker stream.
    ///
    /// The server fetches the bytes with the skill's internal Bearer secret and
    /// forwards them to the speaker without a media container or file wrapper.
    pub fn stream_pcm(
        &self,
        sample_rate: u32,
        channels: u8,
        format: impl Into<String>,
        body: Body,
    ) -> Result<AudioSource> {
        let format = format.into();
        anyhow::ensure!(
            matches!(sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000),
            "unsupported PCM sample rate {sample_rate}"
        );
        anyhow::ensure!(matches!(channels, 1 | 2), "unsupported PCM channel count {channels}");
        anyhow::ensure!(format == "S16_LE", "unsupported PCM format {format}");
        let token = self.insert_stream(StreamEntry::LivePipe {
            content_type: "application/octet-stream".to_string(),
            response: Arc::new(Mutex::new(Some(body))),
            expires_at: Instant::now() + SOURCE_TTL,
        })?;
        Ok(AudioSource::pcm_stream(token, sample_rate, channels, format))
    }

    /// Keep upstream credentials inside the skill process.
    pub fn upstream(&self, url: String, headers: HashMap<String, String>) -> Result<AudioSource> {
        let token = self.insert_stream(StreamEntry::Upstream {
            url,
            headers,
            expires_at: Instant::now() + SOURCE_TTL,
        })?;
        Ok(AudioSource::stream(token))
    }

    fn insert_stream(&self, entry: StreamEntry) -> Result<String> {
        let token = format!("sdk_{}", uuid::Uuid::new_v4().simple());
        let now = Instant::now();
        let mut map = self.streams.write().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at() > now);
        anyhow::ensure!(map.len() < 256, "too many pending audio sources");
        if let StreamEntry::Buffered { bytes, .. } = &entry {
            let used: usize = map
                .values()
                .filter_map(|v| match v {
                    StreamEntry::Buffered { bytes, .. } => Some(bytes.len()),
                    _ => None,
                })
                .sum();
            anyhow::ensure!(
                used + bytes.len() <= 128 * 1024 * 1024,
                "skill audio buffer full"
            );
        }
        let expires_at = entry.expires_at();
        map.insert(token.clone(), entry);
        let streams = Arc::downgrade(&self.streams);
        let key = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(expires_at.into()).await;
            if let Some(streams) = streams.upgrade() {
                streams
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
            }
        });
        Ok(token)
    }

    pub(crate) async fn serve(
        &self,
        method: Method,
        token: &str,
        req_headers: &HeaderMap,
    ) -> Response {
        let now = Instant::now();
        let resolved = self
            .streams
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .filter(|entry| entry.expires_at() > now)
            .cloned();

        let Some(resolved) = resolved else {
            return (StatusCode::NOT_FOUND, "stream token expired or not found").into_response();
        };

        match resolved {
            StreamEntry::Upstream {
                url,
                headers: custom_headers,
                ..
            } => {
                let mut builder = self.stream_http.request(method, &url);
                for (k, v) in &custom_headers {
                    builder = builder.header(k, v);
                }
                if let Some(range) = req_headers.get(header::RANGE) {
                    builder = builder.header(header::RANGE, range);
                }

                let upstream = match builder.send().await {
                    Ok(r) => r,
                    Err(err) => {
                        warn!(error = %err.without_url(), "audio upstream fetch failed");
                        return (StatusCode::BAD_GATEWAY, "upstream stream failed").into_response();
                    }
                };
                let status = StatusCode::from_u16(upstream.status().as_u16())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                let mut resp_builder = Response::builder().status(status);
                for h in [
                    header::CONTENT_TYPE,
                    header::CONTENT_LENGTH,
                    header::CONTENT_RANGE,
                    header::ACCEPT_RANGES,
                ] {
                    if let Some(val) = upstream.headers().get(&h) {
                        resp_builder = resp_builder.header(h, val);
                    }
                }
                let body_stream = upstream.bytes_stream();
                resp_builder
                    .body(Body::from_stream(body_stream))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            StreamEntry::LivePipe {
                content_type,
                response: slot,
                ..
            } => {
                let body = if method == Method::HEAD {
                    Body::empty()
                } else {
                    let Some(resp) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                        return (StatusCode::GONE, "audio already consumed").into_response();
                    };
                    resp
                };
                Response::builder()
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            StreamEntry::Buffered {
                content_type,
                bytes,
                ..
            } => {
                let total = bytes.len();
                if let Some(range_str) =
                    req_headers.get(header::RANGE).and_then(|v| v.to_str().ok())
                {
                    if let Some((start, end)) = parse_byte_range(range_str, total) {
                        let slice = bytes.slice(start..=end);
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_TYPE, content_type)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, slice.len())
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .body(Body::from(slice))
                            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    }
                    return Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, total)
                    .body(Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_byte_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=100-110", 100), None);
    }

    #[tokio::test]
    async fn pcm_stream_labels_private_live_pipe() {
        let store = AudioStore::new().unwrap();
        let source = store
            .stream_pcm(24_000, 1, "S16_LE", Body::from(vec![1u8, 2, 3, 4]))
            .unwrap();
        let AudioSource::PcmStream {
            id,
            sample_rate,
            channels,
            format,
        } = &source
        else {
            panic!("expected pcm stream source");
        };
        assert!(id.starts_with("sdk_"));
        assert_eq!(*sample_rate, 24_000);
        assert_eq!(*channels, 1);
        assert_eq!(format, "S16_LE");
        assert_eq!(store.active_streams(), 1);

        let response = store
            .serve(Method::GET, id, &HeaderMap::new())
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        let body = axum::body::to_bytes(response.into_body(), 16).await.unwrap();
        assert_eq!(&body[..], &[1, 2, 3, 4]);
        assert_eq!(store.active_streams(), 1);
    }

    #[tokio::test]
    async fn pcm_stream_rejects_unsupported_parameters() {
        let store = AudioStore::new().unwrap();
        for (rate, channels, format) in [
            (44_100, 1, "S16_LE"),
            (24_000, 3, "S16_LE"),
            (24_000, 1, "F32_LE"),
        ] {
            assert!(store
                .stream_pcm(rate, channels, format, Body::empty())
                .is_err());
        }
        assert_eq!(store.active_streams(), 0);
    }
}
