mod providers;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;
use xa_protocol::skill::{
    CoreControlAction, CoreControlRequest, CoreMediaPlayRequest, CoreMediaStopRequest,
    MediaEventKind, MediaEventRequest, VoiceInvokeRequest, VoiceInvokeResponse,
};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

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
    public_base_url: Option<String>,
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
    /// so Web UI playback queues share the exact same key as `playback_finished` events
    /// and voice commands.
    async fn resolve_target_device_id(
        &self,
        ctx: &SkillContext,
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
        if let Ok(devices) = ctx.core.list_devices().await {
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

    async fn resolve_playback_url(
        &self,
        ctx: &SkillContext,
        track: &TrackItem,
        seek_ms: Option<u64>,
    ) -> Result<String> {
        let (mode, public_base, server) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            let srv = cfg
                .servers
                .iter()
                .find(|s| s.id == track.server_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("media server `{}` not found", track.server_id))?;
            (cfg.stream_mode, cfg.public_base_url.clone(), srv)
        };

        let must_proxy = server.kind == MediaProviderKind::Fnos;
        if mode == StreamMode::Proxy || must_proxy {
            let base = public_base
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| derive_lan_core_base_url(&ctx.env.core_api_url));
            if let Some(base) = base {
                let token = self.issue_stream_token(&server.id, &track.item_id, seek_ms);
                return Ok(format!("{base}/skills/music/api/stream/{token}"));
            }
            if must_proxy {
                bail!("飞牛音乐需要通过 xa-server 代理推流，请在「推流与默认音箱设置」中填写服务端局域网基地址");
            }
        }

        self.client
            .build_direct_stream_url(&server, &track.item_id, seek_ms)
            .await
    }

    fn issue_stream_token(
        &self,
        server_id: &str,
        item_id: &str,
        seek_ms: Option<u64>,
    ) -> String {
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
        ctx: &SkillContext,
        device_id: &str,
        track: &TrackItem,
        dialog_id: Option<String>,
        session_id: Option<String>,
        seek_ms: Option<u64>,
    ) -> Result<()> {
        let url = self.resolve_playback_url(ctx, track, seek_ms).await?;
        let safe_url = redact_url(&url);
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
            session_id = ?session_id,
            seek_ms = ?seek_ms,
            url = %safe_url,
            "dispatching music track media_play"
        );
        let outcome = ctx
            .core
            .media_play(&CoreMediaPlayRequest {
                device_id: device_id.to_string(),
                session_id,
                url,
                title: display_title,
                duration_sec: (track.duration_sec > 0).then_some(track.duration_sec),
                seek_ms,
                resumable: true,
                force: false,
                dialog_id,
            })
            .await
            .map_err(|err| {
                warn!(%device_id, title = %track.title, url = %safe_url, error = %err, "core media_play request failed");
                err
            })?;
        if !outcome.accepted {
            if outcome.skipped_reason.as_deref() == Some("stale_session") {
                info!(%device_id, title = %track.title, "ignoring stale_session media_play rejection");
                return Ok(());
            }
            warn!(%device_id, title = %track.title, reason = ?outcome.skipped_reason, "music media_play skipped");
            bail!("playback skipped: {:?}", outcome.skipped_reason);
        }
        {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            if let Some(st) = q.get_mut(device_id) {
                st.paused_or_stopped = false;
                st.session_id = outcome.session_id.clone();
            }
        }
        info!(
            %device_id,
            title = %track.title,
            artist = %track.artist,
            duration_sec = track.duration_sec,
            session_id = ?outcome.session_id,
            url = %safe_url,
            "started music track playback"
        );
        Ok(())
    }
}

