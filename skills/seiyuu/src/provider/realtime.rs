use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{
    connect_async, tungstenite::client::IntoClientRequest, MaybeTlsStream, WebSocketStream,
};
use tracing::{info, warn};

use crate::config::{DuplexMode, Profile, RealtimeProtocol, RealtimeProviderConfig};
use crate::provider::{
    extract_protocol_error, extract_response_failure_detail, is_ignorable_protocol_error, option,
    spawn_duplex_task, DuplexCommand, DuplexSession, ProviderOption, VoiceEvent,
};

type WsSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub const SAMPLE_RATE: u32 = 24_000;

pub async fn connect(
    profile: &Profile,
    cfg: &RealtimeProviderConfig,
    protocol: RealtimeProtocol,
) -> Result<DuplexSession> {
    let model = profile.model.trim();
    let voice = profile.voice.trim();
    anyhow::ensure!(!model.is_empty(), "请先为该角色填写模型名称");
    anyhow::ensure!(!voice.is_empty(), "请先为该角色填写音色");
    anyhow::ensure!(
        !cfg.api_key.trim().is_empty(),
        "请先在 Provider 设置中填写实时语音 API Key"
    );

    let url = build_realtime_url(cfg, model)?;
    let mut request = url
        .clone()
        .into_client_request()
        .context("实时语音 WebSocket 地址无效")?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", cfg.api_key.trim()).parse()?,
    );
    request
        .headers_mut()
        .insert("User-Agent", format!("xa-buddy-seiyuu-skill/{}", env!("CARGO_PKG_VERSION")).parse()?);

    let connect_started = Instant::now();
    let (mut socket, response) = timeout(Duration::from_secs(15), connect_async(request))
        .await
        .context("连接实时语音服务超时")?
        .context("连接实时语音服务失败")?;
    let logid = response
        .headers()
        .get("x-tt-logid")
        .or_else(|| response.headers().get("x-request-id"))
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    info!(
        event_name = "voice.realtime.connected",
        elapsed_ms = connect_started.elapsed().as_millis() as u64,
        protocol = ?protocol,
        %logid,
        "已连接实时语音服务"
    );

    // Wait for session.created before sending session.update.
    timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(body))) => {
                    let value: Value =
                        serde_json::from_str(&body).context("解析实时语音握手响应失败")?;
                    match value["type"].as_str().unwrap_or("") {
                        "session.created" => break Ok::<_, anyhow::Error>(()),
                        "error" => {
                            bail!("实时语音会话创建失败：{}", extract_error_message(&value));
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    bail!("实时语音服务关闭连接：{:?}", frame);
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => bail!("实时语音连接错误：{err}"),
                None => bail!("实时语音服务在握手完成前断开连接"),
            }
        }
    })
    .await
    .context("等待实时语音会话创建超时")??;

    let update = session_update_payload(protocol, profile);
    send_json(&mut socket, &update).await?;

    timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(body))) => {
                    let value: Value =
                        serde_json::from_str(&body).context("解析实时语音配置响应失败")?;
                    match value["type"].as_str().unwrap_or("") {
                        "session.updated" => break Ok::<_, anyhow::Error>(()),
                        "error" => {
                            bail!("实时语音会话配置失败：{}", extract_error_message(&value));
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    bail!("实时语音服务关闭连接：{:?}", frame);
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => bail!("实时语音连接错误：{err}"),
                None => bail!("实时语音服务在配置确认前断开连接"),
            }
        }
    })
    .await
    .context("等待实时语音会话配置确认超时")??;

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (event_tx, event_rx) = mpsc::channel(64);
    let (control, task_guard) =
        spawn_duplex_task(cmd_tx, run_task(socket, protocol, cmd_rx, event_tx));
    Ok(DuplexSession {
        control,
        events: event_rx,
        _task_guard: task_guard,
    })
}

