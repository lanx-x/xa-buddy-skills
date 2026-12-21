use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use base64::Engine as _;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::{info, warn};

use crate::config::{CascadeLlmConfig, CascadeProviderConfig, CascadeTtsConfig, Profile, TtsProtocol};
use crate::provider::{doubao, option, PcmTurn, ProviderOption};

const TTS_SAMPLE_RATE: u32 = 24_000;
const MAX_HISTORY_MESSAGES: usize = 40;
const MAX_SESSIONS: usize = 32;
const SOFT_SPLIT_MIN_CHARS: usize = 10;
const FORCE_SPLIT_CHARS: usize = 60;
const DEFAULT_OPENAI_TTS_MODEL: &str = "gpt-4o-mini-tts";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionKey {
    profile_id: String,
    session_id: String,
}

#[derive(Clone)]
struct ChatMessage {
    role: String,
    content: String,
}

struct HistoryEntry {
    messages: Vec<ChatMessage>,
    last_used: Instant,
}

pub struct CascadeProvider {
    http: reqwest::Client,
    histories: Arc<Mutex<HashMap<SessionKey, HistoryEntry>>>,
}

impl CascadeProvider {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(120))
                .build()
                .expect("build cascade HTTP client"),
            histories: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn clear_sessions(&self) {
        self.histories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn clear_profile_sessions(&self, profile_id: &str) {
        self.histories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| key.profile_id != profile_id);
    }

    pub async fn ask(
        &self,
        profile: &Profile,
        cfg: &CascadeProviderConfig,
        session_id: &str,
        text: &str,
    ) -> Result<PcmTurn> {
        if llm_requires_api_key(&cfg.llm) {
            anyhow::ensure!(
                !cfg.llm.api_key.trim().is_empty(),
                "请先在级联模式设置中填写 LLM API Key"
            );
        }
        if tts_requires_api_key(&cfg.tts) {
            anyhow::ensure!(
                !cfg.tts.api_key.trim().is_empty(),
                "请先在级联模式设置中填写 TTS API Key"
            );
        }
        let model = profile.model.trim();
        let voice = profile.voice.trim();
        anyhow::ensure!(!model.is_empty(), "请先为该角色填写 LLM 模型");
        anyhow::ensure!(!voice.is_empty(), "请先为该角色填写 TTS 音色");

        let key = SessionKey {
            profile_id: profile.id.clone(),
            session_id: session_id.to_string(),
        };
        let messages = {
            let mut map = self.histories.lock().unwrap_or_else(|e| e.into_inner());
            let mut messages = Vec::new();
            let instructions = profile.instructions.trim();
            if !instructions.is_empty() {
                messages.push(json!({"role": "system", "content": instructions}));
            }
            if let Some(entry) = map.get_mut(&key) {
                entry.last_used = Instant::now();
                for message in &entry.messages {
                    messages.push(json!({"role": message.role, "content": message.content}));
                }
            }
            messages.push(json!({"role": "user", "content": text}));
            messages
        };

        let (tx, rx) = mpsc::channel::<Vec<u8>>(32);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        let cancel_probe = tx.clone();
        let http = self.http.clone();
        let histories = self.histories.clone();
        let cfg = cfg.clone();
        let profile_id = profile.id.clone();
        let model = model.to_string();
        let voice = voice.to_string();
        let text = text.to_string();
        let task = tokio::spawn(async move {
            let mut ready_slot = Some(ready_tx);
            let result = run_cascade(
                http,
                histories,
                profile_id,
                key,
                cfg,
                model,
                voice,
                messages,
                text,
                tx,
                &mut ready_slot,
            )
            .await;
            if let Err(message) = result {
                if !cancel_probe.is_closed() {
                    warn!(error = %message, "cascade failed");
                    if let Some(sender) = ready_slot.take() {
                        let _ = sender.send(Err(message));
                    }
                }
            }
        });

        match timeout(Duration::from_secs(30), ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(PcmTurn {
                sample_rate: TTS_SAMPLE_RATE,
                rx,
            }),
            Ok(Ok(Err(message))) => {
                task.abort();
                let _ = task.await;
                bail!("{message}");
            }
            Ok(Err(_)) => {
                task.abort();
                let _ = task.await;
                bail!("级联模式推流任务意外结束");
            }
            Err(_) => {
                task.abort();
                let _ = task.await;
                bail!("等待级联模式响应超时");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_cascade(
    http: reqwest::Client,
    histories: Arc<Mutex<HashMap<SessionKey, HistoryEntry>>>,
    profile_id: String,
    key: SessionKey,
    cfg: CascadeProviderConfig,
    model: String,
    voice: String,
    messages: Vec<Value>,
    text: String,
    tx: mpsc::Sender<Vec<u8>>,
    ready: &mut Option<oneshot::Sender<Result<(), String>>>,
) -> std::result::Result<(), String> {
    let started = Instant::now();
    let url = chat_completions_url(&cfg.llm.base_url);
    let body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    let mut request = http.post(&url).json(&body);
    if !cfg.llm.api_key.trim().is_empty() {
        request = request.bearer_auth(cfg.llm.api_key.trim());
    }
    let response = request
        .send()
        .await
        .map_err(|err| format!("LLM 请求失败：{err}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!(
            "LLM 请求失败（HTTP {}）：{}",
            status,
            truncate_text(&body, 300)
        ));
    }
    info!(
        event_name = "voice.cascade.llm.started",
        profile_id,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "开始接收级联模式 LLM 流"
    );

    let mut stream = response.bytes_stream();
    let mut sse_buf: Vec<u8> = Vec::new();
    let mut pending = String::new();
    let mut full_reply = String::new();
    let mut done = false;
    while !done {
        if tx.is_closed() {
            return Err("音频流已取消".to_string());
        }
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("读取 LLM 流失败：{err}"))?;
        sse_buf.extend_from_slice(&chunk);
        let payloads = drain_sse_payloads(&mut sse_buf)?;
        for payload in payloads {
            if payload == "[DONE]" {
                done = true;
                break;
            }
            let value: Value =
                serde_json::from_str(&payload).map_err(|err| format!("解析 LLM 流失败：{err}"))?;
            let Some(delta) = extract_chat_delta(&value)? else {
                continue;
            };
            full_reply.push_str(&delta);
            pending.push_str(&delta);
            let sentences = take_sentences(&mut pending, false);
            for sentence in sentences {
                synthesize_sentence(&http, &cfg.tts, &voice, &sentence, &tx, ready).await?;
            }
        }
    }
    if !sse_buf.is_empty() {
        sse_buf.push(b'\n');
        let payloads = drain_sse_payloads(&mut sse_buf)?;
        for payload in payloads {
            if payload == "[DONE]" {
                continue;
            }
            let value: Value =
                serde_json::from_str(&payload).map_err(|err| format!("解析 LLM 流失败：{err}"))?;
            if let Some(delta) = extract_chat_delta(&value)? {
                full_reply.push_str(&delta);
                pending.push_str(&delta);
            }
        }
    }
    for sentence in take_sentences(&mut pending, true) {
        synthesize_sentence(&http, &cfg.tts, &voice, &sentence, &tx, ready).await?;
    }
    let reply = full_reply.trim().to_string();
    if reply.is_empty() {
        return Err("LLM 未返回文本".to_string());
    }
    {
        let mut map = histories.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key).or_insert_with(|| HistoryEntry {
            messages: Vec::new(),
            last_used: Instant::now(),
        });
        entry.last_used = Instant::now();
        entry.messages.push(ChatMessage {
            role: "user".to_string(),
            content: text,
        });
        entry.messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: reply,
        });
        if entry.messages.len() > MAX_HISTORY_MESSAGES {
            let excess = entry.messages.len() - MAX_HISTORY_MESSAGES;
            entry.messages.drain(..excess);
        }
        while map.len() > MAX_SESSIONS {
            let oldest = map
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(oldest) => {
                    map.remove(&oldest);
                }
                None => break,
            }
        }
    }
    info!(
        event_name = "voice.cascade.response.done",
        profile_id,
        elapsed_ms = started.elapsed().as_millis() as u64,
        chars = full_reply.chars().count(),
        "级联模式本轮回复结束"
    );
    Ok(())
}

