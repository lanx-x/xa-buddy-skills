use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{
    connect_async, tungstenite::client::IntoClientRequest, MaybeTlsStream, WebSocketStream,
};
use tracing::{info, warn};

use crate::config::{is_mac_address, Profile, XiaozhiBinding, XiaozhiProviderConfig};
use crate::provider::PcmTurn;

type WsSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const MAX_SESSIONS: usize = 8;
const MAX_TEXT_CHARS: usize = 16;

struct WsSession {
    socket: WsSocket,
    sample_rate: u32,
    audio_format: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionKey {
    profile_id: String,
    session_id: String,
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
    sessions: &Mutex<HashMap<SessionKey, SessionEntry>>,
    key: &SessionKey,
    conn: &Arc<tokio::sync::Mutex<WsSession>>,
) {
    let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = map.get(key) {
        if Arc::ptr_eq(&entry.conn, conn) {
            map.remove(key);
        }
    }
}

fn prune_sessions(map: &mut HashMap<SessionKey, SessionEntry>) {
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

pub struct XiaozhiProvider {
    sessions: Arc<Mutex<HashMap<SessionKey, SessionEntry>>>,
    http: reqwest::Client,
}

impl XiaozhiProvider {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("build HTTP client"),
        }
    }

    pub fn clear_sessions(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn clear_profile_sessions(&self, profile_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| key.profile_id != profile_id);
    }

    pub async fn request_ota(
        &self,
        cfg: &XiaozhiProviderConfig,
        binding: &XiaozhiBinding,
    ) -> Result<serde_json::Value> {
        anyhow::ensure!(
            is_mac_address(&binding.device_id),
            "设备 ID 必须是冒号分隔的 MAC 格式"
        );
        anyhow::ensure!(!binding.client_id.trim().is_empty(), "客户端 ID 不能为空");
        let payload = serde_json::json!({
            "version": 2,
            "language": "zh-CN",
            "flash_size": 16777216,
            "minimum_free_heap_size": "65536",
            "mac_address": binding.device_id,
            "uuid": binding.client_id,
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
                "mac": binding.device_id
            },
            "protocol": {"features": {"mcp": false, "aec": false, "glyph_push": false}}
        });
        let response = self
            .http
            .post(&cfg.ota_url)
            .header("Device-Id", &binding.device_id)
            .header("Client-Id", &binding.client_id)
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

