mod audio;
mod config;
mod provider;
mod router;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use axum::extract::Path;
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};
use xa_skill_sdk::{
    xa_skill, Action, AudioDuplex, AudioSession, AudioSessionEvent, AudioStore, BackendKind,
    Config, ConfigStore, CoreDynamicTriggersRequest, Devices, Triggers, Voice,
};

use crate::audio::{pcm_body, wav_body};
use crate::config::{
    build_config, merge_provider_config, prepare_loaded_config, DuplexMode, Profile, ProviderKind,
    ProvidersConfig, PublicConfig, RealtimeProtocol, TtsProtocol, VoiceConfig, VoiceConfigInput,
    XiaozhiBinding,
};
use crate::provider::{
    connect_duplex, option, DuplexSession, ProviderOption, VoiceEvent, VoiceProvider,
};
use crate::router::{collect_dynamic_triggers, find_profile, match_profile};

const PENDING_ROUTE_TTL: Duration = Duration::from_secs(30);
const MAX_PENDING_ROUTES: usize = 64;
const OUTPUT_SAMPLE_RATE: u32 = 24_000;
const OUTPUT_FRAME_MS: u64 = 20;
const OUTPUT_FRAME_BYTES: usize =
    (OUTPUT_SAMPLE_RATE as usize * 2 * OUTPUT_FRAME_MS as usize) / 1000;
/// Ignore speaker playback tail/reverb after output_done when the skill enforces
/// half-duplex on a speaker running in full-duplex mode.
const HALF_DUPLEX_END_GUARD: Duration = Duration::from_millis(450);

#[derive(Clone)]
struct ActiveProfile {
    profile_id: String,
    last_used: Instant,
}

struct PendingRoute {
    profile_id: String,
    device_id: String,
    created_at: Instant,
    session: Option<DuplexSession>,
}

struct SessionEntry {
    device_id: String,
    profile_id: String,
    profile_name: String,
    provider: ProviderKind,
    duplex: &'static str,
    started_at: Instant,
    stop_tx: watch::Sender<bool>,
}

struct SessionGuard {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    session_id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
    }
}

#[derive(Deserialize)]
struct ModelOptionsRequest {
    provider: ProviderKind,
    #[serde(default)]
    providers: ProvidersConfig,
}

#[derive(Deserialize)]
struct ProviderTestRequest {
    provider: ProviderKind,
    #[serde(default)]
    part: Option<String>,
    #[serde(default)]
    providers: ProvidersConfig,
}

struct VoiceSkill {
    config: Arc<RwLock<VoiceConfig>>,
    generation: Arc<AtomicU64>,
    active: Arc<Mutex<HashMap<String, ActiveProfile>>>,
    pending: Arc<Mutex<HashMap<String, PendingRoute>>>,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    provider: VoiceProvider,
}

impl VoiceSkill {
    fn new() -> Self {
        Self {
            config: Arc::new(RwLock::new(VoiceConfig::default())),
            generation: Arc::new(AtomicU64::new(0)),
            active: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            provider: VoiceProvider::new(),
        }
    }

    fn snapshot(&self) -> VoiceConfig {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn request_stop_all(&self) -> usize {
        let senders: Vec<watch::Sender<bool>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|entry| entry.stop_tx.clone())
            .collect();
        let count = senders.len();
        for tx in senders {
            let _ = tx.send(true);
        }
        count
    }

    fn clear_runtime_state(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.request_stop_all();
        self.provider.clear_sessions();
    }

    fn remember_active(&self, device_id: &str, profile_id: &str) {
        let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            device_id.to_string(),
            ActiveProfile {
                profile_id: profile_id.to_string(),
                last_used: Instant::now(),
            },
        );
        if map.len() > 64 {
            let oldest = map
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(device, _)| device.clone());
            if let Some(device) = oldest {
                map.remove(&device);
            }
        }
    }

    fn active_profile_id(&self, device_id: &str) -> Option<String> {
        let map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        map.get(device_id).map(|entry| entry.profile_id.clone())
    }

    fn remember_pending_route(
        &self,
        session_id: &str,
        device_id: &str,
        profile_id: &str,
        session: Option<DuplexSession>,
    ) {
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, route| now.duration_since(route.created_at) < PENDING_ROUTE_TTL);
        map.insert(
            session_id.to_string(),
            PendingRoute {
                profile_id: profile_id.to_string(),
                device_id: device_id.to_string(),
                created_at: now,
                session,
            },
        );
        while map.len() > MAX_PENDING_ROUTES {
            let oldest = map
                .iter()
                .min_by_key(|(_, route)| route.created_at)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => {
                    map.remove(&id);
                }
                None => break,
            }
        }
    }

    fn take_pending_route(&self, session_id: &str) -> Option<PendingRoute> {
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let route = map.remove(session_id)?;
        if route.created_at.elapsed() >= PENDING_ROUTE_TTL {
            return None;
        }
        Some(route)
    }

    fn save_profile_binding(
        &self,
        profile_id: &str,
        binding: XiaozhiBinding,
        store: &ConfigStore,
    ) -> Result<Option<Profile>> {
        let (profile, snapshot) = {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            let Some(profile) = guard
                .profiles
                .iter_mut()
                .find(|profile| profile.id == profile_id)
            else {
                return Ok(None);
            };
            if profile.provider != ProviderKind::Xiaozhi {
                bail!("角色「{}」不是小智角色", profile.name);
            }
            profile.xiaozhi = Some(binding);
            (profile.clone(), guard.clone())
        };
        store.save(&snapshot)?;
        self.provider.clear_profile_sessions(profile_id);
        Ok(Some(profile))
    }

    async fn complete_activation_for_profile(
        &self,
        profile_id: &str,
        store: &ConfigStore,
    ) -> Result<Option<Profile>> {
        let cfg = self.snapshot();
        let Some(profile) = cfg
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .cloned()
        else {
            return Ok(None);
        };
        let Some(mut binding) = profile.xiaozhi.clone() else {
            return Ok(None);
        };
        if binding.bound && !binding.binding_pending {
            return Ok(Some(profile));
        }
        if !binding.binding_pending {
            return Ok(None);
        }
        let activated = self
            .provider
            .xiaozhi()
            .check_activation(&cfg.providers.xiaozhi, &mut binding)
            .await?;
        if !activated {
            return Ok(None);
        }
        self.save_profile_binding(profile_id, binding, store)
    }
}

