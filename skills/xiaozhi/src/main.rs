use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::response::IntoResponse;
use axum::Json;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{
    connect_async, tungstenite::client::IntoClientRequest, MaybeTlsStream, WebSocketStream,
};
use tracing::{info, warn};
use xa_skill_sdk::{xa_skill, Action, AudioStore, BackendKind, Config, ConfigStore, Voice};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct XiaoZhiConfig {
    #[serde(default = "default_ota_url")]
    ota_url: String,
    #[serde(default = "default_websocket_url")]
    websocket_url: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    identity_initialized: bool,
    #[serde(default)]
    activation_code: String,
    #[serde(default)]
    activation_challenge: String,
    #[serde(default)]
    binding_pending: bool,
    #[serde(default)]
    bound: bool,
    #[serde(default = "default_true")]
    continuous: bool,
    #[serde(default = "default_timeout")]
    session_timeout_secs: u64,
}

impl Default for XiaoZhiConfig {
    fn default() -> Self {
        Self {
            ota_url: default_ota_url(),
            websocket_url: default_websocket_url(),
            access_token: String::new(),
            device_id: String::new(),
            client_id: String::new(),
            identity_initialized: false,
            activation_code: String::new(),
            activation_challenge: String::new(),
            binding_pending: false,
            bound: false,
            continuous: true,
            session_timeout_secs: default_timeout(),
        }
    }
}

fn generate_virtual_device_id() -> String {
    let mut bytes = [0u8; 6];
    bytes.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..6]);
    // Locally administered, unicast MAC for this skill's virtual XiaoZhi identity.
    bytes[0] = (bytes[0] & 0xfc) | 0x02;
    bytes.map(|b| format!("{b:02x}")).join(":")
}

fn default_ota_url() -> String {
    "https://api.tenclass.net/xiaozhi/ota/".to_string()
}

fn default_websocket_url() -> String {
    "wss://api.tenclass.net/xiaozhi/v1/".to_string()
}

fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    30
}

fn is_mac_address(value: &str) -> bool {
    let parts: Vec<_> = value.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && u8::from_str_radix(part, 16).is_ok())
}

fn clear_binding_state(cfg: &mut XiaoZhiConfig) {
    cfg.websocket_url = default_websocket_url();
    cfg.access_token.clear();
    cfg.activation_code.clear();
    cfg.activation_challenge.clear();
    cfg.binding_pending = false;
    cfg.bound = false;
}

type WsSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct WsSession {
    socket: WsSocket,
    sample_rate: u32,
    audio_format: String,
}

struct SessionEntry {
    conn: Arc<tokio::sync::Mutex<WsSession>>,
    sample_rate: u32,
    audio_format: String,
    last_used: Instant,
}

enum StreamInit {
    Ready,
    Retryable(String),
    Server(String),
}

enum PumpOutcome {
    Completed,
    Interrupted,
    ConnectionError(String),
    ServerError(String),
}

fn remove_session_if(
    sessions: &std::sync::Mutex<HashMap<String, SessionEntry>>,
    session_id: &str,
    conn: &Arc<tokio::sync::Mutex<WsSession>>,
) {
    let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = map.get(session_id) {
        if Arc::ptr_eq(&entry.conn, conn) {
            map.remove(session_id);
        }
    }
}

const MAX_SESSIONS: usize = 8;
const MAX_TEXT_CHARS: usize = 16;

fn prune_sessions(map: &mut HashMap<String, SessionEntry>) {
    while map.len() > MAX_SESSIONS {
        let oldest = map
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(key) => {
                map.remove(&key);
            }
            None => break,
        }
    }
}

struct XiaoZhiSkill {
    config: Arc<RwLock<XiaoZhiConfig>>,
    sessions: Arc<std::sync::Mutex<HashMap<String, SessionEntry>>>,
    http: reqwest::Client,
}

impl XiaoZhiSkill {
    fn new() -> Self {
        Self {
            config: Arc::new(RwLock::new(XiaoZhiConfig::default())),
            sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("build HTTP client"),
        }
    }

