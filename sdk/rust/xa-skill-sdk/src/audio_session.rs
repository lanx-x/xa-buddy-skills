//! Server-initiated bidirectional audio session (`GET /invoke/audio` WebSocket).
//!
//! A skill returns `Action::open_audio_session()` from a voice handler. The server
//! then connects to this skill's `/invoke/audio` endpoint, sends `session.start`,
//! streams canonical 16 kHz mono S16_LE microphone PCM as Binary frames and accepts
//! output PCM as Binary frames. Control messages are UTF-8 JSON Text frames.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::extract::ws::{Message as WsMessage, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

const OUTBOUND_QUEUE_CAP: usize = 64;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioPcmSpec {
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
}

impl Default for AudioPcmSpec {
    fn default() -> Self {
        Self {
            sample_rate: 16_000,
            channels: 1,
            format: "S16_LE".to_string(),
        }
    }
}

/// First JSON text frame sent by xa-server after the `/invoke/audio` WebSocket connects.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioSessionStart {
    #[serde(rename = "type", default = "default_start_type")]
    pub message_type: String,
    pub session_id: String,
    pub device_id: String,
    #[serde(default)]
    pub dialog_id: Option<String>,
    pub duplex: xa_skill_protocol::AudioDuplex,
    #[serde(default)]
    pub input: AudioPcmSpec,
    #[serde(default)]
    pub output: AudioPcmSpec,
}

fn default_start_type() -> String {
    "session.start".to_string()
}

impl AudioSessionStart {
    pub fn duplex(&self) -> xa_skill_protocol::AudioDuplex {
        self.duplex
    }
}

pub enum AudioSessionEvent {
    /// Canonical 16 kHz mono S16_LE uplink PCM from the speaker.
    Pcm(Vec<u8>),
    /// JSON control frame from the server.
    Control(serde_json::Value),
    /// The WebSocket has closed.
    Closed,
}

enum AudioOutbound {
    Pcm(Vec<u8>),
    Text(String),
    Close,
}

/// Cloneable writer for concurrent downlink playback while the handler reads uplink.
#[derive(Clone)]
pub struct AudioSessionWriter {
    tx: mpsc::Sender<AudioOutbound>,
}

impl AudioSessionWriter {
    pub async fn send_pcm(&self, pcm: impl Into<Vec<u8>>) -> Result<()> {
        self.tx
            .send(AudioOutbound::Pcm(pcm.into()))
            .await
            .context("audio session writer closed")
    }

    pub async fn configure_output(
        &self,
        sample_rate: u32,
        channels: u8,
        format: impl Into<String>,
    ) -> Result<()> {
        let format = format.into().to_ascii_uppercase();
        anyhow::ensure!(
            matches!(sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000),
            "unsupported output sample rate {sample_rate}"
        );
        anyhow::ensure!((1..=2).contains(&channels), "unsupported output channels {channels}");
        anyhow::ensure!(format == "S16_LE", "unsupported output format {format}");
        self.send_text(serde_json::json!({
            "type": "audio.output.config",
            "sample_rate": sample_rate,
            "channels": channels,
            "format": format,
        }))
        .await
    }

    pub async fn output_done(&self) -> Result<()> {
        self.send_text(serde_json::json!({ "type": "audio.output.done" }))
            .await
    }

    /// Immediately stop current speaker PCM playback while keeping the session open.
    /// Used for full-duplex barge-in when new user speech arrives during output.
    pub async fn cancel_output(&self) -> Result<()> {
        self.send_text(serde_json::json!({ "type": "audio.output.cancel" }))
            .await
    }

    pub async fn end(&self) -> Result<()> {
        self.send_text(serde_json::json!({ "type": "session.end" })).await?;
        self.tx
            .send(AudioOutbound::Close)
            .await
            .context("audio session writer closed")
    }

    async fn send_text(&self, value: serde_json::Value) -> Result<()> {
        self.tx
            .send(AudioOutbound::Text(value.to_string()))
            .await
            .context("audio session writer closed")
    }
}