    /// Query the activation endpoint for a pending binding.
    /// Returns true when the device became bound, false while still awaiting confirmation.
    pub async fn check_activation(
        &self,
        cfg: &XiaozhiProviderConfig,
        binding: &mut XiaozhiBinding,
    ) -> Result<bool> {
        anyhow::ensure!(
            !binding.activation_challenge.is_empty(),
            "小智 OTA 未返回激活 challenge，请重新获取绑定码"
        );
        let activate_url = format!("{}/activate", cfg.ota_url.trim_end_matches('/'));
        let response = self
            .http
            .post(&activate_url)
            .header("Device-Id", &binding.device_id)
            .header("Client-Id", &binding.client_id)
            .header("User-Agent", "xa-buddy-xiaozhi-skill/0.1.0")
            .header("Accept-Language", "zh-CN")
            .header("Activation-Version", "1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .context("查询小智设备激活状态失败")?;
        match response.status() {
            reqwest::StatusCode::OK => {}
            reqwest::StatusCode::ACCEPTED => return Ok(false),
            status => bail!("小智激活接口返回 HTTP {}", status),
        }
        let ota = self.request_ota(cfg, binding).await?;
        binding.apply_ota_response(&ota);
        anyhow::ensure!(
            binding.bound && !binding.binding_pending,
            "小智服务仍要求绑定，请检查控制台设备状态"
        );
        Ok(true)
    }

    async fn open_session(&self, binding: &XiaozhiBinding) -> Result<WsSession> {
        anyhow::ensure!(
            !binding.websocket_url.trim().is_empty(),
            "尚未获取小智云端连接地址，请先完成设备绑定"
        );
        anyhow::ensure!(!binding.device_id.trim().is_empty(), "请先填写小智设备 ID");
        anyhow::ensure!(!binding.client_id.trim().is_empty(), "请先填写客户端 ID");

        let mut request = binding
            .websocket_url
            .trim()
            .into_client_request()
            .context("小智 WebSocket 地址无效")?;
        let headers = request.headers_mut();
        if !binding.access_token.trim().is_empty() {
            headers.insert(
                "Authorization",
                format!("Bearer {}", binding.access_token.trim()).parse()?,
            );
        }
        headers.insert("Protocol-Version", "1".parse()?);
        headers.insert("Device-Id", binding.device_id.trim().parse()?);
        headers.insert("Client-Id", binding.client_id.trim().parse()?);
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
            event_name = "voice.xiaozhi.session.opened",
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
        profile_id: &str,
        binding: &XiaozhiBinding,
        session_id: &str,
    ) -> Result<(Arc<tokio::sync::Mutex<WsSession>>, u32, String)> {
        let key = SessionKey {
            profile_id: profile_id.to_string(),
            session_id: session_id.to_string(),
        };
        let existing = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.get_mut(&key).map(|entry| {
                entry.last_used = Instant::now();
                (
                    entry.conn.clone(),
                    entry.sample_rate,
                    entry.audio_format.clone(),
                )
            })
        };
        if let Some(existing) = existing {
            info!(
                event_name = "voice.xiaozhi.session.reused",
                profile_id, "复用已连接的小智会话"
            );
            return Ok(existing);
        }
        let opened = self.open_session(binding).await?;
        let sample_rate = opened.sample_rate;
        let audio_format = opened.audio_format.clone();
        let conn = Arc::new(tokio::sync::Mutex::new(opened));
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&key) {
            entry.last_used = Instant::now();
            return Ok((
                entry.conn.clone(),
                entry.sample_rate,
                entry.audio_format.clone(),
            ));
        }
        map.insert(
            key,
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
        tx: &mpsc::Sender<Vec<u8>>,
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
            event_name = "voice.xiaozhi.listen.sent",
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
                            event_name = "voice.xiaozhi.audio.first",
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
                        Err(err) => {
                            return PumpOutcome::ConnectionError(format!(
                                "解析小智响应失败：{err}"
                            ));
                        }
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
                                    event_name = "voice.xiaozhi.server.alert",
                                    elapsed_ms = started.elapsed().as_millis() as u64,
                                    message = %message,
                                    "小智服务提示"
                                );
                                return PumpOutcome::ServerError(format!(
                                    "小智服务提示：{message}"
                                ));
                            }
                            "error" => {
                                warn!(
                                    event_name = "voice.xiaozhi.server.error",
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
                                event_name = "voice.xiaozhi.tts.start",
                                elapsed_ms, "小智开始返回 TTS 音频"
                            );
                        }
                        ("tts", "stop") if received_tts => {
                            info!(
                                event_name = "voice.xiaozhi.tts.stop",
                                elapsed_ms, "小智 TTS 音频结束"
                            );
                            return PumpOutcome::Completed;
                        }
                        ("stt", _) if !saw_stt => {
                            saw_stt = true;
                            info!(
                                event_name = "voice.xiaozhi.stt.received",
                                elapsed_ms, "小智已识别文本"
                            );
                        }
                        ("llm", _) if !saw_llm => {
                            saw_llm = true;
                            info!(
                                event_name = "voice.xiaozhi.llm.first",
                                elapsed_ms, "小智模型开始输出"
                            );
                        }
                        ("alert", _) => {
                            let message = value["message"].as_str().unwrap_or("未知提示");
                            warn!(
                                event_name = "voice.xiaozhi.server.alert",
                                elapsed_ms,
                                message = %message,
                                "小智服务提示"
                            );
                            return PumpOutcome::ServerError(format!("小智服务提示：{message}"));
                        }
                        ("error", _) => {
                            warn!(
                                event_name = "voice.xiaozhi.server.error",
                                elapsed_ms, "小智服务返回错误"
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
        sessions: Arc<Mutex<HashMap<SessionKey, SessionEntry>>>,
        key: SessionKey,
        text: String,
        tx: mpsc::Sender<Vec<u8>>,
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
                        remove_session_if(&sessions, &key, &conn);
                    }
                }
                PumpOutcome::ServerError(message) => {
                    warn!(error = %message, "xiaozhi streaming rejected");
                    let _ = guard.socket.close(None).await;
                    remove_session_if(&sessions, &key, &conn);
                }
                PumpOutcome::Interrupted => {
                    let _ = guard.socket.close(None).await;
                    remove_session_if(&sessions, &key, &conn);
                }
                PumpOutcome::ConnectionError(message) => {
                    warn!(error = %message, "xiaozhi streaming connection failed");
                    remove_session_if(&sessions, &key, &conn);
                }
            }
        })
    }

    pub async fn ask(&self, profile: &Profile, session_id: &str, text: &str) -> Result<PcmTurn> {
        let binding = profile
            .xiaozhi_binding()
            .context("当前角色尚未初始化小智绑定")?;
        anyhow::ensure!(
            binding.bound,
            "尚未完成小智设备绑定，请先在「百变声优」面板获取验证码并绑定"
        );
        let char_count = text.chars().count();
        anyhow::ensure!(
            char_count <= MAX_TEXT_CHARS,
            "小智服务单条文本最多 {MAX_TEXT_CHARS} 个字符，请简短一些"
        );

        let mut attempt = 0;
        loop {
            let (conn, sample_rate, _audio_format) = self
                .get_or_open_session(&profile.id, binding, session_id)
                .await?;
            let (tx, rx) = mpsc::channel::<Vec<u8>>(32);
            let (init_tx, init_rx) = tokio::sync::oneshot::channel::<StreamInit>();
            let key = SessionKey {
                profile_id: profile.id.clone(),
                session_id: session_id.to_string(),
            };
            let task = Self::spawn_stream_task(
                conn.clone(),
                self.sessions.clone(),
                key.clone(),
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
                        event_name = "voice.xiaozhi.playback.ready",
                        profile_id = %profile.id,
                        sample_rate,
                        "小智音频流已就绪"
                    );
                    return Ok(PcmTurn { sample_rate, rx });
                }
                StreamInit::Server(message) => {
                    let _ = task.await;
                    bail!("{message}");
                }
                StreamInit::Retryable(message) => {
                    task.abort();
                    let _ = task.await;
                    remove_session_if(&self.sessions, &key, &conn);
                    if attempt == 0 {
                        attempt = 1;
                        continue;
                    }
                    bail!("{message}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_xiaozhi_opus_packet_to_60ms_pcm() {
        // First Opus packet from the official Xiaozhi cloud (60 ms, 24 kHz mono).
        let packet: [u8; 121] = [
            0xdb, 0x83, 0x02, 0x02, 0xff, 0xfe, 0xff, 0xfe, 0x7a, 0x9a, 0x4a, 0xfd, 0xf4, 0x4c,
            0xaa, 0x10, 0x1c, 0xa7, 0x02, 0x97, 0x33, 0x9d, 0xeb, 0x2d, 0xe9, 0x34, 0x30, 0x17,
            0x7f, 0x5a, 0xae, 0x0c, 0xa0, 0xf5, 0x62, 0xf4, 0x32, 0xe2, 0x22, 0x2f, 0x94, 0x1d,
            0x04, 0x50, 0x74, 0x44, 0x97, 0x1e, 0xfd, 0x36, 0xce, 0x30, 0x18, 0xe1, 0xaa, 0xd9,
            0xd5, 0x04, 0x67, 0xca, 0xb0, 0xdf, 0x09, 0x2d, 0x6c, 0x6a, 0xe7, 0x75, 0x75, 0xf6,
            0x69, 0x50, 0xd5, 0x2c, 0x45, 0x98, 0x33, 0x47, 0xff, 0x6e, 0x3e, 0xd4, 0xf4, 0x2b,
            0xf4, 0xff, 0xb8, 0x4f, 0x39, 0x90, 0x4e, 0x6b, 0x17, 0x53, 0xb1, 0xc1, 0xbd, 0x16,
            0xfc, 0x6f, 0xc3, 0x3c, 0x41, 0x9d, 0xad, 0x5b, 0x1a, 0x78, 0x63, 0xa6, 0xa8, 0x21,
            0x23, 0xc2, 0x4f, 0x44, 0x6a, 0x7a, 0xb0, 0xf3, 0x7b,
        ];
        let mut decoder = opus_pure::OpusDecoder::new(24_000, 1).unwrap();
        let mut pcm = vec![0i16; opus_pure::MAX_PACKET_SAMPLES];
        let samples = decoder
            .decode_s16(&packet, opus_pure::MAX_PACKET_SAMPLES, &mut pcm)
            .unwrap();
        assert_eq!(samples, 1_440);
        assert!(pcm[..samples].iter().any(|&s| s != 0));
    }
}
