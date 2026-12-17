mod providers;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path, Query};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;
use xa_skill_sdk::{
    xa_skill, Action, AudioSource, Config, ConfigStore, Devices, Executor, MediaEvent,
    MediaEventKind, MediaSession, Voice, VoiceAction,
};

use crate::providers::{
    MediaClient, MediaProviderKind, MediaServerConfig, PlaylistInfo, TrackItem,
};

const STREAM_TOKEN_TTL: Duration = Duration::from_secs(2 * 3600);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum StreamMode {
    #[default]
    Direct,
    Proxy,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum LoopMode {
    #[default]
    List,
    Single,
    Shuffle,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct MusicConfig {
    #[serde(default)]
    stream_mode: StreamMode,
    #[serde(default)]
    default_device_id: Option<String>,
    #[serde(default)]
    servers: Vec<MediaServerConfig>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct DeviceQueueState {
    tracks: Vec<TrackItem>,
    current_index: usize,
    loop_mode: LoopMode,
    /// Active Core media session ID when this skill holds media focus on the device.
    #[serde(default)]
    session_id: Option<String>,
    /// True when paused/stopped by user or after receiving `focus_lost`.
    paused_or_stopped: bool,
}

impl DeviceQueueState {
    fn current(&self) -> Option<&TrackItem> {
        self.tracks.get(self.current_index)
    }

    fn advance_next(&mut self) -> Option<&TrackItem> {
        if self.tracks.is_empty() {
            return None;
        }
        match self.loop_mode {
            LoopMode::Single => {}
            LoopMode::List => {
                self.current_index = (self.current_index + 1) % self.tracks.len();
            }
            LoopMode::Shuffle => {
                if self.tracks.len() > 1 {
                    let seed = Uuid::new_v4().as_u128() as usize;
                    let mut next = seed % self.tracks.len();
                    if next == self.current_index {
                        next = (next + 1) % self.tracks.len();
                    }
                    self.current_index = next;
                }
            }
        }
        self.tracks.get(self.current_index)
    }

    fn advance_prev(&mut self) -> Option<&TrackItem> {
        if self.tracks.is_empty() {
            return None;
        }
        if self.current_index == 0 {
            self.current_index = self.tracks.len() - 1;
        } else {
            self.current_index -= 1;
        }
        self.tracks.get(self.current_index)
    }
}

struct StreamTokenEntry {
    server_id: String,
    item_id: String,
    seek_ms: Option<u64>,
    expires_at: Instant,
}

#[derive(Clone)]
struct MusicSkill {
    config: Arc<RwLock<MusicConfig>>,
    queues: Arc<RwLock<HashMap<String, DeviceQueueState>>>,
    tokens: Arc<RwLock<HashMap<String, StreamTokenEntry>>>,
    client: MediaClient,
    playlist_regex: Regex,
    play_regex: Regex,
}

impl MusicSkill {
    fn play_query<'a>(&self, text: &'a str) -> Option<&'a str> {
        let query = if matches!(
            text,
            "本地播放音乐"
                | "本地播放歌曲"
                | "本地播放"
                | "播放本地音乐"
                | "播放本地歌曲"
                | "播放本地"
        ) {
            ""
        } else if let Some(caps) = self.play_regex.captures(text) {
            caps.get(1).map(|m| m.as_str().trim()).unwrap_or("")
        } else {
            return None;
        };
        Some(query)
    }

    fn new() -> Result<Self> {
        Ok(Self {
            config: Arc::new(RwLock::new(MusicConfig::default())),
            queues: Arc::new(RwLock::new(HashMap::new())),
            tokens: Arc::new(RwLock::new(HashMap::new())),
            client: MediaClient::new()?,
            playlist_regex: Regex::new(
                r"^(?:请)?(?:帮我)?(?:本地(?:播放|放|听)(?:歌单|播放列表)|(?:播放|放|听)本地(?:歌单|播放列表))(.+)$",
            )
            .expect("valid playlist regex"),
            play_regex: Regex::new(
                r"^(?:请)?(?:帮我)?(?:本地(?:播放歌曲|播放音乐|播放|放一首|点歌|点播|听)|(?:播放|放一首|点歌|点播|听)本地(?:歌曲|音乐)?)(.+)$",
            )
            .expect("valid play regex"),
        })
    }

    /// Resolves `""` or `"default"` to the actual online speaker `device_id` via Core API
    /// so Web UI playback queues share the exact same key as `track_finished` events
    /// and voice commands.
    async fn resolve_target_device_id(
        &self,
        devices: &Devices,
        requested: Option<String>,
    ) -> String {
        let configured = requested
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .default_device_id
                    .clone()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        if let Some(id) = configured {
            if !id.eq_ignore_ascii_case("default") {
                return id;
            }
        }
        if let Ok(devices) = devices.list().await {
            if let Some(online) = devices.iter().find(|d| d.online && !d.hidden) {
                return online.device_id.clone();
            }
            if let Some(online) = devices.iter().find(|d| d.online) {
                return online.device_id.clone();
            }
            if let Some(first) = devices.first() {
                return first.device_id.clone();
            }
        }
        "default".to_string()
    }

    async fn list_all_playlists(
        &self,
        server_filter: Option<&str>,
    ) -> (Vec<PlaylistInfo>, Vec<String>) {
        let servers: Vec<MediaServerConfig> = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers
                .iter()
                .filter(|s| s.enabled && server_filter.map(|f| f == s.id).unwrap_or(true))
                .cloned()
                .collect()
        };

        let mut all = Vec::new();
        let mut errors = Vec::new();
        for srv in &servers {
            match self.client.list_playlists(srv).await {
                Ok(mut lists) => all.append(&mut lists),
                Err(err) => {
                    warn!(server_id = %srv.id, kind = ?srv.kind, error = %err, "media server list_playlists failed");
                    errors.push(format!("{}: {err}", srv.name));
                }
            }
        }
        (all, errors)
    }

    async fn fetch_playlist_tracks(
        &self,
        server_id: &str,
        playlist_id: &str,
    ) -> Result<Vec<TrackItem>> {
        let server = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers
                .iter()
                .find(|s| s.id == server_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("media server `{server_id}` not found"))?
        };
        self.client.get_playlist_tracks(&server, playlist_id).await
    }

    async fn search_all_servers(
        &self,
        query: &str,
        server_filter: Option<&str>,
    ) -> Result<Vec<TrackItem>> {
        let servers: Vec<MediaServerConfig> = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers
                .iter()
                .filter(|s| s.enabled && server_filter.map(|f| f == s.id).unwrap_or(true))
                .cloned()
                .collect()
        };

        let mut all = Vec::new();
        for srv in &servers {
            match self.client.search_audio(srv, query, 25).await {
                Ok(mut tracks) => all.append(&mut tracks),
                Err(err) => {
                    warn!(server_id = %srv.id, kind = ?srv.kind, error = %err, "media server search failed");
                }
            }
        }
        Ok(all)
    }

    async fn playback_source(
        &self,
        track: &TrackItem,
        seek_ms: Option<u64>,
    ) -> Result<AudioSource> {
        let (mode, server) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            let srv = cfg
                .servers
                .iter()
                .find(|s| s.id == track.server_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("media server `{}` not found", track.server_id))?;
            (cfg.stream_mode, srv)
        };

        let must_proxy = server.kind == MediaProviderKind::Fnos;
        if mode == StreamMode::Proxy || must_proxy {
            return Ok(AudioSource::stream(self.issue_stream_token(
                &server.id,
                &track.item_id,
                seek_ms,
            )));
        }
        let url = self
            .client
            .build_direct_stream_url(&server, &track.item_id, seek_ms)
            .await?;
        Ok(AudioSource::Url { url, direct: true })
    }

    fn issue_stream_token(&self, server_id: &str, item_id: &str, seek_ms: Option<u64>) -> String {
        let now = Instant::now();
        let token = Uuid::new_v4().to_string();
        let mut guard = self.tokens.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| v.expires_at > now);
        guard.insert(
            token.clone(),
            StreamTokenEntry {
                server_id: server_id.to_string(),
                item_id: item_id.to_string(),
                seek_ms,
                expires_at: now + STREAM_TOKEN_TTL,
            },
        );
        token
    }

    async fn play_track_on_device(
        &self,
        executor: &Executor,
        device_id: &str,
        track: &TrackItem,
        seek_ms: Option<u64>,
    ) -> Result<()> {
        let action = self.track_action(device_id, track, seek_ms).await?;
        let outcome = executor.execute(device_id, vec![action]).await?;
        self.bind_session(device_id, outcome.media_session_id);
        Ok(())
    }
    fn bind_session(&self, device_id: &str, session: Option<String>) {
        if let Some(st) = self
            .queues
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(device_id)
        {
            st.paused_or_stopped = false;
            st.session_id = session;
        }
    }
    async fn voice_track(
        &self,
        device_id: &str,
        track: &TrackItem,
        session: MediaSession,
    ) -> Result<Option<Vec<Action>>> {
        let action = self.track_action(device_id, track, None).await?;
        self.bind_session(device_id, session.0);
        Ok(Some(vec![action]))
    }
    async fn track_action(
        &self,
        device_id: &str,
        track: &TrackItem,
        seek_ms: Option<u64>,
    ) -> Result<Action> {
        let source = self.playback_source(track, seek_ms).await?;
        let display_title = if track.artist.trim().is_empty() {
            track.title.clone()
        } else {
            format!("{} - {}", track.artist, track.title)
        };
        info!(
            %device_id,
            server_id = %track.server_id,
            server_name = %track.server_name,
            title = %track.title,
            artist = %track.artist,
            seek_ms = ?seek_ms,
            "preparing music track"
        );
        Ok(VoiceAction::PlayMedia {
            source,
            title: display_title,
            duration_sec: (track.duration_sec > 0).then_some(track.duration_sec),
            seek_ms,
            resumable: true,
        }
        .into())
    }
}
#[xa_skill]
impl MusicSkill {
    #[init]
    fn init() -> Result<Self> {
        Self::new()
    }