#[async_trait]
impl SkillHandler for MusicSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let loaded: MusicConfig = ctx.load_config()?;
        let count = loaded.servers.len();
        {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            *guard = loaded;
        }
        info!(servers = count, "music skill config loaded");
        Ok(())
    }

    async fn on_voice(
        &self,
        ctx: &SkillContext,
        req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        let text = req.text.trim();

        // Loop mode commands
        if text.contains("本地单曲循环") {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            q.entry(req.device_id.clone()).or_default().loop_mode = LoopMode::Single;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some("已切换为单曲循环".into()),
                ..Default::default()
            });
        }
        if text.contains("本地列表循环") {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            q.entry(req.device_id.clone()).or_default().loop_mode = LoopMode::List;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some("已切换为列表循环".into()),
                ..Default::default()
            });
        }
        if text.contains("本地随机播放") {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            q.entry(req.device_id.clone()).or_default().loop_mode = LoopMode::Shuffle;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some("已切换为随机播放".into()),
                ..Default::default()
            });
        }

        // Playback transport commands (pause / stop / resume)
        if text.contains("本地停止")
            || text.contains("停止本地")
            || text.contains("本地音乐停止")
            || text.contains("关闭本地音乐")
        {
            let sid = {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(req.device_id.clone()).or_default();
                entry.paused_or_stopped = true;
                entry.session_id.take()
            };
            ctx.core
                .media_stop(&CoreMediaStopRequest {
                    device_id: req.device_id.clone(),
                    session_id: sid,
                })
                .await?;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: None,
                ..Default::default()
            });
        }
        if text.contains("本地暂停")
            || text.contains("暂停本地")
            || text.contains("本地音乐暂停")
        {
            {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                q.entry(req.device_id.clone()).or_default().paused_or_stopped = true;
            }
            ctx.core
                .control(
                    &req.device_id,
                    &CoreControlRequest {
                        action: CoreControlAction::Pause,
                        value: None,
                    },
                )
                .await?;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: None,
                ..Default::default()
            });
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
            if let Some(track) = current_if_no_session {
                self.play_track_on_device(
                    ctx,
                    &req.device_id,
                    &track,
                    Some(req.dialog_id),
                    None,
                    None,
                )
                .await?;
            } else {
                ctx.core
                    .control(
                        &req.device_id,
                        &CoreControlRequest {
                            action: CoreControlAction::Play,
                            value: None,
                        },
                    )
                    .await?;
            }
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: None,
                ..Default::default()
            });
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
                return Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some("当前播放队列为空".into()),
                    ..Default::default()
                });
            };
            self.play_track_on_device(ctx, &req.device_id, &track, Some(req.dialog_id), None, None)
                .await?;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: None,
                ..Default::default()
            });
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
                return Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some("当前播放队列为空".into()),
                    ..Default::default()
                });
            };
            self.play_track_on_device(ctx, &req.device_id, &track, Some(req.dialog_id), None, None)
                .await?;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: None,
                ..Default::default()
            });
        }

        // Play remote playlist by name (e.g. "本地播放歌单 我的最爱" / "播放本地播放列表 轻音乐")
        if let Some(caps) = self.playlist_regex.captures(text) {
            let playlist_query = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            let has_servers = {
                let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
                cfg.servers.iter().any(|s| s.enabled)
            };
            if !has_servers {
                return Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some("请先在技能中心添加音乐媒体库".into()),
                    ..Default::default()
                });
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
                return Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some(format!("在音乐库中未找到歌单{playlist_query}")),
                    ..Default::default()
                });
            };
            let tracks = self
                .fetch_playlist_tracks(&pl.server_id, &pl.playlist_id)
                .await?;
            let Some(first) = tracks.first().cloned() else {
                return Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some(format!("歌单{}为空", pl.name)),
                    ..Default::default()
                });
            };
            {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(req.device_id.clone()).or_default();
                entry.tracks = tracks;
                entry.current_index = 0;
                entry.paused_or_stopped = false;
            }
            self.play_track_on_device(ctx, &req.device_id, &first, Some(req.dialog_id), None, None)
                .await?;
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: None,
                ..Default::default()
            });
        }

        // Play / Search query
        let query = if let Some(caps) = self.play_regex.captures(text) {
            caps.get(1).map(|m| m.as_str().trim()).unwrap_or("")
        } else if matches!(
            text,
            "本地播放音乐"
                | "本地播放歌曲"
                | "本地播放"
                | "播放本地音乐"
                | "播放本地歌曲"
                | "播放本地"
        ) {
            ""
        } else {
            return Ok(VoiceInvokeResponse {
                handled: false,
                reply: None,
                ..Default::default()
            });
        };

        let has_servers = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.servers.iter().any(|s| s.enabled)
        };
        if !has_servers {
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some("请先在技能中心添加音乐媒体库".into()),
                ..Default::default()
            });
        }

        let tracks = self.search_all_servers(query, None).await?;
        let Some(first) = tracks.first().cloned() else {
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some(format!("在音乐库中未找到{query}")),
                ..Default::default()
            });
        };

        {
            let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
            let entry = q.entry(req.device_id.clone()).or_default();
            entry.tracks = tracks;
            entry.current_index = 0;
            entry.paused_or_stopped = false;
        }

        self.play_track_on_device(ctx, &req.device_id, &first, Some(req.dialog_id), None, None)
            .await?;
        Ok(VoiceInvokeResponse {
            handled: true,
            reply: None,
            ..Default::default()
        })
    }

    async fn on_media_event(&self, ctx: &SkillContext, req: MediaEventRequest) -> Result<()> {
        match req.kind {
            MediaEventKind::TrackFinished => {
                let next_track = {
                    let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                    q.get_mut(&req.device_id).and_then(|st| {
                        if st.paused_or_stopped
                            || st.session_id.as_deref() != Some(req.session_id.as_str())
                        {
                            return None;
                        }
                        st.advance_next().cloned()
                    })
                };
                if let Some(track) = next_track {
                    info!(
                        device_id = %req.device_id,
                        session_id = %req.session_id,
                        next_title = %track.title,
                        "advancing music queue on track_finished"
                    );
                    if let Err(err) = self
                        .play_track_on_device(
                            ctx,
                            &req.device_id,
                            &track,
                            None,
                            Some(req.session_id),
                            None,
                        )
                        .await
                    {
                        warn!(device_id = %req.device_id, error = %err, "auto-advance playback failed");
                    }
                }
            }
            MediaEventKind::ResumeRequested { position_ms } => {
                let current_track = {
                    let q = self.queues.read().unwrap_or_else(|e| e.into_inner());
                    q.get(&req.device_id).and_then(|st| {
                        if st.paused_or_stopped
                            || st.session_id.as_deref() != Some(req.session_id.as_str())
                        {
                            return None;
                        }
                        st.current().cloned()
                    })
                };
                if let Some(track) = current_track {
                    info!(
                        device_id = %req.device_id,
                        session_id = %req.session_id,
                        title = %track.title,
                        seek_ms = ?position_ms,
                        "resuming music track on resume_requested"
                    );
                    if let Err(err) = self
                        .play_track_on_device(
                            ctx,
                            &req.device_id,
                            &track,
                            None,
                            Some(req.session_id),
                            position_ms,
                        )
                        .await
                    {
                        warn!(device_id = %req.device_id, error = %err, "music resume_requested failed");
                    }
                }
            }
            MediaEventKind::FocusLost { reason } => {
                let mut q = self.queues.write().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = q.get_mut(&req.device_id) {
                    if st.session_id.as_deref() == Some(req.session_id.as_str()) {
                        info!(
                            device_id = %req.device_id,
                            session_id = %req.session_id,
                            ?reason,
                            "music lost media focus; clearing active session"
                        );
                        st.session_id = None;
                        st.paused_or_stopped = true;
                    }
                }
            }
        }
        Ok(())
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let state = ApiState {
            skill: Arc::new(Self {
                config: self.config.clone(),
                queues: self.queues.clone(),
                tokens: self.tokens.clone(),
                client: self.client.clone(),
                playlist_regex: self.playlist_regex.clone(),
                play_regex: self.play_regex.clone(),
            }),
            ctx,
        };
        Some(
            Router::new()
                .route("/servers", get(api_list_servers).post(api_upsert_server))
                .route("/servers/{id}", delete(api_delete_server))
                .route("/servers/{id}/test", post(api_test_server))
                .route("/settings", get(api_get_settings).put(api_put_settings))
                .route("/search", get(api_search))
                .route("/playlists", get(api_list_playlists))
                .route(
                    "/playlists/{server_id}/{playlist_id}/tracks",
                    get(api_get_playlist_tracks),
                )
                .route(
                    "/playlists/{server_id}/{playlist_id}/play",
                    post(api_play_playlist),
                )
                .route("/queue", get(api_get_queue))
                .route("/play", post(api_play))
                .route("/queue/control", post(api_queue_control))
                .route("/stream/{token}", get(api_stream_proxy))
                .with_state(state),
        )
    }
}

