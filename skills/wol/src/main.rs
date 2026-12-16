use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WolConfig {
    #[serde(default)]
    hosts: Vec<WolHost>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WolHost {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub mac: String,
    #[serde(default = "default_broadcast")]
    pub broadcast: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub via_device_id: Option<String>,
    #[serde(default)]
    pub use_source_speaker: bool,
}

fn default_broadcast() -> String {
    "255.255.255.255".to_string()
}

fn default_port() -> u16 {
    9
}

#[derive(Debug, Deserialize)]
struct VoiceInvokeRequest {
    device_id: String,
    #[allow(dead_code)]
    #[serde(default)]
    dialog_id: String,
    text: String,
}

#[derive(Debug, Serialize)]
struct VoiceInvokeResponse {
    handled: bool,
    reply: Option<String>,
}

#[derive(Debug, Serialize)]
struct CoreWolRequest {
    mac: String,
    broadcast: String,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    via_device_id: Option<String>,
}

#[derive(Clone)]
struct AppState {
    config: Arc<RwLock<WolConfig>>,
    config_path: PathBuf,
    core_api_url: String,
    skill_secret: String,
    http: reqwest::Client,
}

impl AppState {
    fn check_auth(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let expected = format!("Bearer {}", self.skill_secret);
        let ok = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| v == expected)
            .unwrap_or(false);
        if ok {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }

    fn reload_config(&self) -> Result<usize, String> {
        let loaded = load_config_from_disk(&self.config_path)?;
        let count = loaded.hosts.len();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = loaded;
        Ok(count)
    }

    fn find_matching_host(&self, text: &str) -> Option<WolHost> {
        let lower = text.to_lowercase();
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        for host in &cfg.hosts {
            if !host.name.is_empty() && lower.contains(&host.name.to_lowercase()) {
                return Some(host.clone());
            }
            for alias in &host.aliases {
                if !alias.is_empty() && lower.contains(&alias.to_lowercase()) {
                    return Some(host.clone());
                }
            }
        }
        None
    }

    async fn send_wol(&self, device_id: &str, req: &CoreWolRequest) -> Result<(), String> {
        let url = format!("{}/speaker/{}/wol", self.core_api_url, device_id);
        let resp = self
            .http
            .post(&url)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.skill_secret))
            .json(req)
            .send()
            .await
            .map_err(|e| format!("POST {url} failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Core send_wol failed ({status}): {body}"));
        }
        Ok(())
    }
}

fn load_config_from_disk(path: &Path) -> Result<WolConfig, String> {
    if !path.exists() {
        return Ok(WolConfig::default());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {path:?} failed: {e}"))?;
    if raw.trim().is_empty() {
        return Ok(WolConfig::default());
    }
    serde_json::from_str(&raw).map_err(|e| format!("parse {path:?} failed: {e}"))
}

fn save_config_to_disk(path: &Path, cfg: &WolConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir {parent:?} failed: {e}"))?;
    }
    let body = serde_json::to_string_pretty(cfg).map_err(|e| format!("serialize failed: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("write {tmp:?} failed: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp:?} -> {path:?} failed: {e}"))?;
    Ok(())
}

async fn handle_health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn handle_config_reload(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if let Err(code) = state.check_auth(&headers) {
        return Err((code, Json(serde_json::json!({ "error": "unauthorized" }))));
    }
    match state.reload_config() {
        Ok(count) => {
            eprintln!("[xa-skill-wol] config reloaded hosts={count}");
            Ok(Json(serde_json::json!({ "ok": true })))
        }
        Err(err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err })),
        )),
    }
}

async fn handle_voice(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<VoiceInvokeRequest>,
) -> Result<Json<VoiceInvokeResponse>, (StatusCode, Json<serde_json::Value>)> {
    if let Err(code) = state.check_auth(&headers) {
        return Err((code, Json(serde_json::json!({ "error": "unauthorized" }))));
    }

    let Some(host) = state.find_matching_host(&req.text) else {
        return Ok(Json(VoiceInvokeResponse {
            handled: false,
            reply: None,
        }));
    };

    let via = host.via_device_id.clone().or_else(|| {
        if host.use_source_speaker {
            Some(req.device_id.clone())
        } else {
            Some("server".to_string())
        }
    });
    let path_dev = via.as_deref().unwrap_or("server");

    if let Err(err) = state
        .send_wol(
            path_dev,
            &CoreWolRequest {
                mac: host.mac.clone(),
                broadcast: host.broadcast.clone(),
                port: host.port,
                via_device_id: via.clone(),
            },
        )
        .await
    {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err })),
        ));
    }

    eprintln!(
        "[xa-skill-wol] woke host={} mac={} via={:?}",
        host.name, host.mac, via
    );
    Ok(Json(VoiceInvokeResponse {
        handled: true,
        reply: Some(format!("已向{}发送唤醒信号", host.name)),
    }))
}

