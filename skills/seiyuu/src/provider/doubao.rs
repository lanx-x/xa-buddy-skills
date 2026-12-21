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

use crate::config::{DoubaoProviderConfig, Profile};
use crate::provider::{
    extract_protocol_error, extract_response_failure_detail, is_ignorable_protocol_error, option,
    spawn_duplex_task, DuplexCommand, DuplexSession, ProviderOption, VoiceEvent,
};

type WsSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub const SEEDUPLEX_MODEL: &str = "1.2.6.1";
pub const SAMPLE_RATE: u32 = 24_000;

pub async fn connect(profile: &Profile, cfg: &DoubaoProviderConfig) -> Result<DuplexSession> {
    let url = cfg.ws_url.trim();
    anyhow::ensure!(
        !url.is_empty(),
        "请先在 Provider 设置中填写豆包实时语音地址"
    );
    anyhow::ensure!(
        !cfg.api_key.trim().is_empty(),
        "请先在 Provider 设置中填写豆包 API Key"
    );
    anyhow::ensure!(!profile.voice.trim().is_empty(), "请先为该角色填写豆包音色");
    let mut request = url
        .into_client_request()
        .context("豆包实时语音 WebSocket 地址无效")?;
    request
        .headers_mut()
        .insert("X-Api-Key", cfg.api_key.trim().parse()?);
    request
        .headers_mut()
        .insert("User-Agent", format!("xa-buddy-seiyuu-skill/{}", env!("CARGO_PKG_VERSION")).parse()?);

    let connect_started = Instant::now();
    let (mut socket, response) = timeout(Duration::from_secs(15), connect_async(request))
        .await
        .context("连接豆包实时语音服务超时")?
        .context("连接豆包实时语音服务失败")?;
    let logid = response
        .headers()
        .get("x-tt-logid")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    info!(
        event_name = "voice.doubao.connected",
        elapsed_ms = connect_started.elapsed().as_millis() as u64,
        %logid,
        "已连接豆包全双工实时语音服务"
    );

    let payload = session_create_payload(profile);
    send_json(&mut socket, &payload).await?;

    timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(body))) => {
                    let value: Value =
                        serde_json::from_str(&body).context("解析豆包握手响应失败")?;
                    match value["type"].as_str().unwrap_or("") {
                        "session.created" => break Ok::<_, anyhow::Error>(()),
                        "session.updated" => break Ok::<_, anyhow::Error>(()),
                        "error" => {
                            bail!("豆包会话创建失败：{}", extract_error_message(&value));
                        }
                        "session.closed" => bail!("豆包服务关闭了会话"),
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    bail!("豆包服务关闭连接：{:?}", frame);
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => bail!("豆包实时语音连接错误：{err}"),
                None => bail!("豆包服务在会话创建完成前断开连接"),
            }
        }
    })
    .await
    .context("等待豆包会话创建超时")??;

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (event_tx, event_rx) = mpsc::channel(64);
    let (control, task_guard) = spawn_duplex_task(cmd_tx, run_task(socket, cmd_rx, event_tx));
    Ok(DuplexSession {
        control,
        events: event_rx,
        _task_guard: task_guard,
    })
}

pub fn session_create_payload(profile: &Profile) -> Value {
    json!({
        "type": "session.create",
        "session": {
            "model": SEEDUPLEX_MODEL,
            "instructions": profile.instructions.trim(),
            "audio": {
                "input": {
                    "format": {
                        "type": "pcm",
                        "rate": 16_000
                    }
                },
                "output": {
                    "format": {
                        "type": "pcm_s16le",
                        "rate": SAMPLE_RATE
                    },
                    "voice": profile.voice.trim()
                }
            }
        }
    })
}