fn validate_audio_profile(profile: &Profile, providers: &ProvidersConfig) -> Result<()> {
    match profile.provider {
        ProviderKind::Doubao => {
            anyhow::ensure!(
                !providers.doubao.ws_url.trim().is_empty(),
                "请先在「百变声优」面板填写豆包实时语音地址"
            );
            anyhow::ensure!(
                !providers.doubao.api_key.trim().is_empty(),
                "请先在「百变声优」面板填写豆包 API Key"
            );
            anyhow::ensure!(
                !profile.voice.trim().is_empty(),
                "请先为角色「{}」填写豆包音色",
                profile.name
            );
        }
        ProviderKind::OpenAiRealtime => {
            anyhow::ensure!(
                !providers.openai_realtime.ws_url.trim().is_empty(),
                "请先在「百变声优」面板填写 OpenAI Realtime WebSocket 地址"
            );
            anyhow::ensure!(
                !providers.openai_realtime.api_key.trim().is_empty(),
                "请先在「百变声优」面板填写 OpenAI Realtime API Key"
            );
            anyhow::ensure!(
                !profile.model.trim().is_empty(),
                "请先为角色「{}」填写模型名称",
                profile.name
            );
            anyhow::ensure!(
                !profile.voice.trim().is_empty(),
                "请先为角色「{}」填写音色",
                profile.name
            );
        }
        ProviderKind::QwenRealtime => {
            anyhow::ensure!(
                !providers.qwen_realtime.ws_url.trim().is_empty(),
                "请先在「百变声优」面板填写通义千问 Realtime WebSocket 地址"
            );
            anyhow::ensure!(
                !providers.qwen_realtime.api_key.trim().is_empty(),
                "请先在「百变声优」面板填写通义千问 API Key"
            );
            anyhow::ensure!(
                !profile.model.trim().is_empty(),
                "请先为角色「{}」填写模型名称",
                profile.name
            );
            anyhow::ensure!(
                !profile.voice.trim().is_empty(),
                "请先为角色「{}」填写音色",
                profile.name
            );
        }
        _ => {}
    }
    Ok(())
}

fn pcm_rms(pcm: &[u8]) -> f32 {
    if pcm.len() < 2 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for chunk in pcm.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
        sum += sample * sample;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64).sqrt() as f32
    }
}

/// Detect sustained near-end audio on the echo-cancelled 16 kHz uplink.
/// Provider speech events can arrive only after the first transcribed word.
#[derive(Default)]
struct BargeIn {
    active_samples: usize,
    cancelling: bool,
}

impl BargeIn {
    fn observe(&mut self, rms: f32, samples: usize) -> bool {
        if self.cancelling {
            return false;
        }
        // About -37 dBFS for 120 ms; short residual spikes decay instead of stacking.
        if rms >= 0.014 {
            self.active_samples += samples;
        } else {
            self.active_samples = self.active_samples.saturating_sub(samples);
        }
        if self.active_samples < 16_000 * 120 / 1000 {
            return false;
        }
        self.active_samples = 0;
        self.cancelling = true;
        true
    }
}

fn resolve_duplex(requested: DuplexMode, session_duplex: AudioDuplex) -> AudioDuplex {
    match (requested, session_duplex) {
        (DuplexMode::Half, _) | (_, AudioDuplex::Half) => AudioDuplex::Half,
        (DuplexMode::Full, AudioDuplex::Full) => AudioDuplex::Full,
    }
}

/// Tracks skill-side half-duplex uplink gating and playback-tail echo guard.
#[derive(Default)]
struct HalfDuplexGate {
    muted: bool,
    resume_at: Option<Instant>,
}

impl HalfDuplexGate {
    fn is_uplink_blocked(&self, output_active: bool) -> bool {
        output_active || self.resume_at.is_some()
    }

    fn is_guard_active(&self) -> bool {
        self.resume_at.is_some()
    }

    /// Returns `true` when the provider should be notified (`output_started`).
    fn on_output_started(&mut self) -> bool {
        self.resume_at = None;
        if self.muted {
            false
        } else {
            self.muted = true;
            true
        }
    }

    /// Called after `writer.output_done()` finishes.
    /// When the speaker itself runs in full-duplex mode, delays unmuting until
    /// `HALF_DUPLEX_END_GUARD` elapses so playback tail/reverb is not sent upstream.
    /// Returns `true` when the provider should be notified immediately (`output_done`).
    fn on_output_done(&mut self, session_duplex: AudioDuplex, now: Instant) -> bool {
        if session_duplex == AudioDuplex::Full {
            self.resume_at = Some(now + HALF_DUPLEX_END_GUARD);
            false
        } else {
            self.resume_at = None;
            std::mem::take(&mut self.muted)
        }
    }

    /// Called on each ticker tick. Returns `true` when the tail guard expires and
    /// the provider should be notified (`output_done`).
    fn poll_resume(&mut self, now: Instant) -> bool {
        if let Some(deadline) = self.resume_at {
            if now >= deadline {
                self.resume_at = None;
                return std::mem::take(&mut self.muted);
            }
        }
        false
    }

    /// Immediately clear any guard window (e.g. response cancelled/failed).
    /// Returns `true` when the provider should be notified (`output_done`).
    fn on_interrupted(&mut self) -> bool {
        self.resume_at = None;
        std::mem::take(&mut self.muted)
    }
}

async fn wait_writer<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(Duration::from_secs(5), future).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("音频输出写入超时")),
    }
}

#[derive(Default)]
struct ResponseCompletionState {
    greeting_pending: bool,
    output_done_pending: bool,
    turn_complete_pending: bool,
    user_turn_seen: bool,
}

impl ResponseCompletionState {
    fn greeting_requested(&mut self) {
        self.greeting_pending = true;
    }

    fn greeting_failed(&mut self) {
        self.greeting_pending = false;
    }

    fn clear_response_state(&mut self) {
        self.greeting_pending = false;
        self.output_done_pending = false;
        self.turn_complete_pending = false;
    }

    fn on_user_turn_detected(&mut self) {
        self.greeting_pending = false;
        self.user_turn_seen = true;
    }

    fn on_user_speech_started(&mut self) {
        self.clear_response_state();
        self.user_turn_seen = true;
    }

    fn on_response_cancelled(&mut self) {
        self.clear_response_state();
    }

    fn on_response_failed(&mut self) {
        self.clear_response_state();
    }

    fn on_response_done(&mut self) {
        self.output_done_pending = true;
        if self.greeting_pending {
            // The greeting is emitted before the user can ask their first question;
            // its completion must not consume a single-turn session.
            self.greeting_pending = false;
            self.turn_complete_pending = false;
        } else if self.user_turn_seen {
            self.turn_complete_pending = true;
            self.user_turn_seen = false;
        } else {
            // Ignore duplicate or late response.done events that are not tied to
            // a new user turn.
            self.turn_complete_pending = false;
        }
    }

    fn has_pending_output_done(&self) -> bool {
        self.output_done_pending
    }

    /// Returns `Some(end_turn)` once a finished response's playback has drained.
    fn take_finished_turn(&mut self) -> Option<bool> {
        if !self.output_done_pending {
            return None;
        }
        self.output_done_pending = false;
        Some(std::mem::take(&mut self.turn_complete_pending))
    }
}

fn take_pcm_frame(queue: &mut VecDeque<u8>, max_bytes: usize) -> Vec<u8> {
    let count = (queue.len().min(max_bytes)) & !1;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if let Some(byte) = queue.pop_front() {
            out.push(byte);
        }
    }
    out
}