async fn run_task(
    mut socket: WsSocket,
    protocol: RealtimeProtocol,
    mut cmd_rx: Receiver<DuplexCommand>,
    event_tx: Sender<VoiceEvent>,
) {
    let mut response_active = false;
    let mut transcript = String::new();
    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(DuplexCommand::Pcm(pcm)) => {
                        if pcm.is_empty() {
                            continue;
                        }
                        let pcm = match protocol {
                            RealtimeProtocol::OpenAi => resample_16k_to_24k(&pcm),
                            RealtimeProtocol::Qwen => pcm,
                        };
                        let encoded = base64::engine::general_purpose::STANDARD.encode(pcm);
                        let event = json!({
                            "type": "input_audio_buffer.append",
                            "audio": encoded,
                        });
                        if send_json(&mut socket, &event).await.is_err() {
                            break;
                        }
                    }
                    Some(DuplexCommand::CancelResponse) => {
                        if response_active {
                            if send_json(&mut socket, &json!({"type": "response.cancel"})).await.is_err() {
                                break;
                            }
                            response_active = false;
                        }
                    }
                    Some(DuplexCommand::OutputStarted) | Some(DuplexCommand::OutputDone) => {}
                    Some(DuplexCommand::StartGreeting { role_name }) => {
                        let instruction = if role_name.trim().is_empty() {
                            "请先用一句简短自然的话主动向用户打招呼，表示已经准备好对话，不要等待用户先说话。".to_string()
                        } else {
                            format!(
                                "你是「{}」。请先用一句简短自然的话主动向用户打招呼，并表明自己已经准备好对话，不要等待用户先说话。",
                                role_name.trim()
                            )
                        };
                        // Both Qwen and OpenAI-compatible servers backed by chat
                        // templates require at least one user message before
                        // `response.create` is accepted. Role instructions are
                        // already applied through `session.update`.
                        let create = json!({
                            "type": "conversation.item.create",
                            "item": {
                                "type": "message",
                                "role": "user",
                                "content": [{"type": "input_text", "text": instruction}],
                            },
                        });
                        if send_json(&mut socket, &create).await.is_err() {
                            break;
                        }
                        if send_json(&mut socket, &json!({"type": "response.create"}))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(DuplexCommand::Close) => {
                        close_socket(&mut socket).await;
                        break;
                    }
                    None => {
                        close_socket(&mut socket).await;
                        break;
                    }
                }
            }
            incoming = socket.next() => {
                match incoming {
                    Some(Ok(Message::Text(body))) => {
                        let value: Value = match serde_json::from_str(&body) {
                            Ok(value) => value,
                            Err(err) => {
                                warn!(error = %err, "解析实时语音响应失败");
                                continue;
                            }
                        };
                        match parse_event(&value, &mut response_active, &mut transcript) {
                            ParsedEvent::Continue(events) => {
                                for event in events {
                                    if event_tx.send(event).await.is_err() {
                                        close_socket(&mut socket).await;
                                        return;
                                    }
                                }
                            }
                            ParsedEvent::Closed => {
                                close_socket(&mut socket).await;
                                break;
                            }
                            ParsedEvent::Error(message) => {
                                if is_ignorable_protocol_error(&message) {
                                    warn!(error = %message, "忽略实时语音可恢复协议错误");
                                    continue;
                                }
                                warn!(error = %message, "实时语音服务错误");
                                close_socket(&mut socket).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        warn!(error = %err, "实时语音连接错误");
                        break;
                    }
                }
            }
        }
    }
}

enum ParsedEvent {
    Continue(Vec<VoiceEvent>),
    Closed,
    Error(String),
}