async fn run_task(
    mut socket: WsSocket,
    mut cmd_rx: Receiver<DuplexCommand>,
    event_tx: Sender<VoiceEvent>,
) {
    let mut response_active = false;
    let mut cancelling = false;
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
                            cancelling = true;
                        }
                    }
                    Some(DuplexCommand::OutputStarted) => {
                        if send_json(&mut socket, &json!({"type": "input_audio_mute.commit"})).await.is_err() {
                            break;
                        }
                    }
                    Some(DuplexCommand::OutputDone) => {
                        if send_json(&mut socket, &json!({"type": "input_audio_unmute.commit"})).await.is_err() {
                            break;
                        }
                    }
                    Some(DuplexCommand::StartGreeting { role_name }) => {
                        let text = if role_name.trim().is_empty() {
                            "你好，我在。".to_string()
                        } else {
                            format!("你好，我是{}。", role_name.trim())
                        };
                        if send_json(
                            &mut socket,
                            &json!({"type": "speech_text_buffer.commit", "text": text}),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Some(DuplexCommand::Close) => {
                        let _ = send_json(&mut socket, &json!({"type": "session.close"})).await;
                        let _ = timeout(Duration::from_secs(2), wait_session_closed(&mut socket)).await;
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
                                warn!(error = %err, "解析豆包事件失败");
                                continue;
                            }
                        };
                        match parse_event(
                            &value,
                            &mut response_active,
                            &mut cancelling,
                            &mut transcript,
                        ) {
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
                                    warn!(error = %message, "忽略豆包可恢复协议错误");
                                    continue;
                                }
                                warn!(error = %message, "豆包实时语音错误");
                                close_socket(&mut socket).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        warn!(error = %err, "豆包实时语音连接错误");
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

fn parse_event(
    value: &Value,
    response_active: &mut bool,
    cancelling: &mut bool,
    transcript: &mut String,
) -> ParsedEvent {
    let event_type = value["type"].as_str().unwrap_or("");
    match event_type {
        "error" => ParsedEvent::Error(extract_error_message(value)),
        "session.closed" => ParsedEvent::Closed,
        "input_audio_buffer.speech_started"
        | "conversation.item.input_audio_transcription.started" => {
            *cancelling = false;
            transcript.clear();
            // Keep response_active intact so a client CancelResponse can still reach
            // providers that do not auto-cancel on speech_started. Duplicate cancel
            // errors are filtered as recoverable protocol errors.
            ParsedEvent::Continue(vec![VoiceEvent::UserSpeechStarted, VoiceEvent::Activity])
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
        "response.created" | "response.output_audio.started" => {
            *response_active = true;
            *cancelling = false;
            ParsedEvent::Continue(vec![VoiceEvent::Activity])
        }
        // Drop late in-flight deltas between response.cancel and the cancelled response.done.
        "response.output_audio.delta" if *cancelling => ParsedEvent::Continue(Vec::new()),
        "response.output_audio.delta" => {
            let Some(delta) = value["delta"].as_str().or_else(|| value["audio"].as_str()) else {
                return ParsedEvent::Continue(vec![VoiceEvent::Activity]);
            };
            let bytes = match base64::engine::general_purpose::STANDARD.decode(delta.trim()) {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!(error = %err, "解码豆包输出音频失败，忽略该音频帧");
                    return ParsedEvent::Continue(vec![VoiceEvent::Activity]);
                }
            };
            if bytes.is_empty() {
                return ParsedEvent::Continue(vec![VoiceEvent::Activity]);
            }
            *response_active = true;
            ParsedEvent::Continue(vec![VoiceEvent::Audio(bytes), VoiceEvent::Activity])
        }
        "response.output_audio.done" => ParsedEvent::Continue(vec![VoiceEvent::Activity]),
        "response.done" => {
            *response_active = false;
            *cancelling = false;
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
                    VoiceEvent::ResponseFailed(format!("豆包响应失败：{detail}")),
                    VoiceEvent::Activity,
                ]);
            }
            ParsedEvent::Continue(vec![VoiceEvent::ResponseDone, VoiceEvent::Activity])
        }
        "response.canceled" | "response.cancelled" => {
            *response_active = false;
            *cancelling = false;
            ParsedEvent::Continue(vec![VoiceEvent::ResponseCancelled, VoiceEvent::Activity])
        }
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
    .context("发送豆包实时语音事件超时")?
    .context("发送豆包实时语音事件失败")
}

async fn close_socket(socket: &mut WsSocket) {
    let _ = timeout(Duration::from_secs(2), socket.close(None)).await;
}

async fn wait_session_closed(socket: &mut WsSocket) {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(body))) => {
                let Ok(value) = serde_json::from_str::<Value>(&body) else {
                    continue;
                };
                if matches!(
                    value["type"].as_str().unwrap_or(""),
                    "session.closed" | "error"
                ) {
                    return;
                }
            }
            Some(Ok(Message::Close(_))) | None => return,
            Some(Ok(_)) => {}
            Some(Err(_)) => return,
        }
    }
}

pub fn extract_error_message(value: &Value) -> String {
    extract_protocol_error(value)
}