async fn synthesize_sentence(
    http: &reqwest::Client,
    cfg: &CascadeTtsConfig,
    voice: &str,
    sentence: &str,
    tx: &mpsc::Sender<Vec<u8>>,
    ready: &mut Option<oneshot::Sender<Result<(), String>>>,
) -> std::result::Result<(), String> {
    match cfg.protocol {
        TtsProtocol::Doubao => {
            synthesize_doubao_sentence(http, cfg, voice, sentence, tx, ready).await
        }
        TtsProtocol::OpenAi => {
            synthesize_openai_sentence(http, cfg, voice, sentence, tx, ready).await
        }
    }
}

async fn synthesize_doubao_sentence(
    http: &reqwest::Client,
    cfg: &CascadeTtsConfig,
    voice: &str,
    sentence: &str,
    tx: &mpsc::Sender<Vec<u8>>,
    ready: &mut Option<oneshot::Sender<Result<(), String>>>,
) -> std::result::Result<(), String> {
    let body = json!({
        "req_params": {
            "text": sentence,
            "speaker": voice,
            "audio_params": {
                "format": "pcm",
                "sample_rate": TTS_SAMPLE_RATE
            }
        }
    });
    let response = http
        .post(cfg.url.trim())
        .header("X-Api-Key", cfg.api_key.trim())
        .header("X-Api-Resource-Id", cfg.resource_id.trim())
        .header("X-Api-Request-Id", uuid::Uuid::new_v4().to_string())
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|err| format!("豆包 TTS 请求失败：{err}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!(
            "豆包 TTS 请求失败（HTTP {}）：{}",
            status,
            truncate_text(&body, 300)
        ));
    }
    let mut stream = response.bytes_stream();
    let mut parser = JsonObjectStream::new();
    loop {
        if tx.is_closed() {
            return Err("音频流已取消".to_string());
        }
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("读取豆包 TTS 流失败：{err}"))?;
        for value in parser.push(&chunk)? {
            let code = value["code"].as_i64().unwrap_or(0);
            if code != 0 && code != 20_000_000 {
                let message = value["message"].as_str().unwrap_or("未知错误");
                return Err(format!("豆包 TTS 合成失败（code {code}）：{message}"));
            }
            if let Some(data) = value["data"].as_str().filter(|data| !data.is_empty()) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|err| format!("解码豆包 TTS 音频失败：{err}"))?;
                if !bytes.is_empty() {
                    if let Some(sender) = ready.take() {
                        let _ = sender.send(Ok(()));
                    }
                    tx.send(bytes)
                        .await
                        .map_err(|_| "音频流已取消".to_string())?;
                }
            }
            if code == 20_000_000 {
                return Ok(());
            }
        }
    }
    parser.finish()?;
    Ok(())
}