    fn clear_sessions(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    async fn request_ota(&self, cfg: &XiaoZhiConfig) -> Result<serde_json::Value> {
        anyhow::ensure!(
            is_mac_address(&cfg.device_id),
            "设备 ID 必须是冒号分隔的 MAC 格式"
        );
        anyhow::ensure!(!cfg.client_id.trim().is_empty(), "客户端 ID 不能为空");
        let payload = serde_json::json!({
            "version": 2,
            "language": "zh-CN",
            "flash_size": 16777216,
            "minimum_free_heap_size": "65536",
            "mac_address": cfg.device_id,
            "uuid": cfg.client_id,
            "chip_model_name": "esp32s3",
            "chip_info": {"model": 9, "cores": 2, "revision": 0, "features": 18},
            "application": {
                "name": "xa-buddy-xiaozhi-skill",
                "version": "0.1.0",
                "compile_time": "2026-12-19T00:00:00Z",
                "idf_version": "software-client"
            },
            "partition_table": [],
            "ota": {"label": "ota_0"},
            "board": {
                "type": "xa-buddy-xiaozhi-skill",
                "name": "xa-buddy-xiaozhi-skill",
                "manufacturer": "lanx-x",
                "mac": cfg.device_id
            },
            "protocol": {"features": {"mcp": false, "aec": false, "glyph_push": false}}
        });
        let response = self
            .http
            .post(&cfg.ota_url)
            .header("Device-Id", &cfg.device_id)
            .header("Client-Id", &cfg.client_id)
            .header("User-Agent", "xa-buddy-xiaozhi-skill/0.1.0")
            .header("Accept-Language", "zh-CN")
            .header("Activation-Version", "1")
            .json(&payload)
            .send()
            .await
            .context("请求小智官方 OTA 配置失败")?;
        anyhow::ensure!(
            response.status().is_success(),
            "小智 OTA 返回 HTTP {}",
            response.status()
        );
        response.json().await.context("解析小智 OTA 响应失败")
    }

    fn apply_ota_response(cfg: &mut XiaoZhiConfig, value: &serde_json::Value) {
        let mut received_websocket = false;
        if let Some(ws) = value.get("websocket") {
            if let Some(url) = ws.get("url").and_then(|x| x.as_str()) {
                if !url.trim().is_empty() {
                    cfg.websocket_url = url.trim().to_string();
                }
            }
            if let Some(token) = ws.get("token").and_then(|x| x.as_str()) {
                cfg.access_token = token.trim().to_string();
            }
            received_websocket = ws.get("url").is_some() || ws.get("token").is_some();
        }
        let activation = value.get("activation");
        let activation_code = activation
            .and_then(|a| a.get("code"))
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if activation_code.is_empty() {
            cfg.activation_code.clear();
            cfg.activation_challenge.clear();
            cfg.binding_pending = false;
            // OTA without an activation challenge means the identity is already bound.
            cfg.bound = received_websocket || !cfg.access_token.trim().is_empty();
        } else {
            cfg.activation_code = activation_code;
            cfg.activation_challenge = activation
                .and_then(|a| a.get("challenge"))
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            cfg.binding_pending = true;
            cfg.bound = false;
        }
    }

    async fn open_session(&self, cfg: &XiaoZhiConfig) -> Result<WsSession> {
        anyhow::ensure!(
            !cfg.websocket_url.trim().is_empty(),
            "尚未获取小智云端连接地址，请先完成设备绑定"
        );
        anyhow::ensure!(!cfg.device_id.trim().is_empty(), "请先填写小智设备 ID");
        anyhow::ensure!(!cfg.client_id.trim().is_empty(), "请先填写客户端 ID");

        let mut request = cfg
            .websocket_url
            .trim()
            .into_client_request()
            .context("小智 WebSocket 地址无效")?;
        let headers = request.headers_mut();
        if !cfg.access_token.trim().is_empty() {
            headers.insert(
                "Authorization",
                format!("Bearer {}", cfg.access_token.trim()).parse()?,
            );
        }
        headers.insert("Protocol-Version", "1".parse()?);
        headers.insert("Device-Id", cfg.device_id.trim().parse()?);
        headers.insert("Client-Id", cfg.client_id.trim().parse()?);
        let connect_started = Instant::now();
        let (mut socket, _) = timeout(Duration::from_secs(15), connect_async(request))
            .await
            .context("连接小智服务超时")??;
        let connect_ms = connect_started.elapsed().as_millis() as u64;

        let handshake_started = Instant::now();
        socket
            .send(Message::Text(
                serde_json::json!({
                    "type":"hello", "version":1, "transport":"websocket",
                    "audio_params":{"format":"opus","sample_rate":16000,"channels":1,"frame_duration":60}
                })
                .to_string()
                .into(),
            ))
            .await?;

        let mut sample_rate = 16_000u32;
        let mut audio_format = "opus".to_string();
        timeout(Duration::from_secs(10), async {
            while let Some(msg) = socket.next().await {
                match msg? {
                    Message::Text(body) => {
                        let value: serde_json::Value = serde_json::from_str(&body)?;
                        if value["type"] == "hello" && value["transport"] == "websocket" {
                            sample_rate = value["audio_params"]["sample_rate"]
                                .as_u64()
                                .unwrap_or(16_000) as u32;
                            audio_format = value["audio_params"]["format"]
                                .as_str()
                                .unwrap_or("opus")
                                .to_ascii_lowercase();
                            return Ok::<_, anyhow::Error>(());
                        }
                        if value["type"] == "error" || value["type"] == "alert" {
                            bail!("小智服务握手失败：{}", value);
                        }
                    }
                    Message::Close(frame) => bail!("小智服务关闭连接：{:?}", frame),
                    _ => {}
                }
            }
            bail!("小智服务在握手完成前断开连接")
        })
        .await
        .context("等待小智服务握手超时")??;
        let handshake_ms = handshake_started.elapsed().as_millis() as u64;
        info!(
            event_name = "xiaozhi.session.opened",
            connect_ms,
            handshake_ms,
            sample_rate,
            audio_format = %audio_format,
            "已连接小智服务"
        );

        Ok(WsSession {
            socket,
            sample_rate,
            audio_format,
        })
    }

    async fn get_or_open_session(
        &self,
        cfg: &XiaoZhiConfig,
        session_id: &str,
    ) -> Result<(Arc<tokio::sync::Mutex<WsSession>>, u32, String)> {
        let existing = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.get_mut(session_id).map(|entry| {
                entry.last_used = Instant::now();
                (
                    entry.conn.clone(),
                    entry.sample_rate,
                    entry.audio_format.clone(),
                )
            })
        };
        if let Some(existing) = existing {
            info!(event_name = "xiaozhi.session.reused", "复用已连接的小智会话");
            return Ok(existing);
        }
        let opened = self.open_session(cfg).await?;
        let sample_rate = opened.sample_rate;
        let audio_format = opened.audio_format.clone();
        let conn = Arc::new(tokio::sync::Mutex::new(opened));
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(session_id) {
            entry.last_used = Instant::now();
            return Ok((
                entry.conn.clone(),
                entry.sample_rate,
                entry.audio_format.clone(),
            ));
        }
        // A new conversation session starts a fresh XiaoZhi WebSocket. Drop cached
        // connections from previous sessions so they do not linger on the cloud side.
        map.retain(|key, _| key == session_id);
        map.insert(
            session_id.to_string(),
            SessionEntry {
                conn: conn.clone(),
                sample_rate,
                audio_format: audio_format.clone(),
                last_used: Instant::now(),
            },
        );
        prune_sessions(&mut map);
        Ok((conn, sample_rate, audio_format))
    }

