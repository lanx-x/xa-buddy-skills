use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::RwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, warn};

const API_BASE: &str = "https://ytmsout.radio.cn";
const WEB_SIGN_KEY: &str = "f0fc4c668392f9f9a447e48584c214ee";
const META_CACHE_TTL: Duration = Duration::from_secs(12 * 3600);
const STATION_CACHE_TTL: Duration = Duration::from_secs(180);

fn de_string_or_int<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Null => Ok(String::new()),
        other => Ok(other.to_string()),
    }
}

fn de_null_default_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Province {
    #[serde(rename = "provinceCode", deserialize_with = "de_string_or_int")]
    pub province_code: String,
    #[serde(rename = "provinceName", default, deserialize_with = "de_null_default_string")]
    pub province_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    #[serde(deserialize_with = "de_string_or_int")]
    pub id: String,
    #[serde(rename = "categoryName", default, deserialize_with = "de_null_default_string")]
    pub category_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteStation {
    #[serde(rename = "contentId", deserialize_with = "de_string_or_int")]
    pub content_id: String,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub title: String,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub subtitle: String,
    #[serde(default, deserialize_with = "de_null_default_string")]
    pub image: String,
    #[serde(rename = "mp3PlayUrlHigh", default)]
    pub mp3_play_url_high: Option<String>,
    #[serde(rename = "mp3PlayUrlLow", default)]
    pub mp3_play_url_low: Option<String>,
    #[serde(rename = "playUrlMulti", default)]
    pub play_url_multi: Option<String>,
    #[serde(rename = "playUrlLow", default)]
    pub play_url_low: Option<String>,
    #[serde(rename = "playUrlHigh", default)]
    pub play_url_high: Option<String>,
}

impl RemoteStation {
    pub fn best_direct_url(&self) -> Option<&str> {
        [
            self.mp3_play_url_high.as_deref(),
            self.mp3_play_url_low.as_deref(),
            self.play_url_multi.as_deref(),
            self.play_url_low.as_deref(),
            self.play_url_high.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|u| !u.is_empty())
    }

    pub fn aac_hls_url(&self) -> Option<&str> {
        [
            self.play_url_low.as_deref(),
            self.play_url_high.as_deref(),
            self.mp3_play_url_low.as_deref(),
            self.mp3_play_url_high.as_deref(),
            self.play_url_multi.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|u| !u.is_empty())
    }
}

fn default_none<T>() -> Option<T> {
    None
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    code: i64,
    #[serde(default)]
    message: Option<String>,
    #[serde(default = "default_none")]
    data: Option<T>,
}

pub struct RadioCnClient {
    http: reqwest::Client,
    provinces_cache: RwLock<Option<(Instant, Vec<Province>)>>,
    categories_cache: RwLock<Option<(Instant, Vec<Category>)>>,
    stations_cache: RwLock<HashMap<(String, String), (Instant, Vec<RemoteStation>)>>,
}

impl RadioCnClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(12))
            .user_agent("Mozilla/5.0 (compatible; xa-buddy-radio/0.1)")
            .build()
            .expect("build radio.cn http client");
        Self {
            http,
            provinces_cache: RwLock::new(None),
            categories_cache: RwLock::new(None),
            stations_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    async fn get_signed<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string();

        let (sorted_query, sign) = sign_request(params, &ts);
        let url = if sorted_query.is_empty() {
            format!("{API_BASE}{path}")
        } else {
            format!("{API_BASE}{path}?{sorted_query}")
        };

        debug!(path = %path, query = %sorted_query, "calling radio.cn api");
        let resp = self
            .http
            .get(&url)
            .header("Content-Type", "application/json")
            .header("equipmentId", "0000")
            .header("platformCode", "WEB")
            .header("timestamp", &ts)
            .header("sign", &sign)
            .send()
            .await
            .with_context(|| format!("request radio.cn `{path}`"))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("radio.cn `{path}` returned HTTP {status}: {}", truncate(&body, 200));
        }

        let env: ApiEnvelope<T> = serde_json::from_str(&body)
            .with_context(|| format!("decode radio.cn `{path}` JSON: {}", truncate(&body, 200)))?;
        if env.code != 0 {
            bail!(
                "radio.cn `{path}` returned code {}: {}",
                env.code,
                env.message.unwrap_or_else(|| "unknown error".into())
            );
        }
        env.data
            .ok_or_else(|| anyhow::anyhow!("radio.cn `{path}` returned empty data"))
    }

    pub async fn list_provinces(&self) -> Result<Vec<Province>> {
        if let Some((at, cached)) = self
            .provinces_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            if at.elapsed() < META_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
        let list: Vec<Province> = self.get_signed("/web/appProvince/list/all", &[]).await?;
        *self
            .provinces_cache
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    pub async fn list_categories(&self) -> Result<Vec<Category>> {
        if let Some((at, cached)) = self
            .categories_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            if at.elapsed() < META_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
        let list: Vec<Category> = self.get_signed("/web/appCategory/list/all", &[]).await?;
        *self
            .categories_cache
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    pub async fn list_stations(
        &self,
        category_id: &str,
        province_code: &str,
        force_refresh: bool,
    ) -> Result<Vec<RemoteStation>> {
        let cat = if category_id.trim().is_empty() {
            "0"
        } else {
            category_id.trim()
        };
        let prov = if province_code.trim().is_empty() {
            "0"
        } else {
            province_code.trim()
        };
        let key = (cat.to_string(), prov.to_string());

        if !force_refresh {
            let guard = self.stations_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some((at, cached)) = guard.get(&key) {
                if at.elapsed() < STATION_CACHE_TTL {
                    return Ok(cached.clone());
                }
            }
        }

        let list: Vec<RemoteStation> = self
            .get_signed(
                "/web/appBroadcast/list",
                &[("categoryId", cat), ("provinceCode", prov)],
            )
            .await?;

        let mut guard = self
            .stations_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(key, (Instant::now(), list.clone()));
        Ok(list)
    }

    /// Resolves a fresh signed station entry (re-fetching if cache expired).
    pub async fn resolve_station(
        &self,
        content_id: &str,
        province_code: &str,
    ) -> Result<RemoteStation> {
        let stations = self.list_stations("0", province_code, false).await?;
        if let Some(found) = stations.into_iter().find(|s| s.content_id == content_id) {
            return Ok(found);
        }
        // Fallback: force refresh once in case station list changed
        let fresh = self.list_stations("0", province_code, true).await?;
        fresh
            .into_iter()
            .find(|s| s.content_id == content_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "未在 radio.cn 找到频道 content_id={} (province={})",
                    content_id,
                    province_code
                )
            })
    }
}