async fn send_openai_tts_request(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    model: &str,
    voice: &str,
    sentence: &str,
    response_format: &str,
) -> std::result::Result<reqwest::Response, String> {
    let body = json!({
        "model": model,
        "voice": voice,
        "input": sentence,
        "response_format": response_format,
    });
    let mut request = http.post(url).json(&body);
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    request
        .send()
        .await
        .map_err(|err| format!("OpenAI 兼容 TTS 请求失败：{err}"))
}

/// Find the start offset of raw PCM data inside a RIFF/WAVE header.
/// Returns `Ok(Some(offset))` once the `data` chunk header is complete,
/// `Ok(None)` if more header bytes are needed, or `Err(())` if not WAV.
fn find_wav_data_offset(buf: &[u8]) -> std::result::Result<Option<usize>, ()> {
    if buf.len() < 4 {
        return if b"RIFF".starts_with(buf) {
            Ok(None)
        } else {
            Err(())
        };
    }
    if &buf[0..4] != b"RIFF" {
        return Err(());
    }
    if buf.len() < 12 {
        return Ok(None);
    }
    if &buf[8..12] != b"WAVE" {
        return Err(());
    }
    let mut pos = 12;
    while pos + 8 <= buf.len() {
        let id = &buf[pos..pos + 4];
        let size = u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]])
            as usize;
        pos += 8;
        if id == b"data" {
            return Ok(Some(pos));
        }
        // Subchunks are word-aligned (padded to even size).
        let padded = size.saturating_add(size & 1);
        let Some(next) = pos.checked_add(padded) else {
            return Err(());
        };
        if next > buf.len() {
            return Ok(None);
        }
        pos = next;
    }
    Ok(None)
}