    #[on_config_change]
    fn configure(&self, Config(loaded): Config<MusicConfig>) -> Result<()> {
        let count = loaded.servers.len();
        {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            *guard = loaded;
        }
        info!(servers = count, "music skill config loaded");
        Ok(())
    }

    #[on_voice]
    async fn on_voice(&self, req: Voice, reservation: MediaSession) -> Result<Option<Vec<Action>>> {
        let text = req.text.trim();

        // Loop mode commands
        if text.contains("本地单曲循环") {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            q.entry(req.device_id.clone()).or_default().loop_mode = LoopMode::Single;
            return Ok(Some(vec![Action::speak("已切换为单曲循环")]));
        }
        if text.contains("本地列表循环") {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            q.entry(req.device_id.clone()).or_default().loop_mode = LoopMode::List;
            return Ok(Some(vec![Action::speak("已切换为列表循环")]));
        }
        if text.contains("本地随机播放") {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            q.entry(req.device_id.clone()).or_default().loop_mode = LoopMode::Shuffle;
            return Ok(Some(vec![Action::speak("已切换为随机播放")]));
        }

        // Playback transport commands (pause / stop / resume)
        if text.contains("本地停止")
            || text.contains("停止本地")
            || text.contains("本地音乐停止")
            || text.contains("关闭本地音乐")
        {
            {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(req.device_id.clone()).or_default();
                entry.paused_or_stopped = true;
                entry.session_id = None;
            }
            return Ok(Some(vec![Action::stop()]));
        }
        if text.contains("本地暂停") || text.contains("暂停本地") || text.contains("本地音乐暂停")
        {
            {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                q.entry(req.device_id.clone())
                    .or_default()
                    .paused_or_stopped = true;
            }
            return Ok(Some(vec![Action::pause()]));
        }
        if text.contains("本地继续") || text.contains("继续本地") {
            let current_if_no_session = {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(req.device_id.clone()).or_default();
                entry.paused_or_stopped = false;
                if entry.session_id.is_none() {
                    entry.current().cloned()
                } else {
                    None
                }
            };
            return match current_if_no_session {
                Some(track) => self.voice_track(&req.device_id, &track, reservation).await,
                None => Ok(Some(vec![Action::resume()])),
            };
        }
        // Next / Previous track
        if text.contains("本地下一首") || text.contains("本地切歌") {
            let next = {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                q.get_mut(&req.device_id).and_then(|st| {
                    st.paused_or_stopped = false;
                    st.advance_next().cloned()
                })
            };
            let Some(track) = next else {
                return Ok(Some(vec![Action::speak("当前播放队列为空")]));
            };
            return self.voice_track(&req.device_id, &track, reservation).await;
        }
        if text.contains("本地上一首") {
            let prev = {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                q.get_mut(&req.device_id).and_then(|st| {
                    st.paused_or_stopped = false;
                    st.advance_prev().cloned()
                })
            };
            let Some(track) = prev else {
                return Ok(Some(vec![Action::speak("当前播放队列为空")]));
            };
            return self.voice_track(&req.device_id, &track, reservation).await;
        }

        // Play remote playlist by name (e.g. "本地播放歌单 我的最爱" / "播放本地播放列表 轻音乐")
        if let Some(caps) = self.playlist_regex.captures(text) {
            let playlist_query = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            let has_servers = {
                let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
                cfg.servers.iter().any(|s| s.enabled)
            };
            if !has_servers {
                return Ok(Some(vec![Action::speak("请先在技能中心添加音乐媒体库")]));
            }
            let (playlists, _) = self.list_all_playlists(None).await;
            let q_lower = playlist_query.to_lowercase();
            let matched = playlists
                .iter()
                .find(|p| p.name.to_lowercase() == q_lower)
                .or_else(|| {
                    playlists
                        .iter()
                        .find(|p| p.name.to_lowercase().contains(&q_lower))
                })
                .cloned();
            let Some(pl) = matched else {
                return Ok(Some(vec![Action::speak(format!(
                    "在音乐库中未找到歌单{playlist_query}"
                ))]));
            };
            let tracks = self
                .fetch_playlist_tracks(&pl.server_id, &pl.playlist_id)
                .await?;
            let Some(first) = tracks.first().cloned() else {
                return Ok(Some(vec![Action::speak(format!("歌单{}为空", pl.name))]));
            };
            {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(req.device_id.clone()).or_default();
                entry.tracks = tracks;
                entry.current_index = 0;
                entry.paused_or_stopped = false;
            }
            return self.voice_track(&req.device_id, &first, reservation).await;
        }

        // Play / Search query
        let Some(query) = self.play_query(text) else {
            return Ok(None);
        };

        let has_servers = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers.iter().any(|s| s.enabled)
        };
        if !has_servers {
            return Ok(Some(vec![Action::speak("请先在技能中心添加音乐媒体库")]));
        }