/// Owns the active audio session. The handler usually loops on [`Self::recv`] and
/// uses [`Self::send_pcm`] / [`Self::output_done`] (or clones [`Self::writer`] for
/// concurrent full-duplex downlink generation).
pub struct AudioSession {
    start: AudioSessionStart,
    reader: mpsc::Receiver<AudioSessionEvent>,
    writer: mpsc::Sender<AudioOutbound>,
    reader_task: JoinHandle<()>,
    /// Kept alive so the writer drains queued outbound frames before closing the socket.
    _writer_task: JoinHandle<()>,
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

impl AudioSession {
    pub async fn accept(socket: WebSocket) -> Result<Self> {
        let (mut sink, mut stream) = socket.split();
        let start = tokio::time::timeout(START_TIMEOUT, async {
            loop {
                match stream.next().await {
                    Some(Ok(WsMessage::Text(text))) => {
                        return serde_json::from_str::<AudioSessionStart>(&text)
                            .context("invalid audio session.start payload");
                    }
                    Some(Ok(WsMessage::Binary(_))) => continue,
                    Some(Ok(WsMessage::Close(_))) | None => bail!("closed before session.start"),
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(err).context("audio session read error"),
                }
            }
        })
        .await
        .context("timed out waiting for session.start")??;

        let (event_tx, event_rx) = mpsc::channel::<AudioSessionEvent>(OUTBOUND_QUEUE_CAP);
        let (out_tx, mut out_rx) = mpsc::channel::<AudioOutbound>(OUTBOUND_QUEUE_CAP);

        let reader_task = tokio::spawn(async move {
            loop {
                match stream.next().await {
                    Some(Ok(WsMessage::Binary(bytes))) => {
                        if event_tx.send(AudioSessionEvent::Pcm(bytes.to_vec())).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Text(text))) => {
                        let value = serde_json::from_str::<serde_json::Value>(&text)
                            .unwrap_or_else(|_| serde_json::Value::String(text.to_string()));
                        let end = value["type"].as_str() == Some("session.end");
                        if event_tx.send(AudioSessionEvent::Control(value)).await.is_err() {
                            break;
                        }
                        if end {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        debug!(error = %err, "audio session WebSocket read error");
                        break;
                    }
                }
            }
            let _ = event_tx.send(AudioSessionEvent::Closed).await;
        });

        let writer_task = tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                let msg = match item {
                    AudioOutbound::Pcm(bytes) => WsMessage::Binary(bytes.into()),
                    AudioOutbound::Text(text) => WsMessage::Text(text.into()),
                    AudioOutbound::Close => {
                        let _ = sink.close().await;
                        break;
                    }
                };
                match tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        debug!(error = %err, "audio session WebSocket write error");
                        break;
                    }
                    Err(_) => {
                        warn!("audio session WebSocket write timed out");
                        break;
                    }
                }
            }
        });

        Ok(Self {
            start,
            reader: event_rx,
            writer: out_tx,
            reader_task,
            _writer_task: writer_task,
        })
    }

    pub fn start(&self) -> &AudioSessionStart {
        &self.start
    }

    pub fn device_id(&self) -> &str {
        &self.start.device_id
    }

    pub fn session_id(&self) -> &str {
        &self.start.session_id
    }

    pub fn dialog_id(&self) -> Option<&str> {
        self.start.dialog_id.as_deref()
    }

    pub fn duplex(&self) -> xa_skill_protocol::AudioDuplex {
        self.start.duplex
    }

    pub fn writer(&self) -> AudioSessionWriter {
        AudioSessionWriter {
            tx: self.writer.clone(),
        }
    }

    pub async fn recv(&mut self) -> Option<AudioSessionEvent> {
        self.reader.recv().await
    }

    pub async fn send_pcm(&self, pcm: impl Into<Vec<u8>>) -> Result<()> {
        self.writer().send_pcm(pcm).await
    }

    pub async fn configure_output(
        &self,
        sample_rate: u32,
        channels: u8,
        format: impl Into<String>,
    ) -> Result<()> {
        self.writer()
            .configure_output(sample_rate, channels, format)
            .await
    }

    pub async fn output_done(&self) -> Result<()> {
        self.writer().output_done().await
    }

    pub async fn cancel_output(&self) -> Result<()> {
        self.writer().cancel_output().await
    }

    pub async fn end(&self) -> Result<()> {
        self.writer().end().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writer_emits_cancel_output_control_frame() {
        let (tx, mut rx) = mpsc::channel(4);
        let writer = AudioSessionWriter { tx };
        writer.cancel_output().await.unwrap();
        match rx.recv().await.unwrap() {
            AudioOutbound::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value, serde_json::json!({"type": "audio.output.cancel"}));
            }
            _ => panic!("expected text control frame"),
        }
    }

    #[test]
    fn parses_session_start_payload() {
        let start: AudioSessionStart = serde_json::from_value(serde_json::json!({
            "type": "session.start",
            "session_id": "s1",
            "device_id": "d1",
            "dialog_id": "dlg",
            "duplex": "full",
            "input": {"sample_rate": 16000, "channels": 1, "format": "S16_LE"},
            "output": {"sample_rate": 24000, "channels": 1, "format": "S16_LE"}
        }))
        .unwrap();
        assert_eq!(start.session_id, "s1");
        assert_eq!(start.device_id, "d1");
        assert_eq!(start.duplex(), xa_skill_protocol::AudioDuplex::Full);
        assert_eq!(start.input.sample_rate, 16_000);
        assert_eq!(start.output.sample_rate, 24_000);
    }
}