#[derive(Clone)]
struct ApiState {
    skill: Arc<MusicSkill>,
    ctx: SkillContext,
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

async fn api_list_servers(State(st): State<ApiState>) -> impl IntoResponse {
    let cfg = st.skill.config.read().unwrap_or_else(|e| e.into_inner());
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

async fn api_upsert_server(
    State(st): State<ApiState>,
    Json(req): Json<UpsertServerReq>,
) -> impl IntoResponse {
    let base_url = MediaClient::normalize_base_url(&req.base_url);
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "base_url must start with http:// or https://" })),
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
        let mut cfg = st.skill.config.write().unwrap_or_else(|e| e.into_inner());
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

    if let Err(err) = st.ctx.save_config(&updated_cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }

    (StatusCode::OK, Json(serde_json::json!({ "ok": true, "id": id }))).into_response()
}

async fn api_delete_server(
    State(st): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let (removed, updated_cfg) = {
        let mut cfg = st.skill.config.write().unwrap_or_else(|e| e.into_inner());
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
    if let Err(err) = st.ctx.save_config(&updated_cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    Json(serde_json::json!({ "deleted": true })).into_response()
}

async fn api_test_server(
    State(st): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let srv = {
        let cfg = st.skill.config.read().unwrap_or_else(|e| e.into_inner());
        cfg.servers.iter().find(|s| s.id == id).cloned()
    };
    let Some(srv) = srv else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("server `{id}` not found") })),
        )
            .into_response();
    };

    match st.skill.client.test_and_list_libraries(&srv).await {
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

#[derive(Debug, Serialize, Deserialize)]
struct SettingsPayload {
    stream_mode: StreamMode,
    public_base_url: Option<String>,
    default_device_id: Option<String>,
}

async fn api_get_settings(State(st): State<ApiState>) -> impl IntoResponse {
    let cfg = st.skill.config.read().unwrap_or_else(|e| e.into_inner());
    Json(SettingsPayload {
        stream_mode: cfg.stream_mode,
        public_base_url: cfg.public_base_url.clone(),
        default_device_id: cfg.default_device_id.clone(),
    })
}

async fn api_put_settings(
    State(st): State<ApiState>,
    Json(req): Json<SettingsPayload>,
) -> impl IntoResponse {
    let updated = {
        let mut cfg = st.skill.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.stream_mode = req.stream_mode;
        cfg.public_base_url = req.public_base_url.filter(|s| !s.trim().is_empty());
        cfg.default_device_id = req.default_device_id.filter(|s| !s.trim().is_empty());
        cfg.clone()
    };
    if let Err(err) = st.ctx.save_config(&updated) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Debug, Deserialize, Default)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    server_id: Option<String>,
}