        let tracks = self.search_all_servers(query, None).await?;
        let Some(first) = tracks.first().cloned() else {
            return Ok(Some(vec![Action::speak(format!(
                "在音乐库中未找到{query}"
            ))]));
        };

        {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            let entry = q.entry(req.device_id.clone()).or_default();
            entry.tracks = tracks;
            entry.current_index = 0;
            entry.paused_or_stopped = false;
        }

        self.voice_track(&req.device_id, &first, reservation).await
    }

    #[on_media]
    async fn on_media(&self, req: MediaEvent) -> Result<Option<Action>> {
        let (track, seek) = {
            let mut queues = self.queues.write().unwrap_or_else(|e| e.into_inner());
            let Some(q) = queues.get_mut(&req.device_id) else {
                return Ok(None);
            };
            if q.session_id.as_deref() != Some(&req.session_id) {
                return Ok(None);
            }
            match req.kind {
                MediaEventKind::FocusLost { .. } => {
                    q.session_id = None;
                    q.paused_or_stopped = true;
                    return Ok(None);
                }
                _ if q.paused_or_stopped => return Ok(None),
                MediaEventKind::TrackFinished => (q.advance_next().cloned(), None),
                MediaEventKind::ResumeRequested { position_ms } => {
                    (q.current().cloned(), position_ms)
                }
            }
        };
        let Some(track) = track else { return Ok(None) };
        Ok(Some(self.track_action(&req.device_id, &track, seek).await?))
    }

    #[get("/servers")]
    async fn api_list_servers(&self) -> impl IntoResponse {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        let servers: Vec<MaskedServer> = cfg
            .servers
            .iter()
            .map(|s| MaskedServer {
                id: s.id.clone(),
                name: s.name.clone(),
                kind: s.kind,
                base_url: s.base_url.clone(),
                api_key_masked: mask_key(&s.api_key),
                username: s.username.clone(),
                user_id: s.user_id.clone(),
                library_ids: s.library_ids.clone(),
                enabled: s.enabled,
            })
            .collect();
        Json(serde_json::json!({ "servers": servers }))
    }

    #[post("/servers")]
    async fn api_upsert_server(
        &self,
        store: ConfigStore,
        Json(req): Json<UpsertServerReq>,
    ) -> impl IntoResponse {
        let base_url = MediaClient::normalize_base_url(&req.base_url);
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::json!({ "error": "base_url must start with http:// or https://" }),
                ),
            )
                .into_response();
        }

        let id = req
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("lib-{}", &Uuid::new_v4().to_string()[..8]));

        let clean_username = req
            .username
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        let clean_user_id = req
            .user_id
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());

        let updated_cfg = {
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cfg.servers.iter_mut().find(|s| s.id == id) {
                existing.name = req.name.trim().to_string();
                existing.kind = req.kind;
                existing.base_url = base_url;
                if let Some(k) = req
                    .api_key
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                {
                    existing.api_key = k;
                }
                existing.username = clean_username;
                existing.user_id = clean_user_id;
                existing.library_ids = req.library_ids;
                existing.enabled = req.enabled;
            } else {
                let Some(api_key) = req
                    .api_key
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "api_key / token / 密码不能为空" })),
                    )
                        .into_response();
                };
                cfg.servers.push(MediaServerConfig {
                    id: id.clone(),
                    name: req.name.trim().to_string(),
                    kind: req.kind,
                    base_url,
                    api_key,
                    username: clean_username,
                    user_id: clean_user_id,
                    library_ids: req.library_ids,
                    enabled: req.enabled,
                });
            }
            cfg.clone()
        };

        if let Err(err) = store.save(&updated_cfg) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }

        (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "id": id })),
        )
            .into_response()
    }

    #[delete("/servers/{id}")]
    async fn api_delete_server(
        &self,
        store: ConfigStore,
        Path(id): Path<String>,
    ) -> impl IntoResponse {
        let (removed, updated_cfg) = {
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            let before = cfg.servers.len();
            cfg.servers.retain(|s| s.id != id);
            (cfg.servers.len() != before, cfg.clone())
        };
        if !removed {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": format!("server `{id}` not found") })),
            )
                .into_response();
        }
        if let Err(err) = store.save(&updated_cfg) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Json(serde_json::json!({ "deleted": true })).into_response()
    }

    #[post("/servers/{id}/test")]
    async fn api_test_server(&self, Path(id): Path<String>) -> impl IntoResponse {
        let srv = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers.iter().find(|s| s.id == id).cloned()
        };
        let Some(srv) = srv else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": format!("server `{id}` not found") })),
            )
                .into_response();
        };

        match self.client.test_and_list_libraries(&srv).await {
            Ok((user_id, libs)) => Json(serde_json::json!({
                "ok": true,
                "kind": srv.kind,
                "user_id": user_id,
                "libraries": libs,
            }))
            .into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }

    #[get("/settings")]
    async fn api_get_settings(&self) -> impl IntoResponse {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        Json(SettingsPayload {
            stream_mode: cfg.stream_mode,
            default_device_id: cfg.default_device_id.clone(),
        })
    }

    #[put("/settings")]
    async fn api_put_settings(
        &self,
        store: ConfigStore,
        Json(req): Json<SettingsPayload>,
    ) -> impl IntoResponse {
        let updated = {
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            cfg.stream_mode = req.stream_mode;
            cfg.default_device_id = req.default_device_id.filter(|s| !s.trim().is_empty());
            cfg.clone()
        };
        if let Err(err) = store.save(&updated) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Json(serde_json::json!({ "ok": true })).into_response()
    }

    #[get("/search")]
    async fn api_search(&self, Query(params): Query<SearchQuery>) -> impl IntoResponse {
        match self
            .search_all_servers(&params.q, params.server_id.as_deref())
            .await
        {
            Ok(tracks) => Json(serde_json::json!({ "tracks": tracks })).into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }

    #[get("/playlists")]
    async fn api_list_playlists(&self, Query(params): Query<PlaylistsQuery>) -> impl IntoResponse {
        let filter = params
            .server_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (playlists, errors) = self.list_all_playlists(filter).await;
        Json(serde_json::json!({
            "playlists": playlists,
            "errors": errors,
        }))
    }

    #[get("/playlists/{server_id}/{playlist_id}/tracks")]
    async fn api_get_playlist_tracks(
        &self,
        Path((server_id, playlist_id)): Path<(String, String)>,
    ) -> impl IntoResponse {
        match self.fetch_playlist_tracks(&server_id, &playlist_id).await {
            Ok(tracks) => Json(serde_json::json!({ "tracks": tracks })).into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }

    #[post("/playlists/{server_id}/{playlist_id}/play")]
    async fn api_play_playlist(
        &self,
        executor: Executor,
        devices: Devices,
        Path((server_id, playlist_id)): Path<(String, String)>,
        Json(req): Json<PlayPlaylistReq>,
    ) -> impl IntoResponse {
        let tracks = match self.fetch_playlist_tracks(&server_id, &playlist_id).await {
            Ok(t) => t,
            Err(err) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        };
        if tracks.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "该远端播放列表为空" })),
            )
                .into_response();
        }

        let dev = self.resolve_target_device_id(&devices, req.device_id).await;

        let idx = if req.shuffle {
            (Uuid::new_v4().as_u128() as usize) % tracks.len()
        } else {
            req.start_index.min(tracks.len() - 1)
        };
        let target = tracks[idx].clone();
        let count = tracks.len();

        {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            let entry = q.entry(dev.clone()).or_default();
            entry.tracks = tracks;
            entry.current_index = idx;
            entry.paused_or_stopped = false;
            if req.shuffle {
                entry.loop_mode = LoopMode::Shuffle;
            }
        }

        match self
            .play_track_on_device(&executor, &dev, &target, None)
            .await
        {
            Ok(()) => Json(serde_json::json!({
                "ok": true,
                "playing": target,
                "track_count": count,
            }))
            .into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }

    #[get("/queue")]
    async fn api_get_queue(
        &self,
        devices: Devices,
        Query(params): Query<DeviceQuery>,
    ) -> impl IntoResponse {
        let dev = self
            .resolve_target_device_id(&devices, params.device_id)
            .await;
        let state = self
            .queues
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&dev)
            .cloned()
            .unwrap_or_default();
        Json(serde_json::json!({
            "device_id": dev,
            "current": state.current().cloned(),
            "current_index": state.current_index,
            "loop_mode": state.loop_mode,
            "tracks": state.tracks,
        }))
    }

    #[post("/play")]
    async fn api_play(
        &self,
        executor: Executor,
        devices: Devices,
        Json(req): Json<PlayReq>,
    ) -> impl IntoResponse {
        if req.tracks.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "tracks list must not be empty" })),
            )
                .into_response();
        }
        let dev = self.resolve_target_device_id(&devices, req.device_id).await;
        let idx = req.start_index.min(req.tracks.len() - 1);
        let target = req.tracks[idx].clone();

        {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            let entry = q.entry(dev.clone()).or_default();
            entry.tracks = req.tracks;
            entry.current_index = idx;
            entry.paused_or_stopped = false;
        }

        match self
            .play_track_on_device(&executor, &dev, &target, None)
            .await
        {
            Ok(()) => Json(serde_json::json!({ "ok": true, "playing": target })).into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }

    #[post("/queue/control")]
    async fn api_queue_control(
        &self,
        executor: Executor,
        devices: Devices,
        Json(req): Json<QueueCtrlReq>,
    ) -> impl IntoResponse {
        let dev = self.resolve_target_device_id(&devices, req.device_id).await;

        match req.action.as_str() {
            "next" => {
                let next = {
                    let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                    q.get_mut(&dev).and_then(|s| {
                        s.paused_or_stopped = false;
                        s.advance_next().cloned()
                    })
                };
                let Some(track) = next else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "queue is empty" })),
                    )
                        .into_response();
                };
                match self
                    .play_track_on_device(&executor, &dev, &track, None)
                    .await
                {
                    Ok(()) => {
                        Json(serde_json::json!({ "ok": true, "playing": track })).into_response()
                    }
                    Err(err) => (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": err.to_string() })),
                    )
                        .into_response(),
                }
            }
            "prev" => {
                let prev = {
                    let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                    q.get_mut(&dev).and_then(|s| {
                        s.paused_or_stopped = false;
                        s.advance_prev().cloned()
                    })
                };
                let Some(track) = prev else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "queue is empty" })),
                    )
                        .into_response();
                };
                match self
                    .play_track_on_device(&executor, &dev, &track, None)
                    .await
                {
                    Ok(()) => {
                        Json(serde_json::json!({ "ok": true, "playing": track })).into_response()
                    }
                    Err(err) => (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": err.to_string() })),
                    )
                        .into_response(),
                }
            }
            "jump" => {
                let Some(idx) = req.index else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "index is required" })),
                    )
                        .into_response();
                };
                let target = {
                    let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                    q.get_mut(&dev).and_then(|s| {
                        if idx < s.tracks.len() {
                            s.current_index = idx;
                            s.paused_or_stopped = false;
                            s.tracks.get(idx).cloned()
                        } else {
                            None
                        }
                    })
                };
                let Some(track) = target else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "track index out of range" })),
                    )
                        .into_response();
                };
                match self
                    .play_track_on_device(&executor, &dev, &track, None)
                    .await
                {
                    Ok(()) => {
                        Json(serde_json::json!({ "ok": true, "playing": track })).into_response()
                    }
                    Err(err) => (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": err.to_string() })),
                    )
                        .into_response(),
                }
            }
            "stop" => {
                {
                    let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                    let entry = q.entry(dev.clone()).or_default();
                    entry.paused_or_stopped = true;
                    entry.tracks.clear();
                    entry.current_index = 0;
                    entry.session_id = None;
                }
                match executor.execute(&dev, vec![Action::stop()]).await {
                    Ok(_) => Json(serde_json::json!({ "ok": true })).into_response(),
                    Err(err) => (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": err.to_string() })),
                    )
                        .into_response(),
                }
            }
            "pause" | "play" => {
                let is_pause = req.action == "pause";
                let replay_if_unowned = {
                    let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                    let entry = q.entry(dev.clone()).or_default();
                    entry.paused_or_stopped = is_pause;
                    if !is_pause && entry.session_id.is_none() {
                        entry.current().cloned()
                    } else {
                        None
                    }
                };
                if let Some(track) = replay_if_unowned {
                    match self
                        .play_track_on_device(&executor, &dev, &track, None)
                        .await
                    {
                        Ok(_) => Json(serde_json::json!({ "ok": true })).into_response(),
                        Err(err) => (
                            StatusCode::BAD_GATEWAY,
                            Json(serde_json::json!({ "error": err.to_string() })),
                        )
                            .into_response(),
                    }
                } else {
                    let action = if is_pause {
                        VoiceAction::Pause {}
                    } else {
                        VoiceAction::Resume {}
                    };
                    match executor.execute(&dev, vec![action.into()]).await {
                        Ok(_) => Json(serde_json::json!({ "ok": true })).into_response(),
                        Err(err) => (
                            StatusCode::BAD_GATEWAY,
                            Json(serde_json::json!({ "error": err.to_string() })),
                        )
                            .into_response(),
                    }
                }
            }
            "loop_mode" => {
                let Some(mode) = req.loop_mode else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "loop_mode is required" })),
                    )
                        .into_response();
                };
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                q.entry(dev).or_default().loop_mode = mode;
                Json(serde_json::json!({ "ok": true, "loop_mode": mode })).into_response()
            }
            other => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("unknown action `{other}`") })),
            )
                .into_response(),
        }
    }

    #[audio("/{token}")]
    async fn api_stream_proxy(&self, Path(token): Path<String>, headers: HeaderMap) -> Response {
        let entry = {
            let now = Instant::now();
            let guard = self.tokens.read().unwrap_or_else(|e| e.into_inner());
            guard
                .get(&token)
                .filter(|e| e.expires_at > now)
                .map(|e| (e.server_id.clone(), e.item_id.clone(), e.seek_ms))
        };
        let Some((server_id, item_id, seek_ms)) = entry else {
            warn!(token_prefix = %token.chars().take(8).collect::<String>(), "stream proxy rejected invalid or expired token");
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "invalid or expired stream token" })),
            )
                .into_response();
        };

        let srv = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers.iter().find(|s| s.id == server_id).cloned()
        };
        let Some(srv) = srv else {
            warn!(%server_id, %item_id, "stream proxy media server not found");
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "media server not found" })),
            )
                .into_response();
        };

        let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
        info!(%server_id, kind = ?srv.kind, %item_id, range = ?range, "stream proxy request from speaker");
        let upstream = match self
            .client
            .fetch_audio_stream(&srv, &item_id, range, seek_ms)
            .await
        {
            Ok(r) => r,
            Err(err) => {
                warn!(%server_id, %item_id, error = %err, "stream proxy upstream fetch failed");
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        };

        let status = upstream.status();
        let ct = upstream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-");
        let cl = upstream
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-");
        info!(%server_id, %item_id, %status, content_type = %ct, content_length = %cl, "stream proxy serving audio");
        let mut out_headers = HeaderMap::new();
        for name in [
            "content-type",
            "content-length",
            "content-range",
            "accept-ranges",
        ] {
            if let Some(val) = upstream.headers().get(name) {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_bytes(val.as_bytes()),
                ) {
                    out_headers.insert(hn, hv);
                }
            }
        }

        let mut resp = Response::new(Body::from_stream(upstream.bytes_stream()));
        *resp.status_mut() = status;
        *resp.headers_mut() = out_headers;
        resp
    }
}
#[derive(Serialize)]
struct MaskedServer {
    id: String,
    name: String,
    kind: MediaProviderKind,
    base_url: String,
    api_key_masked: String,
    username: Option<String>,
    user_id: Option<String>,
    library_ids: Vec<String>,
    enabled: bool,
}