    async fn pump_stream(
        session: &mut WsSession,
        text: &str,
        init_tx: &mut Option<tokio::sync::oneshot::Sender<StreamInit>>,
        tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> PumpOutcome {
        let sample_rate = session.sample_rate;
        let decode_opus = session.audio_format.eq_ignore_ascii_case("opus");
        let mut decoder = if decode_opus {
            match opus_pure::OpusDecoder::new(sample_rate as i32, 1) {
                Ok(decoder) => Some(decoder),
                Err(err) => {
                    return PumpOutcome::ConnectionError(format!("初始化 Opus 解码器失败：{err}"));
                }
            }
        } else {
            None
        };
        let max_samples = opus_pure::MAX_PACKET_SAMPLES * sample_rate as usize / 48_000;
        let mut pcm = vec![0i16; max_samples];
        let WsSession { socket, .. } = session;
        let started = Instant::now();
        if let Err(err) = socket
            .send(Message::Text(
                serde_json::json!({"type":"listen","state":"detect","text":text})
                    .to_string()
                    .into(),
            ))
            .await
        {
            return PumpOutcome::ConnectionError(format!("发送小智请求失败：{err}"));
        }
        info!(
            event_name = "xiaozhi.listen.sent",
            elapsed_ms = started.elapsed().as_millis() as u64,
            chars = text.chars().count(),
            "已发送小智文本请求"
        );

        let mut ready = false;
        let mut received_tts = false;
        let mut saw_audio = false;
        let mut saw_stt = false;
        let mut saw_llm = false;
        loop {
            let next = tokio::select! {
                _ = tx.closed() => return PumpOutcome::Interrupted,
                result = timeout(Duration::from_secs(30), socket.next()) => match result {
                    Ok(Some(Ok(msg))) => msg,
                    Ok(Some(Err(err))) => return PumpOutcome::ConnectionError(format!("小智连接错误：{err}")),
                    Ok(None) => return PumpOutcome::ConnectionError("小智服务连接已断开".to_string()),
                    Err(_) => return PumpOutcome::Interrupted,
                },
            };
            match next {
                Message::Binary(chunk) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if !saw_audio {
                        saw_audio = true;
                        info!(
                            event_name = "xiaozhi.audio.first",
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            bytes = chunk.len(),
                            "收到小智首包音频"
                        );
                    }
                    let payload = if let Some(decoder) = decoder.as_mut() {
                        match decoder.decode_s16(&chunk, max_samples, &mut pcm) {
                            Ok(samples) => {
                                let mut bytes = Vec::with_capacity(samples * 2);
                                for sample in &pcm[..samples] {
                                    bytes.extend_from_slice(&sample.to_le_bytes());
                                }
                                bytes
                            }
                            Err(err) => {
                                return PumpOutcome::ConnectionError(format!(
                                    "解码小智 Opus 音频失败：{err}"
                                ));
                            }
                        }
                    } else {
                        chunk.to_vec()
                    };
                    if !ready {
                        ready = true;
                        if let Some(t) = init_tx.take() {
                            let _ = t.send(StreamInit::Ready);
                        }
                    }
                    if tx.send(payload).await.is_err() {
                        return PumpOutcome::Interrupted;
                    }
                }
                Message::Text(body) => {
                    let value: serde_json::Value = match serde_json::from_str(&body) {
                        Ok(value) => value,
                        Err(err) => return PumpOutcome::ConnectionError(format!("解析小智响应失败：{err}")),
                    };
                    let message_type = value["type"].as_str().unwrap_or("");
                    let state = value["state"].as_str().unwrap_or("");
                    if !ready {
                        match message_type {
                            "stt" | "llm" | "tts" => {
                                ready = true;
                                if let Some(t) = init_tx.take() {
                                    let _ = t.send(StreamInit::Ready);
                                }
                            }
                            "alert" => {
                                let message = value["message"].as_str().unwrap_or("未知提示");
                                warn!(
                                    event_name = "xiaozhi.server.alert",
                                    elapsed_ms = started.elapsed().as_millis() as u64,
                                    message = %message,
                                    "小智服务提示"
                                );
                                return PumpOutcome::ServerError(format!("小智服务提示：{message}"));
                            }
                            "error" => {
                                warn!(
                                    event_name = "xiaozhi.server.error",
                                    elapsed_ms = started.elapsed().as_millis() as u64,
                                    "小智服务返回错误"
                                );
                                return PumpOutcome::ServerError(format!("小智对话失败：{value}"));
                            }
                            _ => continue,
                        }
                    }
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    match (message_type, state) {
                        ("tts", "start") => {
                            received_tts = true;
                            info!(
                                event_name = "xiaozhi.tts.start",
                                elapsed_ms,
                                "小智开始返回 TTS 音频"
                            );
                        }
                        ("tts", "stop") if received_tts => {
                            info!(
                                event_name = "xiaozhi.tts.stop",
                                elapsed_ms,
                                "小智 TTS 音频结束"
                            );
                            return PumpOutcome::Completed;
                        }
                        ("stt", _) if !saw_stt => {
                            saw_stt = true;
                            info!(event_name = "xiaozhi.stt.received", elapsed_ms, "小智已识别文本");
                        }
                        ("llm", _) if !saw_llm => {
                            saw_llm = true;
                            info!(event_name = "xiaozhi.llm.first", elapsed_ms, "小智模型开始输出");
                        }
                        ("alert", _) => {
                            let message = value["message"].as_str().unwrap_or("未知提示");
                            warn!(
                                event_name = "xiaozhi.server.alert",
                                elapsed_ms,
                                message = %message,
                                "小智服务提示"
                            );
                            return PumpOutcome::ServerError(format!("小智服务提示：{message}"));
                        }
                        ("error", _) => {
                            warn!(
                                event_name = "xiaozhi.server.error",
                                elapsed_ms,
                                "小智服务返回错误"
                            );
                            return PumpOutcome::ServerError(format!("小智对话失败：{value}"));
                        }
                        _ => {}
                    }
                }
                Message::Close(_) => {
                    return PumpOutcome::ConnectionError("小智服务关闭连接".to_string());
                }
                _ => {}
            }
        }
    }

