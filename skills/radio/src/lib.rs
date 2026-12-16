mod radio_cn;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;
use xa_protocol::skill::{
    CoreDynamicTriggersRequest, CoreMediaPlayRequest, CoreMediaStopRequest, MediaEventKind,
    MediaEventRequest, VoiceInvokeRequest, VoiceInvokeResponse,
};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

use crate::radio_cn::{RadioCnClient, RemoteStation, spawn_aac_hls_stream};

const STREAM_TOKEN_TTL: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedStation {
    pub content_id: String,
    #[serde(default = "default_province_code")]
    pub province_code: String,
    #[serde(default)]
    pub province_name: String,
    pub title: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub image: String,
}

fn default_province_code() -> String {
    "0".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RadioConfig {
    #[serde(default)]
    pub stations: Vec<SavedStation>,
    #[serde(default)]
    pub default_station_id: Option<String>,
    #[serde(default)]
    pub default_device_id: Option<String>,
    #[serde(default)]
    pub proxy_stream: bool,
    #[serde(default)]
    pub public_base_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NowPlaying {
    device_id: String,
    #[serde(default)]
    session_id: Option<String>,
    content_id: String,
    province_code: String,
    title: String,
    subtitle: String,
    image: String,
    proxied: bool,
}

#[derive(Debug, Clone)]
struct StreamTokenEntry {
    playlist_url: String,
    title: String,
    expires_at: Instant,
}

struct RadioSkill {
    config: Arc<RwLock<RadioConfig>>,
    client: Arc<RadioCnClient>,
    now_playing: Arc<RwLock<HashMap<String, NowPlaying>>>,
    stream_tokens: Arc<RwLock<HashMap<String, StreamTokenEntry>>>,
}

impl RadioSkill {
    fn new() -> Self {
        Self {
            config: Arc::new(RwLock::new(RadioConfig::default())),
            client: Arc::new(RadioCnClient::new()),
            now_playing: Arc::new(RwLock::new(HashMap::new())),
            stream_tokens: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn collect_dynamic_triggers(cfg: &RadioConfig) -> CoreDynamicTriggersRequest {
        let mut keywords = Vec::new();
        let prefixes = ["播放", "收听", "听", "打开"];
        for st in &cfg.stations {
            let mut names = vec![st.title.trim()];
            for alias in &st.aliases {
                let a = alias.trim();
                if !a.is_empty() {
                    names.push(a);
                }
            }
            for name in names {
                if name.is_empty() {
                    continue;
                }
                for p in prefixes {
                    let kw = format!("{p}{name}");
                    if !keywords.iter().any(|existing| existing == &kw) {
                        keywords.push(kw);
                    }
                }
            }
        }
        CoreDynamicTriggersRequest {
            keywords,
            regex: Vec::new(),
        }
    }

    fn register_stream_token(&self, playlist_url: String, title: String) -> String {
        let token = format!("{}.aac", Uuid::new_v4().simple());
        let now = Instant::now();
        let mut map = self
            .stream_tokens
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at > now);
        map.insert(
            token.clone(),
            StreamTokenEntry {
                playlist_url,
                title,
                expires_at: now + STREAM_TOKEN_TTL,
            },
        );
        token
    }

    async fn play_station_on_device(
        &self,
        ctx: &SkillContext,
        device_id: &str,
        content_id: &str,
        province_code: &str,
        fallback_title: Option<&str>,
        dialog_id: Option<String>,
        session_id: Option<String>,
    ) -> Result<NowPlaying> {
        let remote = self
            .client
            .resolve_station(content_id, province_code)
            .await?;

        let (proxy_stream, public_base_url) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            (cfg.proxy_stream, cfg.public_base_url.clone())
        };

        let title = if remote.title.trim().is_empty() {
            fallback_title.unwrap_or("网络电台").to_string()
        } else {
            remote.title.clone()
        };

        let (play_url, proxied) = if proxy_stream {
            let aac_hls = remote
                .aac_hls_url()
                .ok_or_else(|| anyhow::anyhow!("频道「{title}」暂无可用音频流"))?
                .to_string();
            let base = resolve_public_base(public_base_url.as_deref(), ctx)?;
            let token = self.register_stream_token(aac_hls, title.clone());
            (format!("{base}/skills/radio/api/stream/{token}"), true)
        } else {
            let direct = remote
                .best_direct_url()
                .ok_or_else(|| anyhow::anyhow!("频道「{title}」暂无可用音频流"))?
                .to_string();
            (direct, false)
        };

        info!(
            device_id = %device_id,
            content_id = %remote.content_id,
            title = %title,
            subtitle = %remote.subtitle,
            proxied,
            url = %sanitize_url_for_log(&play_url),
            "dispatching radio station media_play"
        );

        let outcome = ctx
            .core
            .media_play(&CoreMediaPlayRequest {
                device_id: device_id.to_string(),
                session_id,
                url: play_url,
                title: title.clone(),
                duration_sec: None,
                seek_ms: None,
                resumable: true,
                force: false,
                dialog_id,
            })
            .await?;

        if !outcome.accepted {
            anyhow::bail!(
                "音箱拒绝播放 ({})",
                outcome.skipped_reason.unwrap_or_else(|| "unknown".into())
            );
        }

        let np = NowPlaying {
            device_id: device_id.to_string(),
            session_id: outcome.session_id,
            content_id: remote.content_id,
            province_code: province_code.to_string(),
            title,
            subtitle: remote.subtitle,
            image: remote.image,
            proxied,
        };
        self.now_playing
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(device_id.to_string(), np.clone());

        Ok(np)
    }

    async fn stop_on_device(&self, ctx: &SkillContext, device_id: &str) -> Result<()> {
        info!(device_id = %device_id, "stopping radio playback");
        let session_id = self
            .now_playing
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(device_id)
            .and_then(|np| np.session_id);
        ctx.core
            .media_stop(&CoreMediaStopRequest {
                device_id: device_id.to_string(),
                session_id,
            })
            .await?;
        Ok(())
    }

    fn pick_next_station(&self, device_id: &str, delta: isize) -> Option<SavedStation> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        if cfg.stations.is_empty() {
            return None;
        }
        let current_id = self
            .now_playing
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .map(|np| np.content_id.clone());

        let len = cfg.stations.len() as isize;
        let idx = match current_id.and_then(|cid| cfg.stations.iter().position(|s| s.content_id == cid)) {
            Some(cur) => ((cur as isize + delta).rem_euclid(len)) as usize,
            None => 0,
        };
        cfg.stations.get(idx).cloned()
    }

    fn pick_default_station(&self) -> Option<SavedStation> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        if let Some(def_id) = cfg.default_station_id.as_deref() {
            if let Some(st) = cfg.stations.iter().find(|s| s.content_id == def_id) {
                return Some(st.clone());
            }
        }
        cfg.stations.first().cloned()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum VoiceIntent {
    Stop,
    Switch { delta: isize },
    Play { query: Option<String> },
}

fn parse_voice_intent(raw: &str) -> Option<VoiceIntent> {
    let text = raw
        .trim()
        .trim_end_matches(|c: char| matches!(c, '。' | '！' | '!' | '？' | '?' | '，' | ','));
    if text.is_empty() {
        return None;
    }

    if matches!(
        text,
        "关闭电台" | "停止电台" | "关闭广播" | "停止广播" | "关闭网络电台" | "停止网络电台"
    ) {
        return Some(VoiceIntent::Stop);
    }

    if text.contains("上一个") && (text.contains("电台") || text.contains("广播") || text.contains("频道") || text.contains("台")) {
        return Some(VoiceIntent::Switch { delta: -1 });
    }
    if matches!(
        text,
        "换个台" | "换台" | "下一个电台" | "下一个广播" | "下一个频道" | "切换电台" | "切换广播" | "切换频道" | "换一个电台" | "换一个广播"
    ) || ((text.starts_with("切换") || text.starts_with("换"))
        && (text.contains("下一个") || text.ends_with("电台") || text.ends_with("广播") || text.ends_with("频道") || text.ends_with("个台")))
    {
        return Some(VoiceIntent::Switch { delta: 1 });
    }

    // Play / tune-in intent
    let mut rest = text;
    let mut has_verb = false;
    for verb in ["播放一下", "收听一下", "听一下", "打开一下", "播放", "收听", "打开", "听", "切换到", "换到"] {
        if let Some(stripped) = rest.strip_prefix(verb) {
            rest = stripped.trim();
            has_verb = true;
            break;
        }
    }
    if !has_verb {
        return None;
    }

    // Strip generic radio nouns when they wrap the station query
    let mut query = rest;
    for prefix in ["网络电台", "网络广播", "电台频道", "广播电台", "电台", "广播", "频道"] {
        if let Some(stripped) = query.strip_prefix(prefix) {
            query = stripped.trim();
            break;
        }
    }
    for suffix in ["网络电台", "网络广播", "电台", "广播"] {
        if query.len() > suffix.len() {
            if let Some(stripped) = query.strip_suffix(suffix) {
                let candidate = stripped.trim();
                // Keep suffixes like "中国之声" intact, only trim trailing generic word if followed by nothing
                if !candidate.is_empty() && !query.ends_with("交通广播") && !query.ends_with("资讯广播") && !query.ends_with("新闻广播") && !query.ends_with("音乐广播") && !query.ends_with("文艺广播") && !query.ends_with("经济广播") {
                    query = candidate;
                }
            }
        }
    }

    if query.is_empty() {
        // Only treat verb-only as Play default if original text mentioned 电台/广播
        if text.contains("电台") || text.contains("广播") {
            Some(VoiceIntent::Play { query: None })
        } else {
            None
        }
    } else {
        Some(VoiceIntent::Play {
            query: Some(query.to_string()),
        })
    }
}

fn match_saved_station<'a>(stations: &'a [SavedStation], query: &str) -> Option<&'a SavedStation> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    // 1. Exact title or alias match
    for st in stations {
        if st.title.to_lowercase() == q || st.aliases.iter().any(|a| a.trim().to_lowercase() == q) {
            return Some(st);
        }
    }
    // 2. Substring match (either direction)
    for st in stations {
        let t = st.title.to_lowercase();
        if t.contains(&q) || q.contains(&t) {
            return Some(st);
        }
        if st.aliases.iter().any(|a| {
            let al = a.trim().to_lowercase();
            !al.is_empty() && (al.contains(&q) || q.contains(&al))
        }) {
            return Some(st);
        }
    }
    None
}