fn mask_key(key: &str) -> String {
    if key.len() <= 6 {
        "***".to_string()
    } else {
        format!("{}***{}", &key[..3], &key[key.len() - 3..])
    }
}

#[derive(Debug, Deserialize)]
struct UpsertServerReq {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    kind: MediaProviderKind,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    library_ids: Vec<String>,
    #[serde(default = "default_true_val")]
    enabled: bool,
}

fn default_true_val() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
struct SettingsPayload {
    stream_mode: StreamMode,
    default_device_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    server_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct PlaylistsQuery {
    #[serde(default)]
    server_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct PlayPlaylistReq {
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    start_index: usize,
    #[serde(default)]
    shuffle: bool,
}

#[derive(Debug, Deserialize, Default)]
struct DeviceQuery {
    #[serde(default)]
    device_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlayReq {
    #[serde(default)]
    device_id: Option<String>,
    tracks: Vec<TrackItem>,
    #[serde(default)]
    start_index: usize,
}

#[derive(Debug, Deserialize)]
struct QueueCtrlReq {
    #[serde(default)]
    device_id: Option<String>,
    action: String,
    #[serde(default)]
    loop_mode: Option<LoopMode>,
    #[serde(default)]
    index: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_advances_list_and_single_modes() {
        let mut q = DeviceQueueState {
            tracks: vec![
                TrackItem {
                    server_id: "s1".into(),
                    server_name: "Demo".into(),
                    item_id: "1".into(),
                    title: "A".into(),
                    artist: "X".into(),
                    album: "".into(),
                    duration_sec: 100,
                },
                TrackItem {
                    server_id: "s1".into(),
                    server_name: "Demo".into(),
                    item_id: "2".into(),
                    title: "B".into(),
                    artist: "Y".into(),
                    album: "".into(),
                    duration_sec: 120,
                },
            ],
            current_index: 0,
            loop_mode: LoopMode::List,
            session_id: Some("ms-1".into()),
            paused_or_stopped: false,
        };
        assert_eq!(q.advance_next().unwrap().item_id, "2");
        assert_eq!(q.advance_next().unwrap().item_id, "1");
        q.loop_mode = LoopMode::Single;
        assert_eq!(q.advance_next().unwrap().item_id, "1");
    }

    #[tokio::test]
    async fn focus_lost_clears_session_id_and_marks_inactive() {
        let skill = MusicSkill::new().unwrap();
        {
            let mut q = skill.queues.write().unwrap();
            q.insert(
                "lx06-1".into(),
                DeviceQueueState {
                    tracks: vec![TrackItem {
                        server_id: "s1".into(),
                        server_name: "Demo".into(),
                        item_id: "1".into(),
                        title: "天黑黑".into(),
                        artist: "孙燕姿".into(),
                        album: "".into(),
                        duration_sec: 240,
                    }],
                    current_index: 0,
                    loop_mode: LoopMode::List,
                    session_id: Some("ms-42".into()),
                    paused_or_stopped: false,
                },
            );
        }
        for (session, inactive) in [("ms-99", false), ("ms-42", true)] {
            let event = MediaEvent {
                device_id: "lx06-1".into(),
                session_id: session.into(),
                kind: MediaEventKind::FocusLost {
                    reason: xa_skill_sdk::FocusLossReason::StoppedByUser,
                },
            };
            assert!(skill.on_media(event).await.unwrap().is_none());
            let queues = skill.queues.read().unwrap();
            let q = &queues["lx06-1"];
            assert_eq!(q.session_id.as_deref(), (!inactive).then_some("ms-42"));
            assert_eq!(q.paused_or_stopped, inactive);
        }
    }

    #[test]
    fn play_regex_supports_both_word_orders_and_ignores_factory_play() {
        let skill = MusicSkill::new().unwrap();
        assert_eq!(skill.play_query("本地播放音乐"), Some(""));
        assert_eq!(skill.play_query("本地播放晴天"), Some("晴天"));
        let cap = |s: &str| {
            skill
                .play_regex
                .captures(s)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_string())
        };
        assert_eq!(cap("播放本地歌曲天黑黑").as_deref(), Some("天黑黑"));
        assert_eq!(cap("本地播放晴天").as_deref(), Some("晴天"));
        assert_eq!(cap("帮我播放本地音乐周杰伦").as_deref(), Some("周杰伦"));
        assert_eq!(cap("听本地七里香").as_deref(), Some("七里香"));
        assert_eq!(cap("播放晴天"), None);
    }
}