fn parse_event(value: &Value, response_active: &mut bool, transcript: &mut String) -> ParsedEvent {
    let event_type = value["type"].as_str().unwrap_or("");
    match event_type {
        "error" => {
            let code = value
                .pointer("/error/code")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if code.eq_ignore_ascii_case("response_failed") {
                *response_active = false;
                let detail = extract_error_message(value);
                return ParsedEvent::Continue(vec![
                    VoiceEvent::ResponseFailed(format!("实时语音响应失败：{detail}")),
                    VoiceEvent::Activity,
                ]);
            }
            ParsedEvent::Error(extract_error_message(value))
        }
        "input_audio_buffer.speech_started" => {
            transcript.clear();
            // Keep response_active intact so a client CancelResponse can still reach
            // providers that do not auto-cancel on speech_started. Duplicate cancel
            // errors are filtered as recoverable protocol errors.
            ParsedEvent::Continue(vec![VoiceEvent::UserSpeechStarted, VoiceEvent::Activity])
        }
        "input_audio_buffer.speech_stopped" => ParsedEvent::Continue(vec![VoiceEvent::Activity]),
        "conversation.item.input_audio_transcription.started" => {
            transcript.clear();
            ParsedEvent::Continue(vec![VoiceEvent::Activity])
        }
        "conversation.item.input_audio_transcription.delta" => {
            if let Some(text) = event_text(value, &["delta", "text", "transcript"]) {
                transcript.push_str(text);
            }
            ParsedEvent::Continue(vec![VoiceEvent::Activity])
        }
        "conversation.item.input_audio_transcription.completed" => {
            let mut events = vec![VoiceEvent::Activity];
            if let Some(text) = event_text(value, &["transcript", "text", "delta"]) {
                *transcript = text.to_string();
            }
            if !transcript.is_empty() {
                events.push(VoiceEvent::UserTranscriptCompleted(transcript.clone()));
            }
            transcript.clear();
            ParsedEvent::Continue(events)
        }
        "response.created" | "response.output_audio.started" | "response.audio.started" => {
            *response_active = true;
            ParsedEvent::Continue(vec![VoiceEvent::Activity])
        }
        "response.output_audio.delta" | "response.audio.delta" => {
            let Some(delta) = value["delta"]
                .as_str()
                .or_else(|| value["audio"].as_str())
                .map(str::trim)
                .filter(|delta| !delta.is_empty())
            else {
                return ParsedEvent::Continue(vec![VoiceEvent::Activity]);
            };
            let bytes = match base64::engine::general_purpose::STANDARD.decode(delta) {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!(error = %err, "解码实时语音音频失败，忽略该音频帧");
                    return ParsedEvent::Continue(vec![VoiceEvent::Activity]);
                }
            };
            if bytes.is_empty() {
                return ParsedEvent::Continue(vec![VoiceEvent::Activity]);
            }
            *response_active = true;
            ParsedEvent::Continue(vec![VoiceEvent::Audio(bytes), VoiceEvent::Activity])
        }
        "response.output_audio.done" | "response.audio.done" => {
            ParsedEvent::Continue(vec![VoiceEvent::Activity])
        }
        "response.done" => {
            *response_active = false;
            let status = value
                .pointer("/response/status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if status == "cancelled" || status == "canceled" {
                return ParsedEvent::Continue(vec![
                    VoiceEvent::ResponseCancelled,
                    VoiceEvent::Activity,
                ]);
            }
            if status == "failed" {
                let detail = extract_response_failure_detail(value);
                return ParsedEvent::Continue(vec![
                    VoiceEvent::ResponseFailed(format!("实时语音响应失败：{detail}")),
                    VoiceEvent::Activity,
                ]);
            }
            ParsedEvent::Continue(vec![VoiceEvent::ResponseDone, VoiceEvent::Activity])
        }
        "response.canceled" | "response.cancelled" => {
            *response_active = false;
            ParsedEvent::Continue(vec![VoiceEvent::ResponseCancelled, VoiceEvent::Activity])
        }
        "session.closed" => ParsedEvent::Closed,
        _ => ParsedEvent::Continue(Vec::new()),
    }
}

fn event_text<'a>(value: &'a Value, fields: &[&str]) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|field| value[*field].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

async fn send_json(socket: &mut WsSocket, value: &Value) -> Result<()> {
    timeout(
        Duration::from_secs(2),
        socket.send(Message::Text(value.to_string().into())),
    )
    .await
    .context("发送实时语音事件超时")?
    .context("发送实时语音事件失败")
}

async fn close_socket(socket: &mut WsSocket) {
    let _ = timeout(Duration::from_secs(2), socket.close(None)).await;
}

