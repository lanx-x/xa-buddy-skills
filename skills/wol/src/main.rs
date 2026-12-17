mod packet;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use std::sync::RwLock;
use xa_skill_sdk::prelude::*;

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

#[derive(Default)]
struct WolSkill {
    config: RwLock<WolConfig>,
}

#[xa_skill]
impl WolSkill {
    #[init]
    fn init() -> Self {
        Self::default()
    }

    #[on_config_change]
    fn reload(&self, Config(cfg): Config<WolConfig>) {
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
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

    fn wake(&self, device_id: &str, host: &WolHost) -> Result<Action, String> {
        let mac = packet::parse_mac(&host.mac).map_err(|e| e.to_string())?;
        let packet = UdpDatagram {
            address: host.broadcast.parse().map_err(|_| "请填写 IPv4 地址")?,
            port: host.port,
            payload: packet::build_magic_packet(mac).to_vec(),
        };
        Ok(Action::send_udp(packet, Some(device_id.into())))
    }
    #[on_voice]
    fn on_voice(&self, req: Voice) -> Result<Option<Vec<Action>>> {
        let Some(host) = self.find_matching_host(&req.text) else {
            return Ok(None);
        };
        let via = host
            .via_device_id
            .as_deref()
            .unwrap_or(if host.use_source_speaker {
                &req.device_id
            } else {
                "server"
            });
        let action = self.wake(via, &host).map_err(anyhow::Error::msg)?;
        Ok(Some(vec![
            action,
            Action::speak(format!("已向{}发送唤醒信号", host.name)),
        ]))
    }
    #[get("/hosts")]
    fn hosts(&self) -> Json<serde_json::Value> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        Json(serde_json::json!({"hosts":cfg.hosts}))
    }
    #[get("/config")]
    fn config(&self) -> Json<WolConfig> {
        Json(
            self.config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        )
    }
    #[put("/config")]
    fn save(&self, store: ConfigStore, Json(cfg): Json<WolConfig>) -> Result<Json<WolConfig>> {
        store.save(&cfg)?;
        self.reload(Config(cfg.clone()));
        Ok(Json(cfg))
    }
    #[post("/wake/{name}")]
    async fn wake_host(
        &self,
        executor: Executor,
        Path(name): Path<String>,
        body: Option<Json<WakeBody>>,
    ) -> impl IntoResponse {
        let lower = name.to_lowercase();
        let host = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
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

        match async {
            let action = self.wake(path_dev, &host)?;
            executor
                .execute(path_dev, vec![action])
                .await
                .map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        }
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
}
#[derive(Debug, Deserialize, Default)]
struct WakeBody {
    #[serde(default)]
    via_device_id: Option<String>,
}