async fn synthesize_openai_sentence(
    http: &reqwest::Client,
    cfg: &CascadeTtsConfig,
    voice: &str,
    sentence: &str,
    tx: &mpsc::Sender<Vec<u8>>,
    ready: &mut Option<oneshot::Sender<Result<(), String>>>,
) -> std::result::Result<(), String> {
    let model = if cfg.model.trim().is_empty() {
        DEFAULT_OPENAI_TTS_MODEL
    } else {
        cfg.model.trim()
    };
    let url = openai_tts_url(&cfg.url);
    let api_key = cfg.api_key.trim();
    let mut response =
        send_openai_tts_request(http, &url, api_key, model, voice, sentence, "pcm").await?;
    if matches!(
        response.status(),
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        let first_status = response.status();
        let first_body = response.text().await.unwrap_or_default();
        let retry =
            send_openai_tts_request(http, &url, api_key, model, voice, sentence, "wav").await?;
        if retry.status().is_success() {
            response = retry;
        } else {
            return Err(format!(
                "OpenAI 兼容 TTS 请求失败（HTTP {}）：{}",
                first_status,
                truncate_text(&first_body, 300)
            ));
        }
    }
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!(
            "OpenAI 兼容 TTS 请求失败（HTTP {}）：{}",
            status,
            truncate_text(&body, 300)
        ));
    }
    let mut stream = response.bytes_stream();
    let mut header_probe: Option<Vec<u8>> = Some(Vec::new());
    loop {
        if tx.is_closed() {
            return Err("音频流已取消".to_string());
        }
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("读取 OpenAI 兼容 TTS 流失败：{err}"))?;
        if chunk.is_empty() {
            continue;
        }
        let payload = if let Some(mut buf) = header_probe.take() {
            buf.extend_from_slice(&chunk);
            match find_wav_data_offset(&buf) {
                Ok(Some(offset)) => buf.split_off(offset),
                Ok(None) if buf.len() < 4096 => {
                    header_probe = Some(buf);
                    continue;
                }
                Ok(None) | Err(()) => buf,
            }
        } else {
            chunk.to_vec()
        };
        if payload.is_empty() {
            continue;
        }
        if let Some(sender) = ready.take() {
            let _ = sender.send(Ok(()));
        }
        tx.send(payload)
            .await
            .map_err(|_| "音频流已取消".to_string())?;
    }
    if let Some(buf) = header_probe.take() {
        if !buf.is_empty() {
            if let Some(sender) = ready.take() {
                let _ = sender.send(Ok(()));
            }
            tx.send(buf)
                .await
                .map_err(|_| "音频流已取消".to_string())?;
        }
    }
    Ok(())
}

/// Synthesize a short phrase and succeed once the first audio chunk arrives.
pub async fn test_tts(cfg: &CascadeTtsConfig, voice: &str) -> Result<()> {
    if tts_requires_api_key(cfg) {
        anyhow::ensure!(!cfg.api_key.trim().is_empty(), "请先填写并保存 TTS API Key");
    }
    anyhow::ensure!(!voice.trim().is_empty(), "缺少可用于测试的 TTS 音色");
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(45))
        .build()?;
    let (tx, _rx) = mpsc::channel::<Vec<u8>>(4);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
    let cfg = cfg.clone();
    let voice = voice.trim().to_string();
    let task = tokio::spawn(async move {
        let mut ready_slot = Some(ready_tx);
        if let Err(err) =
            synthesize_sentence(&http, &cfg, &voice, "你好。", &tx, &mut ready_slot).await
        {
            if let Some(sender) = ready_slot.take() {
                let _ = sender.send(Err(err));
            }
        }
    });
    let result = timeout(Duration::from_secs(30), ready_rx).await;
    match result {
        Ok(Ok(Ok(()))) => {
            task.abort();
            let _ = task.await;
            Ok(())
        }
        Ok(Ok(Err(err))) => {
            task.abort();
            let _ = task.await;
            bail!("{err}");
        }
        Ok(Err(_)) => {
            task.abort();
            let _ = task.await;
            bail!("TTS 测试任务意外结束，未收到音频");
        }
        Err(_) => {
            task.abort();
            let _ = task.await;
            bail!("等待 TTS 音频超时");
        }
    }
}

