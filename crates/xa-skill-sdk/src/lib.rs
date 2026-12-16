use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use xa_protocol::skill::{
    ArbiterOutcome, CoreControlRequest, CoreDeviceSummary, CoreDynamicTriggersRequest,
    CoreMediaPlayOutcome, CoreMediaPlayRequest, CoreMediaStopRequest, CorePlayUrlRequest,
    CoreSpeakRequest, CoreWolRequest, CronInvokeRequest, EventInvokeRequest, MediaEventRequest,
    VoiceInvokeRequest, VoiceInvokeResponse, env_vars,
};

/// Environment configuration injected by `xa-server` into every Skill subprocess.
#[derive(Debug, Clone)]
pub struct SkillEnv {
    pub skill_id: String,
    pub listen_addr: String,
    pub core_api_url: String,
    pub skill_secret: String,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
}

impl SkillEnv {
    pub fn from_env() -> Result<Self> {
        let skill_id = required_env(env_vars::SKILL_ID)?;
        let listen_addr = required_env(env_vars::SKILL_LISTEN_ADDR)?;
        let core_api_url = required_env(env_vars::CORE_API_URL)?
            .trim_end_matches('/')
            .to_string();
        let skill_secret = required_env(env_vars::SKILL_SECRET)?;
        let data_dir = PathBuf::from(required_env(env_vars::DATA_DIR)?);
        let config_path = PathBuf::from(required_env(env_vars::CONFIG_PATH)?);

        Ok(Self {
            skill_id,
            listen_addr,
            core_api_url,
            skill_secret,
            data_dir,
            config_path,
        })
    }
}

fn required_env(key: &str) -> Result<String> {
    std::env::var(key).with_context(|| format!("missing required environment variable `{key}`"))
}

/// Client for calling `xa-server` internal capability APIs (`/internal/v1/*`).
#[derive(Clone)]
pub struct CoreClient {
    base_url: String,
    secret: String,
    http: reqwest::Client,
}

impl CoreClient {
    pub fn new(base_url: impl Into<String>, secret: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to build CoreClient HTTP client")?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            secret: secret.into(),
            http,
        })
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    pub async fn list_devices(&self) -> Result<Vec<CoreDeviceSummary>> {
        let url = format!("{}/devices", self.base_url);
        let resp = self
            .http
            .get(&url)
            .header("authorization", self.auth_header())
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Core list_devices failed ({status}): {body}");
        }
        resp.json().await.context("decode list_devices response")
    }

    pub async fn speak(&self, device_id: &str, req: &CoreSpeakRequest) -> Result<ArbiterOutcome> {
        let url = format!("{}/speaker/{}/speak", self.base_url, device_id);
        let preview: String = req.text.chars().take(80).collect();
        info!(%device_id, priority = ?req.priority, force = req.force, text = %preview, "core.speak request");
        let resp = self
            .http
            .post(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(%device_id, %status, body = %body, "core.speak failed");
            bail!("Core speak failed ({status}): {body}");
        }
        let outcome: ArbiterOutcome = resp.json().await.context("decode speak outcome")?;
        info!(%device_id, accepted = outcome.accepted, skipped = ?outcome.skipped_reason, "core.speak completed");
        Ok(outcome)
    }

    pub async fn play_url(
        &self,
        device_id: &str,
        req: &CorePlayUrlRequest,
    ) -> Result<ArbiterOutcome> {
        let url = format!("{}/speaker/{}/play_url", self.base_url, device_id);
        let safe_url = redact_sdk_url(&req.url);
        info!(%device_id, priority = ?req.priority, force = req.force, url = %safe_url, "core.play_url request");
        let resp = self
            .http
            .post(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(%device_id, %status, body = %body, "core.play_url failed");
            bail!("Core play_url failed ({status}): {body}");
        }
        let outcome: ArbiterOutcome = resp.json().await.context("decode play_url outcome")?;
        info!(%device_id, accepted = outcome.accepted, skipped = ?outcome.skipped_reason, "core.play_url completed");
        Ok(outcome)
    }

    pub async fn media_play(&self, req: &CoreMediaPlayRequest) -> Result<CoreMediaPlayOutcome> {
        let url = format!("{}/media/play", self.base_url);
        let safe_url = redact_sdk_url(&req.url);
        info!(
            device_id = %req.device_id,
            session_id = ?req.session_id,
            duration_sec = ?req.duration_sec,
            seek_ms = ?req.seek_ms,
            resumable = req.resumable,
            url = %safe_url,
            "core.media_play request"
        );
        let resp = self
            .http
            .post(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(device_id = %req.device_id, %status, body = %body, "core.media_play failed");
            bail!("Core media_play failed ({status}): {body}");
        }
        let outcome: CoreMediaPlayOutcome = resp.json().await.context("decode media_play outcome")?;
        info!(
            device_id = %req.device_id,
            accepted = outcome.accepted,
            session_id = ?outcome.session_id,
            skipped = ?outcome.skipped_reason,
            "core.media_play completed"
        );
        Ok(outcome)
    }

    pub async fn media_stop(&self, req: &CoreMediaStopRequest) -> Result<()> {
        let url = format!("{}/media/stop", self.base_url);
        info!(device_id = %req.device_id, session_id = ?req.session_id, "core.media_stop request");
        let resp = self
            .http
            .post(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(device_id = %req.device_id, %status, body = %body, "core.media_stop failed");
            bail!("Core media_stop failed ({status}): {body}");
        }
        Ok(())
    }

    pub async fn control(&self, device_id: &str, req: &CoreControlRequest) -> Result<()> {
        let url = format!("{}/speaker/{}/control", self.base_url, device_id);
        info!(%device_id, action = ?req.action, value = ?req.value, "core.control request");
        let resp = self
            .http
            .post(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(%device_id, %status, body = %body, "core.control failed");
            bail!("Core control failed ({status}): {body}");
        }
        Ok(())
    }

    pub async fn send_wol(&self, device_id: &str, req: &CoreWolRequest) -> Result<()> {
        let url = format!("{}/speaker/{}/wol", self.base_url, device_id);
        info!(%device_id, mac = %req.mac, broadcast = %req.broadcast, port = req.port, "core.send_wol request");
        let resp = self
            .http
            .post(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(%device_id, %status, body = %body, "core.send_wol failed");
            bail!("Core send_wol failed ({status}): {body}");
        }
        Ok(())
    }

    pub async fn update_dynamic_triggers(&self, req: &CoreDynamicTriggersRequest) -> Result<()> {
        let url = format!("{}/triggers", self.base_url);
        info!(keywords = req.keywords.len(), regex = req.regex.len(), "core.update_dynamic_triggers");
        let resp = self
            .http
            .put(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("PUT {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(%status, body = %body, "core.update_dynamic_triggers failed");
            bail!("Core update_dynamic_triggers failed ({status}): {body}");
        }
        Ok(())
    }
}

