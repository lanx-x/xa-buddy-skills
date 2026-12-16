use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub mod skill;
pub mod wol;

pub const PROTOCOL_VERSION: u8 = 1;
pub const DISCOVER_DEFAULT_PORT: u16 = 19090;
pub const AGENT_DEFAULT_WS_PORT: u16 = 9090;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub const PCM_FRAME_MAGIC: [u8; 2] = [0x58, 0x41]; // "XA"
pub const PCM_FRAME_TYPE_AUDIO: u8 = 0x01;
pub const PCM_HEADER_LEN: usize = 8;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("binary frame too short: expected at least {PCM_HEADER_LEN} bytes, got {0}")]
    FrameTooShort(usize),
    #[error("invalid binary frame magic: {0:?}")]
    InvalidMagic([u8; 2]),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown binary frame type: {0}")]
    UnknownFrameType(u8),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

// ============================================================================
// 1. LAN UDP Discovery Protocol
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoverRequest {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub version: u8,
    pub nonce: String,
}

impl DiscoverRequest {
    pub const TYPE: &'static str = "xa_discover_req";

    pub fn new() -> Self {
        Self {
            msg_type: Self::TYPE.to_string(),
            version: PROTOCOL_VERSION,
            nonce: Uuid::new_v4().to_string(),
        }
    }
}