fn is_official_openai_host(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower == "https://api.openai.com"
        || lower.starts_with("https://api.openai.com/")
        || lower == "http://api.openai.com"
        || lower.starts_with("http://api.openai.com/")
}

fn is_official_deepseek_host(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower == "https://api.deepseek.com" || lower.starts_with("https://api.deepseek.com/")
}

fn tts_requires_api_key(cfg: &CascadeTtsConfig) -> bool {
    match cfg.protocol {
        TtsProtocol::Doubao => true,
        TtsProtocol::OpenAi => is_official_openai_host(&cfg.url),
    }
}

fn llm_requires_api_key(cfg: &CascadeLlmConfig) -> bool {
    is_official_openai_host(&cfg.base_url) || is_official_deepseek_host(&cfg.base_url)
}

pub fn openai_tts_url(url: &str) -> String {
    let base = url.trim().trim_end_matches('/');
    if base.ends_with("/audio/speech") || base.contains("/audio/speech?") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/audio/speech")
    } else if base.ends_with("/audio") {
        format!("{base}/speech")
    } else {
        let without_scheme = base
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(base);
        if !without_scheme.contains('/') {
            format!("{base}/v1/audio/speech")
        } else {
            format!("{base}/audio/speech")
        }
    }
}

pub fn chat_completions_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    }
}

pub fn models_url(base_url: &str) -> String {
    let base = base_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/chat/completions")
        .trim_end_matches('/');
    format!("{base}/models")
}

pub async fn fetch_models(cfg: &CascadeLlmConfig) -> Result<Vec<String>> {
    if llm_requires_api_key(cfg) {
        anyhow::ensure!(!cfg.api_key.trim().is_empty(), "请先填写并保存 LLM API Key");
    }
    let url = models_url(&cfg.base_url);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let mut request = client.get(&url);
    if !cfg.api_key.trim().is_empty() {
        request = request.bearer_auth(cfg.api_key.trim());
    }
    let response = request
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("请求 LLM 模型列表失败：{err}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!(
            "获取 LLM 模型列表失败（HTTP {}）：{}",
            status,
            truncate_text(&body, 200)
        );
    }
    let value: Value = response
        .json()
        .await
        .map_err(|err| anyhow::anyhow!("解析 LLM 模型列表失败：{err}"))?;
    let items = value
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut models = Vec::new();
    for item in items {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let id = id.trim();
        if !id.is_empty() {
            models.push(id.to_string());
        }
    }
    models.sort();
    models.dedup();
    anyhow::ensure!(!models.is_empty(), "LLM 接口未返回可用模型");
    Ok(models)
}

pub fn voice_options(protocol: TtsProtocol) -> Vec<ProviderOption> {
    match protocol {
        TtsProtocol::Doubao => doubao::voice_options(),
        TtsProtocol::OpenAi => vec![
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
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let cleaned = text.replace(['\n', '\r'], " ");
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        let prefix: String = cleaned.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}

fn extract_error_value(error: &Value) -> String {
    error
        .get("message")
        .and_then(|v| v.as_str())
        .or_else(|| error.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| truncate_text(&error.to_string(), 200))
}

fn extract_chat_delta(value: &Value) -> std::result::Result<Option<String>, String> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(format!("LLM 流错误：{}", extract_error_value(error)));
    }
    let delta = value
        .pointer("/choices/0/delta/content")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if delta.is_empty() {
        Ok(None)
    } else {
        Ok(Some(delta.to_string()))
    }
}

fn drain_sse_payloads(buffer: &mut Vec<u8>) -> std::result::Result<Vec<String>, String> {
    let mut payloads = Vec::new();
    loop {
        let Some(pos) = buffer.iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let line: Vec<u8> = buffer.drain(..=pos).collect();
        let mut end = line.len();
        while end > 0 && matches!(line[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        if end == 0 {
            continue;
        }
        let line = std::str::from_utf8(&line[..end])
            .map_err(|err| format!("解析 LLM 流编码失败：{err}"))?;
        if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.trim();
            if !payload.is_empty() {
                payloads.push(payload.to_string());
            }
        }
    }
    Ok(payloads)
}

fn is_strong_boundary(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | ';')
}

fn is_soft_boundary(c: char) -> bool {
    matches!(c, '，' | ',' | '、' | '：' | ':' | '\n')
}