/// Shared context passed to every `SkillHandler` callback.
#[derive(Clone)]
pub struct SkillContext {
    pub env: SkillEnv,
    pub core: CoreClient,
}

impl SkillContext {
    pub fn load_config<T: DeserializeOwned + Default>(&self) -> Result<T> {
        if !self.env.config_path.exists() {
            return Ok(T::default());
        }
        let raw = std::fs::read_to_string(&self.env.config_path)
            .with_context(|| format!("failed to read config {:?}", self.env.config_path))?;
        if raw.trim().is_empty() {
            return Ok(T::default());
        }
        serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse JSON config {:?}", self.env.config_path))
    }

    pub fn save_config<T: Serialize>(&self, cfg: &T) -> Result<()> {
        if let Some(parent) = self.env.config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(cfg)?;
        let tmp = self
            .env
            .config_path
            .with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.env.config_path)?;
        Ok(())
    }
}

#[async_trait]
pub trait SkillHandler: Send + Sync + 'static {
    async fn on_voice(
        &self,
        _ctx: &SkillContext,
        _req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        Ok(VoiceInvokeResponse {
            handled: false,
            reply: None,
            ..Default::default()
        })
    }

    async fn on_event(&self, _ctx: &SkillContext, _req: EventInvokeRequest) -> Result<()> {
        Ok(())
    }

    /// Targeted Media Session v2 callback (`POST /invoke/media`) delivered ONLY when this skill
    /// holds (or just lost) global media focus on a device.
    async fn on_media_event(&self, _ctx: &SkillContext, _req: MediaEventRequest) -> Result<()> {
        Ok(())
    }

    async fn on_cron(&self, _ctx: &SkillContext, _req: CronInvokeRequest) -> Result<()> {
        Ok(())
    }

    async fn on_config_reload(&self, _ctx: &SkillContext) -> Result<()> {
        Ok(())
    }

    /// Optional dynamic keywords/regexes reported to Core for edge preemption & wake-word hotwords
    /// (e.g., outbound webhook rules configured at runtime outside `skill.toml`).
    fn dynamic_triggers(&self) -> Option<CoreDynamicTriggersRequest> {
        None
    }

    /// Optional skill-specific HTTP router mounted under `/api` (proxied from `/skills/<id>/api/*`).
    fn api_router(&self, _ctx: SkillContext) -> Option<Router> {
        None
    }
}

