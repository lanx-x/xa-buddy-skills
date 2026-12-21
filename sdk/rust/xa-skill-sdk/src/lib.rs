use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use anyhow::Result;
use anyhow::{bail, Context};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::net::TcpListener;
/// Use `xa_skill_sdk::tracing::info!(event_name = "my_skill.ready", "Ready")`.
pub use tracing;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
/// Propagate the current invocation's log fields into a separately spawned task.
pub use xa_log::inherit as with_log_context;
pub use xa_skill_protocol::*;

/// Environment configuration injected by `xa-server` into every Skill subprocess.
#[derive(Debug, Clone)]
struct SkillEnv {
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
struct CoreClient {
    base_url: String,
    secret: String,
    http: reqwest::Client,
}

#[derive(Debug, thiserror::Error)]
#[error("action rejected ({status}): {message}")]
pub struct ActionRejected {
    pub status: StatusCode,
    pub message: String,
}

#[derive(Debug)]
pub struct DndActive;
impl std::fmt::Display for DndActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("dnd_active")
    }
}
impl std::error::Error for DndActive {}
impl CoreClient {
    pub fn new(base_url: impl Into<String>, secret: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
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

    pub async fn list_skills(&self) -> Result<Vec<CoreSkillSummary>> {
        let url = format!("{}/skills", self.base_url);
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
            bail!("Core list_skills failed ({status}): {body}");
        }
        resp.json().await.context("decode list_skills response")
    }

    async fn submit(&self, device_id: &str, actions: Vec<VoiceAction>) -> Result<ActionResult> {
        let response = self
            .http
            .post(format!("{}/actions", self.base_url))
            .header("authorization", self.auth_header())
            .json(&ActionRequest {
                device_id: device_id.into(),
                actions,
            })
            .send()
            .await?;
        if response.status() == StatusCode::CONFLICT {
            return Err(DndActive.into());
        }
        if !response.status().is_success() {
            return Err(ActionRejected {
                status: response.status(),
                message: response.text().await?,
            }
            .into());
        }
        Ok(response.json().await?)
    }

    pub async fn update_dynamic_triggers(&self, req: &CoreDynamicTriggersRequest) -> Result<()> {
        let url = format!("{}/triggers", self.base_url);
        info!(
            keywords = req.keywords.len(),
            regex = req.regex.len(),
            "core.update_dynamic_triggers"
        );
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

mod audio;
pub use audio::AudioStore;
mod audio_session;
pub use audio_session::{
    AudioPcmSpec, AudioSession, AudioSessionEvent, AudioSessionStart, AudioSessionWriter,
};
mod actions;
mod capabilities;
mod runtime;

use actions::wire;
pub use actions::Action;
use capabilities::Host;
pub use capabilities::{
    Config, ConfigStore, DataDir, Devices, Executor, HttpClient, MediaSession, Skills, Triggers,
};
pub use xa_skill_macros::xa_skill;
pub use xa_skill_protocol::{
    ActionResult as ExecutionResult, AudioSource as Audio, CronInvokeRequest as Cron,
    EventInvokeRequest as Event, MediaEventRequest as MediaEvent, VoiceInvokeRequest as Voice,
};

pub mod prelude {
    pub use crate::{
        xa_skill, Action, Audio, AudioPcmSpec, AudioSession, AudioSessionEvent, AudioSessionStart,
        AudioSessionWriter, AudioStore, Config, ConfigStore, CoreDynamicTriggersRequest,
        CoreSkillSummary, Cron, DataDir, Devices, Event, ExecutionResult, Executor, HttpClient,
        MediaEvent, MediaEventKind, MediaSession, Result, SkillTest, Skills, Triggers, UdpDatagram,
        Voice,
    };
    pub use xa_skill_protocol::AudioDuplex;
    pub use axum::{
        extract::{Path, Query},
        Json,
    };
    pub use std::time::Duration;
}

#[doc(hidden)]
pub mod __private {
    pub use crate::{
        actions::*, capabilities::Host, prelude::*, runtime::*, CoreDynamicTriggersRequest,
        CronInvokeResponse, VoiceInvokeResponse,
    };
    pub use async_trait::async_trait;
    pub use axum;
}
pub use runtime::SkillTest;