pub fn take_sentences(pending: &mut String, flush: bool) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let total_chars = pending.chars().count();
        let mut first_strong: Option<usize> = None;
        let mut first_soft: Option<usize> = None;
        for (idx, ch) in pending.char_indices() {
            let end = idx + ch.len_utf8();
            if is_strong_boundary(ch) {
                first_strong = Some(end);
                break;
            }
            if is_soft_boundary(ch) && first_soft.is_none() {
                first_soft = Some(end);
            }
        }
        let mut split_at = None;
        if let Some(soft_end) = first_soft {
            if total_chars >= SOFT_SPLIT_MIN_CHARS
                && first_strong.map_or(true, |strong_end| soft_end < strong_end)
            {
                split_at = Some(soft_end);
            }
        }
        if split_at.is_none() {
            split_at = first_strong;
        }
        if split_at.is_none() && total_chars >= FORCE_SPLIT_CHARS {
            let end = pending
                .char_indices()
                .nth(FORCE_SPLIT_CHARS - 1)
                .map(|(idx, ch)| idx + ch.len_utf8())
                .unwrap_or(pending.len());
            split_at = Some(end);
        }
        let Some(end) = split_at else {
            break;
        };
        let chunk = pending[..end].trim().to_string();
        pending.drain(..end);
        if !chunk.is_empty() {
            out.push(chunk);
        }
    }
    if flush {
        let rest = pending.trim().to_string();
        pending.clear();
        if !rest.is_empty() {
            out.push(rest);
        }
    }
    out
}

#[derive(Default)]
pub struct JsonObjectStream {
    buffer: Vec<u8>,
}