/// Computes `radio.cn` Web gateway query string & uppercase MD5 `sign`.
pub fn sign_request(params: &[(&str, &str)], timestamp_ms: &str) -> (String, String) {
    let mut sorted = BTreeMap::new();
    for &(k, v) in params {
        sorted.insert(k, v);
    }
    let query = sorted
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let sign_text = if query.is_empty() {
        format!("timestamp={timestamp_ms}&key={WEB_SIGN_KEY}")
    } else {
        format!("{query}&timestamp={timestamp_ms}&key={WEB_SIGN_KEY}")
    };
    let sign = md5_upper_hex(sign_text.as_bytes());
    (query, sign)
}

/// Parses an HLS media playlist and resolves segment URLs relative to `playlist_url`.
pub fn parse_m3u8_segments(playlist_url: &str, body: &str) -> (u64, Vec<String>) {
    let base = reqwest::Url::parse(playlist_url).ok();
    let mut media_seq: u64 = 0;
    let mut segments = Vec::new();

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = rest.trim().parse::<u64>() {
                media_seq = seq;
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let resolved = if line.starts_with("http://") || line.starts_with("https://") {
            line.to_string()
        } else if let Some(ref base_url) = base {
            base_url
                .join(line)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| line.to_string())
        } else {
            line.to_string()
        };
        segments.push(resolved);
    }

    (media_seq, segments)
}

