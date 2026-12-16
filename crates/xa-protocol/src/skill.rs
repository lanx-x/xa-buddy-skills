use serde::{Deserialize, Serialize};

use crate::{PlaybackEvent, PlaybackStatus, SpeakerCapabilities};

/// Standard audio arbitration priority tiers.
pub mod priority {
    pub const EMERGENCY: i32 = 100;
    pub const VOICE: i32 = 75;
    pub const REMINDER: i32 = 50;
    pub const MUSIC: i32 = 25;
    pub const BACKGROUND: i32 = 10;
}

/// Skill manifest parsed from `skills/<skill_id>/skill.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Optional skill icon: emoji (e.g. "🎵"), relative asset path inside skill dir (e.g. "icon.svg"), or http(s)/data URL.
    #[serde(default)]
    pub icon: Option<String>,
    pub entrypoint: String,
    /// Optional one-time setup command executed inside the skill directory before
    /// starting `entrypoint` (e.g. `"uv sync --frozen"`). Re-run only when `version`
    /// or `setup` changes; skipped on subsequent restarts.
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default)]
    pub ui_dir: Option<String>,
    #[serde(default)]
    pub triggers: SkillTriggers,
    #[serde(default)]
    pub crons: Vec<SkillCron>,
    #[serde(default)]
    pub config_schema: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SkillTriggers {
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
    #[serde(default)]
    pub events: Vec<String>,
    /// Dedicated custom wake words routed directly to this skill in `xa_voice` mode.
    #[serde(default)]
    pub wake_words: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillCron {
    pub id: String,
    pub expr: String,
}

// ============================================================================
// Core -> Skill Callback Payloads
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceInvokeRequest {
    pub device_id: String,
    pub dialog_id: String,
    pub text: String,
    #[serde(default)]
    pub voiceprint_name: String,
    /// True when this utterance was routed to the skill because it holds an active
    /// multi-turn voice session on `device_id` (rather than matching a fresh trigger).
    #[serde(default)]
    pub in_session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct VoiceInvokeResponse {
    pub handled: bool,
    #[serde(default)]
    pub reply: Option<String>,
    /// When true, Core keeps an active multi-turn voice session on this device for
    /// this skill so follow-up utterances route directly without repeating trigger prefixes,
    /// and automatically reopens the speaker microphone on drivers that support it.
    #[serde(default)]
    pub continue_session: bool,
    /// Optional idle timeout in seconds for the multi-turn session (Core defaults to 60s).
    #[serde(default)]
    pub session_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventInvokeRequest {
    pub device_id: String,
    pub event: PlaybackEvent,
    pub status: PlaybackStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronInvokeRequest {
    pub cron_id: String,
    pub triggered_at: String,
}

// ============================================================================
// Skill -> Core Internal API Payloads
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DriverMode {
    EnhancedLan,
    EnhancedReverse,
    Cloud,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreDeviceSummary {
    pub device_id: String,
    pub name: String,
    pub model: String,
    pub online: bool,
    pub mode: DriverMode,
    pub playback_status: PlaybackStatus,
    #[serde(default)]
    pub volume: Option<u8>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub ws_port: Option<u16>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub agent_version: Option<String>,
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub mic_muted: Option<bool>,
    #[serde(default)]
    pub sn: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub speaker_caps: SpeakerCapabilities,
    #[serde(default)]
    pub input_provider_id: Option<String>,
    #[serde(default)]
    pub input_provider_active: Option<String>,
    #[serde(default)]
    pub input_provider_detail: Option<String>,
    #[serde(default)]
    pub has_lan: bool,
    #[serde(default)]
    pub has_reverse: bool,
    #[serde(default)]
    pub has_cloud: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub active_media: Option<ActiveMediaSummary>,
}

/// Business-agnostic summary of the current background media owner on a device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveMediaSummary {
    /// `"skill"` | `"factory"`
    pub owner_kind: String,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub title: String,
    /// `"playing"` | `"paused_by_user"` | `"suspended"`
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreSpeakRequest {
    pub text: String,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dialog_id: Option<String>,
    #[serde(default)]
    pub interrupt_first: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorePlayUrlRequest {
    pub url: String,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dialog_id: Option<String>,
    #[serde(default)]
    pub interrupt_first: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoreControlAction {
    Play,
    Pause,
    Volume,
    GetStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreControlRequest {
    pub action: CoreControlAction,
    #[serde(default)]
    pub value: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreWolRequest {
    pub mac: String,
    #[serde(default = "default_broadcast")]
    pub broadcast: String,
    #[serde(default = "default_wol_port")]
    pub port: u16,
    #[serde(default)]
    pub via_device_id: Option<String>,
}

fn default_broadcast() -> String {
    "255.255.255.255".to_string()
}

fn default_wol_port() -> u16 {
    9
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CoreDynamicTriggersRequest {
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArbiterOutcome {
    pub accepted: bool,
    #[serde(default)]
    pub skipped_reason: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Skill -> Core request to start/advance/resume persistent background media on a device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreMediaPlayRequest {
    pub device_id: String,
    /// Optional existing session ID when advancing tracks or resuming an active session.
    /// If provided and no longer current, Core rejects with `skipped_reason = "stale_session"`.
    #[serde(default)]
    pub session_id: Option<String>,
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// Optional track duration in seconds; when set (> 0), Core manages an EOF watchdog.
    #[serde(default)]
    pub duration_sec: Option<u64>,
    /// Optional resume offset in milliseconds (applied by drivers that support seek).
    #[serde(default)]
    pub seek_ms: Option<u64>,
    /// Whether Core should send `resume_requested` after transient interruptions finish.
    #[serde(default = "default_true")]
    pub resumable: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dialog_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreMediaPlayOutcome {
    pub accepted: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub skipped_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreMediaStopRequest {
    pub device_id: String,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "reason", content = "by", rename_all = "snake_case")]
pub enum FocusLossReason {
    ReplacedBySkill(String),
    ReplacedByFactory,
    StoppedByUser,
    DeviceOffline,
}

/// Targeted Media Session lifecycle event delivered ONLY to the owning Skill (`POST /invoke/media`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum MediaEventKind {
    TrackFinished,
    ResumeRequested {
        #[serde(default)]
        position_ms: Option<u64>,
    },
    FocusLost {
        #[serde(flatten)]
        reason: FocusLossReason,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaEventRequest {
    pub device_id: String,
    pub session_id: String,
    #[serde(flatten)]
    pub kind: MediaEventKind,
}

/// Environment variable names injected by Core into Skill subprocesses.
pub mod env_vars {
    pub const SKILL_ID: &str = "XA_SKILL_ID";
    pub const SKILL_LISTEN_ADDR: &str = "XA_SKILL_LISTEN_ADDR";
    pub const CORE_API_URL: &str = "XA_CORE_API_URL";
    pub const SKILL_SECRET: &str = "XA_SKILL_SECRET";
    pub const DATA_DIR: &str = "XA_DATA_DIR";
    pub const CONFIG_PATH: &str = "XA_CONFIG_PATH";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_invoke_roundtrip() {
        let req = VoiceInvokeRequest {
            device_id: "lx06-1".into(),
            dialog_id: "dlg-1".into(),
            text: "唤醒台式机".into(),
            voiceprint_name: "alice".into(),
            in_session: true,
        };
        let raw = serde_json::to_string(&req).unwrap();
        let decoded: VoiceInvokeRequest = serde_json::from_str(&raw).unwrap();
        assert_eq!(req, decoded);

        let resp: VoiceInvokeResponse =
            serde_json::from_str(r#"{"handled":true,"reply":"好的"}"#).unwrap();
        assert!(resp.handled);
        assert!(!resp.continue_session);
        assert!(resp.session_timeout_secs.is_none());
    }

    #[test]
    fn core_speak_defaults() {
        let req: CoreSpeakRequest = serde_json::from_str(r#"{"text":"你好"}"#).unwrap();
        assert_eq!(req.text, "你好");
        assert!(!req.force);
        assert!(req.priority.is_none());
    }
}