fn match_remote_station<'a>(stations: &'a [RemoteStation], query: &str) -> Option<&'a RemoteStation> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    stations
        .iter()
        .find(|s| s.title.to_lowercase() == q)
        .or_else(|| {
            stations.iter().find(|s| {
                let t = s.title.to_lowercase();
                !t.is_empty() && (t.contains(&q) || q.contains(&t))
            })
        })
}

#[async_trait]
impl SkillHandler for RadioSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let cfg: RadioConfig = ctx.load_config()?;
        let count = cfg.stations.len();
        let triggers = Self::collect_dynamic_triggers(&cfg);
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        info!(stations = count, dynamic_keywords = triggers.keywords.len(), "radio skill config loaded");
        let _ = ctx.core.update_dynamic_triggers(&triggers).await;
        Ok(())
    }

    fn dynamic_triggers(&self) -> Option<CoreDynamicTriggersRequest> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        Some(Self::collect_dynamic_triggers(&cfg))
    }

    async fn on_voice(
        &self,
        ctx: &SkillContext,
        req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        let Some(intent) = parse_voice_intent(&req.text) else {
            return Ok(VoiceInvokeResponse {
                handled: false,
                reply: None,
                ..Default::default()
            });
        };

        match intent {
            VoiceIntent::Stop => {
                if let Err(err) = self.stop_on_device(ctx, &req.device_id).await {
                    warn!(device_id = %req.device_id, error = %err, "failed to stop radio");
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: Some("停止电台失败".to_string()),
                        ..Default::default()
                    });
                }
                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some("已关闭电台".to_string()),
                    ..Default::default()
                })
            }
            VoiceIntent::Switch { delta } => {
                let Some(next) = self.pick_next_station(&req.device_id, delta) else {
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: Some("你还没有添加收藏电台频道，请在网页端网络电台面板中添加".to_string()),
                        ..Default::default()
                    });
                };
                match self
                    .play_station_on_device(
                        ctx,
                        &req.device_id,
                        &next.content_id,
                        &next.province_code,
                        Some(&next.title),
                        Some(req.dialog_id),
                        None,
                    )
                    .await
                {
                    Ok(np) => {
                        info!(device_id = %req.device_id, title = %np.title, "switched radio station");
                        Ok(VoiceInvokeResponse {
                            handled: true,
                            reply: None,
                            ..Default::default()
                        })
                    }
                    Err(err) => {
                        warn!(device_id = %req.device_id, error = %err, "failed to switch radio station");
                        Ok(VoiceInvokeResponse {
                            handled: true,
                            reply: Some(format!("切换电台失败：{}", next.title)),
                            ..Default::default()
                        })
                    }
                }
            }
            VoiceIntent::Play { query } => {
                // 1. Try matching user's saved stations
                let saved_match = {
                    let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
                    match query.as_deref() {
                        Some(q) => match_saved_station(&cfg.stations, q).cloned(),
                        None => None,
                    }
                };

                if let Some(st) = saved_match {
                    return self
                        .exec_voice_play(
                            ctx,
                            &req.device_id,
                            &st.content_id,
                            &st.province_code,
                            &st.title,
                            req.dialog_id,
                        )
                        .await;
                }

                // 2. If user asked for default radio (no specific query)
                if query.is_none() {
                    if let Some(def) = self.pick_default_station() {
                        return self
                            .exec_voice_play(
                                ctx,
                                &req.device_id,
                                &def.content_id,
                                &def.province_code,
                                &def.title,
                                req.dialog_id,
                            )
                            .await;
                    }
                    // No saved stations yet: fall back to first national station (中国之声)
                    if let Ok(national) = self.client.list_stations("0", "0", false).await {
                        if let Some(first) = national.first() {
                            return self
                                .exec_voice_play(
                                    ctx,
                                    &req.device_id,
                                    &first.content_id,
                                    "0",
                                    &first.title,
                                    req.dialog_id,
                                )
                                .await;
                        }
                    }
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: Some("暂时无法获取电台列表，请稍后再试".to_string()),
                        ..Default::default()
                    });
                }

                // 3. Specific query didn't match saved stations: check national station list
                let q = query.unwrap_or_default();
                if let Ok(national) = self.client.list_stations("0", "0", false).await {
                    if let Some(found) = match_remote_station(&national, &q) {
                        return self
                            .exec_voice_play(
                                ctx,
                                &req.device_id,
                                &found.content_id,
                                "0",
                                &found.title,
                                req.dialog_id,
                            )
                            .await;
                    }
                }

                // If the original utterance didn't explicitly mention 电台/广播, let other skills (e.g. music) handle it.
                if !req.text.contains("电台") && !req.text.contains("广播") {
                    return Ok(VoiceInvokeResponse {
                        handled: false,
                        reply: None,
                        ..Default::default()
                    });
                }

                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some(format!("没有找到名为{q}的电台频道，请在网页端网络电台面板中收藏该频道")),
                    ..Default::default()
                })
            }
        }
    }

    async fn on_media_event(&self, ctx: &SkillContext, req: MediaEventRequest) -> Result<()> {
        match req.kind {
            MediaEventKind::FocusLost { reason } => {
                let mut map = self.now_playing.write().unwrap_or_else(|e| e.into_inner());
                let matches = map
                    .get(&req.device_id)
                    .and_then(|np| np.session_id.as_deref())
                    == Some(req.session_id.as_str());
                if matches {
                    info!(
                        device_id = %req.device_id,
                        session_id = %req.session_id,
                        ?reason,
                        "radio lost media focus; clearing now_playing"
                    );
                    map.remove(&req.device_id);
                }
            }
            MediaEventKind::ResumeRequested { .. } => {
                let current = {
                    let map = self.now_playing.read().unwrap_or_else(|e| e.into_inner());
                    map.get(&req.device_id).cloned()
                };
                if let Some(np) = current {
                    if np.session_id.as_deref() == Some(req.session_id.as_str()) {
                        info!(
                            device_id = %req.device_id,
                            session_id = %req.session_id,
                            title = %np.title,
                            "reconnecting radio stream on resume_requested"
                        );
                        if let Err(err) = self
                            .play_station_on_device(
                                ctx,
                                &req.device_id,
                                &np.content_id,
                                &np.province_code,
                                Some(&np.title),
                                None,
                                Some(req.session_id),
                            )
                            .await
                        {
                            warn!(device_id = %req.device_id, error = %err, "radio resume_requested failed");
                        }
                    }
                }
            }
            MediaEventKind::TrackFinished => {}
        }
        Ok(())
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let state = ApiState {
            skill: Arc::new(RadioSkillHandle {
                config: self.config.clone(),
                client: self.client.clone(),
                now_playing: self.now_playing.clone(),
                stream_tokens: self.stream_tokens.clone(),
            }),
            ctx,
        };
        Some(
            Router::new()
                .route("/status", get(api_status))
                .route("/config", get(api_get_config).put(api_put_config))
                .route("/devices", get(api_devices))
                .route("/catalog/provinces", get(api_provinces))
                .route("/catalog/categories", get(api_categories))
                .route("/catalog/stations", get(api_stations))
                .route("/play", post(api_play))
                .route("/stop", post(api_stop))
                .route("/stream/{token}", get(api_stream))
                .with_state(state),
        )
    }
}

