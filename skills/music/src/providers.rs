use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FNOS_AUTHX_PREFIX: &str = "NDzZTVxnRKP8Z0jXg1VAMonaG8akvh";
const FNOS_MUSIC_API_KEY: &str = "6D5602D4-A342-4799-A0F0-BB795E7167D0";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MediaProviderKind {
    #[default]
    Jellyfin,
    Fnos,
    Plex,
    Subsonic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaServerConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: MediaProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    /// Used by Subsonic / fnOS (飛牛音乐) / Navidrome accounts
    #[serde(default)]
    pub username: Option<String>,
    /// Optional Jellyfin user_id
    #[serde(default)]
    pub user_id: Option<String>,
    /// Selected music library / section IDs (empty = search all)
    #[serde(default)]
    pub library_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaLibraryInfo {
    pub id: String,
    pub name: String,
    pub collection_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackItem {
    pub server_id: String,
    pub server_name: String,
    pub item_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistInfo {
    pub server_id: String,
    pub server_name: String,
    pub server_kind: MediaProviderKind,
    pub playlist_id: String,
    pub name: String,
    pub track_count: usize,
    pub duration_sec: u64,
}

#[derive(Clone)]
pub struct MediaClient {
    http: reqwest::Client,
    fnos_tokens: Arc<RwLock<HashMap<String, String>>>,
}

impl MediaClient {
    pub fn new() -> Result<Self> {
        // Self-hosted LAN/NAS media servers (Jellyfin/Plex/Subsonic/fnOS) should bypass system proxies
        // and accept self-signed or newer CA certificates cleanly.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .build()
            .context("failed to build MediaClient HTTP client")?;
        Ok(Self {
            http,
            fnos_tokens: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn normalize_base_url(raw: &str) -> String {
        let mut s = raw.trim().trim_end_matches('/').to_string();
        if !s.is_empty() && !s.starts_with("http://") && !s.starts_with("https://") {
            s = format!("http://{s}");
        }
        for suffix in ["/web/index.html", "/web"] {
            if let Some(stripped) = s.strip_suffix(suffix) {
                s = stripped.trim_end_matches('/').to_string();
            }
        }
        s
    }

    pub async fn test_and_list_libraries(
        &self,
        server: &MediaServerConfig,
    ) -> Result<(Option<String>, Vec<MediaLibraryInfo>)> {
        match server.kind {
            MediaProviderKind::Jellyfin => {
                let uid = self.jellyfin_resolve_user_id(server).await?;
                let libs = self.jellyfin_list_libraries(server, &uid).await?;
                Ok((Some(uid), libs))
            }
            MediaProviderKind::Plex => {
                let libs = self.plex_list_libraries(server).await?;
                Ok((None, libs))
            }
            MediaProviderKind::Fnos => {
                let libs = self.fnos_test_and_list(server).await?;
                Ok((server.username.clone(), libs))
            }
            MediaProviderKind::Subsonic => {
                let libs = self.subsonic_test_and_list(server).await?;
                Ok((server.username.clone(), libs))
            }
        }
    }

    pub async fn search_audio(
        &self,
        server: &MediaServerConfig,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackItem>> {
        match server.kind {
            MediaProviderKind::Jellyfin => self.jellyfin_search(server, query, limit).await,
            MediaProviderKind::Plex => self.plex_search(server, query, limit).await,
            MediaProviderKind::Fnos => self.fnos_search(server, query, limit).await,
            MediaProviderKind::Subsonic => self.subsonic_search(server, query, limit).await,
        }
    }

    pub async fn list_playlists(&self, server: &MediaServerConfig) -> Result<Vec<PlaylistInfo>> {
        match server.kind {
            MediaProviderKind::Jellyfin => self.jellyfin_list_playlists(server).await,
            MediaProviderKind::Plex => self.plex_list_playlists(server).await,
            MediaProviderKind::Fnos => self.fnos_list_playlists(server).await,
            MediaProviderKind::Subsonic => self.subsonic_list_playlists(server).await,
        }
    }

    pub async fn get_playlist_tracks(
        &self,
        server: &MediaServerConfig,
        playlist_id: &str,
    ) -> Result<Vec<TrackItem>> {
        match server.kind {
            MediaProviderKind::Jellyfin => {
                self.jellyfin_get_playlist_tracks(server, playlist_id).await
            }
            MediaProviderKind::Plex => self.plex_get_playlist_tracks(server, playlist_id).await,
            MediaProviderKind::Fnos => self.fnos_get_playlist_tracks(server, playlist_id).await,
            MediaProviderKind::Subsonic => {
                self.subsonic_get_playlist_tracks(server, playlist_id).await
            }
        }
    }

    pub async fn build_direct_stream_url(
        &self,
        server: &MediaServerConfig,
        item_id: &str,
        seek_ms: Option<u64>,
    ) -> Result<String> {
        let base = Self::normalize_base_url(&server.base_url);
        let key = server.api_key.trim();
        let seek = seek_ms.filter(|&ms| ms >= 2_000);
        match server.kind {
            MediaProviderKind::Jellyfin => {
                if let Some(ms) = seek {
                    // Jellyfin server-side seek: 1 tick = 100ns => ms * 10_000 ticks.
                    // Omit `static=true` and request MP3 stream so Jellyfin seeks cleanly for all speakers.
                    let ticks = ms.saturating_mul(10_000);
                    Ok(format!(
                        "{base}/Audio/{item_id}/stream.mp3?audioCodec=mp3&audioBitRate=192000&startTimeTicks={ticks}&api_key={key}"
                    ))
                } else {
                    Ok(format!("{base}/Audio/{item_id}/stream?static=true&api_key={key}"))
                }
            }
            MediaProviderKind::Plex => {
                let path = item_id.strip_prefix("part:").unwrap_or(item_id);
                let sep = if path.contains('?') { '&' } else { '?' };
                Ok(format!("{base}{path}{sep}X-Plex-Token={key}"))
            }
            MediaProviderKind::Fnos => {
                bail!("飞牛音乐音频流需要携带 authx 与 Cookie 鉴权，必须通过代理推流")
            }
            MediaProviderKind::Subsonic => {
                let user = server.username.as_deref().unwrap_or("admin").trim();
                if let Some(ms) = seek {
                    let sec = ms / 1000;
                    Ok(format!(
                        "{base}/rest/stream.view?id={item_id}&u={user}&p={key}&v=1.16.1&c=xa-buddy&format=mp3&timeOffset={sec}"
                    ))
                } else {
                    Ok(format!(
                        "{base}/rest/stream.view?id={item_id}&u={user}&p={key}&v=1.16.1&c=xa-buddy"
                    ))
                }
            }
        }
    }

    pub async fn fetch_audio_stream(
        &self,
        server: &MediaServerConfig,
        item_id: &str,
        range: Option<&str>,
        seek_ms: Option<u64>,
    ) -> Result<reqwest::Response> {
        if server.kind == MediaProviderKind::Fnos {
            return self.fnos_fetch_audio_stream(server, item_id, range).await;
        }
        let base = Self::normalize_base_url(&server.base_url);
        let key = server.api_key.trim();
        let seek = seek_ms.filter(|&ms| ms >= 2_000);
        let mut req = match server.kind {
            MediaProviderKind::Jellyfin => {
                let url = if let Some(ms) = seek {
                    let ticks = ms.saturating_mul(10_000);
                    format!(
                        "{base}/Audio/{item_id}/stream.mp3?audioCodec=mp3&audioBitRate=192000&startTimeTicks={ticks}"
                    )
                } else {
                    format!("{base}/Audio/{item_id}/stream?static=true")
                };
                Self::jellyfin_auth(self.http.get(&url), key)
            }
            MediaProviderKind::Plex => {
                let path = item_id.strip_prefix("part:").unwrap_or(item_id);
                let url = format!("{base}{path}");
                self.http.get(&url).header("X-Plex-Token", key)
            }
            MediaProviderKind::Subsonic => {
                let user = server.username.as_deref().unwrap_or("admin").trim();
                let url = format!("{base}/rest/stream.view");
                let mut q = vec![
                    ("id", item_id.to_string()),
                    ("u", user.to_string()),
                    ("p", key.to_string()),
                    ("v", "1.16.1".to_string()),
                    ("c", "xa-buddy".to_string()),
                ];
                if let Some(ms) = seek {
                    q.push(("format", "mp3".to_string()));
                    q.push(("timeOffset", (ms / 1000).to_string()));
                }
                self.http.get(&url).query(&q)
            }
            MediaProviderKind::Fnos => unreachable!(),
        };
        if let Some(r) = range {
            req = req.header("Range", r);
        }
        req.send()
            .await
            .map_err(|e| anyhow::anyhow!("媒体库音频流代理失败: {}", e.without_url()))
    }

    // ------------------------------------------------------------------------
    // Jellyfin
    // ------------------------------------------------------------------------
    fn jellyfin_auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
        let key = api_key.trim();
        let auth_val = format!(
            "MediaBrowser Token=\"{key}\", Client=\"xa-buddy\", Device=\"xa-server\", DeviceId=\"xa-skill-music\", Version=\"0.1.0\""
        );
        req.header("Authorization", auth_val)
            .header("X-Emby-Token", key)
    }

    async fn jellyfin_resolve_user_id(&self, server: &MediaServerConfig) -> Result<String> {
        if let Some(uid) = server.user_id.as_deref().filter(|s| !s.trim().is_empty()) {
            return Ok(uid.trim().to_string());
        }
        let base = Self::normalize_base_url(&server.base_url);
        let me_url = format!("{base}/Users/Me");
        if let Ok(resp) = Self::jellyfin_auth(self.http.get(&me_url), &server.api_key)
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(u) = resp.json::<JfUser>().await {
                    if !u.id.is_empty() {
                        return Ok(u.id);
                    }
                }
            }
        }
        let url = format!("{base}/Users");
        let resp = Self::jellyfin_auth(self.http.get(&url), &server.api_key)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Jellyfin /Users 请求失败: {}", format_reqwest_err(e)))?;
        if !resp.status().is_success() {
            bail!("Jellyfin /Users 返回 HTTP {}", resp.status());
        }
        let users: Vec<JfUser> = resp.json().await.context("parse Jellyfin /Users")?;
        users
            .into_iter()
            .next()
            .map(|u| u.id)
            .ok_or_else(|| anyhow::anyhow!("Jellyfin 服务器未找到用户"))
    }

    async fn jellyfin_list_libraries(
        &self,
        server: &MediaServerConfig,
        user_id: &str,
    ) -> Result<Vec<MediaLibraryInfo>> {
        let base = Self::normalize_base_url(&server.base_url);
        let url = format!("{base}/Users/{user_id}/Views");
        let resp = Self::jellyfin_auth(self.http.get(&url), &server.api_key)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Jellyfin /Views 请求失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Jellyfin /Views 返回 HTTP {}", resp.status());
        }
        let body: JfItemsResponse = resp.json().await.context("parse Jellyfin /Views")?;
        Ok(body
            .items
            .into_iter()
            .map(|it| MediaLibraryInfo {
                id: it.id,
                name: it.name,
                collection_type: it.collection_type.unwrap_or_default(),
            })
            .collect())
    }

    async fn jellyfin_search(
        &self,
        server: &MediaServerConfig,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackItem>> {
        let user_id = self.jellyfin_resolve_user_id(server).await?;
        let base = Self::normalize_base_url(&server.base_url);
        let parents: Vec<Option<&str>> = if server.library_ids.is_empty() {
            vec![None]
        } else {
            server.library_ids.iter().map(|s| Some(s.as_str())).collect()
        };

        let mut seen = HashSet::new();
        let mut results = Vec::new();
        let limit_str = limit.clamp(1, 100).to_string();

        for parent in parents {
            let mut params: Vec<(&str, String)> = vec![
                ("IncludeItemTypes", "Audio".to_string()),
                ("Recursive", "true".to_string()),
                ("Fields", "MediaSources,RunTimeTicks,Artists,Album".to_string()),
                ("Limit", limit_str.clone()),
            ];
            if !query.trim().is_empty() {
                params.push(("SearchTerm", query.trim().to_string()));
            } else {
                params.push(("SortBy", "Random".to_string()));
            }
            if let Some(pid) = parent {
                params.push(("ParentId", pid.to_string()));
            }
            let url = format!("{base}/Users/{user_id}/Items");
            let resp = Self::jellyfin_auth(self.http.get(&url), &server.api_key)
                .query(&params)
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("Jellyfin 搜索失败: {}", e.without_url()))?;
            if !resp.status().is_success() {
                bail!("Jellyfin 搜索返回 HTTP {}", resp.status());
            }
            let parsed: JfItemsResponse = resp.json().await?;
            for item in parsed.items {
                if seen.insert(item.id.clone()) {
                    let artist = if !item.artists.is_empty() {
                        item.artists.join(" / ")
                    } else {
                        item.album_artist.unwrap_or_default()
                    };
                    results.push(TrackItem {
                        server_id: server.id.clone(),
                        server_name: server.name.clone(),
                        item_id: item.id,
                        title: item.name,
                        artist,
                        album: item.album.unwrap_or_default(),
                        duration_sec: item.run_time_ticks.unwrap_or(0) / 10_000_000,
                    });
                }
            }
        }
        Ok(results)
    }

    async fn jellyfin_list_playlists(
        &self,
        server: &MediaServerConfig,
    ) -> Result<Vec<PlaylistInfo>> {
        let user_id = self.jellyfin_resolve_user_id(server).await?;
        let base = Self::normalize_base_url(&server.base_url);
        let url = format!("{base}/Users/{user_id}/Items");
        let resp = Self::jellyfin_auth(self.http.get(&url), &server.api_key)
            .query(&[
                ("IncludeItemTypes", "Playlist"),
                ("Recursive", "true"),
                ("Fields", "ChildCount,RunTimeTicks,MediaType"),
                ("SortBy", "SortName"),
                ("SortOrder", "Ascending"),
            ])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Jellyfin 获取播放列表失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Jellyfin 获取播放列表返回 HTTP {}", resp.status());
        }
        let parsed: JfItemsResponse = resp.json().await?;
        Ok(parsed
            .items
            .into_iter()
            .filter(|it| !matches!(it.media_type.as_deref(), Some("Video")))
            .map(|it| PlaylistInfo {
                server_id: server.id.clone(),
                server_name: server.name.clone(),
                server_kind: server.kind,
                playlist_id: it.id,
                name: it.name,
                track_count: it.child_count.unwrap_or(0) as usize,
                duration_sec: it.run_time_ticks.unwrap_or(0) / 10_000_000,
            })
            .collect())
    }

    async fn jellyfin_get_playlist_tracks(
        &self,
        server: &MediaServerConfig,
        playlist_id: &str,
    ) -> Result<Vec<TrackItem>> {
        let user_id = self.jellyfin_resolve_user_id(server).await?;
        let base = Self::normalize_base_url(&server.base_url);
        let url = format!("{base}/Playlists/{playlist_id}/Items");
        let resp = Self::jellyfin_auth(self.http.get(&url), &server.api_key)
            .query(&[
                ("UserId", user_id.as_str()),
                ("Fields", "MediaSources,RunTimeTicks,Artists,Album,MediaType"),
            ])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Jellyfin 获取歌单曲目失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Jellyfin 获取歌单曲目返回 HTTP {}", resp.status());
        }
        let parsed: JfItemsResponse = resp.json().await?;
        Ok(parsed
            .items
            .into_iter()
            .filter(|it| !matches!(it.media_type.as_deref(), Some("Video")))
            .map(|item| {
                let artist = if !item.artists.is_empty() {
                    item.artists.join(" / ")
                } else {
                    item.album_artist.unwrap_or_default()
                };
                TrackItem {
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    item_id: item.id,
                    title: item.name,
                    artist,
                    album: item.album.unwrap_or_default(),
                    duration_sec: item.run_time_ticks.unwrap_or(0) / 10_000_000,
                }
            })
            .collect())
    }

    // ------------------------------------------------------------------------
    // Plex Media Server
    // ------------------------------------------------------------------------
    async fn plex_list_libraries(&self, server: &MediaServerConfig) -> Result<Vec<MediaLibraryInfo>> {
        let base = Self::normalize_base_url(&server.base_url);
        let url = format!("{base}/library/sections");
        let resp = self
            .http
            .get(&url)
            .header("X-Plex-Token", server.api_key.trim())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Plex /library/sections 请求失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Plex 返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        let dirs = val
            .pointer("/MediaContainer/Directory")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(dirs
            .into_iter()
            .map(|d| MediaLibraryInfo {
                id: d.get("key").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                name: d.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                collection_type: d.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            })
            .collect())
    }

    async fn plex_search(
        &self,
        server: &MediaServerConfig,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackItem>> {
        let base = Self::normalize_base_url(&server.base_url);
        let url = if !query.trim().is_empty() {
            format!("{base}/hubs/search")
        } else if let Some(sec) = server.library_ids.first() {
            format!("{base}/library/sections/{sec}/all")
        } else {
            format!("{base}/hubs/search")
        };

        let mut req = self
            .http
            .get(&url)
            .header("X-Plex-Token", server.api_key.trim())
            .header("Accept", "application/json");
        if !query.trim().is_empty() {
            req = req.query(&[("query", query.trim()), ("limit", &limit.to_string())]);
        } else {
            req = req.query(&[("type", "10")]);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Plex 搜索失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Plex 搜索返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        let mut tracks = Vec::new();

        // Collect from either `/MediaContainer/Metadata` or `/MediaContainer/Hub[*]/Metadata`
        let mut candidates: Vec<&serde_json::Value> = Vec::new();
        if let Some(arr) = val.pointer("/MediaContainer/Metadata").and_then(|v| v.as_array()) {
            candidates.extend(arr.iter());
        }
        if let Some(hubs) = val.pointer("/MediaContainer/Hub").and_then(|v| v.as_array()) {
            for hub in hubs {
                if let Some(arr) = hub.get("Metadata").and_then(|v| v.as_array()) {
                    candidates.extend(arr.iter());
                }
            }
        }

        for m in candidates {
            if m.get("type").and_then(|v| v.as_str()) != Some("track") {
                continue;
            }
            let Some(part_key) = m
                .pointer("/Media/0/Part/0/key")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            tracks.push(TrackItem {
                server_id: server.id.clone(),
                server_name: server.name.clone(),
                item_id: format!("part:{part_key}"),
                title: m.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                artist: m
                    .get("grandparentTitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                album: m
                    .get("parentTitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                duration_sec: m.get("duration").and_then(|v| v.as_u64()).unwrap_or(0) / 1000,
            });
            if tracks.len() >= limit {
                break;
            }
        }
        Ok(tracks)
    }

    async fn plex_list_playlists(&self, server: &MediaServerConfig) -> Result<Vec<PlaylistInfo>> {
        let base = Self::normalize_base_url(&server.base_url);
        let url = format!("{base}/playlists");
        let resp = self
            .http
            .get(&url)
            .query(&[("playlistType", "audio")])
            .header("X-Plex-Token", server.api_key.trim())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Plex 获取播放列表失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Plex 获取播放列表返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        let items = val
            .pointer("/MediaContainer/Metadata")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .into_iter()
            .filter_map(|m| {
                let id = m.get("ratingKey")?.as_str()?.to_string();
                let name = m.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let count = m.get("leafCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let duration_sec = m.get("duration").and_then(|v| v.as_u64()).unwrap_or(0) / 1000;
                Some(PlaylistInfo {
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    server_kind: server.kind,
                    playlist_id: id,
                    name,
                    track_count: count,
                    duration_sec,
                })
            })
            .collect())
    }

    async fn plex_get_playlist_tracks(
        &self,
        server: &MediaServerConfig,
        playlist_id: &str,
    ) -> Result<Vec<TrackItem>> {
        let base = Self::normalize_base_url(&server.base_url);
        let url = format!("{base}/playlists/{playlist_id}/items");
        let resp = self
            .http
            .get(&url)
            .header("X-Plex-Token", server.api_key.trim())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Plex 获取歌单曲目失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Plex 获取歌单曲目返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        let items = val
            .pointer("/MediaContainer/Metadata")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut tracks = Vec::new();
        for m in items {
            let Some(part_key) = m
                .pointer("/Media/0/Part/0/key")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            tracks.push(TrackItem {
                server_id: server.id.clone(),
                server_name: server.name.clone(),
                item_id: format!("part:{part_key}"),
                title: m.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                artist: m
                    .get("grandparentTitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                album: m
                    .get("parentTitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                duration_sec: m.get("duration").and_then(|v| v.as_u64()).unwrap_or(0) / 1000,
            });
        }
        Ok(tracks)
    }

    // ------------------------------------------------------------------------
    // fnOS (飞牛音乐) & Subsonic / Navidrome REST API
    // ------------------------------------------------------------------------
    async fn subsonic_test_and_list(
        &self,
        server: &MediaServerConfig,
    ) -> Result<Vec<MediaLibraryInfo>> {
        let base = Self::normalize_base_url(&server.base_url);
        let user = server.username.as_deref().unwrap_or("admin").trim();
        let pass = server.api_key.trim();

        let ping_url = format!("{base}/rest/ping.view");
        let resp = self
            .http
            .get(&ping_url)
            .query(&[
                ("u", user),
                ("p", pass),
                ("v", "1.16.1"),
                ("c", "xa-buddy"),
                ("f", "json"),
            ])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Subsonic/飞牛音乐 ping 失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Subsonic/飞牛音乐 ping 返回 HTTP {}", resp.status());
        }
        let body: serde_json::Value = resp.json().await?;
        if body.pointer("/subsonic-response/status").and_then(|v| v.as_str()) != Some("ok") {
            let msg = body
                .pointer("/subsonic-response/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("鉴权失败或接口不兼容");
            bail!("Subsonic/飞牛音乐错误: {msg}");
        }

        let folders_url = format!("{base}/rest/getMusicFolders.view");
        let f_resp = self
            .http
            .get(&folders_url)
            .query(&[
                ("u", user),
                ("p", pass),
                ("v", "1.16.1"),
                ("c", "xa-buddy"),
                ("f", "json"),
            ])
            .send()
            .await;
        if let Ok(r) = f_resp {
            if let Ok(val) = r.json::<serde_json::Value>().await {
                if let Some(arr) = val
                    .pointer("/subsonic-response/musicFolders/musicFolder")
                    .and_then(|v| v.as_array())
                {
                    return Ok(arr
                        .iter()
                        .map(|f| MediaLibraryInfo {
                            id: f
                                .get("id")
                                .map(|v| v.to_string().trim_matches('"').to_string())
                                .unwrap_or_default(),
                            name: f.get("name").and_then(|v| v.as_str()).unwrap_or("音乐库").to_string(),
                            collection_type: "music".to_string(),
                        })
                        .collect());
                }
            }
        }
        Ok(vec![])
    }

    async fn subsonic_search(
        &self,
        server: &MediaServerConfig,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackItem>> {
        let base = Self::normalize_base_url(&server.base_url);
        let user = server.username.as_deref().unwrap_or("admin").trim();
        let pass = server.api_key.trim();
        let limit_s = limit.clamp(1, 100).to_string();

        let (url, params) = if !query.trim().is_empty() {
            (
                format!("{base}/rest/search3.view"),
                vec![
                    ("query", query.trim().to_string()),
                    ("songCount", limit_s),
                    ("albumCount", "0".to_string()),
                    ("artistCount", "0".to_string()),
                    ("u", user.to_string()),
                    ("p", pass.to_string()),
                    ("v", "1.16.1".to_string()),
                    ("c", "xa-buddy".to_string()),
                    ("f", "json".to_string()),
                ],
            )
        } else {
            (
                format!("{base}/rest/getRandomSongs.view"),
                vec![
                    ("size", limit_s),
                    ("u", user.to_string()),
                    ("p", pass.to_string()),
                    ("v", "1.16.1".to_string()),
                    ("c", "xa-buddy".to_string()),
                    ("f", "json".to_string()),
                ],
            )
        };

        let resp = self
            .http
            .get(&url)
            .query(&params)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Subsonic/飞牛音乐搜索失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Subsonic/飞牛音乐搜索返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        let songs = val
            .pointer("/subsonic-response/searchResult3/song")
            .or_else(|| val.pointer("/subsonic-response/randomSongs/song"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        Ok(songs
            .into_iter()
            .filter_map(|s| {
                let id = json_id_to_string(s.get("id")?)?;
                Some(TrackItem {
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    item_id: id,
                    title: s.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    artist: s.get("artist").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    album: s.get("album").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    duration_sec: s.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
                })
            })
            .collect())
    }

    async fn subsonic_list_playlists(
        &self,
        server: &MediaServerConfig,
    ) -> Result<Vec<PlaylistInfo>> {
        let base = Self::normalize_base_url(&server.base_url);
        let user = server.username.as_deref().unwrap_or("admin").trim();
        let pass = server.api_key.trim();
        let url = format!("{base}/rest/getPlaylists.view");
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("u", user),
                ("p", pass),
                ("v", "1.16.1"),
                ("c", "xa-buddy"),
                ("f", "json"),
            ])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Subsonic/飞牛音乐获取播放列表失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Subsonic/飞牛音乐获取播放列表返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        if val.pointer("/subsonic-response/status").and_then(|v| v.as_str()) != Some("ok") {
            let msg = val
                .pointer("/subsonic-response/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("获取播放列表失败");
            bail!("Subsonic/飞牛音乐错误: {msg}");
        }
        let list = val
            .pointer("/subsonic-response/playlists/playlist")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(list
            .into_iter()
            .filter_map(|p| {
                let id = json_id_to_string(p.get("id")?)?;
                Some(PlaylistInfo {
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    server_kind: server.kind,
                    playlist_id: id,
                    name: p.get("name").and_then(|v| v.as_str()).unwrap_or("未命名歌单").to_string(),
                    track_count: p.get("songCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                    duration_sec: p.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
                })
            })
            .collect())
    }

    async fn subsonic_get_playlist_tracks(
        &self,
        server: &MediaServerConfig,
        playlist_id: &str,
    ) -> Result<Vec<TrackItem>> {
        let base = Self::normalize_base_url(&server.base_url);
        let user = server.username.as_deref().unwrap_or("admin").trim();
        let pass = server.api_key.trim();
        let url = format!("{base}/rest/getPlaylist.view");
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("id", playlist_id),
                ("u", user),
                ("p", pass),
                ("v", "1.16.1"),
                ("c", "xa-buddy"),
                ("f", "json"),
            ])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Subsonic/飞牛音乐获取歌单曲目失败: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("Subsonic/飞牛音乐获取歌单曲目返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await?;
        if val.pointer("/subsonic-response/status").and_then(|v| v.as_str()) != Some("ok") {
            let msg = val
                .pointer("/subsonic-response/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("获取歌单曲目失败");
            bail!("Subsonic/飞牛音乐错误: {msg}");
        }
        let entries = val
            .pointer("/subsonic-response/playlist/entry")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|s| {
                let id = json_id_to_string(s.get("id")?)?;
                Some(TrackItem {
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    item_id: id,
                    title: s.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    artist: s.get("artist").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    album: s.get("album").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    duration_sec: s.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
                })
            })
            .collect())
    }

    // ------------------------------------------------------------------------
    // fnOS (飞牛音乐) Native REST API (/music/api/v1/* + authx + music-token)
    // ------------------------------------------------------------------------
    fn fnos_music_base(raw: &str) -> String {
        let base = Self::normalize_base_url(raw);
        if base.ends_with("/music") {
            base
        } else {
            format!("{base}/music")
        }
    }

    fn fnos_request_path(music_base: &str, api_path: &str) -> String {
        let path_prefix = music_base
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|idx| &rest[idx..]))
            .unwrap_or("")
            .trim_end_matches('/');
        format!("{path_prefix}{api_path}")
    }

    fn fnos_cookie_header(token: &str) -> String {
        format!("music-token={}", percent_encode_component(token))
    }

    async fn fnos_login(&self, server: &MediaServerConfig) -> Result<String> {
        let user = server
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("飞牛音乐需要填写登录用户名"))?;
        let pass = server.api_key.trim();
        if pass.is_empty() {
            bail!("飞牛音乐需要填写登录密码");
        }

        let music_base = Self::fnos_music_base(&server.base_url);
        let api_path = "/api/v1/user/password-login";
        let full_path = Self::fnos_request_path(&music_base, api_path);
        let url = format!("{music_base}{api_path}");

        let body_json = serde_json::json!({
            "username": user,
            "password": sha256_hex(pass),
            "deviceId": md5_hex(&format!("xa-buddy:{}", server.id)),
        });
        let body_str = serde_json::to_string(&body_json)?;
        let authx = fnos_sign_authx(&full_path, &body_str);

        let resp = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("authx", authx)
            .body(body_str)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("飞牛音乐登录请求失败: {}", format_reqwest_err(e)))?;

        if !resp.status().is_success() {
            bail!("飞牛音乐登录返回 HTTP {}", resp.status());
        }
        let val: serde_json::Value = resp
            .json()
            .await
            .context("解析飞牛音乐登录响应失败（请确认地址为飞牛 NAS 端口，如 http://IP:5666）")?;
        let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = val
                .get("msg")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("用户名或密码错误");
            bail!("飞牛音乐登录失败 (code={code}): {msg}");
        }
        let token = val
            .pointer("/data/userToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("飞牛音乐登录响应缺少 userToken"))?
            .to_string();

        if let Ok(mut cache) = self.fnos_tokens.write() {
            cache.insert(server.id.clone(), token.clone());
        }
        Ok(token)
    }

    async fn fnos_get_token(&self, server: &MediaServerConfig, force_refresh: bool) -> Result<String> {
        if !force_refresh {
            if let Ok(cache) = self.fnos_tokens.read() {
                if let Some(tok) = cache.get(&server.id) {
                    return Ok(tok.clone());
                }
            }
        }
        self.fnos_login(server).await
    }

    async fn fnos_get_json(
        &self,
        server: &MediaServerConfig,
        api_path: &str,
        params: &[(&str, String)],
    ) -> Result<serde_json::Value> {
        let music_base = Self::fnos_music_base(&server.base_url);
        let full_path = Self::fnos_request_path(&music_base, api_path);
        let url = format!("{music_base}{api_path}");
        let canon = fnos_canonical_query(params);

        for attempt in 0..2 {
            let token = self.fnos_get_token(server, attempt > 0).await?;
            let authx = fnos_sign_authx(&full_path, &canon);
            let mut req = self
                .http
                .get(&url)
                .header("authx", authx)
                .header("Cookie", Self::fnos_cookie_header(&token));
            if !params.is_empty() {
                req = req.query(params);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("飞牛音乐请求失败: {}", format_reqwest_err(e)))?;

            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            if !resp.status().is_success() {
                bail!("飞牛音乐 {api_path} 返回 HTTP {}", resp.status());
            }
            let val: serde_json::Value = resp
                .json()
                .await
                .with_context(|| format!("解析飞牛音乐 {api_path} 响应失败"))?;
            let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
            if code != 0 {
                if attempt == 0 && (code == 401 || code == 10001 || code == 10002) {
                    continue;
                }
                let msg = val
                    .get("msg")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("接口返回错误");
                bail!("飞牛音乐 {api_path} 错误 (code={code}): {msg}");
            }
            return Ok(val);
        }
        bail!("飞牛音乐鉴权重试失败")
    }

    async fn fnos_test_and_list(
        &self,
        server: &MediaServerConfig,
    ) -> Result<Vec<MediaLibraryInfo>> {
        // Always verify credentials fresh on explicit test.
        let _ = self.fnos_get_token(server, true).await?;
        let val = self
            .fnos_get_json(server, "/api/v1/shared-library/list", &[])
            .await?;
        let list = val
            .pointer("/data/list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(list
            .into_iter()
            .filter_map(|it| {
                let id = it.get("guid")?.as_str()?.to_string();
                let name = it
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| it.get("path").and_then(|v| v.as_str()))
                    .unwrap_or("飞牛音乐库")
                    .to_string();
                Some(MediaLibraryInfo {
                    id,
                    name,
                    collection_type: "music".to_string(),
                })
            })
            .collect())
    }

    fn fnos_parse_track(server: &MediaServerConfig, item: &serde_json::Value) -> Option<TrackItem> {
        let guid = item.get("guid")?.as_str()?.to_string();
        if guid.is_empty() {
            return None;
        }
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let artist = item
            .get("artists")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        let album = item
            .pointer("/album/name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let duration_ms = item
            .get("duration")
            .and_then(|v| v.as_u64())
            .or_else(|| item.pointer("/audioSpec/duration").and_then(|v| v.as_u64()))
            .unwrap_or(0);
        Some(TrackItem {
            server_id: server.id.clone(),
            server_name: server.name.clone(),
            item_id: guid,
            title,
            artist,
            album,
            duration_sec: duration_ms / 1000,
        })
    }

    async fn fnos_search(
        &self,
        server: &MediaServerConfig,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackItem>> {
        let size = limit.clamp(1, 100).to_string();
        let val = if !query.trim().is_empty() {
            self.fnos_get_json(
                server,
                "/api/v1/search/track",
                &[
                    ("q", query.trim().to_string()),
                    ("page", "1".to_string()),
                    ("size", size),
                ],
            )
            .await?
        } else {
            self.fnos_get_json(
                server,
                "/api/v1/track/list",
                &[("page", "1".to_string()), ("size", size)],
            )
            .await?
        };
        let list = val
            .pointer("/data/list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|it| Self::fnos_parse_track(server, it))
            .collect())
    }

    async fn fnos_list_playlists(&self, server: &MediaServerConfig) -> Result<Vec<PlaylistInfo>> {
        let val = self
            .fnos_get_json(server, "/api/v1/playlist/list", &[])
            .await?;
        let list = val
            .pointer("/data/list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(list
            .into_iter()
            .filter_map(|p| {
                let id = p.get("guid")?.as_str()?.to_string();
                let name = p
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("未命名歌单")
                    .to_string();
                let track_count = p.get("trackCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                Some(PlaylistInfo {
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    server_kind: server.kind,
                    playlist_id: id,
                    name,
                    track_count,
                    duration_sec: 0,
                })
            })
            .collect())
    }

    async fn fnos_get_playlist_tracks(
        &self,
        server: &MediaServerConfig,
        playlist_id: &str,
    ) -> Result<Vec<TrackItem>> {
        let mut all = Vec::new();
        let page_size = 100usize;
        for page in 1..=10 {
            let val = self
                .fnos_get_json(
                    server,
                    "/api/v1/track/playlist-detail/list",
                    &[
                        ("playlistGUID", playlist_id.to_string()),
                        ("page", page.to_string()),
                        ("size", page_size.to_string()),
                    ],
                )
                .await?;
            let total = val
                .pointer("/data/total")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let list = val
                .pointer("/data/list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let got = list.len();
            all.extend(list.iter().filter_map(|it| Self::fnos_parse_track(server, it)));
            if got < page_size || all.len() >= total {
                break;
            }
        }
        Ok(all)
    }

    async fn fnos_fetch_audio_stream(
        &self,
        server: &MediaServerConfig,
        item_id: &str,
        range: Option<&str>,
    ) -> Result<reqwest::Response> {
        let music_base = Self::fnos_music_base(&server.base_url);
        let api_path = "/api/v1/track/stream";
        let full_path = Self::fnos_request_path(&music_base, api_path);
        let url = format!("{music_base}{api_path}");
        let params = vec![("guid", item_id.to_string())];
        let canon = fnos_canonical_query(&params);

        for attempt in 0..2 {
            let token = self.fnos_get_token(server, attempt > 0).await?;
            let authx = fnos_sign_authx(&full_path, &canon);
            let mut req = self
                .http
                .get(&url)
                .query(&params)
                .header("authx", authx)
                .header("Cookie", Self::fnos_cookie_header(&token));
            if let Some(r) = range {
                req = req.header("Range", r);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("飞牛音乐音频流代理失败: {}", e.without_url()))?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            return Ok(resp);
        }
        bail!("飞牛音乐音频流鉴权失败")
    }
}

fn json_id_to_string(v: &serde_json::Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    } else if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    } else if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    None
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfUser {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfItemsResponse {
    #[serde(default)]
    items: Vec<JfItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfItem {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    collection_type: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    child_count: Option<u64>,
    #[serde(default)]
    artists: Vec<String>,
    #[serde(default)]
    album_artist: Option<String>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    run_time_ticks: Option<u64>,
}

fn format_reqwest_err(err: reqwest::Error) -> String {
    use std::error::Error as StdError;
    let err = err.without_url();
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !parts.last().is_some_and(|p| p == &s) {
            parts.push(s);
        }
        cur = src.source();
    }
    parts.join(": ")
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn fnos_canonical_query(params: &[(&str, String)]) -> String {
    let mut filtered: Vec<(&str, &str)> = params
        .iter()
        .filter(|(_, v)| v != "undefined" && v != "null")
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    filtered.sort_by(|a, b| a.0.cmp(b.0));
    filtered
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn fnos_sign_authx(request_path: &str, data_str: &str) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let nonce = 100_000u64 + ((uuid::Uuid::new_v4().as_u128() as u64) % 900_000);
    let data_hash = md5_hex(data_str);
    let signing_text = format!(
        "{FNOS_AUTHX_PREFIX}_{request_path}_{nonce}_{now_ms}_{data_hash}_{FNOS_MUSIC_API_KEY}"
    );
    let sign = md5_hex(&signing_text);
    format!("nonce={nonce}&timestamp={now_ms}&sign={sign}")
}

fn percent_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

/// Pure-Rust RFC 1321 MD5 hex digest (used exclusively for fnOS `authx` protocol compatibility).
fn md5_hex(input: &str) -> String {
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

    let mut msg = input.as_bytes().to_vec();
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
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

    let mut out = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{MediaClient, fnos_canonical_query, md5_hex, sha256_hex};

    #[test]
    fn md5_and_sha256_match_standard_vectors() {
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex("page=1&size=50"), "6da002d7fdcb7a848138cca7cb81d927");
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn fnos_url_and_canonical_query_work() {
        assert_eq!(
            MediaClient::fnos_music_base("http://10.0.0.129:5666"),
            "http://10.0.0.129:5666/music"
        );
        assert_eq!(
            MediaClient::fnos_music_base("http://10.0.0.129:5666/music/"),
            "http://10.0.0.129:5666/music"
        );
        assert_eq!(
            MediaClient::fnos_request_path("http://10.0.0.129:5666/music", "/api/v1/playlist/list"),
            "/music/api/v1/playlist/list"
        );
        assert_eq!(
            fnos_canonical_query(&[("size", "50".into()), ("page", "1".into())]),
            "page=1&size=50"
        );
    }
}
