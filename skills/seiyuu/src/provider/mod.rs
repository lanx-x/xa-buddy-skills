pub mod cascade;
pub mod doubao;
pub mod realtime;
pub mod xiaozhi;

use std::time::Duration;

use anyhow::{bail, Result};
use serde::Serialize;
use tokio::sync::mpsc::{self, Receiver};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::config::{Profile, ProviderKind, ProvidersConfig};
use cascade::CascadeProvider;
use xiaozhi::XiaozhiProvider;

/// A provider-normalized PCM stream, always 16-bit little-endian mono samples.
pub struct PcmTurn {
    pub sample_rate: u32,
    pub rx: Receiver<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderOption {
    pub value: String,
    pub label: String,
}

pub fn option(value: impl Into<String>, label: impl Into<String>) -> ProviderOption {
    ProviderOption {
        value: value.into(),
        label: label.into(),
    }
}

#[derive(Debug)]
pub enum VoiceEvent {
    /// Normalized 24 kHz mono S16_LE output PCM.
    Audio(Vec<u8>),
    /// The provider detected that the user started speaking.
    UserSpeechStarted,
    /// The provider finished one assistant response turn normally.
    ResponseDone,
    /// The current assistant response was interrupted and cancelled by VAD or client.
    ResponseCancelled,
    /// The provider failed to complete the current assistant response.
    ResponseFailed(String),
    /// Final user transcript for the completed utterance from provider ASR.
    UserTranscriptCompleted(String),
    /// Any provider protocol activity that should refresh the idle timer.
    Activity,
}

pub enum DuplexCommand {
    Pcm(Vec<u8>),
    CancelResponse,
    OutputStarted,
    OutputDone,
    StartGreeting { role_name: String },
    Close,
}

#[derive(Clone)]
pub struct DuplexControl {
    tx: mpsc::Sender<DuplexCommand>,
    abort: AbortHandle,
    done: watch::Receiver<bool>,
}

impl DuplexControl {
    fn new(
        tx: mpsc::Sender<DuplexCommand>,
        abort: AbortHandle,
        done: watch::Receiver<bool>,
    ) -> Self {
        Self { tx, abort, done }
    }

    pub async fn send_pcm(&self, pcm: impl Into<Vec<u8>>) -> Result<()> {
        match self.tx.try_send(DuplexCommand::Pcm(pcm.into())) {
            Ok(()) => Ok(()),
            // Never block the audio session loop on provider backpressure; drop this
            // microphone frame so stop, timeout and provider events keep flowing.
            Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                bail!("语音服务会话已关闭")
            }
        }
    }

    pub async fn cancel_response(&self) -> Result<()> {
        self.send(DuplexCommand::CancelResponse).await
    }

    pub async fn output_started(&self) -> Result<()> {
        self.send(DuplexCommand::OutputStarted).await
    }

    pub async fn output_done(&self) -> Result<()> {
        self.send(DuplexCommand::OutputDone).await
    }

    pub async fn start_greeting(&self, role_name: impl Into<String>) -> Result<()> {
        self.send(DuplexCommand::StartGreeting {
            role_name: role_name.into(),
        })
        .await
    }

    pub async fn close(&self) -> Result<()> {
        // The provider task may already have exited; closing is best effort, but
        // never leave a dead socket task behind when the command queue is full.
        let sent = matches!(
            timeout(
                Duration::from_millis(500),
                self.tx.send(DuplexCommand::Close)
            )
            .await,
            Ok(Ok(()))
        );
        if !sent {
            self.abort.abort();
            let _ = timeout(Duration::from_millis(500), self.wait_task_done()).await;
            return Ok(());
        }
        if timeout(Duration::from_secs(2), self.wait_task_done())
            .await
            .is_err()
        {
            self.abort.abort();
            let _ = timeout(Duration::from_millis(500), self.wait_task_done()).await;
        }
        Ok(())
    }

    async fn wait_task_done(&self) {
        let mut done = self.done.clone();
        if *done.borrow() {
            return;
        }
        loop {
            if done.changed().await.is_err() || *done.borrow() {
                return;
            }
        }
    }

    async fn send(&self, command: DuplexCommand) -> Result<()> {
        match timeout(Duration::from_secs(2), self.tx.send(command)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => bail!("语音服务会话已关闭"),
            Err(_) => bail!("发送语音服务命令超时"),
        }
    }
}

pub(crate) struct TaskGuard {
    abort: AbortHandle,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

pub(crate) fn spawn_duplex_task<F>(
    cmd_tx: mpsc::Sender<DuplexCommand>,
    task: F,
) -> (DuplexControl, TaskGuard)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (done_tx, done_rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        task.await;
        let _ = done_tx.send(true);
    });
    let abort = handle.abort_handle();
    (
        DuplexControl::new(cmd_tx, abort.clone(), done_rx),
        TaskGuard { abort },
    )
}

fn scalar_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub fn extract_protocol_error(value: &serde_json::Value) -> String {
    let message = value
        .pointer("/error/message")
        .and_then(scalar_string)
        .or_else(|| value.get("message").and_then(scalar_string))
        .or_else(|| value.get("error").and_then(scalar_string))
        .unwrap_or_else(|| {
            let raw = value.to_string();
            raw.chars().take(300).collect()
        });
    let code = ["/error/code", "/error/type", "/code"]
        .iter()
        .find_map(|pointer| value.pointer(pointer).and_then(scalar_string))
        .map(|code| code.trim().to_string())
        .filter(|code| !code.is_empty() && !code.eq_ignore_ascii_case("error"));
    match code {
        Some(code) if !message.to_lowercase().contains(&code.to_lowercase()) => {
            format!("{code}: {message}")
        }
        _ => message,
    }
}