impl Default for DiscoverRequest {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// Produces raw microphone PCM audio stream -> forwarded to server / `xa-voice`.
    AudioStream,
    /// Produces already-transcribed text from a vendor/built-in ASR engine.
    Transcript,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputCapability {
    PcmStream,
    MediaUrl,
    NativeTts,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputProviderDesc {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub kind: InputKind,
    /// Optional self-contained animated SVG diagram provided by the platform/driver.
    /// Uses theme CSS variables (`--sd-stroke`, `--sd-muted`, `--sd-box-fill`,
    /// `--sd-box-stroke`, `--sd-text`, `--sd-sub`, `--sd-accent`, `--sd-warn`,
    /// `--sd-amber`) so the Web UI remains completely vendor-agnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagram_svg: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SpeakerCapabilities {
    #[serde(default)]
    pub inputs: Vec<InputProviderDesc>,
    #[serde(default)]
    pub outputs: Vec<OutputCapability>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device_id: String,
    #[serde(default)]
    pub vendor: String,
    pub model: String,
    pub hostname: String,
    pub ws_port: u16,
    pub agent_version: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub speaker_caps: SpeakerCapabilities,
    #[serde(default)]
    pub sn: Option<String>,
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub mic_muted: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoverResponse {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub version: u8,
    pub nonce: String,
    pub device: DeviceInfo,
}

impl DiscoverResponse {
    pub const TYPE: &'static str = "xa_discover_resp";

    pub fn new(nonce: impl Into<String>, device: DeviceInfo) -> Self {
        Self {
            msg_type: Self::TYPE.to_string(),
            version: PROTOCOL_VERSION,
            nonce: nonce.into(),
            device,
        }
    }
}

// ============================================================================
// 2. WebSocket JSON Control & Event Envelope
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Envelope<T> {
    pub msg_id: String,
    pub ts_ms: u64,
    #[serde(flatten)]
    pub body: T,
}

impl<T> Envelope<T> {
    pub fn new(body: T, ts_ms: u64) -> Self {
        Self {
            msg_id: Uuid::new_v4().to_string(),
            ts_ms,
            body,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Idle,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackEvent {
    StateChanged,
    Finished,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DialogPhase {
    Started,
    Finished,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum AgentMessage {
    Hello(DeviceInfo),
    VoiceCommand {
        dialog_id: String,
        text: String,
        #[serde(default)]
        voiceprint_name: String,
        #[serde(default)]
        wake_word: Option<String>,
        #[serde(default)]
        target_skill: Option<String>,
    },
    PlaybackState {
        status: PlaybackStatus,
        event: PlaybackEvent,
        #[serde(default)]
        position_ms: Option<u64>,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    /// Lifecycle signal for speaker dialogs (including unmatched factory dialogs).
    DialogEvent {
        dialog_id: String,
        phase: DialogPhase,
        #[serde(default)]
        is_factory: bool,
        #[serde(default)]
        estimated_tts_ms: Option<u64>,
    },
    /// Notifies server that official speaker firmware started persistent media playback
    /// (e.g. `AudioPlayer.Play` during an unmatched factory dialog).
    FactoryMediaStarted {
        dialog_id: String,
    },
    /// Observability event for edge voice interception / input provider diagnostics.
    PreemptEvent {
        stage: String,
        #[serde(default)]
        dialog_id: String,
        #[serde(default)]
        namespace: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        detail: String,
    },
    /// Reports the active input provider on the speaker after startup or hot-switch.
    InputProviderStatus {
        requested: String,
        active: String,
        #[serde(default)]
        detail: String,
    },
    /// Notifies server that speaker started raw PCM microphone uplink.
    AudioUplinkStart {
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    },
    /// Notifies server that speaker stopped raw PCM microphone uplink.
    AudioUplinkStop {
        stream_id: u32,
    },
    CommandAck {
        reply_to: String,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
    Ping,
    Pong,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InterruptMode {
    /// Lightweight pause/preempt (e.g., `mphelper pause`).
    Soft,
    /// Full restart of `mico_aivs_lab`.
    Hard,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackAction {
    Play,
    Pause,
    GetStatus,
    SetVolume { volume: u8 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndicatorState {
    Idle,
    Listening,
    Thinking,
    Speaking,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RoutingMeta {
    #[serde(default)]
    pub dialog_id: Option<String>,
    #[serde(default)]
    pub server_id: Option<String>,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ServerMessage {
    Interrupt {
        #[serde(flatten)]
        meta: RoutingMeta,
        mode: InterruptMode,
    },
    Speak {
        #[serde(flatten)]
        meta: RoutingMeta,
        text: String,
        #[serde(default)]
        interrupt_first: bool,
    },
    PlayUrl {
        #[serde(flatten)]
        meta: RoutingMeta,
        url: String,
        #[serde(default)]
        interrupt_first: bool,
        #[serde(default)]
        seek_ms: Option<u64>,
    },
    PlaybackCtrl {
        action: PlaybackAction,
    },
    SendWol {
        mac: String,
        #[serde(default = "default_wol_broadcast")]
        broadcast: String,
        #[serde(default = "default_wol_port")]
        port: u16,
    },
    StreamStart {
        #[serde(flatten)]
        meta: RoutingMeta,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        /// ALSA format string, e.g., "S16_LE"
        format: String,
        #[serde(default)]
        interrupt_first: bool,
    },
    StreamEnd {
        stream_id: u32,
    },
    StreamCancel {
        stream_id: u32,
    },
    /// Push active specific skill triggers to `xa-agent` for optional local matching.
    SyncVoiceTriggers {
        #[serde(default)]
        keywords: Vec<String>,
        #[serde(default)]
        regex: Vec<String>,
    },
    /// Enable or disable temporary catch-all voice interception on the speaker
    /// during an active multi-turn skill session.
    SetVoiceCapture {
        active: bool,
    },
    /// Ask the speaker to programmatically open the microphone for a follow-up turn.
    ReopenMic,
    /// Server notifies speaker that it has claimed this dialog turn.
    DialogClaimed {
        dialog_id: String,
    },
    /// Server notifies speaker that this dialog turn has completed.
    DialogFinished {
        dialog_id: String,
        handled: bool,
    },
    /// Hot-switch the speaker's active `VoiceInput` provider by self-described `provider_id`.
    SetInputProvider {
        provider_id: String,
        #[serde(default)]
        params: serde_json::Value,
    },
    /// Update the speaker's hardware dialog indicator (LED ring / status light / media ducking).
    SetIndicator {
        state: IndicatorState,
    },
    /// Instruct `xa-agent` to download a new binary, verify it, replace itself atomically, and restart.
    SelfUpdate {
        url: String,
        #[serde(default)]
        sha256: Option<String>,
        #[serde(default)]
        version: Option<String>,
    },
    /// Instruct `xa-agent` to enter zero-footprint standby mode: unmount all hooks,
    /// stop voice inputs and playback pollers, and keep only the WS listener alive
    /// so the speaker behaves 100% stock while in Cloud mode and can wake on reconnect.
    EnterStandby,
    Ping,
    Pong,
}

fn default_wol_broadcast() -> String {
    "255.255.255.255".to_string()
}

fn default_wol_port() -> u16 {
    9
}

// ============================================================================
// 3. WebSocket Binary Frame (Real-Time PCM Audio Stream)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmFrame {
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl PcmFrame {
    pub fn new(stream_id: u32, payload: Vec<u8>) -> Self {
        Self { stream_id, payload }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(PCM_HEADER_LEN + self.payload.len());
        buf.extend_from_slice(&PCM_FRAME_MAGIC);
        buf.push(PROTOCOL_VERSION);
        buf.push(PCM_FRAME_TYPE_AUDIO);
        buf.extend_from_slice(&self.stream_id.to_be_bytes());
        buf.extend_from_slice(&self.payload);
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < PCM_HEADER_LEN {
            return Err(ProtocolError::FrameTooShort(bytes.len()));
        }
        let magic = [bytes[0], bytes[1]];
        if magic != PCM_FRAME_MAGIC {
            return Err(ProtocolError::InvalidMagic(magic));
        }
        let version = bytes[2];
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(version));
        }
        let frame_type = bytes[3];
        if frame_type != PCM_FRAME_TYPE_AUDIO {
            return Err(ProtocolError::UnknownFrameType(frame_type));
        }
        let stream_id = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let payload = bytes[PCM_HEADER_LEN..].to_vec();
        Ok(Self { stream_id, payload })
    }
}

/// Computes lowercase hex-encoded SHA-256 digest (FIPS 180-4) with zero external dependencies.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_roundtrip() {
        let req = DiscoverRequest::new();
        let raw = serde_json::to_string(&req).unwrap();
        let decoded: DiscoverRequest = serde_json::from_str(&raw).unwrap();
        assert_eq!(req, decoded);
        assert_eq!(decoded.msg_type, "xa_discover_req");
    }

    #[test]
    fn agent_voice_command_roundtrip() {
        let env = Envelope::new(
            AgentMessage::VoiceCommand {
                dialog_id: "dlg-001".to_string(),
                text: "播放音乐".to_string(),
                voiceprint_name: "".to_string(),
                wake_word: None,
                target_skill: None,
            },
            1700000000000,
        );
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains("\"kind\":\"voice_command\""));
        let parsed: Envelope<AgentMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(env, parsed);
    }

    #[test]
    fn server_speak_roundtrip() {
        let env = Envelope::new(
            ServerMessage::Speak {
                meta: RoutingMeta {
                    dialog_id: Some("dlg-001".into()),
                    server_id: Some("srv-main".into()),
                    priority: 10,
                },
                text: "你好世界".into(),
                interrupt_first: true,
            },
            1700000000000,
        );
        let json = serde_json::to_string(&env).unwrap();
        let parsed: Envelope<ServerMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(env, parsed);
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn pcm_frame_roundtrip_and_errors() {
        let frame = PcmFrame::new(42, vec![1, 2, 3, 4, 5]);
        let encoded = frame.encode();
        assert_eq!(&encoded[0..2], b"XA");
        let decoded = PcmFrame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);

        assert!(matches!(
            PcmFrame::decode(&[0x58, 0x41]),
            Err(ProtocolError::FrameTooShort(2))
        ));
        assert!(matches!(
            PcmFrame::decode(&[0x00, 0x00, 1, 1, 0, 0, 0, 1]),
            Err(ProtocolError::InvalidMagic([0, 0]))
        ));
    }
}