    fn spawn_stream_task(
        conn: Arc<tokio::sync::Mutex<WsSession>>,
        sessions: Arc<std::sync::Mutex<HashMap<String, SessionEntry>>>,
        session_id: String,
        text: String,
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        init_tx: tokio::sync::oneshot::Sender<StreamInit>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut guard = conn.lock().await;
            let mut init_slot = Some(init_tx);
            let outcome = Self::pump_stream(&mut guard, &text, &mut init_slot, &tx).await;
            let had_pending_init = init_slot.is_some();
            if let Some(tx_init) = init_slot.take() {
                let init = match &outcome {
                    PumpOutcome::ServerError(message) => StreamInit::Server(message.clone()),
                    PumpOutcome::ConnectionError(message) => StreamInit::Retryable(message.clone()),
                    PumpOutcome::Interrupted => StreamInit::Retryable("小智推流已中断".to_string()),
                    PumpOutcome::Completed => StreamInit::Retryable("小智未返回音频".to_string()),
                };
                let _ = tx_init.send(init);
            }
            match outcome {
                PumpOutcome::Completed => {
                    // Keep a healthy connection for the next turn of the same continuous
                    // conversation, but drop it if no audio stream ever started.
                    if had_pending_init {
                        let _ = guard.socket.close(None).await;
                        remove_session_if(&sessions, &session_id, &conn);
                    }
                }
                PumpOutcome::ServerError(message) => {
                    warn!(error = %message, "xiaozhi streaming rejected");
                    let _ = guard.socket.close(None).await;
                    remove_session_if(&sessions, &session_id, &conn);
                }
                PumpOutcome::Interrupted => {
                    let _ = guard.socket.close(None).await;
                    remove_session_if(&sessions, &session_id, &conn);
                }
                PumpOutcome::ConnectionError(message) => {
                    warn!(error = %message, "xiaozhi streaming connection failed");
                    remove_session_if(&sessions, &session_id, &conn);
                }
            }
        })
    }

    async fn ask_stream(
        &self,
        cfg: &XiaoZhiConfig,
        session_id: &str,
        text: &str,
        audio: &AudioStore,
        use_pcm: bool,
    ) -> Result<Action> {
        let char_count = text.chars().count();
        anyhow::ensure!(
            char_count <= MAX_TEXT_CHARS,
            "小智服务单条文本最多 {MAX_TEXT_CHARS} 个字符，请简短一些"
        );

        let mut attempt = 0;
        loop {
            let (conn, sample_rate, _audio_format) =
                self.get_or_open_session(cfg, session_id).await?;
            let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
            let (init_tx, init_rx) = tokio::sync::oneshot::channel::<StreamInit>();
            let task = Self::spawn_stream_task(
                conn.clone(),
                self.sessions.clone(),
                session_id.to_string(),
                text.to_string(),
                tx,
                init_tx,
            );
            let init = match timeout(Duration::from_secs(10), init_rx).await {
                Ok(Ok(init)) => init,
                Ok(Err(_)) => StreamInit::Retryable("小智推流任务意外结束".to_string()),
                Err(_) => StreamInit::Retryable("等待小智响应超时".to_string()),
            };
            match init {
                StreamInit::Ready => {
                    info!(
                        event_name = "xiaozhi.playback.mode",
                        mode = if use_pcm { "pcm_stream" } else { "wav" },
                        "选择小智音频输出方式"
                    );
                    let source = if use_pcm {
                        audio.stream_pcm(sample_rate, 1, "S16_LE", pcm_stream(rx))?
                    } else {
                        audio.stream("audio/wav", wav_stream(sample_rate, rx))?
                    };
                    return Ok(Action::play_audio(source));
                }
                StreamInit::Server(message) => {
                    let _ = task.await;
                    bail!("{message}");
                }
                StreamInit::Retryable(message) => {
                    task.abort();
                    let _ = task.await;
                    remove_session_if(&self.sessions, session_id, &conn);
                    if attempt == 0 {
                        attempt = 1;
                        continue;
                    }
                    bail!("{message}");
                }
            }
        }
    }

    async fn complete_activation(&self, store: &ConfigStore) -> Result<Option<XiaoZhiConfig>> {
        let mut updated = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if updated.bound && !updated.binding_pending {
            return Ok(Some(updated));
        }
        if !updated.binding_pending {
            return Ok(None);
        }
        anyhow::ensure!(
            !updated.activation_challenge.is_empty(),
            "小智 OTA 未返回激活 challenge，请重新获取绑定码"
        );
        let activate_url = format!("{}/activate", updated.ota_url.trim_end_matches('/'));
        let response = self
            .http
            .post(&activate_url)
            .header("Device-Id", &updated.device_id)
            .header("Client-Id", &updated.client_id)
            .header("User-Agent", "xa-buddy-xiaozhi-skill/0.1.0")
            .header("Accept-Language", "zh-CN")
            .header("Activation-Version", "1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .context("查询小智设备激活状态失败")?;
        match response.status() {
            reqwest::StatusCode::OK => {}
            reqwest::StatusCode::ACCEPTED => return Ok(None),
            status => bail!("小智激活接口返回 HTTP {}", status),
        }
        let ota = self.request_ota(&updated).await?;
        Self::apply_ota_response(&mut updated, &ota);
        anyhow::ensure!(
            updated.bound && !updated.binding_pending,
            "小智服务仍要求绑定，请检查控制台设备状态"
        );
        store.save(&updated)?;
        self.clear_sessions();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = updated.clone();
        Ok(Some(updated))
    }
}