fn normalize_command_text(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '。' | '！'
                        | '!'
                        | '？'
                        | '?'
                        | '，'
                        | ','
                        | '.'
                        | '、'
                        | '；'
                        | ';'
                        | '：'
                        | ':'
                        | '~'
                        | '～'
                        | '…'
                        | '"'
                        | '“'
                        | '”'
                        | '‘'
                        | '’'
                        | '\''
                )
        })
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn is_exit_voice_command(text: &str) -> bool {
    let normalized = normalize_command_text(text);
    if normalized.is_empty() {
        return false;
    }
    let mut core = normalized.as_str();
    loop {
        let next = core
            .strip_prefix("请")
            .or_else(|| core.strip_prefix("帮我"))
            .or_else(|| core.strip_prefix("现在"))
            .or_else(|| core.strip_prefix("可以"));
        match next {
            Some(rest) if !rest.is_empty() => core = rest,
            _ => break,
        }
    }
    let strong = [
        "退出对话",
        "结束对话",
        "停止对话",
        "关闭对话",
        "退出语音",
        "关闭语音",
        "退出多轮对话",
        "结束多轮对话",
    ];
    let exact = [
        "安静",
        "退出",
        "结束",
        "再见",
        "拜拜",
        "不用了",
        "不聊了",
        "退下",
        "小爱同学",
    ];
    let trimmed = core.trim_end_matches(['吧', '啊', '呀', '了', '呢', '哈']);
    let exact_trimmed = [
        "安静",
        "退出",
        "结束",
        "再见",
        "拜拜",
        "不用",
        "不聊",
        "退下",
        "小爱同学",
    ];
    strong.contains(&core)
        || exact.contains(&core)
        || strong.contains(&trimmed)
        || exact_trimmed.contains(&trimmed)
}

fn speech_error(error: &anyhow::Error) -> String {
    let detail = format!("{error:#}");
    let lower = detail.to_lowercase();
    if lower.contains("unsupported voice") {
        "所选音色不被当前模型支持，请更换音色后重试".to_string()
    } else if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("invalid x-api-key")
    {
        "API Key 无效或未授权".to_string()
    } else if lower.contains("403") || lower.contains("forbidden") {
        "服务无权访问，请检查账号开通状态".to_string()
    } else if lower.contains("timed out") || detail.contains("超时") {
        "连接超时，请检查网络".to_string()
    } else if detail.chars().count() > 120 {
        format!("{}…", detail.chars().take(120).collect::<String>())
    } else {
        detail
    }
}

fn test_profile(provider: ProviderKind, model: &str, voice: &str) -> Profile {
    Profile {
        id: "provider-test".to_string(),
        name: "测试".to_string(),
        triggers: Vec::new(),
        provider,
        duplex_mode: DuplexMode::Full,
        continuous: false,
        session_timeout_secs: 30,
        model: model.to_string(),
        voice: voice.to_string(),
        instructions: String::new(),
        xiaozhi: None,
    }
}

fn first_voice(provider: ProviderKind) -> String {
    match provider {
        ProviderKind::Doubao => crate::provider::doubao::voice_options()
            .into_iter()
            .next()
            .map(|option| option.value)
            .unwrap_or_default(),
        ProviderKind::OpenAiRealtime => {
            crate::provider::realtime::voice_options(RealtimeProtocol::OpenAi)
                .into_iter()
                .next()
                .map(|option| option.value)
                .unwrap_or_default()
        }
        ProviderKind::QwenRealtime => {
            crate::provider::realtime::voice_options(RealtimeProtocol::Qwen)
                .into_iter()
                .next()
                .map(|option| option.value)
                .unwrap_or_default()
        }
        _ => String::new(),
    }
}

async fn test_audio_profile(profile: &Profile, providers: &ProvidersConfig) -> Result<()> {
    let session = connect_duplex(profile, providers)
        .await
        .map_err(|err| anyhow::anyhow!("{}", speech_error(&err)))?;
    let control = session.control.clone();
    let _ = control.close().await;
    Ok(())
}

fn provider_key(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Xiaozhi => "xiaozhi",
        ProviderKind::Doubao => "doubao",
        ProviderKind::Cascade => "cascade",
        ProviderKind::OpenAiRealtime => "openai_realtime",
        ProviderKind::QwenRealtime => "qwen_realtime",
        ProviderKind::LegacyRealtime => "realtime",
    }
}

#[xa_skill]
impl VoiceSkill {
    #[init]
    fn init() -> Self {
        Self::new()
    }

    #[on_config_change]
    fn configure(&self, Config(cfg): Config<VoiceConfig>, store: ConfigStore) -> Result<()> {
        let mut cfg = cfg;
        let dirty = prepare_loaded_config(&mut cfg)?;
        if dirty {
            store.save(&cfg)?;
        }
        self.clear_runtime_state();
        let profile_count = cfg.profiles.len();
        let trigger_count = collect_dynamic_triggers(&cfg.profiles).keywords.len();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        info!(
            profiles = profile_count,
            dynamic_keywords = trigger_count,
            "voice skill config loaded"
        );
        Ok(())
    }

    #[triggers]
    fn dynamic_triggers(&self) -> CoreDynamicTriggersRequest {
        let cfg = self.snapshot();
        collect_dynamic_triggers(&cfg.profiles)
    }

    #[on_voice]
    async fn on_voice(
        &self,
        req: Voice,
        audio: AudioStore,
        store: ConfigStore,
        devices: Devices,
    ) -> Result<Option<Vec<Action>>> {
        let generation = self.generation.load(Ordering::SeqCst);
        let cfg = self.snapshot();
        if cfg.profiles.is_empty() {
            return Ok(None);
        }
        let raw_text = req.text.trim();
        if raw_text.is_empty() {
            return Ok(None);
        }
        if req.in_session && is_exit_voice_command(raw_text) {
            self.active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req.device_id);
            info!(
                event_name = "voice.role.exit",
                device_id = %req.device_id,
                "退出语音角色连续对话"
            );
            return Ok(Some(vec![Action::speak("好的，已退出对话".to_string())]));
        }

        let active_id = if req.in_session {
            self.active_profile_id(&req.device_id)
        } else {
            None
        };
        let route = if req.in_session {
            if let Some(found) = match_profile(raw_text, &cfg.profiles, true) {
                if active_id.as_deref() != Some(found.profile.id.as_str()) {
                    info!(
                        event_name = "voice.role.switch",
                        device_id = %req.device_id,
                        from = active_id.as_deref().unwrap_or(""),
                        to = %found.profile.id,
                        "切换到语音角色"
                    );
                }
                Some((found.profile.id.clone(), found.remainder))
            } else if let Some(active_id) = active_id {
                find_profile(&cfg.profiles, &active_id).map(|_| (active_id, raw_text.to_string()))
            } else {
                match_profile(raw_text, &cfg.profiles, false)
                    .map(|found| (found.profile.id.clone(), found.remainder))
            }
        } else {
            match_profile(raw_text, &cfg.profiles, false)
                .map(|found| (found.profile.id.clone(), found.remainder))
        };

        let Some((profile_id, remainder)) = route else {
            if req.in_session {
                return Ok(Some(vec![Action::speak(
                    "当前语音角色已失效，请先说「我找」加角色名重新选择。".to_string(),
                )]));
            }
            return Ok(None);
        };

        let Some(mut profile) = find_profile(&cfg.profiles, &profile_id).cloned() else {
            return Ok(None);
        };