struct RuntimeState<H: SkillHandler> {
    handler: Arc<H>,
    ctx: SkillContext,
}

impl<H: SkillHandler> Clone for RuntimeState<H> {
    fn clone(&self) -> Self {
        Self {
            handler: Arc::clone(&self.handler),
            ctx: self.ctx.clone(),
        }
    }
}

pub struct SkillRuntime;

impl SkillRuntime {
    pub fn init_tracing() {
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .try_init();
    }

    pub async fn run<H: SkillHandler>(handler: H) -> Result<()> {
        Self::init_tracing();
        let env = SkillEnv::from_env()?;
        std::fs::create_dir_all(&env.data_dir)
            .with_context(|| format!("create skill data dir {:?}", env.data_dir))?;

        let core = CoreClient::new(&env.core_api_url, &env.skill_secret)?;
        let ctx = SkillContext {
            env: env.clone(),
            core,
        };
        let handler = Arc::new(handler);

        // Trigger initial config load; fail startup if config is invalid so skills never fail open.
        handler
            .on_config_reload(&ctx)
            .await
            .with_context(|| format!("initial config load failed for skill `{}`", env.skill_id))?;

        let mut app = Router::new()
            .route("/health", get(handle_health::<H>))
            .route("/invoke/voice", post(handle_voice::<H>))
            .route("/invoke/event", post(handle_event::<H>))
            .route("/invoke/media", post(handle_media_event::<H>))
            .route("/invoke/cron", post(handle_cron::<H>))
            .route("/config/reload", post(handle_config_reload::<H>))
            .with_state(RuntimeState {
                handler: handler.clone(),
                ctx: ctx.clone(),
            });

        if let Some(api) = handler.api_router(ctx.clone()) {
            app = app.nest("/api", api);
        }

        let listener = TcpListener::bind(&env.listen_addr)
            .await
            .with_context(|| format!("failed to bind skill listener on {}", env.listen_addr))?;

        info!(
            skill_id = %env.skill_id,
            addr = %env.listen_addr,
            "skill subprocess started"
        );

        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .context("skill HTTP server exited with error")?;

        info!(skill_id = %env.skill_id, "skill subprocess stopped cleanly");
        Ok(())
    }
}

fn check_core_auth(headers: &HeaderMap, expected_secret: &str) -> bool {
    let Some(val) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = val.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_secret.as_bytes())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_health<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
) -> impl IntoResponse {
    let mut body = serde_json::json!({
        "status": "ok",
        "skill_id": state.ctx.env.skill_id,
    });
    if let Some(dynamic) = state.handler.dynamic_triggers() {
        body["dynamic_triggers"] = serde_json::to_value(dynamic).unwrap_or_default();
    }
    Json(body)
}

async fn handle_voice<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<VoiceInvokeRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "unauthorized"})))
            .into_response();
    }
    let started = std::time::Instant::now();
    let device_id = req.device_id.clone();
    let dialog_id = req.dialog_id.clone();
    let text = req.text.clone();
    info!(%device_id, %dialog_id, text = %text, "on_voice received");
    match state.handler.on_voice(&state.ctx, req).await {
        Ok(resp) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let reply_preview = resp
                .reply
                .as_deref()
                .map(|s| s.chars().take(80).collect::<String>());
            info!(%device_id, handled = resp.handled, reply = ?reply_preview, elapsed_ms, "on_voice finished");
            (StatusCode::OK, Json(resp)).into_response()
        }
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, %device_id, error = %err, "on_voice failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_event<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<EventInvokeRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "unauthorized"})))
            .into_response();
    }
    info!(device_id = %req.device_id, event = ?req.event, status = ?req.status, "on_event received");
    match state.handler.on_event(&state.ctx, req).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_event failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_media_event<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<MediaEventRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "unauthorized"})))
            .into_response();
    }
    info!(
        device_id = %req.device_id,
        session_id = %req.session_id,
        kind = ?req.kind,
        "on_media_event received"
    );
    match state.handler.on_media_event(&state.ctx, req).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_media_event failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_cron<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<CronInvokeRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "unauthorized"})))
            .into_response();
    }
    info!(cron_id = %req.cron_id, triggered_at = %req.triggered_at, "on_cron received");
    match state.handler.on_cron(&state.ctx, req).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_cron failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_config_reload<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "unauthorized"})))
            .into_response();
    }
    info!("on_config_reload triggered");
    match state.handler.on_config_reload(&state.ctx).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_config_reload failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

fn redact_sdk_url(url: &str) -> String {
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

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"secret-123", b"secret-123"));
        assert!(!constant_time_eq(b"secret-123", b"secret-124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }
}