fn wav_stream_header(sample_rate: u32) -> Vec<u8> {
    // Streaming WAV: sizes are left as "unknown" so data can be appended live.
    const UNKNOWN: u32 = 0xFFFF_FFFF;
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&UNKNOWN.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&UNKNOWN.to_le_bytes());
    out
}

fn pcm_stream(rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Body {
    use futures_util::StreamExt;
    let chunks = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let body = chunks.map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk)));
    Body::from_stream(body)
}

fn wav_stream(sample_rate: u32, rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Body {
    use futures_util::StreamExt;
    let header = wav_stream_header(sample_rate);
    let chunks = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let body = futures_util::stream::once(async move { header })
        .chain(chunks)
        .map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk)));
    Body::from_stream(body)
}

#[derive(Serialize)]
struct PublicConfig {
    ota_url: String,
    device_id: String,
    client_id: String,
    activation_code: String,
    binding_pending: bool,
    bound: bool,
    continuous: bool,
    session_timeout_secs: u64,
}

#[derive(Deserialize)]
struct UpdateConfig {
    #[serde(default = "default_ota_url")]
    ota_url: String,
    continuous: bool,
    session_timeout_secs: u64,
}

#[xa_skill]
impl XiaoZhiSkill {
    #[init]
    fn init() -> Self {
        Self::new()
    }