pub fn resample_16k_to_24k(pcm: &[u8]) -> Vec<u8> {
    let samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    if samples.is_empty() {
        return Vec::new();
    }
    let input_len = samples.len();
    let output_len = input_len * 3 / 2;
    let mut out = Vec::with_capacity(output_len * 2);
    for i in 0..output_len {
        let pos_num = i * 2;
        let src_idx = pos_num / 3;
        let frac = pos_num % 3;
        let a = samples[src_idx.min(input_len - 1)] as i32;
        let b = samples[(src_idx + 1).min(input_len - 1)] as i32;
        let value = a + (b - a) * frac as i32 / 3;
        let sample = value.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

pub fn encode_query_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn build_realtime_url(cfg: &RealtimeProviderConfig, model: &str) -> Result<String> {
    let base = cfg.ws_url.trim();
    anyhow::ensure!(
        !base.is_empty(),
        "请先在 Provider 设置中填写实时语音 WebSocket 地址"
    );
    let encoded_model = encode_query_component(model.trim());
    if base.contains("{model}") {
        return Ok(base.replace("{model}", &encoded_model));
    }
    if base.contains("model=") || model.trim().is_empty() {
        return Ok(base.to_string());
    }
    let separator = if base.contains('?') { '&' } else { '?' };
    Ok(format!("{base}{separator}model={encoded_model}"))
}

pub struct RealtimeModelFetch {
    pub models: Vec<String>,
    pub source: String,
    pub warning: Option<String>,
}

pub fn preset_models(protocol: RealtimeProtocol) -> Vec<String> {
    match protocol {
        RealtimeProtocol::OpenAi => vec![
            "gpt-realtime-2.1".to_string(),
            "gpt-realtime-2.1-mini".to_string(),
            "gpt-realtime-1.5".to_string(),
            "gpt-realtime".to_string(),
            "gpt-4o-realtime-preview".to_string(),
        ],
        RealtimeProtocol::Qwen => vec![
            "qwen-audio-3.1-realtime-plus".to_string(),
            "qwen-audio-3.1-realtime-flash".to_string(),
            "qwen-audio-3.0-realtime-plus".to_string(),
            "qwen-audio-3.0-realtime-flash".to_string(),
            "qwen3.8-omni-flash-realtime".to_string(),
            "qwen3.5-omni-plus-realtime".to_string(),
            "qwen3.5-omni-flash-realtime".to_string(),
            "qwen3-omni-flash-realtime-2025-09-15".to_string(),
        ],
    }
}

pub fn models_url_from_ws(
    cfg: &RealtimeProviderConfig,
    protocol: RealtimeProtocol,
) -> Option<String> {
    let raw = cfg.ws_url.trim();
    if raw.is_empty() {
        return None;
    }
    let http = if let Some(rest) = raw.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = raw.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if raw.starts_with("https://") || raw.starts_with("http://") {
        raw.to_string()
    } else {
        return None;
    };
    let no_query = http
        .split('?')
        .next()
        .unwrap_or(&http)
        .trim_end_matches('/')
        .to_string();
    match protocol {
        RealtimeProtocol::Qwen => {
            if no_query.contains("dashscope.aliyuncs.com") {
                Some("https://dashscope.aliyuncs.com/compatible-mode/v1/models".to_string())
            } else if no_query.contains("dashscope-intl.aliyuncs.com") {
                Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1/models".to_string())
            } else if let Some(idx) = no_query.find("/api-ws/") {
                Some(format!("{}/compatible-mode/v1/models", &no_query[..idx]))
            } else if let Some(idx) = no_query.find("/realtime") {
                Some(format!("{}/models", &no_query[..idx]))
            } else {
                Some(format!("{no_query}/models"))
            }
        }
        RealtimeProtocol::OpenAi => {
            if let Some(idx) = no_query.find("/realtime") {
                Some(format!("{}/models", &no_query[..idx]))
            } else if let Some(idx) = no_query.find("/live/") {
                Some(format!("{}/models", &no_query[..idx]))
            } else if let Some(prefix) = no_query.strip_suffix("/live") {
                Some(format!("{prefix}/models"))
            } else {
                Some(format!("{no_query}/models"))
            }
        }
    }
}

async fn fetch_remote_models(
    cfg: &RealtimeProviderConfig,
    protocol: RealtimeProtocol,
) -> Result<Vec<String>> {
    anyhow::ensure!(!cfg.api_key.trim().is_empty(), "请先填写并保存 API Key");
    let url = models_url_from_ws(cfg, protocol).context("无法从 WebSocket 地址推导模型列表接口")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let response = client
        .get(&url)
        .bearer_auth(cfg.api_key.trim())
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("请求模型列表失败：{err}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let body: String = body.chars().take(200).collect();
        bail!("获取模型列表失败（HTTP {status}）：{body}");
    }
    let value: Value = response
        .json()
        .await
        .map_err(|err| anyhow::anyhow!("解析模型列表失败：{err}"))?;
    let items = value
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut all = Vec::new();
    for item in items {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let id = id.trim();
        if !id.is_empty() {
            all.push(id.to_string());
        }
    }
    let filtered: Vec<String> = match protocol {
        RealtimeProtocol::OpenAi => all
            .iter()
            .filter(|id| id.to_lowercase().contains("realtime"))
            .cloned()
            .collect(),
        RealtimeProtocol::Qwen => all
            .iter()
            .filter(|id| {
                let lower = id.to_lowercase();
                lower.contains("omni") || lower.contains("realtime")
            })
            .cloned()
            .collect(),
    };
    let mut models = if filtered.is_empty() { all } else { filtered };
    models.sort();
    models.dedup();
    Ok(models)
}

pub async fn fetch_models(
    cfg: &RealtimeProviderConfig,
    protocol: RealtimeProtocol,
) -> RealtimeModelFetch {
    let presets = preset_models(protocol);
    match fetch_remote_models(cfg, protocol).await {
        Ok(models) if !models.is_empty() => RealtimeModelFetch {
            models,
            source: "remote".to_string(),
            warning: None,
        },
        Ok(_) => RealtimeModelFetch {
            models: presets,
            source: "preset".to_string(),
            warning: Some("模型接口未返回模型".to_string()),
        },
        Err(err) => RealtimeModelFetch {
            models: presets,
            source: "preset".to_string(),
            warning: Some(err.to_string()),
        },
    }
}

pub fn voice_options(protocol: RealtimeProtocol) -> Vec<ProviderOption> {
    match protocol {
        RealtimeProtocol::OpenAi => vec![
            option("alloy", "alloy"),
            option("ash", "ash"),
            option("ballad", "ballad"),
            option("cedar", "cedar"),
            option("coral", "coral"),
            option("echo", "echo"),
            option("fable", "fable"),
            option("marin", "marin"),
            option("nova", "nova"),
            option("onyx", "onyx"),
            option("sage", "sage"),
            option("shimmer", "shimmer"),
            option("verse", "verse"),
        ],
        RealtimeProtocol::Qwen => {
            let mut voices = Vec::new();
            // Full-duplex Qwen Omni Realtime models (e.g. qwen-audio-3.0-realtime-flash)
            // use the longan/loong/v3.1/v3.6 voice families.
            for id in [
                "longanqian",
                "longanlingxin",
                "longanlufeng",
                "longanlingxi",
                "longanxiaoxin",
                "longanfengyue",
                "longanyuanfei",
                "longanhuan_v3.6",
                "longjielidou_v3.6",
                "longpaopao_v3.6",
                "longhuohuo_v3.6",
                "longchuanshu_v3.6",
                "loongmary",
                "loongeva_v3.6",
                "loongjohn",
                "daniel",
                "echo",
                "hannah",
                "sherry",
                "longanqian_v3.1",
                "yuxiaoyun_v3.1",
                "qiaoxiaojiao_v3.1",
                "xiaxiaochen_v3.1",
                "anmingyuan_v3.1",
                "wenhuaiqing_v3.1",
                "anxiaolan_v3.1",
                "xieshurou_v3.1",
                "baiqinglan_v3.1",
                "xuyuyuan_v3.1",
                "anruorou_v3.1",
                "wenhuaizhi_v3.1",
                "xiaoxingzhi_v3.1",
                "guyunshu_v3.1",
                "huozhuoshi_v3.1",
                "yeqinghe_v3.1",
                "yunhuanhuan_v3.1",
                "xuxiaoqiao_v3.1",
                "baianran_v3.1",
                "xuyanchu_v3.1",
                "yezhiqing_v3.1",
                "andi_v3.1",
                "anyuqing_v3.1",
                "emily_v3.1",
                "luna_v3.1",
                "eric_v3.1",
                "luca_v3.1",
                "abby_v3.1",
                "annie_v3.1",
                "ava_v3.1",
                "beth_v3.1",
                "betty_v3.1",
                "cally_v3.1",
                "cindy_v3.1",
                "donna_v3.1",
                "andy_v3.1",
                "brian_v3.1",
                "david_v3.1",
                "longanyuanfei_v3.1",
                "longjielidou_v3.1",
                "longanlingxi_v3.1",
                "longhuohuo_v3.1",
                "longyingtao_v3.1",
                "longanya_v3.1",
                "longwan_v3.1",
                "longxing_v3.1",
                "longhua_v3.1",
                "longhan_v3.1",
                "longanzhi_v3.1",
                "longzhe_v3.1",
                "longanyang_v3.1",
                "libai_v3.1",
                "longling_v3.1",
                "longniuniu_v3.1",
                "longshanshan_v3.1",
                "longpaopao_v3.1",
                "loongstella_v3.1",
                "longtian_v3.1",
                "longyuan_v3.1",
                "longmiao_v3.1",
                "longsanshu_v3.1",
                "longanli_v3.1",
                "longanwen_v3.1",
                "longanlang_v3.1",
                "longxiaoxia_v3.1",
                "longanchong_v3.1",
                "longanlingxin_v3.1",
                "xunanchuan_v3.1",
                "longanhuan_v3.1",
                "longanfengyue_v3.1",
            ] {
                voices.push(option(id, id));
            }
            // Legacy Qwen Omni Realtime voices kept for older models.
            for id in [
                "Tina", "Cherry", "Ethan", "Serena", "Dylan", "Jada", "Sunny", "Cindy", "Momo",
            ] {
                voices.push(option(id, id));
            }
            voices
        }
    }
}

pub fn session_update_payload(protocol: RealtimeProtocol, profile: &Profile) -> Value {
    let instructions = profile.instructions.trim();
    let voice = profile.voice.trim();
    let model = profile.model.trim();
    match protocol {
        RealtimeProtocol::OpenAi => json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "model": model,
                "output_modalities": ["audio"],
                "instructions": instructions,
                "audio": {
                    "input": {
                        "format": {"type": "audio/pcm", "rate": SAMPLE_RATE},
                        "turn_detection": {
                            "type": "server_vad",
                            "interrupt_response": profile.duplex_mode == DuplexMode::Full
                        },
                        "transcription": {"model": "gpt-4o-mini-transcribe"}
                    },
                    "output": {
                        "format": {"type": "audio/pcm", "rate": SAMPLE_RATE},
                        "voice": voice
                    }
                }
            }
        }),
        RealtimeProtocol::Qwen => {
            if model.starts_with("qwen-audio-") {
                json!({
                    "type": "session.update",
                    "session": {
                        "modalities": ["text", "audio"],
                        "voice": voice,
                        "instructions": instructions,
                        "input_audio_format": "pcm",
                        "output_audio_format": "pcm",
                        "turn_detection": {"type": "smart_turn_v2"}
                    }
                })
            } else {
                json!({
                    "type": "session.update",
                    "session": {
                        "modalities": ["text", "audio"],
                        "voice": voice,
                        "instructions": instructions,
                        "audio": {
                            "input": {
                                "format": {"type": "pcm", "sample_rate": 16_000},
                                "turn_detection": {"type": "server_vad"}
                            },
                            "output": {
                                "format": {"type": "pcm", "sample_rate": SAMPLE_RATE}
                            }
                        }
                    }
                })
            }
        }
    }
}