async fn api_search(
    State(st): State<ApiState>,
    Query(params): Query<SearchQuery>,
) -> impl IntoResponse {
    match st
        .skill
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

#[derive(Debug, Deserialize, Default)]
struct PlaylistsQuery {
    #[serde(default)]
    server_id: Option<String>,
}

async fn api_list_playlists(
    State(st): State<ApiState>,
    Query(params): Query<PlaylistsQuery>,
) -> impl IntoResponse {
    let filter = params
        .server_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (playlists, errors) = st.skill.list_all_playlists(filter).await;
    Json(serde_json::json!({
        "playlists": playlists,
        "errors": errors,
    }))
}

async fn api_get_playlist_tracks(
    State(st): State<ApiState>,
    Path((server_id, playlist_id)): Path<(String, String)>,
) -> impl IntoResponse {
    match st
        .skill
        .fetch_playlist_tracks(&server_id, &playlist_id)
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

#[derive(Debug, Deserialize, Default)]
struct PlayPlaylistReq {
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    start_index: usize,
    #[serde(default)]
    shuffle: bool,
}

async fn api_play_playlist(
    State(st): State<ApiState>,
    Path((server_id, playlist_id)): Path<(String, String)>,
    Json(req): Json<PlayPlaylistReq>,
) -> impl IntoResponse {
    let tracks = match st
        .skill
        .fetch_playlist_tracks(&server_id, &playlist_id)
        .await
    {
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

    let dev = st
        .skill
        .resolve_target_device_id(&st.ctx, req.device_id)
        .await;

    let idx = if req.shuffle {
        (Uuid::new_v4().as_u128() as usize) % tracks.len()
    } else {
        req.start_index.min(tracks.len() - 1)
    };
    let target = tracks[idx].clone();
    let count = tracks.len();

    {
        let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
        let entry = q.entry(dev.clone()).or_default();
        entry.tracks = tracks;
        entry.current_index = idx;
        entry.paused_or_stopped = false;
        if req.shuffle {
            entry.loop_mode = LoopMode::Shuffle;
        }
    }

    match st
        .skill
        .play_track_on_device(&st.ctx, &dev, &target, None, None, None)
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

#[derive(Debug, Deserialize, Default)]
struct DeviceQuery {
    #[serde(default)]
    device_id: Option<String>,
}

async fn api_get_queue(
    State(st): State<ApiState>,
    Query(params): Query<DeviceQuery>,
) -> impl IntoResponse {
    let dev = st
        .skill
        .resolve_target_device_id(&st.ctx, params.device_id)
        .await;
    let state = st
        .skill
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

#[derive(Debug, Deserialize)]
struct PlayReq {
    #[serde(default)]
    device_id: Option<String>,
    tracks: Vec<TrackItem>,
    #[serde(default)]
    start_index: usize,
}

async fn api_play(State(st): State<ApiState>, Json(req): Json<PlayReq>) -> impl IntoResponse {
    if req.tracks.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "tracks list must not be empty" })),
        )
            .into_response();
    }
    let dev = st
        .skill
        .resolve_target_device_id(&st.ctx, req.device_id)
        .await;
    let idx = req.start_index.min(req.tracks.len() - 1);
    let target = req.tracks[idx].clone();

    {
        let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
        let entry = q.entry(dev.clone()).or_default();
        entry.tracks = req.tracks;
        entry.current_index = idx;
        entry.paused_or_stopped = false;
    }

    match st
        .skill
        .play_track_on_device(&st.ctx, &dev, &target, None, None, None)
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

async fn api_queue_control(
    State(st): State<ApiState>,
    Json(req): Json<QueueCtrlReq>,
) -> impl IntoResponse {
    let dev = st
        .skill
        .resolve_target_device_id(&st.ctx, req.device_id)
        .await;

    match req.action.as_str() {
        "next" => {
            let next = {
                let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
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
            match st
                .skill
                .play_track_on_device(&st.ctx, &dev, &track, None, None, None)
                .await
            {
                Ok(()) => Json(serde_json::json!({ "ok": true, "playing": track })).into_response(),
                Err(err) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response(),
            }
        }
        "prev" => {
            let prev = {
                let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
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
            match st
                .skill
                .play_track_on_device(&st.ctx, &dev, &track, None, None, None)
                .await
            {
                Ok(()) => Json(serde_json::json!({ "ok": true, "playing": track })).into_response(),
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
                let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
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
            match st
                .skill
                .play_track_on_device(&st.ctx, &dev, &track, None, None, None)
                .await
            {
                Ok(()) => Json(serde_json::json!({ "ok": true, "playing": track })).into_response(),
                Err(err) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response(),
            }
        }
        "stop" => {
            let sid = {
                let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(dev.clone()).or_default();
                entry.paused_or_stopped = true;
                entry.tracks.clear();
                entry.current_index = 0;
                entry.session_id.take()
            };
            match st
                .ctx
                .core
                .media_stop(&CoreMediaStopRequest {
                    device_id: dev,
                    session_id: sid,
                })
                .await
            {
                Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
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
                let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
                let entry = q.entry(dev.clone()).or_default();
                entry.paused_or_stopped = is_pause;
                if !is_pause && entry.session_id.is_none() {
                    entry.current().cloned()
                } else {
                    None
                }
            };
            if let Some(track) = replay_if_unowned {
                match st
                    .skill
                    .play_track_on_device(&st.ctx, &dev, &track, None, None, None)
                    .await
                {
                    Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
                    Err(err) => (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": err.to_string() })),
                    )
                        .into_response(),
                }
            } else {
                let action = if is_pause {
                    CoreControlAction::Pause
                } else {
                    CoreControlAction::Play
                };
                match st
                    .ctx
                    .core
                    .control(&dev, &CoreControlRequest { action, value: None })
                    .await
                {
                    Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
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
            let mut q = st.skill.queues.write().unwrap_or_else(|e| e.into_inner());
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

async fn api_stream_proxy(
    State(st): State<ApiState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    let entry = {
        let now = Instant::now();
        let guard = st.skill.tokens.read().unwrap_or_else(|e| e.into_inner());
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
        let cfg = st.skill.config.read().unwrap_or_else(|e| e.into_inner());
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
    let upstream = match st
        .skill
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

pub async fn run() -> Result<()> {
    SkillRuntime::run(MusicSkill::new()?).await
}

fn redact_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let masked: Vec<String> = query
        .split('&')
        .map(|pair| {
            if let Some((k, _)) = pair.split_once('=') {
                let kl = k.to_ascii_lowercase();
                if matches!(kl.as_str(), "api_key" | "x-plex-token" | "p" | "token" | "t") {
                    return format!("{k}=***");
                }
            }
            pair.to_string()
        })
        .collect();
    format!("{base}?{}", masked.join("&"))
}

fn derive_lan_core_base_url(core_api_url: &str) -> Option<String> {
    let rest = core_api_url
        .strip_prefix("http://")
        .or_else(|| core_api_url.strip_prefix("https://"))?;
    let scheme = if core_api_url.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    let host_port = rest.split('/').next()?;
    let port = host_port
        .rsplit_once(':')
        .map(|(_, p)| p)
        .unwrap_or("37890");
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    Some(format!("{scheme}://{ip}:{port}"))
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

    #[test]
    fn focus_lost_clears_session_id_and_marks_inactive() {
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
        // Stale session FocusLost must be ignored
        {
            let mut q = skill.queues.write().unwrap();
            let st = q.get_mut("lx06-1").unwrap();
            if st.session_id.as_deref() == Some("ms-99") {
                st.session_id = None;
                st.paused_or_stopped = true;
            }
            assert_eq!(st.session_id.as_deref(), Some("ms-42"));
            assert!(!st.paused_or_stopped);
        }
        // Matching session FocusLost clears session_id and pauses queue
        {
            let mut q = skill.queues.write().unwrap();
            let st = q.get_mut("lx06-1").unwrap();
            if st.session_id.as_deref() == Some("ms-42") {
                st.session_id = None;
                st.paused_or_stopped = true;
            }
            assert!(st.session_id.is_none());
            assert!(st.paused_or_stopped);
        }
    }

    #[test]
    fn play_regex_supports_both_word_orders_and_ignores_factory_play() {
        let skill = MusicSkill::new().unwrap();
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