    #[on_config_change]
    fn configure(&self, Config(cfg): Config<XiaoZhiConfig>, store: ConfigStore) -> Result<()> {
        let mut cfg = cfg;
        let mut dirty = false;
        let identity_valid = cfg.identity_initialized
            && is_mac_address(&cfg.device_id)
            && uuid::Uuid::parse_str(&cfg.client_id).is_ok();
        if !identity_valid {
            cfg.device_id = generate_virtual_device_id();
            cfg.client_id = uuid::Uuid::new_v4().to_string();
            cfg.identity_initialized = true;
            // A new virtual device identity cannot reuse the previous cloud binding.
            clear_binding_state(&mut cfg);
            dirty = true;
        }
        if !cfg.bound && !cfg.binding_pending && !cfg.access_token.trim().is_empty() {
            // Migrate configs saved before the explicit bound flag existed.
            cfg.bound = true;
            dirty = true;
        }
        if dirty {
            store.save(&cfg)?;
        }
        self.clear_sessions();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        info!("xiaozhi skill config loaded");
        Ok(())
    }

    #[on_voice]
    async fn on_voice(
        &self,
        req: Voice,
        audio: AudioStore,
        store: ConfigStore,
    ) -> Result<Option<Vec<Action>>> {
        let mut cfg = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let text = req.text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if cfg.binding_pending {
            match self.complete_activation(&store).await {
                Ok(Some(updated)) => cfg = updated,
                Ok(None) => {
                    return Ok(Some(vec![Action::speak(
                        "请先在小智控制台添加设备并输入验证码，完成后会自动确认绑定。"
                            .to_string(),
                    )]));
                }
                Err(err) => {
                    warn!(error = %err, "xiaozhi binding check failed");
                    return Ok(Some(vec![Action::speak(format!(
                        "小智绑定检查失败：{}",
                        err
                    ))]));
                }
            }
        }
        if !cfg.bound {
            return Ok(Some(vec![Action::speak(
                "请先到技能面板申请绑定码并完成小智设备绑定。".to_string(),
            )]));
        }
        let timeout_secs = cfg.session_timeout_secs.clamp(5, 180);
        let use_pcm = req.backend == Some(BackendKind::Agent);
        let action = match self
            .ask_stream(&cfg, &req.session_id, text, &audio, use_pcm)
            .await
        {
            Ok(action) => action,
            Err(err) => {
                warn!(error = %err, "xiaozhi request failed");
                return Ok(Some(vec![Action::speak(format!(
                    "小智暂时无法回复：{}",
                    err
                ))]));
            }
        };
        Ok(Some(vec![if cfg.continuous {
            action.expect_reply_for(Duration::from_secs(timeout_secs))
        } else {
            action
        }]))
    }