impl RadioSkill {
    async fn exec_voice_play(
        &self,
        ctx: &SkillContext,
        device_id: &str,
        content_id: &str,
        province_code: &str,
        title: &str,
        dialog_id: String,
    ) -> Result<VoiceInvokeResponse> {
        match self
            .play_station_on_device(
                ctx,
                device_id,
                content_id,
                province_code,
                Some(title),
                Some(dialog_id),
                None,
            )
            .await
        {
            Ok(np) => {
                info!(device_id = %device_id, title = %np.title, "started radio playback via voice");
                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: None,
                    ..Default::default()
                })
            }
            Err(err) => {
                warn!(device_id = %device_id, title = %title, error = %err, "failed to start radio via voice");
                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: Some(format!("播放电台{title}失败")),
                    ..Default::default()
                })
            }
        }
    }
}

/// Lightweight clonable handle sharing state between `RadioSkill` and HTTP handlers.
struct RadioSkillHandle {
    config: Arc<RwLock<RadioConfig>>,
    client: Arc<RadioCnClient>,
    now_playing: Arc<RwLock<HashMap<String, NowPlaying>>>,
    stream_tokens: Arc<RwLock<HashMap<String, StreamTokenEntry>>>,
}

impl RadioSkillHandle {
    fn as_skill(&self) -> RadioSkill {
        RadioSkill {
            config: self.config.clone(),
            client: self.client.clone(),
            now_playing: self.now_playing.clone(),
            stream_tokens: self.stream_tokens.clone(),
        }
    }
}