pub fn extract_response_failure_detail(value: &serde_json::Value) -> String {
    if let Some(error) = value.pointer("/response/status_details/error") {
        let detail = extract_protocol_error(error);
        if !detail.is_empty() && detail != "{}" {
            return detail;
        }
    }
    if let Some(reason) = value
        .pointer("/response/status_details/reason")
        .and_then(scalar_string)
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty())
    {
        return reason;
    }
    if let Some(details) = value.pointer("/response/status_details") {
        let detail = extract_protocol_error(details);
        if !detail.is_empty() && detail != "{}" && !detail.starts_with('{') {
            return detail;
        }
    }
    if let Some(message) = value
        .get("message")
        .and_then(scalar_string)
        .map(|message| message.trim().to_string())
        .filter(|message| !message.is_empty())
    {
        return message;
    }
    let detail = extract_protocol_error(value);
    if detail.is_empty() {
        "未知错误".to_string()
    } else {
        detail
    }
}

/// Some providers report an error event when a response was already cancelled by
/// server VAD before our own cancel command arrives. Those must not tear down the session.
pub fn is_ignorable_protocol_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "response_cancel_not_active",
        "no active response",
        "no response to cancel",
        "nothing to cancel",
        "not currently responding",
        "already cancelled",
        "already canceled",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub struct DuplexSession {
    pub control: DuplexControl,
    pub events: Receiver<VoiceEvent>,
    _task_guard: TaskGuard,
}

pub async fn connect_duplex(
    profile: &Profile,
    providers: &ProvidersConfig,
) -> Result<DuplexSession> {
    match profile.provider {
        ProviderKind::Doubao => doubao::connect(profile, &providers.doubao).await,
        ProviderKind::OpenAiRealtime => {
            realtime::connect(
                profile,
                &providers.openai_realtime,
                crate::config::RealtimeProtocol::OpenAi,
            )
            .await
        }
        ProviderKind::QwenRealtime => {
            realtime::connect(
                profile,
                &providers.qwen_realtime,
                crate::config::RealtimeProtocol::Qwen,
            )
            .await
        }
        ProviderKind::Xiaozhi | ProviderKind::Cascade | ProviderKind::LegacyRealtime => {
            bail!("当前角色的 Provider 不支持双向音频会话")
        }
    }
}

pub struct VoiceProvider {
    xiaozhi: XiaozhiProvider,
    cascade: CascadeProvider,
}

impl VoiceProvider {
    pub fn new() -> Self {
        Self {
            xiaozhi: XiaozhiProvider::new(),
            cascade: CascadeProvider::new(),
        }
    }

    pub fn xiaozhi(&self) -> &XiaozhiProvider {
        &self.xiaozhi
    }

    pub async fn ask(
        &self,
        profile: &Profile,
        providers: &ProvidersConfig,
        session_id: &str,
        text: &str,
    ) -> Result<PcmTurn> {
        match profile.provider {
            ProviderKind::Xiaozhi => self.xiaozhi.ask(profile, session_id, text).await,
            ProviderKind::Cascade => {
                self.cascade
                    .ask(profile, &providers.cascade, session_id, text)
                    .await
            }
            ProviderKind::Doubao
            | ProviderKind::OpenAiRealtime
            | ProviderKind::QwenRealtime
            | ProviderKind::LegacyRealtime => {
                bail!("当前角色的 Provider 使用双向音频会话，不支持文本调用")
            }
        }
    }

    pub fn clear_sessions(&self) {
        self.xiaozhi.clear_sessions();
        self.cascade.clear_sessions();
    }

    pub fn clear_profile_sessions(&self, profile_id: &str) {
        self.xiaozhi.clear_profile_sessions(profile_id);
        self.cascade.clear_profile_sessions(profile_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_numeric_error_codes_and_failure_details() {
        let error = serde_json::json!({
            "type": "error",
            "error": {"code": 4100, "message": "no active response"}
        });
        assert_eq!(extract_protocol_error(&error), "4100: no active response");
        assert!(is_ignorable_protocol_error(&extract_protocol_error(&error)));

        let failed = serde_json::json!({
            "type": "response.done",
            "response": {
                "status": "failed",
                "status_details": {
                    "error": {"code": 5501, "message": "upstream timeout"}
                }
            }
        });
        assert_eq!(
            extract_response_failure_detail(&failed),
            "5501: upstream timeout"
        );
    }

    #[test]
    fn ignores_only_specific_cancel_errors() {
        assert!(is_ignorable_protocol_error(
            "response_cancel_not_active: Cancellation failed"
        ));
        assert!(is_ignorable_protocol_error("no active response found"));
        assert!(!is_ignorable_protocol_error("invalid_state"));
        assert!(!is_ignorable_protocol_error("authentication failed"));
    }

    #[tokio::test]
    async fn dropping_task_guard_aborts_provider_task() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (_control, guard) = spawn_duplex_task(cmd_tx, async move {
            let _notify = NotifyOnDrop(Some(dropped_tx));
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        started_rx.await.expect("task should start");
        drop(guard);
        timeout(Duration::from_secs(1), dropped_rx)
            .await
            .expect("task should be aborted promptly")
            .expect("drop hook should fire");
    }
}