/// Spawns a background task that continuously polls an AAC-segment HLS playlist
/// (`playUrlLow` on radio.cn) and concatenates raw ADTS `.aac` frames into a
/// continuous HTTP byte stream without requiring FFmpeg.
pub fn spawn_aac_hls_stream(
    http: reqwest::Client,
    playlist_url: String,
) -> mpsc::Receiver<std::result::Result<Bytes, std::io::Error>> {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let mut seen: VecDeque<String> = VecDeque::with_capacity(64);
        let mut consecutive_errors = 0u32;

        loop {
            if tx.is_closed() {
                debug!("aac hls proxy client disconnected");
                break;
            }

            let playlist_text = match http.get(&playlist_url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.text().await {
                    Ok(t) => {
                        consecutive_errors = 0;
                        t
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to read radio m3u8 body");
                        consecutive_errors += 1;
                        if consecutive_errors >= 5 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                },
                Ok(resp) => {
                    warn!(status = %resp.status(), "radio m3u8 returned non-2xx");
                    consecutive_errors += 1;
                    if consecutive_errors >= 5 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                Err(err) => {
                    warn!(error = %err, "failed to fetch radio m3u8");
                    consecutive_errors += 1;
                    if consecutive_errors >= 5 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };

            let (_seq, segments) = parse_m3u8_segments(&playlist_url, &playlist_text);
            let mut fetched_any = false;

            // On first fetch, start from the latest 2 segments to keep live latency low.
            let iter_segments: &[String] = if seen.is_empty() && segments.len() > 2 {
                &segments[segments.len() - 2..]
            } else {
                &segments[..]
            };

            for seg_url in iter_segments {
                if tx.is_closed() {
                    return;
                }
                if seen.iter().any(|s| s == seg_url) {
                    continue;
                }
                match http.get(seg_url).send().await {
                    Ok(seg_resp) if seg_resp.status().is_success() => {
                        if let Ok(bytes) = seg_resp.bytes().await {
                            if !bytes.is_empty() && tx.send(Ok(bytes)).await.is_err() {
                                return;
                            }
                            fetched_any = true;
                            seen.push_back(seg_url.clone());
                            while seen.len() > 48 {
                                seen.pop_front();
                            }
                        }
                    }
                    Ok(seg_resp) => {
                        warn!(status = %seg_resp.status(), "radio aac segment returned non-2xx");
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to fetch radio aac segment");
                    }
                }
            }

            let wait = if fetched_any {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(3)
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = tx.closed() => break,
            }
        }
    });
    rx
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

/// Pure-Rust RFC 1321 MD5 returning uppercase hex digest.
pub fn md5_upper_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(input.len() + 72);
    msg.extend_from_slice(input);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            let off = i * 4;
            *w = u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    digest.iter().map(|b| format!("{b:02X}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_rfc1321_vectors() {
        assert_eq!(md5_upper_hex(b""), "D41D8CD98F00B204E9800998ECF8427E");
        assert_eq!(md5_upper_hex(b"abc"), "900150983CD24FB0D6963F7D28E17F72");
    }

    #[test]
    fn sign_request_sorts_params_and_handles_empty() {
        let (q_empty, s_empty) = sign_request(&[], "1700000000000");
        assert_eq!(q_empty, "");
        assert_eq!(
            s_empty,
            md5_upper_hex(b"timestamp=1700000000000&key=f0fc4c668392f9f9a447e48584c214ee")
        );

        let (q, s) = sign_request(
            &[("provinceCode", "110000"), ("categoryId", "0")],
            "1700000000000",
        );
        assert_eq!(q, "categoryId=0&provinceCode=110000");
        assert_eq!(
            s,
            md5_upper_hex(
                b"categoryId=0&provinceCode=110000&timestamp=1700000000000&key=f0fc4c668392f9f9a447e48584c214ee"
            )
        );
    }

    #[test]
    fn parses_m3u8_relative_segments() {
        let m3u8 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:11098\n#EXTINF:5.0,\nsegment-1.aac\n#EXTINF:5.0,\nhttps://cdn.example.com/segment-2.aac\n";
        let (seq, segs) = parse_m3u8_segments(
            "http://ytlive.radio.cn/130/radios/10639/index_10639.m3u8?type=1&key=abc",
            m3u8,
        );
        assert_eq!(seq, 11098);
        assert_eq!(
            segs,
            vec![
                "http://ytlive.radio.cn/130/radios/10639/segment-1.aac",
                "https://cdn.example.com/segment-2.aac",
            ]
        );
    }
}