#[derive(Clone)]
struct ApiState {
    skill: Arc<RadioSkillHandle>,
    ctx: SkillContext,
}

async fn api_status(State(st): State<ApiState>) -> impl IntoResponse {
    let cfg = st.skill.config.read().unwrap_or_else(|e| e.into_inner()).clone();
    let playing: Vec<NowPlaying> = st
        .skill
        .now_playing
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    Json(serde_json::json!({
        "station_count": cfg.stations.len(),
        "default_station_id": cfg.default_station_id,
        "default_device_id": cfg.default_device_id,
        "proxy_stream": cfg.proxy_stream,
        "public_base_url": cfg.public_base_url,
        "now_playing": playing,
    }))
}

async fn api_get_config(State(st): State<ApiState>) -> impl IntoResponse {
    let cfg = st.skill.config.read().unwrap_or_else(|e| e.into_inner()).clone();
    Json(cfg)
}

async fn api_put_config(
    State(st): State<ApiState>,
    Json(mut cfg): Json<RadioConfig>,
) -> impl IntoResponse {
    cfg.public_base_url = cfg
        .public_base_url
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    cfg.default_device_id = cfg
        .default_device_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    cfg.default_station_id = cfg
        .default_station_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    for station in &mut cfg.stations {
        station.aliases = station
            .aliases
            .iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
    }

    if let Err(err) = st.ctx.save_config(&cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let triggers = RadioSkill::collect_dynamic_triggers(&cfg);
    *st.skill.config.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
    if let Err(err) = st.ctx.core.update_dynamic_triggers(&triggers).await {
        warn!(error = %err, "failed to sync radio dynamic triggers");
    }
    info!(
        stations = cfg.stations.len(),
        dynamic_keywords = triggers.keywords.len(),
        proxy_stream = cfg.proxy_stream,
        "radio skill config updated via panel"
    );
    Json(cfg).into_response()
}

async fn api_devices(State(st): State<ApiState>) -> impl IntoResponse {
    match st.ctx.core.list_devices().await {
        Ok(devs) => Json(serde_json::json!({ "devices": devs })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_provinces(State(st): State<ApiState>) -> impl IntoResponse {
    match st.skill.client.list_provinces().await {
        Ok(provinces) => Json(serde_json::json!({ "provinces": provinces })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_categories(State(st): State<ApiState>) -> impl IntoResponse {
    match st.skill.client.list_categories().await {
        Ok(categories) => Json(serde_json::json!({ "categories": categories })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct StationsQuery {
    #[serde(default)]
    category_id: Option<String>,
    #[serde(default)]
    province_code: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    refresh: Option<bool>,
}

async fn api_stations(
    State(st): State<ApiState>,
    Query(query): Query<StationsQuery>,
) -> impl IntoResponse {
    let cat = query.category_id.as_deref().unwrap_or("0");
    let prov = query.province_code.as_deref().unwrap_or("0");
    let refresh = query.refresh.unwrap_or(false);
    match st.skill.client.list_stations(cat, prov, refresh).await {
        Ok(mut stations) => {
            if let Some(keyword) = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let k = keyword.to_lowercase();
                stations.retain(|s| {
                    s.title.to_lowercase().contains(&k) || s.subtitle.to_lowercase().contains(&k)
                });
            }
            Json(serde_json::json!({ "stations": stations })).into_response()
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct PlayRequest {
    content_id: String,
    #[serde(default = "default_province_code")]
    province_code: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
}

async fn api_play(State(st): State<ApiState>, Json(req): Json<PlayRequest>) -> impl IntoResponse {
    let device_id = match resolve_target_device(&st, req.device_id.as_deref()).await {
        Ok(id) => id,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let skill = st.skill.as_skill();
    match skill
        .play_station_on_device(
            &st.ctx,
            &device_id,
            req.content_id.trim(),
            req.province_code.trim(),
            req.title.as_deref(),
            None,
            None,
        )
        .await
    {
        Ok(np) => Json(serde_json::json!({ "ok": true, "now_playing": np })).into_response(),
        Err(err) => {
            warn!(device_id = %device_id, content_id = %req.content_id, error = %err, "panel radio play failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct StopRequest {
    #[serde(default)]
    device_id: Option<String>,
}

async fn api_stop(State(st): State<ApiState>, Json(req): Json<StopRequest>) -> impl IntoResponse {
    let device_id = match resolve_target_device(&st, req.device_id.as_deref()).await {
        Ok(id) => id,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let skill = st.skill.as_skill();
    match skill.stop_on_device(&st.ctx, &device_id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true, "device_id": device_id })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_stream(State(st): State<ApiState>, Path(token): Path<String>) -> Response {
    let entry = {
        let map = st
            .skill
            .stream_tokens
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&token)
            .filter(|e| e.expires_at > Instant::now())
            .cloned()
    };

    let Some(entry) = entry else {
        return (StatusCode::NOT_FOUND, "stream token expired or not found").into_response();
    };

    info!(token = %token, title = %entry.title, "speaker connected to radio AAC proxy stream");
    let rx = spawn_aac_hls_stream(st.skill.client.http().clone(), entry.playlist_url);
    let byte_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/aac")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(byte_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn resolve_target_device(st: &ApiState, explicit: Option<&str>) -> Result<String> {
    if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(id.to_string());
    }
    let configured = st
        .skill
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .default_device_id
        .clone();
    if let Some(id) = configured.filter(|s| !s.trim().is_empty()) {
        return Ok(id);
    }
    let devices = st.ctx.core.list_devices().await?;
    devices
        .iter()
        .find(|d| d.online)
        .or_else(|| devices.first())
        .map(|d| d.device_id.clone())
        .ok_or_else(|| anyhow::anyhow!("未找到可用音箱，请先在设备页面添加音箱"))
}

fn resolve_public_base(configured: Option<&str>, ctx: &SkillContext) -> Result<String> {
    if let Some(base) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(base.trim_end_matches('/').to_string());
    }
    if let Some(detected) = detect_lan_base_from_core_url(&ctx.env.core_api_url) {
        return Ok(detected);
    }
    anyhow::bail!("无法自动探测宿主机局域网地址，请在设置中填写「代理流基地址」")
}

fn detect_lan_base_from_core_url(core_api_url: &str) -> Option<String> {
    let rest = core_api_url
        .strip_prefix("http://")
        .or_else(|| core_api_url.strip_prefix("https://"))?;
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
    Some(format!("http://{ip}:{port}"))
}

fn sanitize_url_for_log(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(mut u) => {
            if u.query().is_some() {
                u.set_query(Some("***"));
            }
            u.to_string()
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

pub async fn run() -> Result<()> {
    SkillRuntime::run(RadioSkill::new()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_intent_parsing() {
        assert_eq!(parse_voice_intent("关闭电台"), Some(VoiceIntent::Stop));
        assert_eq!(parse_voice_intent("停止广播。"), Some(VoiceIntent::Stop));
        assert_eq!(
            parse_voice_intent("换个台"),
            Some(VoiceIntent::Switch { delta: 1 })
        );
        assert_eq!(
            parse_voice_intent("上一个电台"),
            Some(VoiceIntent::Switch { delta: -1 })
        );
        assert_eq!(
            parse_voice_intent("打开电台"),
            Some(VoiceIntent::Play { query: None })
        );
        assert_eq!(
            parse_voice_intent("播放中国之声"),
            Some(VoiceIntent::Play {
                query: Some("中国之声".into())
            })
        );
        assert_eq!(
            parse_voice_intent("收听电台北京交通广播"),
            Some(VoiceIntent::Play {
                query: Some("北京交通广播".into())
            })
        );
        assert_eq!(parse_voice_intent("今天天气怎么样"), None);
    }

    #[test]
    fn saved_station_matching_and_triggers() {
        let cfg = RadioConfig {
            stations: vec![
                SavedStation {
                    content_id: "639".into(),
                    province_code: "0".into(),
                    province_name: "国家".into(),
                    title: "中国之声".into(),
                    aliases: vec!["央广新闻".into(), "新闻台".into()],
                    image: String::new(),
                },
                SavedStation {
                    content_id: "641".into(),
                    province_code: "0".into(),
                    province_name: "国家".into(),
                    title: "音乐之声".into(),
                    aliases: vec![],
                    image: String::new(),
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            match_saved_station(&cfg.stations, "新闻台").map(|s| s.content_id.as_str()),
            Some("639")
        );
        assert_eq!(
            match_saved_station(&cfg.stations, "中国之声").map(|s| s.content_id.as_str()),
            Some("639")
        );

        let triggers = RadioSkill::collect_dynamic_triggers(&cfg);
        assert!(triggers.keywords.contains(&"播放中国之声".to_string()));
        assert!(triggers.keywords.contains(&"听新闻台".to_string()));
        assert!(triggers.keywords.contains(&"打开音乐之声".to_string()));
    }
}