pub fn extract_error_message(value: &Value) -> String {
    extract_protocol_error(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;

    fn profile(protocol_voice: &str) -> Profile {
        Profile {
            id: "p1".to_string(),
            name: "测试".to_string(),
            triggers: vec!["我找测试".to_string()],
            provider: ProviderKind::OpenAiRealtime,
            duplex_mode: DuplexMode::Full,
            continuous: true,
            session_timeout_secs: 30,
            model: "gpt-realtime-2.1".to_string(),
            voice: protocol_voice.to_string(),
            instructions: "你是助手".to_string(),
            xiaozhi: None,
        }
    }

    fn cfg(addr: std::net::SocketAddr) -> RealtimeProviderConfig {
        RealtimeProviderConfig {
            ws_url: format!("ws://{addr}/realtime"),
            api_key: "test-key".to_string(),
        }
    }

    #[test]
    fn builds_url_with_model_placeholder_or_query() {
        let cfg = RealtimeProviderConfig {
            ws_url: "wss://api.openai.com/v1/realtime".to_string(),
            api_key: String::new(),
        };
        assert_eq!(
            build_realtime_url(&cfg, "gpt-realtime-2.1").unwrap(),
            "wss://api.openai.com/v1/realtime?model=gpt-realtime-2.1"
        );
        let cfg = RealtimeProviderConfig {
            ws_url: "wss://example.test/realtime?x=1".to_string(),
            ..cfg
        };
        assert_eq!(
            build_realtime_url(&cfg, "my/model").unwrap(),
            "wss://example.test/realtime?x=1&model=my%2Fmodel"
        );
        let cfg = RealtimeProviderConfig {
            ws_url: "wss://example.test/realtime/{model}".to_string(),
            ..cfg
        };
        assert_eq!(
            build_realtime_url(&cfg, "m1").unwrap(),
            "wss://example.test/realtime/m1"
        );
    }

    #[test]
    fn builds_audio_session_update_for_openai_and_qwen() {
        let p = profile("alloy");
        let openai = session_update_payload(RealtimeProtocol::OpenAi, &p);
        assert_eq!(openai["session"]["type"], "realtime");
        assert_eq!(openai["session"]["model"], "gpt-realtime-2.1");
        assert_eq!(openai["session"]["output_modalities"][0], "audio");
        assert_eq!(
            openai["session"]["audio"]["input"]["format"]["type"],
            "audio/pcm"
        );
        assert_eq!(
            openai["session"]["audio"]["input"]["turn_detection"]["type"],
            "server_vad"
        );
        assert_eq!(
            openai["session"]["audio"]["input"]["turn_detection"]["interrupt_response"],
            true
        );
        let mut half_profile = profile("alloy");
        half_profile.duplex_mode = DuplexMode::Half;
        let openai_half = session_update_payload(RealtimeProtocol::OpenAi, &half_profile);
        assert_eq!(
            openai_half["session"]["audio"]["input"]["turn_detection"]["interrupt_response"],
            false
        );
        assert_eq!(
            openai["session"]["audio"]["output"]["format"]["type"],
            "audio/pcm"
        );
        assert_eq!(openai["session"]["audio"]["output"]["voice"], "alloy");

        let mut qwen_audio_profile = profile("longanqian_v3.1");
        qwen_audio_profile.model = "qwen-audio-3.1-realtime-plus".to_string();
        let qwen_audio = session_update_payload(RealtimeProtocol::Qwen, &qwen_audio_profile);
        assert_eq!(qwen_audio["session"]["modalities"][0], "text");
        assert_eq!(qwen_audio["session"]["modalities"][1], "audio");
        assert_eq!(qwen_audio["session"]["voice"], "longanqian_v3.1");
        assert_eq!(qwen_audio["session"]["input_audio_format"], "pcm");
        assert_eq!(qwen_audio["session"]["output_audio_format"], "pcm");
        assert_eq!(
            qwen_audio["session"]["turn_detection"]["type"],
            "smart_turn_v2"
        );
        assert!(qwen_audio["session"].get("audio").is_none());

        let qwen_omni = session_update_payload(RealtimeProtocol::Qwen, &p);
        assert_eq!(
            qwen_omni["session"]["audio"]["input"]["format"]["sample_rate"],
            16_000
        );
        assert_eq!(
            qwen_omni["session"]["audio"]["output"]["format"]["type"],
            "pcm"
        );
        assert_eq!(
            qwen_omni["session"]["audio"]["output"]["format"]["sample_rate"],
            24_000
        );
    }

    #[test]
    fn derives_models_url_and_catalogs() {
        let openai = RealtimeProviderConfig {
            ws_url: "wss://api.openai.com/v1/realtime".to_string(),
            api_key: String::new(),
        };
        assert_eq!(
            models_url_from_ws(&openai, RealtimeProtocol::OpenAi).as_deref(),
            Some("https://api.openai.com/v1/models")
        );
        let qwen = RealtimeProviderConfig {
            ws_url: "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string(),
            api_key: String::new(),
        };
        assert_eq!(
            models_url_from_ws(&qwen, RealtimeProtocol::Qwen).as_deref(),
            Some("https://dashscope.aliyuncs.com/compatible-mode/v1/models")
        );
        assert!(!preset_models(RealtimeProtocol::OpenAi).is_empty());
        assert!(!preset_models(RealtimeProtocol::Qwen).is_empty());
        assert!(!voice_options(RealtimeProtocol::OpenAi).is_empty());
        let qwen_voices = voice_options(RealtimeProtocol::Qwen);
        assert!(qwen_voices.iter().any(|voice| voice.value == "longanqian"));
        assert!(qwen_voices.iter().any(|voice| voice.value == "Tina"));
    }

    #[test]
    fn resamples_16k_pcm_to_24k() {
        let input: Vec<u8> = std::iter::repeat(0u8).take(640).collect();
        assert_eq!(resample_16k_to_24k(&input).len(), 960);
        let samples: Vec<i16> = (0..320).map(|i| (i * 100) as i16).collect();
        let mut pcm = Vec::new();
        for sample in &samples {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let out = resample_16k_to_24k(&pcm);
        assert_eq!(out.len(), 960);
        let first = i16::from_le_bytes([out[0], out[1]]);
        assert_eq!(first, 0);
        let last = i16::from_le_bytes([out[958], out[959]]);
        assert_eq!(last, 31900);
    }

    #[test]
    fn parses_audio_delta_and_error_shapes() {
        let mut active = false;
        let mut transcript = String::new();
        let delta = json!({
            "type": "response.output_audio.delta",
            "delta": "AAEC"
        });
        match parse_event(&delta, &mut active, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events
                    .iter()
                    .any(|event| matches!(event, VoiceEvent::Audio(bytes) if bytes == &[0, 1, 2])));
                assert!(active);
            }
            _ => panic!("expected audio"),
        }
        let legacy = json!({
            "type": "response.audio.delta",
            "delta": "AAEC"
        });
        match parse_event(&legacy, &mut active, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events
                    .iter()
                    .any(|event| matches!(event, VoiceEvent::Audio(bytes) if bytes == &[0, 1, 2])));
            }
            _ => panic!("expected legacy audio"),
        }
        let cancelled = json!({
            "type": "response.done",
            "response": {
                "status": "cancelled",
                "status_details": {"reason": "turn_detected"}
            }
        });
        match parse_event(&cancelled, &mut active, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events
                    .iter()
                    .any(|event| matches!(event, VoiceEvent::ResponseCancelled)));
            }
            _ => panic!("expected cancelled response"),
        }
        let malformed = json!({
            "type": "response.output_audio.delta",
            "delta": "%%%"
        });
        match parse_event(&malformed, &mut active, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events
                    .iter()
                    .all(|event| matches!(event, VoiceEvent::Activity)));
            }
            _ => panic!("malformed audio frame should be ignored"),
        }
        let failed = json!({
            "type": "response.done",
            "response": {
                "status": "failed",
                "status_details": {
                    "error": {"code": 5501, "message": "upstream timeout"}
                }
            }
        });
        match parse_event(&failed, &mut active, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events.iter().any(|event| {
                    matches!(event, VoiceEvent::ResponseFailed(detail) if detail.contains("5501: upstream timeout"))
                }));
            }
            _ => panic!("failed response should not be a fatal error"),
        }
        let response_failed_err = json!({
            "type": "error",
            "error": {"code": "response_failed", "message": "Language model generation failed"}
        });
        active = true;
        match parse_event(&response_failed_err, &mut active, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(!active);
                assert!(events.iter().any(|event| {
                    matches!(event, VoiceEvent::ResponseFailed(detail) if detail.contains("response_failed"))
                }));
            }
            _ => panic!("response_failed error event should be recoverable"),
        }
        let error = json!({
            "type": "error",
            "error": {"message": "invalid api key"}
        });
        match parse_event(&error, &mut active, &mut transcript) {
            ParsedEvent::Error(message) => assert_eq!(message, "invalid api key"),
            _ => panic!("expected error"),
        }
    }

    #[tokio::test]
    async fn streams_audio_and_cancels_from_mock_realtime_server() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            async fn next_text(
                ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            ) -> Value {
                let msg = ws.next().await.unwrap().unwrap();
                let Message::Text(body) = msg else {
                    panic!("expected text event");
                };
                serde_json::from_str(&body).unwrap()
            }

            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!({"type": "session.created", "session": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let update = next_text(&mut ws).await;
            assert_eq!(update["type"], "session.update");
            assert_eq!(
                update["session"]["audio"]["input"]["format"]["type"],
                "audio/pcm"
            );
            assert_eq!(update["session"]["audio"]["output"]["voice"], "alloy");
            ws.send(Message::Text(
                json!({"type": "session.updated", "session": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let append = next_text(&mut ws).await;
            assert_eq!(append["type"], "input_audio_buffer.append");
            let audio = base64::engine::general_purpose::STANDARD
                .decode(append["audio"].as_str().unwrap())
                .unwrap();
            assert_eq!(audio.len(), 6);

            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.speech_started"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.created"}).to_string().into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.output_audio.delta", "delta": "AQIDBA=="})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.done", "response": {"status": "completed"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            ws.send(Message::Text(
                json!({"type": "response.created"}).to_string().into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.speech_started"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let cancel = next_text(&mut ws).await;
            assert_eq!(cancel["type"], "response.cancel");
            let _ = ws.next().await;
        });

        let mut session = connect(&profile("alloy"), &cfg(addr), RealtimeProtocol::OpenAi)
            .await
            .unwrap();
        let control = session.control.clone();
        control.send_pcm(vec![1, 2, 3, 4]).await.unwrap();

        let mut got_speech = false;
        let mut got_audio = None;
        let mut got_done = false;
        while !(got_speech && got_done) {
            match timeout(Duration::from_secs(2), session.events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                VoiceEvent::UserSpeechStarted => got_speech = true,
                VoiceEvent::Audio(bytes) => got_audio = Some(bytes),
                VoiceEvent::ResponseDone => got_done = true,
                _ => {}
            }
        }
        assert_eq!(got_audio, Some(vec![1, 2, 3, 4]));

        // Wait until response.created marks the response active.
        loop {
            match timeout(Duration::from_secs(2), session.events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                VoiceEvent::Activity => break,
                _ => {}
            }
        }
        control.cancel_response().await.unwrap();
        control.close().await.unwrap();
        let _ = timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn qwen_greeting_primes_with_a_user_message() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            async fn next_text(
                ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            ) -> Value {
                let msg = ws.next().await.unwrap().unwrap();
                let Message::Text(body) = msg else {
                    panic!("expected text event");
                };
                serde_json::from_str(&body).unwrap()
            }

            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!({"type": "session.created", "session": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let update = next_text(&mut ws).await;
            assert_eq!(update["type"], "session.update");
            assert_eq!(update["session"]["input_audio_format"], "pcm");
            ws.send(Message::Text(
                json!({"type": "session.updated", "session": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let create = next_text(&mut ws).await;
            assert_eq!(create["type"], "conversation.item.create");
            assert_eq!(create["item"]["role"], "user");
            assert_eq!(create["item"]["content"][0]["type"], "input_text");
            assert!(create["item"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("刘备"));
            let response = next_text(&mut ws).await;
            assert_eq!(response["type"], "response.create");
            let _ = ws.next().await;
        });

        let mut p = profile("xunanchuan_v3.1");
        p.name = "刘备".to_string();
        p.model = "qwen-audio-3.1-realtime-plus".to_string();
        let session = connect(&p, &cfg(addr), RealtimeProtocol::Qwen)
            .await
            .unwrap();
        session
            .control
            .start_greeting(p.name.clone())
            .await
            .unwrap();
        session.control.close().await.unwrap();
        timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
    }
}