async fn api_list_hosts(State(state): State<AppState>) -> impl IntoResponse {
    let hosts = state
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .hosts
        .clone();
    Json(serde_json::json!({ "hosts": hosts }))
}

async fn api_get_config(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    Json(cfg)
}

async fn api_put_config(
    State(state): State<AppState>,
    Json(cfg): Json<WolConfig>,
) -> impl IntoResponse {
    if let Err(err) = save_config_to_disk(&state.config_path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response();
    }
    let count = cfg.hosts.len();
    *state.config.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
    eprintln!("[xa-skill-wol] config updated via panel hosts={count}");
    Json(cfg).into_response()
}

#[derive(Debug, Deserialize, Default)]
struct WakeBody {
    #[serde(default)]
    via_device_id: Option<String>,
}

async fn api_wake_host(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    body: Option<Json<WakeBody>>,
) -> impl IntoResponse {
    let lower = name.to_lowercase();
    let host = {
        let cfg = state.config.read().unwrap_or_else(|e| e.into_inner());
        cfg.hosts
            .iter()
            .find(|h| {
                h.name.to_lowercase() == lower
                    || h.aliases.iter().any(|a| a.to_lowercase() == lower)
            })
            .cloned()
    };

    let Some(host) = host else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("host `{name}` not found") })),
        )
            .into_response();
    };

    let via = body
        .and_then(|b| b.0.via_device_id)
        .or_else(|| host.via_device_id.clone())
        .or_else(|| Some("server".to_string()));
    let path_dev = via.as_deref().unwrap_or("server");

    match state
        .send_wol(
            path_dev,
            &CoreWolRequest {
                mac: host.mac.clone(),
                broadcast: host.broadcast.clone(),
                port: host.port,
                via_device_id: via.clone(),
            },
        )
        .await
    {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "host": host.name,
            "mac": host.mac,
            "via": via,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

#[tokio::main]
async fn main() {
    let addr = env::var("XA_SKILL_LISTEN_ADDR").expect("XA_SKILL_LISTEN_ADDR is required");
    let core_api_url = env::var("XA_CORE_API_URL")
        .expect("XA_CORE_API_URL is required")
        .trim_end_matches('/')
        .to_string();
    let skill_secret = env::var("XA_SKILL_SECRET").unwrap_or_default();
    let data_dir = PathBuf::from(env::var("XA_DATA_DIR").unwrap_or_else(|_| ".".to_string()));
    let config_path = PathBuf::from(
        env::var("XA_CONFIG_PATH")
            .unwrap_or_else(|_| data_dir.join("config.json").to_string_lossy().to_string()),
    );
    let _ = std::fs::create_dir_all(&data_dir);

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("build reqwest client");

    let state = AppState {
        config: Arc::new(RwLock::new(WolConfig::default())),
        config_path,
        core_api_url,
        skill_secret,
        http,
    };

    match state.reload_config() {
        Ok(count) => eprintln!("[xa-skill-wol] loaded hosts={count}"),
        Err(err) => {
            eprintln!("[xa-skill-wol] initial config load failed: {err}");
            std::process::exit(1);
        }
    }

    let api_router = Router::new()
        .route("/hosts", get(api_list_hosts))
        .route("/config", get(api_get_config).put(api_put_config))
        .route("/wake/{name}", post(api_wake_host));

    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/invoke/voice", post(handle_voice))
        .route("/config/reload", post(handle_config_reload))
        .nest("/api", api_router)
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("failed to bind listen address");
    eprintln!("[xa-skill-wol] listening on {addr}");
    axum::serve(listener, app).await.expect("server error");
}