impl JsonObjectStream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> std::result::Result<Vec<Value>, String> {
        self.buffer.extend_from_slice(chunk);
        let mut values = Vec::new();
        loop {
            let parsed = {
                let mut iter =
                    serde_json::Deserializer::from_slice(&self.buffer).into_iter::<Value>();
                match iter.next() {
                    Some(Ok(value)) => Ok(Some((value, iter.byte_offset()))),
                    Some(Err(err)) if err.is_eof() => Ok(None),
                    Some(Err(err)) => Err(format!("解析豆包 TTS 响应失败：{err}")),
                    None => Ok(None),
                }
            };
            match parsed? {
                Some((value, consumed)) => {
                    if consumed == 0 {
                        break;
                    }
                    self.buffer.drain(..consumed);
                    values.push(value);
                }
                None => break,
            }
        }
        Ok(values)
    }

    pub fn finish(&mut self) -> std::result::Result<(), String> {
        if self.buffer.iter().all(|byte| byte.is_ascii_whitespace()) {
            self.buffer.clear();
            return Ok(());
        }
        let values = self.push(&[])?;
        if values.is_empty() {
            return Err("豆包 TTS 响应流不完整".to_string());
        }
        if !self.buffer.iter().all(|byte| byte.is_ascii_whitespace()) {
            return Err("豆包 TTS 响应流不完整".to_string());
        }
        self.buffer.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(provider: crate::config::ProviderKind, model: &str) -> Profile {
        Profile {
            id: "p1".to_string(),
            name: "组合".to_string(),
            triggers: vec!["我找组合".to_string()],
            provider,
            duplex_mode: crate::config::DuplexMode::Half,
            continuous: true,
            session_timeout_secs: 30,
            model: model.to_string(),
            voice: "test-voice".to_string(),
            instructions: "你是助手".to_string(),
            xiaozhi: None,
        }
    }

    #[test]
    fn builds_chat_and_models_urls() {
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://example.test/v1/chat/completions"),
            "https://example.test/v1/chat/completions"
        );
        assert_eq!(
            models_url("https://example.test/v1/chat/completions"),
            "https://example.test/v1/models"
        );
    }

    #[test]
    fn has_voice_catalogs() {
        assert!(!voice_options(TtsProtocol::Doubao).is_empty());
        assert!(!voice_options(TtsProtocol::OpenAi).is_empty());
    }

    #[test]
    fn parses_concatenated_tts_json_across_chunks() {
        let mut parser = JsonObjectStream::new();
        let full = "{\"code\":0,\"message\":\"OK\",\"data\":\"AAEC\"}{\"code\":20000000,\"message\":\"ok\",\"data\":null}";
        let bytes = full.as_bytes();
        let mut values = Vec::new();
        for chunk in bytes.chunks(7) {
            values.extend(parser.push(chunk).unwrap());
        }
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["data"], "AAEC");
        assert_eq!(values[1]["code"], 20_000_000);
        parser.finish().unwrap();
    }

    #[test]
    fn parses_sse_data_lines_with_split_utf8() {
        let mut buffer = Vec::new();
        let raw = "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\ndata: [DONE]\n\n";
        let bytes = raw.as_bytes();
        let cut = bytes
            .iter()
            .position(|b| *b == 0xE4)
            .map(|idx| idx + 1)
            .unwrap();
        buffer.extend_from_slice(&bytes[..cut]);
        assert!(drain_sse_payloads(&mut buffer).unwrap().is_empty());
        buffer.extend_from_slice(&bytes[cut..]);
        let payloads = drain_sse_payloads(&mut buffer).unwrap();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1], "[DONE]");
        let value: Value = serde_json::from_str(&payloads[0]).unwrap();
        assert_eq!(extract_chat_delta(&value).unwrap().as_deref(), Some("你好"));
    }

    #[test]
    fn splits_sentences_for_streaming_tts() {
        let mut pending = String::new();
        pending.push_str("你好，");
        assert!(take_sentences(&mut pending, false).is_empty());
        pending.push_str("今天天气很好。我们出去走走");
        let chunks = take_sentences(&mut pending, false);
        assert_eq!(
            chunks,
            vec!["你好，".to_string(), "今天天气很好。".to_string()]
        );
        assert_eq!(pending, "我们出去走走");
        let rest = take_sentences(&mut pending, true);
        assert_eq!(rest, vec!["我们出去走走".to_string()]);
    }

    #[test]
    fn forces_long_chunks_without_punctuation() {
        let mut pending = "字".repeat(70);
        let chunks = take_sentences(&mut pending, false);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].chars().count(), 60);
        assert_eq!(pending.chars().count(), 10);
    }

    #[tokio::test]
    async fn streams_chat_and_doubao_tts_from_mock_server() {
        use axum::body::Body;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};

        async fn chat(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            assert_eq!(
                headers.get("authorization").and_then(|v| v.to_str().ok()),
                Some("Bearer llm-key")
            );
            assert_eq!(body["model"], "test-model");
            assert_eq!(body["stream"], true);
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages[0]["role"], "system");
            assert_eq!(messages[1]["content"], "你好");
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好，\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"世界。\"}}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(sse))
                .unwrap()
        }

        async fn tts(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            assert_eq!(headers.get("x-api-key").unwrap(), "tts-key");
            assert_eq!(headers.get("x-api-resource-id").unwrap(), "seed-tts-2.0");
            let text = body["req_params"]["text"].as_str().unwrap();
            assert!(!text.is_empty());
            assert_eq!(body["req_params"]["audio_params"]["format"], "pcm");
            let payload = concat!(
                "{\"code\":0,\"message\":\"OK\",\"data\":\"AQIDBA==\"}",
                "{\"code\":20000000,\"message\":\"OK\",\"data\":null}"
            );
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/plain")
                .body(Body::from(payload))
                .unwrap()
        }

        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .route("/tts", post(tts));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = CascadeProvider::new();
        let cfg = CascadeProviderConfig {
            llm: CascadeLlmConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "llm-key".to_string(),
            },
            tts: CascadeTtsConfig {
                protocol: TtsProtocol::Doubao,
                url: format!("http://{addr}/tts"),
                api_key: "tts-key".to_string(),
                resource_id: "seed-tts-2.0".to_string(),
                model: String::new(),
            },
        };
        let profile = profile(crate::config::ProviderKind::Cascade, "test-model");
        let mut turn = provider
            .ask(&profile, &cfg, "session-1", "你好")
            .await
            .unwrap();
        assert_eq!(turn.sample_rate, 24_000);
        let first = tokio::time::timeout(Duration::from_secs(2), turn.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, vec![1, 2, 3, 4]);
        assert!(tokio::time::timeout(Duration::from_secs(2), turn.rx.recv())
            .await
            .unwrap()
            .is_none());
        let histories = provider.histories.lock().unwrap();
        let entry = histories
            .get(&SessionKey {
                profile_id: "p1".to_string(),
                session_id: "session-1".to_string(),
            })
            .unwrap();
        assert_eq!(entry.messages.len(), 2);
        assert_eq!(entry.messages[0].content, "你好");
        assert_eq!(entry.messages[1].content, "你好，世界。");
        drop(histories);
        server.abort();
    }

    #[tokio::test]
    async fn streams_chat_and_openai_tts_from_mock_server() {
        use axum::body::Body;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};

        async fn chat(Json(body): Json<Value>) -> Response {
            assert_eq!(body["model"], "test-model");
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好。\"}}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from(sse))
                .unwrap()
        }

        async fn speech(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            assert_eq!(
                headers.get("authorization").and_then(|v| v.to_str().ok()),
                Some("Bearer tts-key")
            );
            assert_eq!(body["model"], "tts-model");
            assert_eq!(body["voice"], "test-voice");
            assert_eq!(body["response_format"], "pcm");
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from(vec![9u8, 8, 7, 6]))
                .unwrap()
        }

        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .route("/audio/speech", post(speech));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = CascadeProvider::new();
        let cfg = CascadeProviderConfig {
            llm: CascadeLlmConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "llm-key".to_string(),
            },
            tts: CascadeTtsConfig {
                protocol: TtsProtocol::OpenAi,
                url: format!("http://{addr}/audio/speech"),
                api_key: "tts-key".to_string(),
                resource_id: "seed-tts-2.0".to_string(),
                model: "tts-model".to_string(),
            },
        };
        let profile = profile(crate::config::ProviderKind::Cascade, "test-model");
        let mut turn = provider
            .ask(&profile, &cfg, "session-openai", "你好")
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), turn.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, vec![9, 8, 7, 6]);
        assert!(tokio::time::timeout(Duration::from_secs(2), turn.rx.recv())
            .await
            .unwrap()
            .is_none());
        server.abort();
    }

    #[test]
    fn normalizes_openai_tts_urls_and_strips_wav_headers() {
        assert_eq!(
            openai_tts_url("https://api.openai.com/v1/audio/speech"),
            "https://api.openai.com/v1/audio/speech"
        );
        assert_eq!(
            openai_tts_url("http://10.0.0.5:8000/v1"),
            "http://10.0.0.5:8000/v1/audio/speech"
        );
        assert_eq!(
            openai_tts_url("http://10.0.0.5:8000/v1/"),
            "http://10.0.0.5:8000/v1/audio/speech"
        );
        assert_eq!(
            openai_tts_url("http://10.0.0.5:8000"),
            "http://10.0.0.5:8000/v1/audio/speech"
        );
        assert_eq!(
            openai_tts_url("http://10.0.0.5:8000/v1/audio"),
            "http://10.0.0.5:8000/v1/audio/speech"
        );
        assert_eq!(
            openai_tts_url("https://proxy.example/tts"),
            "https://proxy.example/tts/audio/speech"
        );

        // Standard 44-byte WAV header + 4 PCM bytes.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&[0u8; 16]);
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(find_wav_data_offset(&wav), Ok(Some(44)));
        assert_eq!(find_wav_data_offset(&[9, 8, 7, 6]), Err(()));
    }

    #[tokio::test]
    async fn openai_tts_accepts_base_url_empty_key_and_wav_fallback() {
        use axum::body::Body;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};

        async fn speech(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            assert!(headers.get("authorization").is_none());
            if body["response_format"] == "pcm" {
                return Response::builder()
                    .status(StatusCode::UNPROCESSABLE_ENTITY)
                    .body(Body::from("unsupported format pcm"))
                    .unwrap();
            }
            assert_eq!(body["response_format"], "wav");
            let mut wav = Vec::new();
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&40u32.to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(b"fmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&[0u8; 16]);
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&4u32.to_le_bytes());
            wav.extend_from_slice(&[42, 43, 44, 45]);
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from(wav))
                .unwrap()
        }

        let app = Router::new().route("/v1/audio/speech", post(speech));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = CascadeTtsConfig {
            protocol: TtsProtocol::OpenAi,
            url: format!("http://{addr}/v1"),
            api_key: String::new(),
            resource_id: String::new(),
            model: "local-tts".to_string(),
        };
        test_tts(&cfg, "alloy").await.unwrap();
        server.abort();
    }
}