    #[get("/config")]
    async fn get_config(&self) -> impl IntoResponse {
        let c = self.config.read().unwrap_or_else(|e| e.into_inner());
        Json(PublicConfig {
            ota_url: c.ota_url.clone(),
            device_id: c.device_id.clone(),
            client_id: c.client_id.clone(),
            activation_code: c.activation_code.clone(),
            binding_pending: c.binding_pending,
            bound: c.bound,
            continuous: c.continuous,
            session_timeout_secs: c.session_timeout_secs,
        })
    }

    #[put("/config")]
    async fn put_config(
        &self,
        store: ConfigStore,
        Json(input): Json<UpdateConfig>,
    ) -> Result<impl IntoResponse> {
        let updated = {
            let mut c = self.config.write().unwrap_or_else(|e| e.into_inner());
            c.ota_url = input.ota_url.trim().to_string();
            c.continuous = input.continuous;
            c.session_timeout_secs = input.session_timeout_secs.clamp(5, 180);
            c.clone()
        };
        store.save(&updated)?;
        Ok(Json(serde_json::json!({"saved": true})))
    }

    #[post("/binding/start")]
    async fn start_binding(&self, store: ConfigStore) -> Result<impl IntoResponse> {
        let mut updated = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if updated.bound && !updated.binding_pending {
            return Ok(Json(serde_json::json!({
                "bound": true,
                "binding_pending": false,
                "activation_code": ""
            })));
        }
        let ota = self.request_ota(&updated).await?;
        Self::apply_ota_response(&mut updated, &ota);
        if updated.binding_pending {
            anyhow::ensure!(!updated.activation_code.is_empty(), "小智 OTA 没有返回绑定验证码");
        }
        anyhow::ensure!(
            updated.binding_pending || updated.bound,
            "小智 OTA 未返回绑定验证码"
        );
        store.save(&updated)?;
        self.clear_sessions();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = updated.clone();
        Ok(Json(serde_json::json!({
            "bound": updated.bound,
            "activation_code": updated.activation_code,
            "binding_pending": updated.binding_pending
        })))
    }