        if matches!(
            profile.provider,
            ProviderKind::Doubao | ProviderKind::OpenAiRealtime | ProviderKind::QwenRealtime
        ) {
            if let Err(err) = validate_audio_profile(&profile, &cfg.providers) {
                return Ok(Some(vec![Action::speak(format!(
                    "「{}」暂时无法开始对话：{err}",
                    profile.name
                ))]));
            }
            let capability = match devices.list().await {
                Ok(list) => list
                    .into_iter()
                    .find(|device| device.device_id == req.device_id)
                    .map(|device| device.speaker_caps.audio_session.is_some()),
                Err(err) => {
                    warn!(error = %err, device_id = %req.device_id, "failed to query device audio session capability");
                    None
                }
            };
            match capability {
                Some(true) => {}
                Some(false) => {
                    return Ok(Some(vec![Action::speak(
                        "当前音箱不支持实时语音对话，请使用支持双向音频会话的音箱助手。"
                            .to_string(),
                    )]));
                }
                None => {
                    return Ok(Some(vec![Action::speak(
                        "暂时无法确认当前音箱是否支持实时语音对话，请稍后重试。".to_string(),
                    )]));
                }
            }
            let prepared = match connect_duplex(&profile, &cfg.providers).await {
                Ok(session) => session,
                Err(err) => {
                    let detail = format!("{err:#}");
                    warn!(
                        error = %detail,
                        device_id = %req.device_id,
                        profile_id = %profile.id,
                        provider = provider_key(profile.provider),
                        "failed to connect voice provider"
                    );
                    return Ok(Some(vec![Action::speak(format!(
                        "「{}」暂时无法开始对话：{}",
                        profile.name,
                        speech_error(&err)
                    ))]));
                }
            };
            if self.generation.load(Ordering::SeqCst) != generation {
                let _ = prepared.control.close().await;
                return Ok(Some(vec![Action::speak(
                    "配置已更新，请重新说触发词。".to_string(),
                )]));
            }
            self.active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req.device_id);
            self.remember_pending_route(
                &req.session_id,
                &req.device_id,
                &profile.id,
                Some(prepared),
            );
            info!(
                event_name = "voice.role.audio_session",
                device_id = %req.device_id,
                profile_id = %profile.id,
                provider = provider_key(profile.provider),
                "打开语音角色双向音频会话"
            );
            return Ok(Some(vec![Action::open_audio_session()]));
        }

        self.remember_active(&req.device_id, &profile.id);
        let query = if remainder.trim().is_empty() {
            "你好".to_string()
        } else {
            remainder.trim().to_string()
        };

        if profile.provider == ProviderKind::Xiaozhi {
            let pending = profile
                .xiaozhi
                .as_ref()
                .map(|binding| binding.binding_pending)
                .unwrap_or(false);
            if pending {
                match self
                    .complete_activation_for_profile(&profile.id, &store)
                    .await
                {
                    Ok(Some(updated)) => profile = updated,
                    Ok(None) => {
                        return Ok(Some(vec![Action::speak(format!(
                            "请先在「百变声优」面板为「{}」输入小智验证码，完成后会自动确认绑定。",
                            profile.name
                        ))]));
                    }
                    Err(err) => {
                        warn!(error = %err, profile_id = %profile.id, "voice binding check failed");
                        return Ok(Some(vec![Action::speak(format!(
                            "角色「{}」绑定检查失败：{}",
                            profile.name, err
                        ))]));
                    }
                }
            }
            let bound = profile
                .xiaozhi
                .as_ref()
                .map(|binding| binding.bound)
                .unwrap_or(false);
            if !bound {
                return Ok(Some(vec![Action::speak(format!(
                    "请先在「百变声优」面板为「{}」获取验证码并完成小智设备绑定。",
                    profile.name
                ))]));
            }
        }

        let timeout_secs = profile.session_timeout_secs.clamp(5, 180);
        let use_pcm = req.backend == Some(BackendKind::Agent);
        let action = match self
            .provider
            .ask(&profile, &cfg.providers, &req.session_id, &query)
            .await
        {
            Ok(turn) => {
                info!(
                    event_name = "voice.playback.mode",
                    profile_id = %profile.id,
                    provider = provider_key(profile.provider),
                    mode = if use_pcm { "pcm_stream" } else { "wav" },
                    "选择语音音频输出方式"
                );
                let source = if use_pcm {
                    audio.stream_pcm(turn.sample_rate, 1, "S16_LE", pcm_body(turn.rx))?
                } else {
                    audio.stream("audio/wav", wav_body(turn.sample_rate, turn.rx))?
                };
                Action::play_audio(source)
            }
            Err(err) => {
                warn!(error = %err, profile_id = %profile.id, "voice request failed");
                return Ok(Some(vec![Action::speak(format!(
                    "{}暂时无法回复：{}",
                    profile.name, err
                ))]));
            }
        };
        Ok(Some(vec![if profile.continuous {
            action.expect_reply_for(Duration::from_secs(timeout_secs))
        } else {
            action
        }]))
    }

    #[on_audio_session]
    async fn audio_session(&self, mut session: AudioSession) -> Result<()> {
        let session_id = session.session_id().to_string();
        let device_id = session.device_id().to_string();
        let session_duplex = session.duplex();
        let Some(route) = self.take_pending_route(&session_id) else {
            warn!(%session_id, %device_id, "no pending voice route for audio session");
            let _ = session.end().await;
            return Ok(());
        };
        if route.device_id != device_id {
            warn!(%session_id, %device_id, expected = %route.device_id, "audio session device mismatch");
            let _ = session.end().await;
            return Ok(());
        }
        let cfg = self.snapshot();
        let Some(profile) = find_profile(&cfg.profiles, &route.profile_id).cloned() else {
            warn!(%session_id, profile_id = %route.profile_id, "voice role removed before audio session started");
            let _ = session.end().await;
            return Ok(());
        };
        let Some(mut duplex_session) = route.session else {
            warn!(%session_id, profile_id = %profile.id, "missing prepared voice provider session");
            let _ = session.end().await;
            return Ok(());
        };
        let duplex = resolve_duplex(profile.duplex_mode, session_duplex);
        let duplex_label = match duplex {
            AudioDuplex::Full => "full",
            AudioDuplex::Half => "half",
        };
        let requested_duplex_label = match profile.duplex_mode {
            DuplexMode::Full => "full",
            DuplexMode::Half => "half",
        };

        let (stop_tx, mut stop_rx) = watch::channel(false);
        {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    session_id.clone(),
                    SessionEntry {
                        device_id: device_id.clone(),
                        profile_id: profile.id.clone(),
                        profile_name: profile.name.clone(),
                        provider: profile.provider,
                        duplex: duplex_label,
                        started_at: Instant::now(),
                        stop_tx,
                    },
                );
        }
        let _guard = SessionGuard {
            sessions: Arc::clone(&self.sessions),
            session_id: session_id.clone(),
        };

        let writer = session.writer();
        session
            .configure_output(OUTPUT_SAMPLE_RATE, 1, "S16_LE")
            .await?;
        let mut responses = ResponseCompletionState::default();
        responses.greeting_requested();
        if let Err(err) = duplex_session
            .control
            .start_greeting(profile.name.clone())
            .await
        {
            responses.greeting_failed();
            warn!(error = %err, %session_id, "failed to request initial greeting");
        }
        info!(
            event_name = "voice.role.session.started",
            %session_id,
            %device_id,
            profile_id = %profile.id,
            provider = provider_key(profile.provider),
            requested_duplex = requested_duplex_label,
            duplex = duplex_label,
            "语音角色双向音频会话已开启"
        );

        let control = duplex_session.control.clone();
        let events = &mut duplex_session.events;
        let timeout_secs = profile.session_timeout_secs.clamp(5, 180) as u64;
        let mut last_activity = Instant::now();
        let mut output_active = false;
        let mut half_duplex = HalfDuplexGate::default();
        let mut barge_in = BargeIn::default();
        let mut playback: VecDeque<u8> = VecDeque::new();
        let mut ticker = tokio::time::interval(Duration::from_millis(OUTPUT_FRAME_MS));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            let mut speech_started = false;
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        info!(%session_id, "voice role stop requested; ending session");
                        let _ = wait_writer(writer.end()).await;
                        break;
                    }
                }
                event = session.recv() => {
                    match event {
                        Some(AudioSessionEvent::Pcm(pcm)) => {
                            if pcm.is_empty() {
                                continue;
                            }
                            if duplex == AudioDuplex::Half
                                && half_duplex.is_uplink_blocked(output_active)
                            {
                                continue;
                            }
                            let rms = pcm_rms(&pcm);
                            if rms >= 0.02 {
                                last_activity = Instant::now();
                            }
                            speech_started = duplex == AudioDuplex::Full && output_active
                                && barge_in.observe(rms, pcm.len() / 2);
                            if let Err(err) = control.send_pcm(pcm).await {
                                warn!(error = %err, %session_id, "failed to forward microphone PCM");
                                break;
                            }
                        }
                        Some(AudioSessionEvent::Control(value)) => {
                            debug!(%value, "audio session control frame");
                            if value.get("type").and_then(|v| v.as_str()) == Some("session.end") {
                                break;
                            }
                        }
                        Some(AudioSessionEvent::Closed) | None => break,
                    }
                }
                event = events.recv() => {
                    let Some(event) = event else {
                        warn!(%session_id, "voice provider session closed");
                        break;
                    };
                    last_activity = Instant::now();
                    match event {
                        VoiceEvent::Audio(pcm) => {
                            // Discard in-flight chunks from the interrupted reply.
                            if pcm.is_empty() || barge_in.cancelling {
                                continue;
                            }
                            playback.extend(pcm);
                        }
                        VoiceEvent::UserSpeechStarted => {
                            barge_in = BargeIn::default();
                            if duplex == AudioDuplex::Full {
                                speech_started = true;
                            } else {
                                responses.on_user_turn_detected();
                            }
                        }
                        VoiceEvent::UserTranscriptCompleted(text) => {
                            barge_in = BargeIn::default();
                            responses.on_user_turn_detected();
                            if is_exit_voice_command(&text) {
                                info!(
                                    event_name = "voice.role.exit_command",
                                    %session_id,
                                    profile_id = %profile.id,
                                    %text,
                                    "检测到退出语音命令，结束双向音频会话"
                                );
                                playback.clear();
                                let _ = wait_writer(writer.cancel_output()).await;
                                let _ = control.cancel_response().await;
                                let _ = wait_writer(writer.end()).await;
                                break;
                            }
                        }
                        VoiceEvent::ResponseCancelled => {
                            barge_in = BargeIn::default();
                            let was_playing = output_active;
                            playback.clear();
                            responses.on_response_cancelled();
                            info!(
                                event_name = "voice.role.response_cancelled",
                                %session_id,
                                profile_id = %profile.id,
                                was_playing,
                                "实时语音响应被打断"
                            );
                            if output_active {
                                if let Err(err) = wait_writer(writer.cancel_output()).await {
                                    warn!(error = %err, %session_id, "failed to cancel interrupted audio output");
                                }
                                output_active = false;
                            }
                            if duplex == AudioDuplex::Half && half_duplex.on_interrupted() {
                                let _ = control.output_done().await;
                            }
                        }
                        VoiceEvent::ResponseFailed(detail) => {
                            barge_in = BargeIn::default();
                            let was_playing = output_active;
                            playback.clear();
                            responses.on_response_failed();
                            warn!(
                                error = %detail,
                                %session_id,
                                profile_id = %profile.id,
                                was_playing,
                                "实时语音响应失败，清理当前轮次"
                            );
                            if output_active {
                                if let Err(err) = wait_writer(writer.cancel_output()).await {
                                    warn!(error = %err, %session_id, "failed to cancel failed response audio output");
                                }
                                output_active = false;
                            }
                            if duplex == AudioDuplex::Half && half_duplex.on_interrupted() {
                                let _ = control.output_done().await;
                            }
                        }
                        VoiceEvent::ResponseDone => {
                            barge_in = BargeIn::default();
                            responses.on_response_done();
                        }
                        VoiceEvent::Activity => {}
                    }
                }
                _ = ticker.tick() => {
                    if !playback.is_empty() {
                        let frame = take_pcm_frame(&mut playback, OUTPUT_FRAME_BYTES);
                        if !frame.is_empty() {
                            if !output_active {
                                output_active = true;
                                if duplex == AudioDuplex::Half && half_duplex.on_output_started() {
                                    if let Err(err) = control.output_started().await {
                                        warn!(error = %err, %session_id, "failed to notify provider output start");
                                    }
                                }
                            }
                            if let Err(err) = wait_writer(writer.send_pcm(frame)).await {
                                warn!(error = %err, %session_id, "failed to send output PCM");
                                break;
                            }
                        }
                    } else if let Some(end_turn) = responses.take_finished_turn() {
                        barge_in = BargeIn::default();
                        if output_active {
                            if let Err(err) = wait_writer(writer.output_done()).await {
                                warn!(error = %err, %session_id, "failed to mark output done");
                                break;
                            }
                            output_active = false;
                            if duplex == AudioDuplex::Half
                                && half_duplex.on_output_done(session_duplex, Instant::now())
                            {
                                if let Err(err) = control.output_done().await {
                                    warn!(error = %err, %session_id, "failed to notify provider output done");
                                }
                            }
                        }
                        last_activity = Instant::now();
                        info!(%session_id, profile_id = %profile.id, "voice role response done");
                        if !profile.continuous && end_turn {
                            let _ = wait_writer(writer.end()).await;
                            break;
                        }
                    } else if duplex == AudioDuplex::Half
                        && half_duplex.poll_resume(Instant::now())
                    {
                        if let Err(err) = control.output_done().await {
                            warn!(error = %err, %session_id, "failed to notify provider output done after tail guard");
                        }
                        last_activity = Instant::now();
                    }
                    if !output_active
                        && playback.is_empty()
                        && !responses.has_pending_output_done()
                        && !half_duplex.is_guard_active()
                        && last_activity.elapsed() >= Duration::from_secs(timeout_secs)
                    {
                        info!(%session_id, profile_id = %profile.id, "voice role idle timeout; ending session");
                        let _ = wait_writer(writer.end()).await;
                        break;
                    }
                }
            }
            if speech_started {
                info!(
                    event_name = "voice.role.user_speech_started",
                    %session_id, profile_id = %profile.id, output_active,
                    local = barge_in.cancelling,
                    "检测到用户开始说话"
                );
                if output_active {
                    info!(
                        event_name = "voice.role.barge_in",
                        %session_id, profile_id = %profile.id, output_active,
                        "检测到用户打断，取消当前播放"
                    );
                    if let Err(err) = wait_writer(writer.cancel_output()).await {
                        warn!(error = %err, %session_id, "failed to cancel audio output");
                        break;
                    }
                    output_active = false;
                }
                playback.clear();
                // A provider may finish before the local playback queue drains.
                if responses.has_pending_output_done() {
                    barge_in = BargeIn::default();
                }
                responses.on_user_speech_started();
                if let Err(err) = control.cancel_response().await {
                    warn!(error = %err, %session_id, "failed to cancel provider response");
                }
            }
        }
        drop(_guard);
        let _ = control.close().await;
        info!(%session_id, profile_id = %profile.id, "voice role audio session closed");
        Ok(())
    }

    #[get("/config")]
    async fn get_config(&self) -> impl IntoResponse {
        let cfg = self.snapshot();
        Json(PublicConfig::from_config(&cfg))
    }

    #[put("/config")]
    async fn put_config(
        &self,
        store: ConfigStore,
        sync: Triggers,
        Json(input): Json<VoiceConfigInput>,
    ) -> Result<impl IntoResponse> {
        let existing = self.snapshot();
        let updated = build_config(input, &existing)?;
        store.save(&updated)?;
        self.clear_runtime_state();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = updated.clone();
        let triggers = collect_dynamic_triggers(&updated.profiles);
        if let Err(err) = sync.update(&triggers).await {
            warn!(error = %err, "failed to sync voice dynamic triggers");
        }
        info!(
            profiles = updated.profiles.len(),
            dynamic_keywords = triggers.keywords.len(),
            "voice skill config updated via panel"
        );
        Ok(Json(PublicConfig::from_config(&updated)))
    }

    #[get("/options/voices")]
    async fn get_voice_options(&self) -> impl IntoResponse {
        Json(serde_json::json!({
            "doubao": crate::provider::doubao::voice_options(),
            "cascade": {
                "doubao": crate::provider::cascade::voice_options(TtsProtocol::Doubao),
                "open_ai": crate::provider::cascade::voice_options(TtsProtocol::OpenAi),
            },
            "openai_realtime": crate::provider::realtime::voice_options(RealtimeProtocol::OpenAi),
            "qwen_realtime": crate::provider::realtime::voice_options(RealtimeProtocol::Qwen),
        }))
    }

    #[post("/options/models")]
    async fn get_model_options(
        &self,
        Json(req): Json<ModelOptionsRequest>,
    ) -> Result<impl IntoResponse> {
        let existing = self.snapshot();
        let providers = merge_provider_config(req.providers, &existing.providers);
        match req.provider {
            ProviderKind::Xiaozhi => bail!("小智的模型和音色请在小智控制台配置"),
            ProviderKind::Doubao => bail!("豆包 Realtime 模型固定为 Seeduplex，无需选择模型"),
            ProviderKind::Cascade => {
                let models = crate::provider::cascade::fetch_models(&providers.cascade.llm).await?;
                let options: Vec<ProviderOption> = models
                    .into_iter()
                    .map(|model| option(model.clone(), model))
                    .collect();
                Ok(Json(serde_json::json!({
                    "models": options,
                    "source": "remote",
                    "warning": null
                })))
            }
            ProviderKind::OpenAiRealtime => {
                let result = crate::provider::realtime::fetch_models(
                    &providers.openai_realtime,
                    RealtimeProtocol::OpenAi,
                )
                .await;
                let options: Vec<ProviderOption> = result
                    .models
                    .into_iter()
                    .map(|model| option(model.clone(), model))
                    .collect();
                Ok(Json(serde_json::json!({
                    "models": options,
                    "source": result.source,
                    "warning": result.warning
                })))
            }
            ProviderKind::QwenRealtime => {
                let result = crate::provider::realtime::fetch_models(
                    &providers.qwen_realtime,
                    RealtimeProtocol::Qwen,
                )
                .await;
                let options: Vec<ProviderOption> = result
                    .models
                    .into_iter()
                    .map(|model| option(model.clone(), model))
                    .collect();
                Ok(Json(serde_json::json!({
                    "models": options,
                    "source": result.source,
                    "warning": result.warning
                })))
            }
            ProviderKind::LegacyRealtime => {
                bail!("旧版 Realtime 配置已迁移，请刷新面板")
            }
        }
    }

    #[post("/test")]
    async fn test_provider(
        &self,
        Json(req): Json<ProviderTestRequest>,
    ) -> Result<impl IntoResponse> {
        let existing = self.snapshot();
        let providers = merge_provider_config(req.providers, &existing.providers);
        let message = match req.provider {
            ProviderKind::Xiaozhi => {
                anyhow::ensure!(
                    !providers.xiaozhi.ota_url.trim().is_empty(),
                    "请先填写小智 OTA 地址"
                );
                let binding = existing
                    .profiles
                    .iter()
                    .find(|profile| profile.provider == ProviderKind::Xiaozhi)
                    .and_then(|profile| profile.xiaozhi.clone())
                    .ok_or_else(|| anyhow::anyhow!("请先添加小智角色后再测试 OTA 服务"))?;
                self.provider
                    .xiaozhi()
                    .request_ota(&providers.xiaozhi, &binding)
                    .await
                    .map_err(|err| anyhow::anyhow!("{}", speech_error(&err)))?;
                "小智 OTA 服务可访问".to_string()
            }
            ProviderKind::Doubao => {
                let profile = existing
                    .profiles
                    .iter()
                    .find(|profile| {
                        profile.provider == ProviderKind::Doubao && !profile.voice.trim().is_empty()
                    })
                    .cloned()
                    .unwrap_or_else(|| {
                        test_profile(ProviderKind::Doubao, "", &first_voice(ProviderKind::Doubao))
                    });
                test_audio_profile(&profile, &providers).await?;
                "豆包 Realtime 连接成功，API Key 与端到端实时语音服务可用".to_string()
            }
            ProviderKind::OpenAiRealtime => {
                let profile = existing
                    .profiles
                    .iter()
                    .find(|profile| profile.provider == ProviderKind::OpenAiRealtime)
                    .cloned()
                    .unwrap_or_else(|| {
                        let model =
                            crate::provider::realtime::preset_models(RealtimeProtocol::OpenAi)
                                .into_iter()
                                .next()
                                .unwrap_or_default();
                        test_profile(
                            ProviderKind::OpenAiRealtime,
                            &model,
                            &first_voice(ProviderKind::OpenAiRealtime),
                        )
                    });
                test_audio_profile(&profile, &providers).await?;
                "OpenAI Realtime 连接成功，模型、音色与协议配置可用".to_string()
            }
            ProviderKind::QwenRealtime => {
                let profile = existing
                    .profiles
                    .iter()
                    .find(|profile| profile.provider == ProviderKind::QwenRealtime)
                    .cloned()
                    .unwrap_or_else(|| {
                        test_profile(
                            ProviderKind::QwenRealtime,
                            "qwen-audio-3.1-realtime-plus",
                            &first_voice(ProviderKind::QwenRealtime),
                        )
                    });
                test_audio_profile(&profile, &providers).await?;
                "通义千问 Realtime 连接成功，模型、音色与协议配置可用".to_string()
            }
            ProviderKind::Cascade => match req.part.as_deref() {
                Some("llm") => {
                    let models = crate::provider::cascade::fetch_models(&providers.cascade.llm)
                        .await
                        .map_err(|err| anyhow::anyhow!("{}", speech_error(&err)))?;
                    format!("LLM 连接成功，获取到 {} 个模型", models.len())
                }
                Some("tts") => {
                    let protocol = providers.cascade.tts.protocol;
                    let saved_protocol = existing.providers.cascade.tts.protocol;
                    let role_voice = if protocol == saved_protocol {
                        existing
                            .profiles
                            .iter()
                            .find(|profile| profile.provider == ProviderKind::Cascade)
                            .map(|profile| profile.voice.trim().to_string())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let default_voice = match protocol {
                        TtsProtocol::Doubao => crate::provider::doubao::voice_options()
                            .into_iter()
                            .next()
                            .map(|option| option.value)
                            .unwrap_or_default(),
                        TtsProtocol::OpenAi => "alloy".to_string(),
                    };
                    let voice = if role_voice.is_empty() {
                        default_voice
                    } else {
                        role_voice
                    };
                    crate::provider::cascade::test_tts(&providers.cascade.tts, &voice)
                        .await
                        .map_err(|err| anyhow::anyhow!("{}", speech_error(&err)))?;
                    "TTS 合成测试通过，已收到音频".to_string()
                }
                _ => bail!("请指定测试 LLM 或 TTS"),
            },
            ProviderKind::LegacyRealtime => {
                bail!("旧版 Realtime 配置已迁移，请刷新面板")
            }
        };
        Ok(Json(serde_json::json!({ "ok": true, "message": message })))
    }

    #[get("/sessions")]
    async fn get_sessions(&self) -> Json<serde_json::Value> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sessions: Vec<serde_json::Value> = guard
            .iter()
            .map(|(session_id, entry)| {
                serde_json::json!({
                    "session_id": session_id,
                    "device_id": entry.device_id,
                    "profile_id": entry.profile_id,
                    "profile_name": entry.profile_name,
                    "provider": provider_key(entry.provider),
                    "duplex": entry.duplex,
                    "elapsed_secs": entry.started_at.elapsed().as_secs(),
                })
            })
            .collect();
        Json(serde_json::json!({
            "active": !sessions.is_empty(),
            "sessions": sessions,
        }))
    }

    #[post("/stop")]
    async fn stop_sessions(&self) -> Json<serde_json::Value> {
        let stopped = self.request_stop_all();
        info!(stopped, "voice role stop requested via panel");
        Json(serde_json::json!({ "ok": true, "stopped": stopped }))
    }

    #[post("/profiles/{id}/binding/start")]
    async fn start_binding(
        &self,
        Path(profile_id): Path<String>,
        store: ConfigStore,
    ) -> Result<Json<serde_json::Value>> {
        let cfg = self.snapshot();
        let Some(profile) = find_profile(&cfg.profiles, &profile_id) else {
            return Ok(stale_profile_response());
        };
        anyhow::ensure!(
            profile.provider == ProviderKind::Xiaozhi,
            "当前角色不是小智角色"
        );
        let mut binding = profile
            .xiaozhi
            .clone()
            .unwrap_or_else(XiaozhiBinding::new_identity);
        if binding.bound && !binding.binding_pending {
            return Ok(Json(serde_json::to_value(binding.public())?));
        }
        binding.ensure_identity();
        let ota = self
            .provider
            .xiaozhi()
            .request_ota(&cfg.providers.xiaozhi, &binding)
            .await?;
        binding.apply_ota_response(&ota);
        if binding.binding_pending {
            anyhow::ensure!(
                !binding.activation_code.is_empty(),
                "小智 OTA 没有返回绑定验证码"
            );
        }
        anyhow::ensure!(
            binding.binding_pending || binding.bound,
            "小智 OTA 未返回绑定验证码"
        );
        let Some(updated) = self.save_profile_binding(&profile_id, binding.clone(), &store)? else {
            return Ok(stale_profile_response());
        };
        let _ = updated;
        Ok(Json(serde_json::to_value(binding.public())?))
    }

    #[post("/profiles/{id}/binding/check")]
    async fn check_binding(
        &self,
        Path(profile_id): Path<String>,
        store: ConfigStore,
    ) -> Result<Json<serde_json::Value>> {
        let cfg = self.snapshot();
        let Some(profile) = find_profile(&cfg.profiles, &profile_id) else {
            return Ok(stale_profile_response());
        };
        anyhow::ensure!(
            profile.provider == ProviderKind::Xiaozhi,
            "当前角色不是小智角色"
        );
        let Some(mut binding) = profile.xiaozhi.clone() else {
            bail!("角色尚未初始化小智绑定");
        };
        let before = binding.clone();
        if binding.bound && !binding.binding_pending {
            // Reconcile with the cloud: a device unbound in the console returns to
            // the activation flow on the next OTA request.
            let ota = self
                .provider
                .xiaozhi()
                .request_ota(&cfg.providers.xiaozhi, &binding)
                .await?;
            binding.apply_ota_response(&ota);
        } else if binding.binding_pending {
            let _activated = self
                .provider
                .xiaozhi()
                .check_activation(&cfg.providers.xiaozhi, &mut binding)
                .await?;
        }
        if binding != before {
            if self
                .save_profile_binding(&profile_id, binding.clone(), &store)?
                .is_none()
            {
                return Ok(stale_profile_response());
            }
        }
        Ok(Json(serde_json::to_value(binding.public())?))
    }
}