pub fn voice_options() -> Vec<ProviderOption> {
    vec![
        option(
            "zh_female_vv_uranus_bigtts",
            "Vivi 2.0 · zh_female_vv_uranus_bigtts",
        ),
        option(
            "zh_female_xiaohe_uranus_bigtts",
            "小何 2.0 · zh_female_xiaohe_uranus_bigtts",
        ),
        option(
            "zh_female_tuanzi_uranus_bigtts",
            "团子 2.0 · zh_female_tuanzi_uranus_bigtts",
        ),
        option(
            "zh_female_shuangkuaisisi_uranus_bigtts",
            "爽快思思 2.0 · zh_female_shuangkuaisisi_uranus_bigtts",
        ),
        option(
            "zh_female_tianmeitaozi_uranus_bigtts",
            "甜美桃子 2.0 · zh_female_tianmeitaozi_uranus_bigtts",
        ),
        option(
            "zh_male_sunwukong_uranus_bigtts",
            "孙悟空 2.0 · zh_male_sunwukong_uranus_bigtts",
        ),
        option(
            "zh_female_gaolengyujie_uranus_bigtts",
            "高冷御姐 2.0 · zh_female_gaolengyujie_uranus_bigtts",
        ),
        option(
            "zh_male_xiaotian_jupiter_bigtts",
            "小天 · zh_male_xiaotian_jupiter_bigtts",
        ),
        option(
            "zh_female_vv_jupiter_bigtts",
            "Vivi · zh_female_vv_jupiter_bigtts",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;

    fn profile() -> Profile {
        Profile {
            id: "p1".to_string(),
            name: "豆包".to_string(),
            triggers: vec!["我找豆包".to_string()],
            provider: ProviderKind::Doubao,
            duplex_mode: crate::config::DuplexMode::Full,
            continuous: true,
            session_timeout_secs: 30,
            model: String::new(),
            voice: "zh_female_vv_uranus_bigtts".to_string(),
            instructions: "你是豆包".to_string(),
            xiaozhi: None,
        }
    }

    fn cfg(addr: std::net::SocketAddr) -> DoubaoProviderConfig {
        DoubaoProviderConfig {
            ws_url: format!("ws://{addr}/api/v3/duplex/realtime/dialogue"),
            api_key: "test-key".to_string(),
        }
    }

    #[test]
    fn builds_seeduplex_session_create_payload() {
        let payload = session_create_payload(&profile());
        assert_eq!(payload["type"], "session.create");
        assert_eq!(payload["session"]["model"], "1.2.6.1");
        assert_eq!(payload["session"]["instructions"], "你是豆包");
        assert_eq!(
            payload["session"]["audio"]["input"]["format"]["type"],
            "pcm"
        );
        assert_eq!(
            payload["session"]["audio"]["input"]["format"]["rate"],
            16_000
        );
        assert_eq!(
            payload["session"]["audio"]["output"]["format"]["type"],
            "pcm_s16le"
        );
        assert_eq!(
            payload["session"]["audio"]["output"]["format"]["rate"],
            24_000
        );
        assert_eq!(
            payload["session"]["audio"]["output"]["voice"],
            "zh_female_vv_uranus_bigtts"
        );
    }

    #[test]
    fn has_voice_catalog() {
        assert!(!voice_options().is_empty());
    }

    #[test]
    fn maps_cancelled_response_done_to_response_cancelled() {
        let mut active = true;
        let mut cancelling = true;
        let mut transcript = String::new();
        let value = json!({
            "type": "response.done",
            "response": {"status": "cancelled"}
        });
        match parse_event(&value, &mut active, &mut cancelling, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(!active);
                assert!(!cancelling);
                assert!(events
                    .iter()
                    .any(|event| matches!(event, VoiceEvent::ResponseCancelled)));
            }
            _ => panic!("expected cancelled response"),
        }
    }

    #[test]
    fn emits_final_transcript_only_on_completed() {
        let mut active = false;
        let mut cancelling = false;
        let mut transcript = String::new();
        let delta = json!({
            "type": "conversation.item.input_audio_transcription.delta",
            "delta": "退出"
        });
        match parse_event(&delta, &mut active, &mut cancelling, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(!events
                    .iter()
                    .any(|event| matches!(event, VoiceEvent::UserTranscriptCompleted(_))));
            }
            _ => panic!("expected activity"),
        }
        let completed = json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "transcript": "退出对话"
        });
        match parse_event(&completed, &mut active, &mut cancelling, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events.iter().any(
                    |event| matches!(event, VoiceEvent::UserTranscriptCompleted(text) if text == "退出对话")
                ));
            }
            _ => panic!("expected completed transcript"),
        }
    }

    #[test]
    fn cancelled_audio_does_not_restart_playback_but_next_response_does() {
        let mut active = false;
        let mut cancelling = true;
        let mut transcript = String::new();
        let delta = json!({"type": "response.output_audio.delta", "delta": "AQI="});
        let ParsedEvent::Continue(events) =
            parse_event(&delta, &mut active, &mut cancelling, &mut transcript)
        else {
            panic!("expected stale frame to be discarded");
        };
        assert!(events.is_empty());
        assert!(!active);

        let done = json!({"type": "response.done", "response": {"status": "cancelled"}});
        let _ = parse_event(&done, &mut active, &mut cancelling, &mut transcript);
        assert!(!cancelling);

        // Even if a duplicate cancel leaves cancelling=true, a new speech turn clears it.
        cancelling = true;
        let speech = json!({"type": "input_audio_buffer.speech_started"});
        let _ = parse_event(&speech, &mut active, &mut cancelling, &mut transcript);
        assert!(!cancelling);

        let ParsedEvent::Continue(events) =
            parse_event(&delta, &mut active, &mut cancelling, &mut transcript)
        else {
            panic!("expected next response audio to play");
        };
        assert!(events.iter().any(|e| matches!(e, VoiceEvent::Audio(_))));
        assert!(active);
    }

    #[test]
    fn malformed_audio_delta_is_dropped_without_error() {
        let mut active = true;
        let mut cancelling = false;
        let mut transcript = String::new();
        let value = json!({
            "type": "response.output_audio.delta",
            "delta": "%%%"
        });
        match parse_event(&value, &mut active, &mut cancelling, &mut transcript) {
            ParsedEvent::Continue(events) => {
                assert!(events
                    .iter()
                    .all(|event| matches!(event, VoiceEvent::Activity)));
            }
            _ => panic!("malformed frame should be ignored"),
        }
    }

    #[tokio::test]
    async fn streams_audio_cancels_and_closes_seeduplex_session() {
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
            let first = ws.next().await.unwrap().unwrap();
            let Message::Text(create) = first else {
                panic!("expected session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            assert_eq!(create["type"], "session.create");
            assert_eq!(create["session"]["model"], "1.2.6.1");
            ws.send(Message::Text(
                json!({"type": "session.created", "session": {"id": "s1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let mute = next_text(&mut ws).await;
            assert_eq!(mute["type"], "input_audio_mute.commit");
            let unmute = next_text(&mut ws).await;
            assert_eq!(unmute["type"], "input_audio_unmute.commit");

            let append = next_text(&mut ws).await;
            assert_eq!(append["type"], "input_audio_buffer.append");
            assert_eq!(append["audio"], "AQIDBA==");
            ws.send(Message::Text(
                json!({"type": "response.output_audio.started"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.output_audio.delta", "delta": "BQYHCA=="})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "response.done"}).to_string().into(),
            ))
            .await
            .unwrap();

            // Even after speech_started, an active response must still accept a
            // client-initiated cancel for providers that do not auto-cancel.
            ws.send(Message::Text(
                json!({"type": "response.output_audio.started"})
                    .to_string()
                    .into(),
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
            ws.send(Message::Text(
                json!({"type": "response.canceled"}).to_string().into(),
            ))
            .await
            .unwrap();

            let close = next_text(&mut ws).await;
            assert_eq!(close["type"], "session.close");
            ws.send(Message::Text(
                json!({"type": "session.closed"}).to_string().into(),
            ))
            .await
            .unwrap();
        });

        let mut session = connect(&profile(), &cfg(addr)).await.unwrap();
        let control = session.control.clone();

        control.output_started().await.unwrap();
        control.output_done().await.unwrap();
        control.send_pcm(vec![1, 2, 3, 4]).await.unwrap();

        let mut got_audio = None;
        let mut got_done = false;
        while !got_done {
            match timeout(Duration::from_secs(2), session.events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                VoiceEvent::Audio(bytes) => got_audio = Some(bytes),
                VoiceEvent::ResponseDone => got_done = true,
                _ => {}
            }
        }
        assert_eq!(got_audio, Some(vec![5, 6, 7, 8]));

        // Wait until response.output_audio.started marks the response active.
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
}