    #[post("/binding/check")]
    async fn check_binding(&self, store: ConfigStore) -> Result<impl IntoResponse> {
        let mut updated = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if updated.bound && !updated.binding_pending {
            // Reconcile with the cloud: a device unbound in the console returns to
            // the activation flow on the next OTA request.
            let before = updated.clone();
            let ota = self.request_ota(&updated).await?;
            Self::apply_ota_response(&mut updated, &ota);
            if updated != before {
                store.save(&updated)?;
                self.clear_sessions();
                *self.config.write().unwrap_or_else(|e| e.into_inner()) = updated;
            }
        } else if updated.binding_pending {
            let _ = self.complete_activation(&store).await?;
        }
        let c = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(Json(serde_json::json!({
            "bound": c.bound,
            "binding_pending": c.binding_pending,
            "activation_code": c.activation_code
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_mac_formatted_virtual_device_ids() {
        assert!(is_mac_address("02:ab:cd:ef:01:23"));
        assert!(!is_mac_address("02-ab-cd-ef-01-23"));
        assert!(!is_mac_address("not-a-device"));
    }

    #[test]
    fn official_ota_config_is_the_default() {
        let cfg = XiaoZhiConfig::default();
        assert_eq!(cfg.ota_url, "https://api.tenclass.net/xiaozhi/ota/");
        assert_eq!(cfg.websocket_url, "wss://api.tenclass.net/xiaozhi/v1/");
        assert!(cfg.continuous);
        assert!(!cfg.bound);
    }

    #[test]
    fn ota_activation_response_clears_bound_state() {
        let mut cfg = XiaoZhiConfig::default();
        cfg.bound = true;
        cfg.access_token = "old-token".to_string();
        XiaoZhiSkill::apply_ota_response(
            &mut cfg,
            &serde_json::json!({
                "activation": {"code": "123456", "challenge": "abc"}
            }),
        );
        assert!(cfg.binding_pending);
        assert!(!cfg.bound);
        assert_eq!(cfg.activation_code, "123456");
        assert_eq!(cfg.activation_challenge, "abc");
    }

    #[test]
    fn ota_bound_response_persists_websocket_credentials() {
        let mut cfg = XiaoZhiConfig::default();
        XiaoZhiSkill::apply_ota_response(
            &mut cfg,
            &serde_json::json!({
                "websocket": {"url": "wss://example.test/v1/", "token": "tok-1"}
            }),
        );
        assert!(cfg.bound);
        assert!(!cfg.binding_pending);
        assert!(cfg.activation_code.is_empty());
        assert_eq!(cfg.websocket_url, "wss://example.test/v1/");
        assert_eq!(cfg.access_token, "tok-1");

        // A subsequent response without websocket details keeps persisted credentials.
        XiaoZhiSkill::apply_ota_response(
            &mut cfg,
            &serde_json::json!({"websocket": {}}),
        );
        assert!(cfg.bound);
        assert_eq!(cfg.websocket_url, "wss://example.test/v1/");
        assert_eq!(cfg.access_token, "tok-1");
    }

    #[test]
    fn decodes_xiaozhi_opus_packet_to_60ms_pcm() {
        // First Opus packet from the official Xiaozhi cloud (60 ms, 24 kHz mono).
        let packet: [u8; 121] = [0xdb, 0x83, 0x02, 0x02, 0xff, 0xfe, 0xff, 0xfe, 0x7a, 0x9a, 0x4a, 0xfd, 0xf4, 0x4c, 0xaa, 0x10, 0x1c, 0xa7, 0x02, 0x97, 0x33, 0x9d, 0xeb, 0x2d, 0xe9, 0x34, 0x30, 0x17, 0x7f, 0x5a, 0xae, 0x0c, 0xa0, 0xf5, 0x62, 0xf4, 0x32, 0xe2, 0x22, 0x2f, 0x94, 0x1d, 0x04, 0x50, 0x74, 0x44, 0x97, 0x1e, 0xfd, 0x36, 0xce, 0x30, 0x18, 0xe1, 0xaa, 0xd9, 0xd5, 0x04, 0x67, 0xca, 0xb0, 0xdf, 0x09, 0x2d, 0x6c, 0x6a, 0xe7, 0x75, 0x75, 0xf6, 0x69, 0x50, 0xd5, 0x2c, 0x45, 0x98, 0x33, 0x47, 0xff, 0x6e, 0x3e, 0xd4, 0xf4, 0x2b, 0xf4, 0xff, 0xb8, 0x4f, 0x39, 0x90, 0x4e, 0x6b, 0x17, 0x53, 0xb1, 0xc1, 0xbd, 0x16, 0xfc, 0x6f, 0xc3, 0x3c, 0x41, 0x9d, 0xad, 0x5b, 0x1a, 0x78, 0x63, 0xa6, 0xa8, 0x21, 0x23, 0xc2, 0x4f, 0x44, 0x6a, 0x7a, 0xb0, 0xf3, 0x7b];
        let mut decoder = opus_pure::OpusDecoder::new(24_000, 1).unwrap();
        let mut pcm = vec![0i16; opus_pure::MAX_PACKET_SAMPLES];
        let samples = decoder
            .decode_s16(&packet, opus_pure::MAX_PACKET_SAMPLES, &mut pcm)
            .unwrap();
        assert_eq!(samples, 1_440);
        assert!(pcm[..samples].iter().any(|&s| s != 0));
    }

    #[test]
    fn streaming_wav_header_marks_unknown_sizes() {
        let header = wav_stream_header(24_000);
        assert_eq!(header.len(), 44);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[8..16], b"WAVEfmt ");
        assert_eq!(&header[36..40], b"data");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), 0xFFFF_FFFF);
        assert_eq!(u32::from_le_bytes(header[40..44].try_into().unwrap()), 0xFFFF_FFFF);
        assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), 24_000);
    }

    #[test]
    fn clearing_binding_state_keeps_settings_but_drops_credentials() {
        let mut cfg = XiaoZhiConfig::default();
        cfg.websocket_url = "wss://example.test/v1/".to_string();
        cfg.access_token = "tok-1".to_string();
        cfg.activation_code = "123456".to_string();
        cfg.activation_challenge = "abc".to_string();
        cfg.binding_pending = true;
        cfg.bound = true;
        cfg.session_timeout_secs = 42;
        clear_binding_state(&mut cfg);
        assert_eq!(cfg.websocket_url, default_websocket_url());
        assert!(cfg.access_token.is_empty());
        assert!(cfg.activation_code.is_empty());
        assert!(cfg.activation_challenge.is_empty());
        assert!(!cfg.binding_pending);
        assert!(!cfg.bound);
        assert_eq!(cfg.session_timeout_secs, 42);
    }
}