fn stale_profile_response() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "stale": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barge_in_requires_sustained_audio_and_fires_once() {
        let mut detector = BargeIn::default();
        for _ in 0..100 {
            assert!(!detector.observe(0.002, 160));
        }
        assert!(!detector.observe(0.5, 320));
        assert!(!detector.observe(0.001, 320));
        for _ in 0..5 {
            assert!(!detector.observe(0.02, 320));
        }
        assert!(!detector.observe(0.02, 160));
        assert!(detector.observe(0.02, 160));
        assert!(!detector.observe(0.02, 160));
    }

    fn profile(provider: ProviderKind, voice: &str, model: &str) -> Profile {
        Profile {
            id: "p1".to_string(),
            name: "测试".to_string(),
            triggers: vec!["我找测试".to_string()],
            provider,
            duplex_mode: DuplexMode::Full,
            continuous: true,
            session_timeout_secs: 30,
            model: model.to_string(),
            voice: voice.to_string(),
            instructions: String::new(),
            xiaozhi: None,
        }
    }

    #[test]
    fn pcm_frame_take_preserves_bytes_and_even_alignment() {
        let mut queue: VecDeque<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        let frame = take_pcm_frame(&mut queue, OUTPUT_FRAME_BYTES);
        assert_eq!(frame.len(), OUTPUT_FRAME_BYTES);
        assert_eq!(frame[0], 0);
        assert_eq!(frame[959], (959 % 251) as u8);
        assert_eq!(queue.len(), 40);
        let tail = take_pcm_frame(&mut queue, OUTPUT_FRAME_BYTES);
        assert_eq!(tail.len(), 40);
        assert!(queue.is_empty());

        let mut odd = VecDeque::from(vec![1, 2, 3]);
        assert_eq!(take_pcm_frame(&mut odd, 4), vec![1, 2]);
        assert_eq!(odd, VecDeque::from(vec![3]));
    }

    #[test]
    fn detects_voice_exit_commands() {
        assert!(is_exit_voice_command("安静"));
        assert!(is_exit_voice_command("安静吧。"));
        assert!(is_exit_voice_command("请安静"));
        assert!(is_exit_voice_command("退出对话"));
        assert!(is_exit_voice_command("结束对话吧。"));
        assert!(is_exit_voice_command("请退出对话"));
        assert!(is_exit_voice_command("小爱同学。"));
        assert!(is_exit_voice_command("不聊了"));
        assert!(!is_exit_voice_command("今天很安静"));
        assert!(!is_exit_voice_command("谢谢你，再给我讲讲"));
        assert!(!is_exit_voice_command("不要退出对话"));
        assert!(!is_exit_voice_command("退出然后呢"));
        assert!(!is_exit_voice_command("小爱同学是谁"));
        assert!(!is_exit_voice_command(""));
    }

    #[test]
    fn validates_audio_provider_configuration() {
        let default = ProvidersConfig::default();
        assert!(validate_audio_profile(&profile(ProviderKind::Doubao, "v", ""), &default).is_err());
        assert!(validate_audio_profile(&profile(ProviderKind::Doubao, "", ""), &default).is_err());
        assert!(
            validate_audio_profile(&profile(ProviderKind::OpenAiRealtime, "v", "m"), &default)
                .is_err()
        );
        assert!(
            validate_audio_profile(&profile(ProviderKind::QwenRealtime, "v", "m"), &default)
                .is_err()
        );

        let mut cfg = ProvidersConfig::default();
        cfg.doubao.api_key = "doubao-key".to_string();
        assert!(validate_audio_profile(&profile(ProviderKind::Doubao, "v", ""), &cfg).is_ok());

        cfg.openai_realtime.api_key = "openai-key".to_string();
        assert!(
            validate_audio_profile(&profile(ProviderKind::OpenAiRealtime, "v", "m"), &cfg).is_ok()
        );
        cfg.qwen_realtime.api_key = "qwen-key".to_string();
        assert!(
            validate_audio_profile(&profile(ProviderKind::QwenRealtime, "v", "m"), &cfg).is_ok()
        );
        assert!(
            validate_audio_profile(&profile(ProviderKind::QwenRealtime, "v", ""), &cfg).is_err()
        );
    }

    #[test]
    fn greeting_completion_does_not_end_single_turn_session() {
        let mut state = ResponseCompletionState::default();
        state.greeting_requested();
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(false));
        assert!(!state.has_pending_output_done());

        state.on_user_turn_detected();
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(true));
        assert!(!state.has_pending_output_done());
    }

    #[test]
    fn duplicate_response_done_does_not_consume_a_turn() {
        let mut state = ResponseCompletionState::default();
        state.greeting_requested();
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(false));
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(false));

        state.on_user_turn_detected();
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(true));
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(false));
    }

    #[test]
    fn half_duplex_user_turn_clears_pending_greeting() {
        let mut state = ResponseCompletionState::default();
        state.greeting_requested();
        state.on_user_turn_detected();
        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(true));
    }

    #[test]
    fn interrupted_response_resets_greeting_and_turn_state() {
        let mut state = ResponseCompletionState::default();
        state.greeting_requested();
        state.on_user_speech_started();
        assert!(!state.has_pending_output_done());

        state.on_response_done();
        assert_eq!(state.take_finished_turn(), Some(true));

        state.on_response_done();
        state.on_response_cancelled();
        assert!(!state.has_pending_output_done());
        assert_eq!(state.take_finished_turn(), None);

        state.on_response_done();
        state.on_response_failed();
        assert!(!state.has_pending_output_done());
        assert_eq!(state.take_finished_turn(), None);
    }

    #[test]
    fn failed_greeting_does_not_consume_first_user_turn() {
        let mut state = ResponseCompletionState::default();
        state.greeting_requested();
        state.greeting_failed();
        state.on_user_turn_detected();
        state.on_response_done();
        // The next completed response is the user's actual first turn.
        assert_eq!(state.take_finished_turn(), Some(true));
    }

    #[test]
    fn pending_routes_are_keyed_by_session_and_expire() {
        let skill = VoiceSkill::new();
        skill.remember_pending_route("s1", "d1", "p1", None);
        skill.remember_pending_route("s2", "d2", "p2", None);
        let route = skill.take_pending_route("s1").unwrap();
        assert_eq!(route.profile_id, "p1");
        assert_eq!(route.device_id, "d1");
        assert!(skill.take_pending_route("s1").is_none());

        {
            let mut map = skill.pending.lock().unwrap();
            let route = map.get_mut("s2").unwrap();
            route.created_at = Instant::now() - PENDING_ROUTE_TTL - Duration::from_secs(1);
        }
        assert!(skill.take_pending_route("s2").is_none());
    }

    #[test]
    fn pending_route_table_is_bounded() {
        let skill = VoiceSkill::new();
        for index in 0..(MAX_PENDING_ROUTES + 10) {
            skill.remember_pending_route(&format!("s{index}"), "d", "p", None);
        }
        let len = skill.pending.lock().unwrap().len();
        assert_eq!(len, MAX_PENDING_ROUTES);
    }

    #[test]
    fn resolve_duplex_honors_user_half_mode_and_hardware_limit() {
        assert_eq!(
            resolve_duplex(DuplexMode::Full, AudioDuplex::Full),
            AudioDuplex::Full
        );
        assert_eq!(
            resolve_duplex(DuplexMode::Half, AudioDuplex::Full),
            AudioDuplex::Half
        );
        assert_eq!(
            resolve_duplex(DuplexMode::Full, AudioDuplex::Half),
            AudioDuplex::Half
        );
        assert_eq!(
            resolve_duplex(DuplexMode::Half, AudioDuplex::Half),
            AudioDuplex::Half
        );
    }

    #[test]
    fn half_duplex_gate_guards_playback_tail_on_full_duplex_speakers() {
        let mut gate = HalfDuplexGate::default();
        let now = Instant::now();
        assert!(!gate.is_uplink_blocked(false));
        assert!(gate.on_output_started());
        assert!(!gate.on_output_started());
        assert!(gate.is_uplink_blocked(true));

        // On a full-duplex speaker, unmuting is delayed by HALF_DUPLEX_END_GUARD.
        assert!(!gate.on_output_done(AudioDuplex::Full, now));
        assert!(gate.is_guard_active());
        assert!(gate.is_uplink_blocked(false));
        assert!(!gate.poll_resume(now + HALF_DUPLEX_END_GUARD - Duration::from_millis(10)));
        assert!(gate.is_uplink_blocked(false));
        assert!(gate.poll_resume(now + HALF_DUPLEX_END_GUARD));
        assert!(!gate.is_guard_active());
        assert!(!gate.is_uplink_blocked(false));
        assert!(!gate.poll_resume(now + HALF_DUPLEX_END_GUARD + Duration::from_millis(20)));

        // On a hardware half-duplex speaker, unmuting happens immediately.
        assert!(gate.on_output_started());
        assert!(gate.on_output_done(AudioDuplex::Half, now));
        assert!(!gate.is_guard_active());
        assert!(!gate.is_uplink_blocked(false));

        // Interruption clears guard and notifies provider when muted.
        assert!(gate.on_output_started());
        assert!(!gate.on_output_done(AudioDuplex::Full, now));
        assert!(gate.on_interrupted());
        assert!(!gate.is_guard_active());
        assert!(!gate.on_interrupted());
    }
}
