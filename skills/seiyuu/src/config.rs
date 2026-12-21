use std::collections::{HashMap, HashSet};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::router::normalize_trigger;

pub fn default_ota_url() -> String {
    "https://api.tenclass.net/xiaozhi/ota/".to_string()
}

pub fn default_websocket_url() -> String {
    "wss://api.tenclass.net/xiaozhi/v1/".to_string()
}

pub fn default_doubao_ws_url() -> String {
    "wss://openspeech.bytedance.com/api/v3/duplex/realtime/dialogue".to_string()
}

pub fn default_cascade_llm_base_url() -> String {
    "https://api.deepseek.com".to_string()
}

pub fn default_doubao_tts_url() -> String {
    "https://openspeech.bytedance.com/api/v3/tts/unidirectional".to_string()
}

pub fn default_openai_tts_url() -> String {
    "https://api.openai.com/v1/audio/speech".to_string()
}

pub fn default_cascade_tts_url(protocol: TtsProtocol) -> String {
    match protocol {
        TtsProtocol::Doubao => default_doubao_tts_url(),
        TtsProtocol::OpenAi => default_openai_tts_url(),
    }
}

pub fn default_doubao_tts_resource_id() -> String {
    "seed-tts-2.0".to_string()
}

pub fn default_openai_realtime_ws_url() -> String {
    "wss://api.openai.com/v1/realtime".to_string()
}

pub fn default_qwen_realtime_ws_url() -> String {
    "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string()
}

pub fn default_realtime_ws_url(protocol: RealtimeProtocol) -> String {
    match protocol {
        RealtimeProtocol::OpenAi => default_openai_realtime_ws_url(),
        RealtimeProtocol::Qwen => default_qwen_realtime_ws_url(),
    }
}

pub fn default_true() -> bool {
    true
}

pub fn default_timeout() -> u64 {
    30
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceConfig {
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub profiles: Vec<Profile>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            providers: ProvidersConfig::default(),
            profiles: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub xiaozhi: XiaozhiProviderConfig,
    #[serde(default)]
    pub doubao: DoubaoProviderConfig,
    #[serde(default, alias = "combo")]
    pub cascade: CascadeProviderConfig,
    #[serde(default = "default_openai_realtime_config")]
    pub openai_realtime: RealtimeProviderConfig,
    #[serde(default = "default_qwen_realtime_config")]
    pub qwen_realtime: RealtimeProviderConfig,
    /// Previous single-Provider layout (`providers.realtime`); migrated on load.
    #[serde(default, rename = "realtime", skip_serializing)]
    pub legacy_realtime: LegacyRealtimeProviderConfig,
}

fn default_openai_realtime_config() -> RealtimeProviderConfig {
    RealtimeProviderConfig {
        ws_url: default_openai_realtime_ws_url(),
        api_key: String::new(),
    }
}

fn default_qwen_realtime_config() -> RealtimeProviderConfig {
    RealtimeProviderConfig {
        ws_url: default_qwen_realtime_ws_url(),
        api_key: String::new(),
    }
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            xiaozhi: XiaozhiProviderConfig::default(),
            doubao: DoubaoProviderConfig::default(),
            cascade: CascadeProviderConfig::default(),
            openai_realtime: default_openai_realtime_config(),
            qwen_realtime: default_qwen_realtime_config(),
            legacy_realtime: LegacyRealtimeProviderConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XiaozhiProviderConfig {
    #[serde(default = "default_ota_url")]
    pub ota_url: String,
}

impl Default for XiaozhiProviderConfig {
    fn default() -> Self {
        Self {
            ota_url: default_ota_url(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DoubaoProviderConfig {
    #[serde(default = "default_doubao_ws_url")]
    pub ws_url: String,
    #[serde(default)]
    pub api_key: String,
}

impl Default for DoubaoProviderConfig {
    fn default() -> Self {
        Self {
            ws_url: default_doubao_ws_url(),
            api_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TtsProtocol {
    #[default]
    Doubao,
    OpenAi,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CascadeLlmConfig {
    #[serde(default = "default_cascade_llm_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
}

impl Default for CascadeLlmConfig {
    fn default() -> Self {
        Self {
            base_url: default_cascade_llm_base_url(),
            api_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CascadeTtsConfig {
    #[serde(default)]
    pub protocol: TtsProtocol,
    #[serde(default = "default_doubao_tts_url")]
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_doubao_tts_resource_id")]
    pub resource_id: String,
    #[serde(default)]
    pub model: String,
}

impl Default for CascadeTtsConfig {
    fn default() -> Self {
        Self {
            protocol: TtsProtocol::default(),
            url: default_doubao_tts_url(),
            api_key: String::new(),
            resource_id: default_doubao_tts_resource_id(),
            model: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CascadeProviderConfig {
    #[serde(default)]
    pub llm: CascadeLlmConfig,
    #[serde(default)]
    pub tts: CascadeTtsConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeProtocol {
    #[default]
    OpenAi,
    Qwen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RealtimeProviderConfig {
    #[serde(default)]
    pub ws_url: String,
    #[serde(default)]
    pub api_key: String,
}

impl Default for RealtimeProviderConfig {
    fn default() -> Self {
        Self {
            ws_url: default_openai_realtime_ws_url(),
            api_key: String::new(),
        }
    }
}

/// Legacy single-Realtime provider config, migrated to either
/// `openai_realtime` or `qwen_realtime` when the skill loads its config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyRealtimeProviderConfig {
    #[serde(default)]
    pub protocol: RealtimeProtocol,
    #[serde(default = "default_realtime_ws_url_default")]
    pub ws_url: String,
    #[serde(default)]
    pub api_key: String,
}

fn default_realtime_ws_url_default() -> String {
    default_realtime_ws_url(RealtimeProtocol::default())
}

impl Default for LegacyRealtimeProviderConfig {
    fn default() -> Self {
        Self {
            protocol: RealtimeProtocol::default(),
            ws_url: default_realtime_ws_url_default(),
            api_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DuplexMode {
    Full,
    #[default]
    Half,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Xiaozhi,
    Doubao,
    #[serde(alias = "combo")]
    Cascade,
    #[serde(rename = "openai_realtime")]
    OpenAiRealtime,
    #[serde(rename = "qwen_realtime")]
    QwenRealtime,
    /// Legacy single-Realtime provider kind; migrated on load.
    #[serde(rename = "realtime")]
    LegacyRealtime,
}

impl ProviderKind {
    pub fn supports_full_duplex(self) -> bool {
        matches!(
            self,
            Self::Doubao | Self::OpenAiRealtime | Self::QwenRealtime
        )
    }
}

impl Default for ProviderKind {
    fn default() -> Self {
        Self::Xiaozhi
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub provider: ProviderKind,
    #[serde(default)]
    pub duplex_mode: DuplexMode,
    #[serde(default = "default_true")]
    pub continuous: bool,
    #[serde(default = "default_timeout")]
    pub session_timeout_secs: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub voice: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub xiaozhi: Option<XiaozhiBinding>,
}

impl Profile {
    pub fn xiaozhi_binding(&self) -> Option<&XiaozhiBinding> {
        self.xiaozhi.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XiaozhiBinding {
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub identity_initialized: bool,
    #[serde(default)]
    pub activation_code: String,
    #[serde(default)]
    pub activation_challenge: String,
    #[serde(default)]
    pub binding_pending: bool,
    #[serde(default)]
    pub bound: bool,
    #[serde(default = "default_websocket_url")]
    pub websocket_url: String,
    #[serde(default)]
    pub access_token: String,
}

impl Default for XiaozhiBinding {
    fn default() -> Self {
        Self::new_identity()
    }
}

impl XiaozhiBinding {
    pub fn new_identity() -> Self {
        Self {
            device_id: generate_virtual_device_id(),
            client_id: Uuid::new_v4().to_string(),
            identity_initialized: true,
            activation_code: String::new(),
            activation_challenge: String::new(),
            binding_pending: false,
            bound: false,
            websocket_url: default_websocket_url(),
            access_token: String::new(),
        }
    }

    pub fn is_identity_valid(&self) -> bool {
        self.identity_initialized
            && is_mac_address(&self.device_id)
            && Uuid::parse_str(&self.client_id).is_ok()
    }

    /// Ensure the virtual device identity exists and is valid. Returns true when changed.
    pub fn ensure_identity(&mut self) -> bool {
        if self.is_identity_valid() {
            return false;
        }
        let fresh = Self::new_identity();
        *self = fresh;
        true
    }

    #[allow(dead_code)]
    pub fn clear_binding_state(&mut self) {
        self.websocket_url = default_websocket_url();
        self.access_token.clear();
        self.activation_code.clear();
        self.activation_challenge.clear();
        self.binding_pending = false;
        self.bound = false;
    }

    pub fn apply_ota_response(&mut self, value: &serde_json::Value) {
        let mut received_websocket = false;
        if let Some(ws) = value.get("websocket") {
            if let Some(url) = ws.get("url").and_then(|x| x.as_str()) {
                if !url.trim().is_empty() {
                    self.websocket_url = url.trim().to_string();
                }
            }
            if let Some(token) = ws.get("token").and_then(|x| x.as_str()) {
                self.access_token = token.trim().to_string();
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
            self.activation_code.clear();
            self.activation_challenge.clear();
            self.binding_pending = false;
            // OTA without an activation challenge means the identity is already bound.
            self.bound = received_websocket || !self.access_token.trim().is_empty();
        } else {
            self.activation_code = activation_code;
            self.activation_challenge = activation
                .and_then(|a| a.get("challenge"))
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            self.binding_pending = true;
            self.bound = false;
        }
    }

    pub fn public(&self) -> PublicXiaozhiBinding {
        PublicXiaozhiBinding {
            device_id: self.device_id.clone(),
            client_id: self.client_id.clone(),
            activation_code: self.activation_code.clone(),
            binding_pending: self.binding_pending,
            bound: self.bound,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicXiaozhiBinding {
    pub device_id: String,
    pub client_id: String,
    pub activation_code: String,
    pub binding_pending: bool,
    pub bound: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicConfig {
    pub providers: PublicProviders,
    pub profiles: Vec<PublicProfile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicProviders {
    pub xiaozhi: XiaozhiProviderConfig,
    pub doubao: PublicDoubaoProvider,
    pub cascade: PublicCascadeProvider,
    pub openai_realtime: PublicRealtimeProvider,
    pub qwen_realtime: PublicRealtimeProvider,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicDoubaoProvider {
    pub ws_url: String,
    pub has_api_key: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicCascadeLlm {
    pub base_url: String,
    pub has_api_key: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicCascadeTts {
    pub protocol: TtsProtocol,
    pub url: String,
    pub resource_id: String,
    pub model: String,
    pub has_api_key: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicCascadeProvider {
    pub llm: PublicCascadeLlm,
    pub tts: PublicCascadeTts,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicRealtimeProvider {
    pub ws_url: String,
    pub has_api_key: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicProfile {
    pub id: String,
    pub name: String,
    pub triggers: Vec<String>,
    pub provider: ProviderKind,
    pub duplex_mode: DuplexMode,
    pub continuous: bool,
    pub session_timeout_secs: u64,
    pub model: String,
    pub voice: String,
    pub instructions: String,
    pub xiaozhi: Option<PublicXiaozhiBinding>,
}

impl PublicConfig {
    pub fn from_config(cfg: &VoiceConfig) -> Self {
        Self {
            providers: PublicProviders {
                xiaozhi: cfg.providers.xiaozhi.clone(),
                doubao: PublicDoubaoProvider {
                    ws_url: cfg.providers.doubao.ws_url.clone(),
                    has_api_key: !cfg.providers.doubao.api_key.trim().is_empty(),
                },
                cascade: PublicCascadeProvider {
                    llm: PublicCascadeLlm {
                        base_url: cfg.providers.cascade.llm.base_url.clone(),
                        has_api_key: !cfg.providers.cascade.llm.api_key.trim().is_empty(),
                    },
                    tts: PublicCascadeTts {
                        protocol: cfg.providers.cascade.tts.protocol,
                        url: cfg.providers.cascade.tts.url.clone(),
                        resource_id: cfg.providers.cascade.tts.resource_id.clone(),
                        model: cfg.providers.cascade.tts.model.clone(),
                        has_api_key: !cfg.providers.cascade.tts.api_key.trim().is_empty(),
                    },
                },
                openai_realtime: PublicRealtimeProvider {
                    ws_url: cfg.providers.openai_realtime.ws_url.clone(),
                    has_api_key: !cfg.providers.openai_realtime.api_key.trim().is_empty(),
                },
                qwen_realtime: PublicRealtimeProvider {
                    ws_url: cfg.providers.qwen_realtime.ws_url.clone(),
                    has_api_key: !cfg.providers.qwen_realtime.api_key.trim().is_empty(),
                },
            },
            profiles: cfg
                .profiles
                .iter()
                .map(|profile| PublicProfile {
                    id: profile.id.clone(),
                    name: profile.name.clone(),
                    triggers: profile.triggers.clone(),
                    provider: profile.provider,
                    duplex_mode: if profile.provider.supports_full_duplex() {
                        profile.duplex_mode
                    } else {
                        DuplexMode::Half
                    },
                    continuous: profile.continuous,
                    session_timeout_secs: profile.session_timeout_secs,
                    model: profile.model.clone(),
                    voice: profile.voice.clone(),
                    instructions: profile.instructions.clone(),
                    xiaozhi: profile.xiaozhi.as_ref().map(XiaozhiBinding::public),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct VoiceConfigInput {
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub profiles: Vec<ProfileInput>,
}

#[derive(Debug, Deserialize)]
pub struct ProfileInput {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub provider: ProviderKind,
    #[serde(default)]
    pub duplex_mode: DuplexMode,
    #[serde(default = "default_true")]
    pub continuous: bool,
    #[serde(default = "default_timeout")]
    pub session_timeout_secs: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub voice: String,
    #[serde(default)]
    pub instructions: String,
}

pub fn generate_virtual_device_id() -> String {
    let mut bytes = [0u8; 6];
    bytes.copy_from_slice(&Uuid::new_v4().as_bytes()[..6]);
    // Locally administered, unicast MAC for this skill's virtual XiaoZhi identity.
    bytes[0] = (bytes[0] & 0xfc) | 0x02;
    bytes.map(|b| format!("{b:02x}")).join(":")
}

pub fn is_mac_address(value: &str) -> bool {
    let parts: Vec<_> = value.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && u8::from_str_radix(part, 16).is_ok())
}

fn generate_profile_id(used: &HashSet<String>) -> String {
    loop {
        let id = Uuid::new_v4().simple().to_string();
        let id = id[..8].to_string();
        if !used.contains(&id) {
            return id;
        }
    }
}

fn is_valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn validate_profile_triggers(profiles: &[Profile]) -> Result<()> {
    let mut seen: HashMap<String, (String, String)> = HashMap::new();
    for profile in profiles {
        if profile.name.trim().is_empty() {
            bail!("请输入角色名称");
        }
        if profile.triggers.is_empty() {
            bail!("角色「{}」至少需要一个触发词", profile.name);
        }
        let mut own = HashSet::new();
        for raw in &profile.triggers {
            let trigger = raw.trim();
            let normalized = normalize_trigger(trigger);
            if normalized.is_empty() {
                bail!("角色「{}」的触发词不能只包含标点或空格", profile.name);
            }
            if !own.insert(normalized.clone()) {
                bail!("角色「{}」存在重复触发词「{}」", profile.name, trigger);
            }
            if let Some((other_id, other_name)) = seen.get(&normalized) {
                if other_id != &profile.id {
                    bail!(
                        "触发词「{}」同时属于角色「{}」和「{}」，请修改避免冲突",
                        trigger,
                        other_name,
                        profile.name
                    );
                }
            } else {
                seen.insert(normalized, (profile.id.clone(), profile.name.clone()));
            }
        }
    }
    Ok(())
}

pub fn merge_provider_config(
    input: ProvidersConfig,
    existing: &ProvidersConfig,
) -> ProvidersConfig {
    let mut providers = input;
    providers.xiaozhi.ota_url = providers.xiaozhi.ota_url.trim().to_string();
    if providers.xiaozhi.ota_url.is_empty() {
        providers.xiaozhi.ota_url = default_ota_url();
    }

    providers.doubao.ws_url = providers.doubao.ws_url.trim().to_string();
    if providers.doubao.ws_url.is_empty() {
        providers.doubao.ws_url = default_doubao_ws_url();
    }
    let doubao_key = providers.doubao.api_key.trim().to_string();
    providers.doubao.api_key = if doubao_key.is_empty() {
        existing.doubao.api_key.clone()
    } else {
        doubao_key
    };

    providers.cascade.llm.base_url = providers.cascade.llm.base_url.trim().to_string();
    if providers.cascade.llm.base_url.is_empty() {
        providers.cascade.llm.base_url = default_cascade_llm_base_url();
    }
    let cascade_llm_key = providers.cascade.llm.api_key.trim().to_string();
    providers.cascade.llm.api_key = if cascade_llm_key.is_empty() {
        existing.cascade.llm.api_key.clone()
    } else {
        cascade_llm_key
    };
    providers.cascade.tts.url = providers.cascade.tts.url.trim().to_string();
    if providers.cascade.tts.url.is_empty() {
        providers.cascade.tts.url = default_cascade_tts_url(providers.cascade.tts.protocol);
    }
    providers.cascade.tts.resource_id = providers.cascade.tts.resource_id.trim().to_string();
    if providers.cascade.tts.resource_id.is_empty() {
        providers.cascade.tts.resource_id = default_doubao_tts_resource_id();
    }
    providers.cascade.tts.model = providers.cascade.tts.model.trim().to_string();
    let cascade_tts_key = providers.cascade.tts.api_key.trim().to_string();
    providers.cascade.tts.api_key = if cascade_tts_key.is_empty() {
        existing.cascade.tts.api_key.clone()
    } else {
        cascade_tts_key
    };

    providers.openai_realtime.ws_url = providers.openai_realtime.ws_url.trim().to_string();
    if providers.openai_realtime.ws_url.is_empty() {
        providers.openai_realtime.ws_url = default_openai_realtime_ws_url();
    }
    let openai_key = providers.openai_realtime.api_key.trim().to_string();
    providers.openai_realtime.api_key = if openai_key.is_empty() {
        existing.openai_realtime.api_key.clone()
    } else {
        openai_key
    };

    providers.qwen_realtime.ws_url = providers.qwen_realtime.ws_url.trim().to_string();
    if providers.qwen_realtime.ws_url.is_empty() {
        providers.qwen_realtime.ws_url = default_qwen_realtime_ws_url();
    }
    let qwen_key = providers.qwen_realtime.api_key.trim().to_string();
    providers.qwen_realtime.api_key = if qwen_key.is_empty() {
        existing.qwen_realtime.api_key.clone()
    } else {
        qwen_key
    };
    providers
}

fn repair_providers(providers: &mut ProvidersConfig) -> bool {
    let mut dirty = false;
    let merged = merge_provider_config(providers.clone(), providers);
    if merged != *providers {
        *providers = merged;
        dirty = true;
    }
    dirty
}

/// Build a validated stored config from panel input, preserving existing bindings by profile id.
pub fn build_config(input: VoiceConfigInput, existing: &VoiceConfig) -> Result<VoiceConfig> {
    let providers = merge_provider_config(input.providers, &existing.providers);

    let existing_by_id: HashMap<&str, &Profile> = existing
        .profiles
        .iter()
        .map(|profile| (profile.id.as_str(), profile))
        .collect();
    let mut used_ids: HashSet<String> = existing_by_id.keys().map(|id| id.to_string()).collect();
    let mut seen_input_ids: HashSet<String> = HashSet::new();
    let mut profiles = Vec::with_capacity(input.profiles.len());

    for item in input.profiles {
        let name = item.name.trim().to_string();
        if name.is_empty() {
            bail!("请输入角色名称");
        }
        let id = item.id.trim().to_string();
        let id = if id.is_empty() {
            let generated = generate_profile_id(&used_ids);
            used_ids.insert(generated.clone());
            generated
        } else {
            if !is_valid_profile_id(&id) {
                bail!("角色 ID 只能包含字母、数字、短横线和下划线");
            }
            if !seen_input_ids.insert(id.clone()) {
                bail!("存在重复的角色 ID：{id}");
            }
            used_ids.insert(id.clone());
            id
        };

        let mut triggers = Vec::new();
        for trigger in item.triggers {
            let trigger = trigger.trim().to_string();
            if !trigger.is_empty() && !triggers.iter().any(|t| t == &trigger) {
                triggers.push(trigger);
            }
        }
        if triggers.is_empty() {
            triggers.push(format!("我找{name}"));
        }

        let model = item.model.trim().to_string();
        let voice = item.voice.trim().to_string();
        let instructions = item.instructions.trim().to_string();
        let xiaozhi = match item.provider {
            ProviderKind::Xiaozhi => {
                let mut binding = existing_by_id
                    .get(id.as_str())
                    .and_then(|profile| profile.xiaozhi.clone())
                    .unwrap_or_else(XiaozhiBinding::new_identity);
                binding.ensure_identity();
                Some(binding)
            }
            ProviderKind::Doubao => {
                if voice.is_empty() {
                    bail!("角色「{name}」需要填写豆包音色");
                }
                None
            }
            ProviderKind::Cascade => {
                if model.is_empty() {
                    bail!("角色「{name}」需要填写 LLM 模型");
                }
                if voice.is_empty() {
                    bail!("角色「{name}」需要填写 TTS 音色");
                }
                None
            }
            ProviderKind::OpenAiRealtime | ProviderKind::QwenRealtime => {
                if model.is_empty() {
                    bail!("角色「{name}」需要填写模型名称");
                }
                if voice.is_empty() {
                    bail!("角色「{name}」需要填写音色");
                }
                None
            }
            ProviderKind::LegacyRealtime => {
                bail!("旧版 Realtime 角色请切换为 OpenAI Realtime 或通义千问 Realtime")
            }
        };

        let duplex_mode = if item.provider.supports_full_duplex() {
            item.duplex_mode
        } else {
            DuplexMode::Half
        };

        profiles.push(Profile {
            id,
            name,
            triggers,
            provider: item.provider,
            duplex_mode,
            continuous: item.continuous,
            session_timeout_secs: item.session_timeout_secs.clamp(5, 180),
            model,
            voice,
            instructions,
            xiaozhi,
        });
    }

    validate_profile_triggers(&profiles)?;
    Ok(VoiceConfig {
        providers,
        profiles,
    })
}

fn migrate_legacy_realtime(cfg: &mut VoiceConfig) -> bool {
    let legacy = cfg.providers.legacy_realtime.clone();
    let has_legacy_profiles = cfg
        .profiles
        .iter()
        .any(|profile| profile.provider == ProviderKind::LegacyRealtime);
    let openai_default = default_openai_realtime_ws_url();
    let has_legacy_data = has_legacy_profiles
        || !legacy.api_key.trim().is_empty()
        || legacy.ws_url.trim() != openai_default
        || legacy.protocol == RealtimeProtocol::Qwen;
    if !has_legacy_data {
        return false;
    }
    let is_qwen = legacy.protocol == RealtimeProtocol::Qwen;
    let (target_config, target_kind) = if is_qwen {
        (&mut cfg.providers.qwen_realtime, ProviderKind::QwenRealtime)
    } else {
        (
            &mut cfg.providers.openai_realtime,
            ProviderKind::OpenAiRealtime,
        )
    };
    let legacy_ws = legacy.ws_url.trim();
    let legacy_default = default_realtime_ws_url(legacy.protocol);
    let openai_default = default_openai_realtime_ws_url();
    let qwen_default = default_qwen_realtime_ws_url();
    let target_ws = target_config.ws_url.trim();
    let target_is_default =
        target_ws.is_empty() || target_ws == openai_default || target_ws == qwen_default;
    let legacy_is_custom =
        !legacy_ws.is_empty() && legacy_ws != openai_default && legacy_ws != qwen_default;
    if target_is_default {
        if legacy_is_custom {
            target_config.ws_url = legacy_ws.to_string();
        } else {
            target_config.ws_url = legacy_default;
        }
    }
    if target_config.api_key.trim().is_empty() && !legacy.api_key.trim().is_empty() {
        target_config.api_key = legacy.api_key.trim().to_string();
    }
    for profile in &mut cfg.profiles {
        if profile.provider == ProviderKind::LegacyRealtime {
            profile.provider = target_kind;
        }
    }
    cfg.providers.legacy_realtime = LegacyRealtimeProviderConfig::default();
    true
}

/// Validate and repair config loaded from disk. Returns true when it must be saved.
pub fn prepare_loaded_config(cfg: &mut VoiceConfig) -> Result<bool> {
    let mut dirty = migrate_legacy_realtime(cfg);
    if repair_providers(&mut cfg.providers) {
        dirty = true;
    }
    let mut used_ids: HashSet<String> = cfg
        .profiles
        .iter()
        .filter(|p| !p.id.trim().is_empty())
        .map(|p| p.id.clone())
        .collect();
    for profile in &mut cfg.profiles {
        let trimmed_name = profile.name.trim().to_string();
        if trimmed_name != profile.name {
            profile.name = trimmed_name;
            dirty = true;
        }
        let trimmed_id = profile.id.trim().to_string();
        if trimmed_id != profile.id {
            profile.id = trimmed_id;
            dirty = true;
        }
        if profile.id.is_empty() || !is_valid_profile_id(&profile.id) {
            loop {
                let generated = generate_profile_id(&used_ids);
                if !used_ids.contains(&generated) {
                    used_ids.insert(generated.clone());
                    profile.id = generated;
                    dirty = true;
                    break;
                }
            }
        }
        let clamped = profile.session_timeout_secs.clamp(5, 180);
        if clamped != profile.session_timeout_secs {
            profile.session_timeout_secs = clamped;
            dirty = true;
        }
        let mut seen_triggers = HashSet::new();
        let cleaned_triggers: Vec<String> = profile
            .triggers
            .iter()
            .map(|trigger| trigger.trim().to_string())
            .filter(|trigger| {
                !trigger.is_empty()
                    && !normalize_trigger(trigger).is_empty()
                    && seen_triggers.insert(normalize_trigger(trigger))
            })
            .collect();
        if cleaned_triggers != profile.triggers {
            profile.triggers = cleaned_triggers;
            dirty = true;
        }
        if profile.triggers.is_empty() {
            profile.triggers.push(format!("我找{}", profile.name));
            dirty = true;
        }
        match profile.provider {
            ProviderKind::Xiaozhi => {
                let binding = profile
                    .xiaozhi
                    .get_or_insert_with(XiaozhiBinding::new_identity);
                if binding.ensure_identity() {
                    dirty = true;
                }
            }
            ProviderKind::Doubao
            | ProviderKind::Cascade
            | ProviderKind::OpenAiRealtime
            | ProviderKind::QwenRealtime
            | ProviderKind::LegacyRealtime => {
                if profile.xiaozhi.is_some() {
                    profile.xiaozhi = None;
                    dirty = true;
                }
            }
        }
        if !profile.provider.supports_full_duplex() && profile.duplex_mode != DuplexMode::Half {
            profile.duplex_mode = DuplexMode::Half;
            dirty = true;
        }
    }
    validate_profile_triggers(&cfg.profiles)?;
    Ok(dirty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_protocol_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&RealtimeProtocol::OpenAi).unwrap(),
            "\"open_ai\""
        );
        assert_eq!(
            serde_json::to_string(&RealtimeProtocol::Qwen).unwrap(),
            "\"qwen\""
        );
    }

    #[test]
    fn tts_protocol_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&TtsProtocol::Doubao).unwrap(),
            "\"doubao\""
        );
        assert_eq!(
            serde_json::to_string(&TtsProtocol::OpenAi).unwrap(),
            "\"open_ai\""
        );
    }

    #[test]
    fn ignores_old_doubao_two_step_config_fields() {
        let cfg: VoiceConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "doubao": {
                    "chat_base_url": "https://ark.example/v1",
                    "chat_api_key": "old-chat",
                    "tts_url": "https://tts.example",
                    "tts_resource_id": "old-resource",
                    "tts_api_key": "old-tts"
                }
            },
            "profiles": []
        }))
        .unwrap();
        assert_eq!(cfg.providers.doubao.ws_url, default_doubao_ws_url());
        assert!(cfg.providers.doubao.api_key.is_empty());
        assert_eq!(
            cfg.providers.cascade.llm.base_url,
            default_cascade_llm_base_url()
        );
        assert_eq!(cfg.providers.cascade.tts.protocol, TtsProtocol::Doubao);
        assert!(cfg.providers.cascade.tts.api_key.is_empty());
    }

    #[test]
    fn accepts_mac_formatted_virtual_device_ids() {
        assert!(is_mac_address("02:ab:cd:ef:01:23"));
        assert!(!is_mac_address("02-ab-cd-ef-01-23"));
        assert!(!is_mac_address("not-a-device"));
    }

    #[test]
    fn generated_identity_is_valid_and_unique() {
        let a = XiaozhiBinding::new_identity();
        let b = XiaozhiBinding::new_identity();
        assert!(a.is_identity_valid());
        assert!(b.is_identity_valid());
        assert_ne!(a.device_id, b.device_id);
        assert_ne!(a.client_id, b.client_id);
        assert_ne!(a.device_id, "00:00:00:00:00:00");
    }

    #[test]
    fn ota_activation_response_clears_bound_state() {
        let mut binding = XiaozhiBinding::new_identity();
        binding.bound = true;
        binding.access_token = "old-token".to_string();
        binding.apply_ota_response(&serde_json::json!({
            "activation": {"code": "123456", "challenge": "abc"}
        }));
        assert!(binding.binding_pending);
        assert!(!binding.bound);
        assert_eq!(binding.activation_code, "123456");
        assert_eq!(binding.activation_challenge, "abc");
    }

    #[test]
    fn ota_bound_response_persists_websocket_credentials() {
        let mut binding = XiaozhiBinding::new_identity();
        binding.apply_ota_response(&serde_json::json!({
            "websocket": {"url": "wss://example.test/v1/", "token": "tok-1"}
        }));
        assert!(binding.bound);
        assert!(!binding.binding_pending);
        assert!(binding.activation_code.is_empty());
        assert_eq!(binding.websocket_url, "wss://example.test/v1/");
        assert_eq!(binding.access_token, "tok-1");

        // A subsequent response without websocket details keeps persisted credentials.
        binding.apply_ota_response(&serde_json::json!({"websocket": {}}));
        assert!(binding.bound);
        assert_eq!(binding.websocket_url, "wss://example.test/v1/");
        assert_eq!(binding.access_token, "tok-1");
    }

    #[test]
    fn clearing_binding_state_keeps_identity_but_drops_credentials() {
        let mut binding = XiaozhiBinding::new_identity();
        let device_id = binding.device_id.clone();
        let client_id = binding.client_id.clone();
        binding.websocket_url = "wss://example.test/v1/".to_string();
        binding.access_token = "tok-1".to_string();
        binding.activation_code = "123456".to_string();
        binding.activation_challenge = "abc".to_string();
        binding.binding_pending = true;
        binding.bound = true;
        binding.clear_binding_state();
        assert_eq!(binding.websocket_url, default_websocket_url());
        assert!(binding.access_token.is_empty());
        assert!(binding.activation_code.is_empty());
        assert!(binding.activation_challenge.is_empty());
        assert!(!binding.binding_pending);
        assert!(!binding.bound);
        assert_eq!(binding.device_id, device_id);
        assert_eq!(binding.client_id, client_id);
    }

    #[test]
    fn build_config_generates_ids_and_per_profile_identities() {
        let input = VoiceConfigInput {
            providers: ProvidersConfig::default(),
            profiles: vec![
                ProfileInput {
                    id: String::new(),
                    name: "小智".to_string(),
                    triggers: vec!["我找小智".to_string()],
                    provider: ProviderKind::Xiaozhi,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: String::new(),
                    voice: String::new(),
                    instructions: String::new(),
                },
                ProfileInput {
                    id: String::new(),
                    name: "猴哥".to_string(),
                    triggers: vec!["我找猴哥".to_string()],
                    provider: ProviderKind::Xiaozhi,
                    duplex_mode: DuplexMode::Full,
                    continuous: false,
                    session_timeout_secs: 500,
                    model: String::new(),
                    voice: String::new(),
                    instructions: String::new(),
                },
            ],
        };
        let cfg = build_config(input, &VoiceConfig::default()).unwrap();
        assert_eq!(cfg.profiles.len(), 2);
        assert_ne!(cfg.profiles[0].id, cfg.profiles[1].id);
        assert_eq!(cfg.profiles[1].session_timeout_secs, 180);
        let a = cfg.profiles[0].xiaozhi.as_ref().unwrap();
        let b = cfg.profiles[1].xiaozhi.as_ref().unwrap();
        assert_ne!(a.device_id, b.device_id);
        assert_ne!(a.client_id, b.client_id);
    }

    #[test]
    fn build_config_preserves_existing_binding_and_rejects_duplicate_triggers() {
        let existing = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: String::new(),
                    name: "猴哥".to_string(),
                    triggers: vec!["我找猴哥".to_string()],
                    provider: ProviderKind::Xiaozhi,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: String::new(),
                    voice: String::new(),
                    instructions: String::new(),
                }],
            },
            &VoiceConfig::default(),
        )
        .unwrap();
        let mut existing = existing;
        let id = existing.profiles[0].id.clone();
        let binding = existing.profiles[0].xiaozhi.as_mut().unwrap();
        binding.bound = true;
        binding.access_token = "secret-token".to_string();
        let device_id = binding.device_id.clone();

        let duplicate = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![
                    ProfileInput {
                        id,
                        name: "猴哥".to_string(),
                        triggers: vec!["我找猴哥".to_string()],
                        provider: ProviderKind::Xiaozhi,
                        duplex_mode: DuplexMode::Full,
                        continuous: true,
                        session_timeout_secs: 30,
                        model: String::new(),
                        voice: String::new(),
                        instructions: String::new(),
                    },
                    ProfileInput {
                        id: String::new(),
                        name: "赵云".to_string(),
                        triggers: vec!["我找 猴哥".to_string()],
                        provider: ProviderKind::Xiaozhi,
                        duplex_mode: DuplexMode::Full,
                        continuous: true,
                        session_timeout_secs: 30,
                        model: String::new(),
                        voice: String::new(),
                        instructions: String::new(),
                    },
                ],
            },
            &existing,
        );
        assert!(duplicate.is_err());

        let updated = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: existing.profiles[0].id.clone(),
                    name: "大圣".to_string(),
                    triggers: vec!["我找大圣".to_string()],
                    provider: ProviderKind::Xiaozhi,
                    duplex_mode: DuplexMode::Full,
                    continuous: false,
                    session_timeout_secs: 45,
                    model: String::new(),
                    voice: String::new(),
                    instructions: String::new(),
                }],
            },
            &existing,
        )
        .unwrap();
        let binding = updated.profiles[0].xiaozhi.as_ref().unwrap();
        assert!(binding.bound);
        assert_eq!(binding.access_token, "secret-token");
        assert_eq!(binding.device_id, device_id);
        assert_eq!(updated.profiles[0].name, "大圣");
    }

    #[test]
    fn provider_secrets_are_preserved_on_save_and_hidden_from_public_config() {
        let mut existing = VoiceConfig::default();
        existing.providers.doubao.api_key = "doubao-secret".to_string();
        existing.providers.cascade.llm.api_key = "llm-secret".to_string();
        existing.providers.cascade.tts.api_key = "tts-secret".to_string();
        existing.providers.openai_realtime.api_key = "openai-secret".to_string();
        existing.providers.qwen_realtime.api_key = "qwen-secret".to_string();

        let input = VoiceConfigInput {
            providers: ProvidersConfig {
                xiaozhi: XiaozhiProviderConfig::default(),
                doubao: DoubaoProviderConfig {
                    ws_url: " wss://example.test/realtime ".to_string(),
                    api_key: String::new(),
                },
                cascade: CascadeProviderConfig {
                    llm: CascadeLlmConfig {
                        base_url: " https://example.test/v1/ ".to_string(),
                        api_key: String::new(),
                    },
                    tts: CascadeTtsConfig {
                        protocol: TtsProtocol::OpenAi,
                        url: " https://example.test/audio/speech ".to_string(),
                        api_key: String::new(),
                        resource_id: String::new(),
                        model: " tts-model ".to_string(),
                    },
                },
                openai_realtime: RealtimeProviderConfig {
                    ws_url: " ".to_string(),
                    api_key: String::new(),
                },
                qwen_realtime: RealtimeProviderConfig {
                    ws_url: " ".to_string(),
                    api_key: String::new(),
                },
                legacy_realtime: LegacyRealtimeProviderConfig::default(),
            },
            profiles: vec![
                ProfileInput {
                    id: "zhaoyun".to_string(),
                    name: "赵云".to_string(),
                    triggers: vec!["我找赵云".to_string()],
                    provider: ProviderKind::Doubao,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: " ignored ".to_string(),
                    voice: " zh_female_vv ".to_string(),
                    instructions: " 你是赵云 ".to_string(),
                },
                ProfileInput {
                    id: "cascade".to_string(),
                    name: "组合".to_string(),
                    triggers: vec!["我找组合".to_string()],
                    provider: ProviderKind::Cascade,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: " gpt-test ".to_string(),
                    voice: " alloy ".to_string(),
                    instructions: String::new(),
                },
                ProfileInput {
                    id: "qwen".to_string(),
                    name: "千问".to_string(),
                    triggers: vec!["我找千问".to_string()],
                    provider: ProviderKind::QwenRealtime,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: "qwen-audio-3.1-realtime-plus".to_string(),
                    voice: "longanqian_v3.1".to_string(),
                    instructions: String::new(),
                },
            ],
        };
        let cfg = build_config(input, &existing).unwrap();
        assert_eq!(cfg.providers.doubao.api_key, "doubao-secret");
        assert_eq!(cfg.providers.cascade.llm.api_key, "llm-secret");
        assert_eq!(cfg.providers.cascade.tts.api_key, "tts-secret");
        assert_eq!(cfg.providers.openai_realtime.api_key, "openai-secret");
        assert_eq!(cfg.providers.qwen_realtime.api_key, "qwen-secret");
        assert_eq!(cfg.providers.doubao.ws_url, "wss://example.test/realtime");
        assert_eq!(cfg.providers.cascade.llm.base_url, "https://example.test/v1/");
        assert_eq!(
            cfg.providers.cascade.tts.url,
            "https://example.test/audio/speech"
        );
        assert_eq!(
            cfg.providers.cascade.tts.resource_id,
            default_doubao_tts_resource_id()
        );
        assert_eq!(cfg.providers.cascade.tts.model, "tts-model");
        assert_eq!(
            cfg.providers.openai_realtime.ws_url,
            default_openai_realtime_ws_url()
        );
        assert_eq!(
            cfg.providers.qwen_realtime.ws_url,
            default_qwen_realtime_ws_url()
        );
        assert!(cfg.profiles[0].xiaozhi.is_none());
        assert_eq!(cfg.profiles[0].voice, "zh_female_vv");
        assert_eq!(cfg.profiles[0].instructions, "你是赵云");
        assert!(cfg.profiles[1].xiaozhi.is_none());
        assert_eq!(cfg.profiles[1].model, "gpt-test");
        assert_eq!(cfg.profiles[1].voice, "alloy");
        assert!(cfg.profiles[2].xiaozhi.is_none());

        let json = serde_json::to_string(&PublicConfig::from_config(&cfg)).unwrap();
        assert!(!json.contains("doubao-secret"));
        assert!(!json.contains("llm-secret"));
        assert!(!json.contains("tts-secret"));
        assert!(!json.contains("openai-secret"));
        assert!(!json.contains("qwen-secret"));
        assert!(json.contains("\"has_api_key\":true"));
        assert!(json.contains("\"openai_realtime\""));
        assert!(json.contains("\"qwen_realtime\""));
    }

    #[test]
    fn migrates_legacy_realtime_provider_and_profiles() {
        let mut cfg: VoiceConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "realtime": {
                    "protocol": "qwen",
                    "ws_url": "wss://example.test/realtime",
                    "api_key": "legacy-key"
                }
            },
            "profiles": [{
                "id": "liubei",
                "name": "刘备",
                "triggers": ["我找刘备"],
                "provider": "realtime",
                "continuous": true,
                "session_timeout_secs": 30,
                "model": "qwen-audio-3.1-realtime-plus",
                "voice": "longanqian_v3.1",
                "instructions": "你是刘备",
                "xiaozhi": null
            }]
        }))
        .unwrap();
        assert!(prepare_loaded_config(&mut cfg).unwrap());
        assert_eq!(cfg.profiles[0].provider, ProviderKind::QwenRealtime);
        assert_eq!(cfg.providers.qwen_realtime.api_key, "legacy-key");
        assert_eq!(
            cfg.providers.qwen_realtime.ws_url,
            "wss://example.test/realtime"
        );
        assert!(cfg.providers.openai_realtime.api_key.is_empty());
        assert_eq!(
            cfg.providers.legacy_realtime,
            LegacyRealtimeProviderConfig::default()
        );
        assert!(!prepare_loaded_config(&mut cfg).unwrap());
    }

    #[test]
    fn qwen_realtime_missing_ws_url_uses_qwen_default() {
        let cfg: VoiceConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "qwen_realtime": {"api_key": "qwen-key"}
            },
            "profiles": []
        }))
        .unwrap();
        let mut cfg = cfg;
        assert!(prepare_loaded_config(&mut cfg).unwrap());
        assert_eq!(
            cfg.providers.qwen_realtime.ws_url,
            default_qwen_realtime_ws_url()
        );
        assert!(
            cfg.providers.openai_realtime.ws_url.is_empty()
                || cfg.providers.openai_realtime.ws_url == default_openai_realtime_ws_url()
        );
    }

    #[test]
    fn migrates_legacy_qwen_default_url() {
        let mut cfg: VoiceConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "realtime": {
                    "protocol": "qwen",
                    "ws_url": "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
                    "api_key": "legacy-key"
                }
            },
            "profiles": [{
                "id": "liubei",
                "name": "刘备",
                "triggers": ["我找刘备"],
                "provider": "realtime",
                "model": "qwen-audio-3.1-realtime-plus",
                "voice": "longanqian_v3.1"
            }]
        }))
        .unwrap();
        assert!(prepare_loaded_config(&mut cfg).unwrap());
        assert_eq!(
            cfg.providers.qwen_realtime.ws_url,
            default_qwen_realtime_ws_url()
        );
        assert_eq!(cfg.profiles[0].provider, ProviderKind::QwenRealtime);
    }

    #[test]
    fn migrates_legacy_qwen_with_openai_default_ws_url() {
        let mut cfg: VoiceConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "realtime": {
                    "protocol": "qwen",
                    "ws_url": "wss://api.openai.com/v1/realtime",
                    "api_key": "legacy-key"
                }
            },
            "profiles": [{
                "id": "liubei",
                "name": "刘备",
                "triggers": ["我找刘备"],
                "provider": "realtime",
                "model": "qwen-audio-3.1-realtime-plus",
                "voice": "longanqian_v3.1"
            }]
        }))
        .unwrap();
        assert!(prepare_loaded_config(&mut cfg).unwrap());
        assert_eq!(
            cfg.providers.qwen_realtime.ws_url,
            default_qwen_realtime_ws_url()
        );
    }

    #[test]
    fn duplicate_role_names_reject_same_trigger_by_profile_id() {
        let result = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![
                    ProfileInput {
                        id: "a".to_string(),
                        name: "同名".to_string(),
                        triggers: vec!["我找同名".to_string()],
                        provider: ProviderKind::Doubao,
                        duplex_mode: DuplexMode::Full,
                        continuous: true,
                        session_timeout_secs: 30,
                        model: String::new(),
                        voice: "zh_female_vv_uranus_bigtts".to_string(),
                        instructions: String::new(),
                    },
                    ProfileInput {
                        id: "b".to_string(),
                        name: "同名".to_string(),
                        triggers: vec!["我找同名".to_string()],
                        provider: ProviderKind::Doubao,
                        duplex_mode: DuplexMode::Full,
                        continuous: true,
                        session_timeout_secs: 30,
                        model: String::new(),
                        voice: "zh_female_vv_uranus_bigtts".to_string(),
                        instructions: String::new(),
                    },
                ],
            },
            &VoiceConfig::default(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn empty_triggers_default_to_wo_zhao_plus_role_name() {
        let cfg = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: "liubei".to_string(),
                    name: "刘备".to_string(),
                    triggers: vec!["  ".to_string()],
                    provider: ProviderKind::QwenRealtime,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: "qwen-audio-3.1-realtime-plus".to_string(),
                    voice: "longanqian_v3.1".to_string(),
                    instructions: String::new(),
                }],
            },
            &VoiceConfig::default(),
        )
        .unwrap();
        assert_eq!(cfg.profiles[0].triggers, vec!["我找刘备".to_string()]);
    }

    #[test]
    fn non_xiaozhi_profiles_require_model_and_voice() {
        let missing_model = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: "a".to_string(),
                    name: "组合".to_string(),
                    triggers: vec!["我找组合".to_string()],
                    provider: ProviderKind::Cascade,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: String::new(),
                    voice: "alloy".to_string(),
                    instructions: String::new(),
                }],
            },
            &VoiceConfig::default(),
        );
        assert!(missing_model.is_err());

        let missing_voice = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: "b".to_string(),
                    name: "千问".to_string(),
                    triggers: vec!["我找千问".to_string()],
                    provider: ProviderKind::QwenRealtime,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: "qwen-audio-3.1-realtime-plus".to_string(),
                    voice: String::new(),
                    instructions: String::new(),
                }],
            },
            &VoiceConfig::default(),
        );
        assert!(missing_voice.is_err());

        let doubao_with_voice = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: "c".to_string(),
                    name: "豆包".to_string(),
                    triggers: vec!["我找豆包".to_string()],
                    provider: ProviderKind::Doubao,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: String::new(),
                    voice: "zh_female_vv".to_string(),
                    instructions: String::new(),
                }],
            },
            &VoiceConfig::default(),
        );
        assert!(doubao_with_voice.is_ok());
    }

    #[test]
    fn public_config_hides_private_binding_fields() {
        let mut cfg = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![ProfileInput {
                    id: "monkey".to_string(),
                    name: "猴哥".to_string(),
                    triggers: vec!["我找猴哥".to_string()],
                    provider: ProviderKind::Xiaozhi,
                    duplex_mode: DuplexMode::Full,
                    continuous: true,
                    session_timeout_secs: 30,
                    model: String::new(),
                    voice: String::new(),
                    instructions: String::new(),
                }],
            },
            &VoiceConfig::default(),
        )
        .unwrap();
        let binding = cfg.profiles[0].xiaozhi.as_mut().unwrap();
        binding.access_token = "secret-token".to_string();
        binding.activation_challenge = "secret-challenge".to_string();
        binding.websocket_url = "wss://secret.example/v1/".to_string();
        let json = serde_json::to_string(&PublicConfig::from_config(&cfg)).unwrap();
        assert!(!json.contains("secret-token"));
        assert!(!json.contains("secret-challenge"));
        assert!(!json.contains("secret.example"));
        assert!(json.contains("我找猴哥"));
    }

    #[test]
    fn duplex_mode_defaults_to_half_and_normalizes_turn_based_providers() {
        assert_eq!(
            serde_json::to_string(&DuplexMode::Full).unwrap(),
            "\"full\""
        );
        assert_eq!(
            serde_json::to_string(&DuplexMode::Half).unwrap(),
            "\"half\""
        );

        let mut loaded: VoiceConfig = serde_json::from_value(serde_json::json!({
            "profiles": [
                {
                    "id": "db1",
                    "name": "豆包",
                    "triggers": ["我找豆包"],
                    "provider": "doubao",
                    "voice": "zh_female_vv_uranus_bigtts"
                },
                {
                    "id": "xz1",
                    "name": "小智",
                    "triggers": ["我找小智"],
                    "provider": "xiaozhi",
                    "duplex_mode": "full"
                }
            ]
        }))
        .unwrap();
        assert_eq!(loaded.profiles[0].duplex_mode, DuplexMode::Half);
        assert!(prepare_loaded_config(&mut loaded).unwrap());
        assert_eq!(loaded.profiles[0].duplex_mode, DuplexMode::Half);
        assert_eq!(loaded.profiles[1].duplex_mode, DuplexMode::Half);

        let built = build_config(
            VoiceConfigInput {
                providers: ProvidersConfig::default(),
                profiles: vec![
                    ProfileInput {
                        id: "db1".to_string(),
                        name: "豆包".to_string(),
                        triggers: vec!["我找豆包".to_string()],
                        provider: ProviderKind::Doubao,
                        duplex_mode: DuplexMode::Full,
                        continuous: true,
                        session_timeout_secs: 30,
                        model: String::new(),
                        voice: "zh_female_vv_uranus_bigtts".to_string(),
                        instructions: String::new(),
                    },
                    ProfileInput {
                        id: "cb1".to_string(),
                        name: "级联".to_string(),
                        triggers: vec!["我找级联".to_string()],
                        provider: ProviderKind::Cascade,
                        duplex_mode: DuplexMode::Full,
                        continuous: true,
                        session_timeout_secs: 30,
                        model: "deepseek-chat".to_string(),
                        voice: "zh_female_vv_uranus_bigtts".to_string(),
                        instructions: String::new(),
                    },
                ],
            },
            &VoiceConfig::default(),
        )
        .unwrap();
        assert_eq!(built.profiles[0].duplex_mode, DuplexMode::Full);
        assert_eq!(built.profiles[1].duplex_mode, DuplexMode::Half);
        let public = PublicConfig::from_config(&built);
        assert_eq!(public.profiles[0].duplex_mode, DuplexMode::Full);
        assert_eq!(public.profiles[1].duplex_mode, DuplexMode::Half);
    }

    #[test]
    fn accepts_legacy_combo_config_alias() {
        let cfg: VoiceConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "combo": {
                    "llm": {"base_url": "http://127.0.0.1:8000/v1", "api_key": "k1"},
                    "tts": {"protocol": "open_ai", "url": "http://127.0.0.1:8000/v1"}
                }
            },
            "profiles": [{
                "id": "c1",
                "name": "级联",
                "triggers": ["我找级联"],
                "provider": "combo",
                "model": "qwen",
                "voice": "alloy"
            }]
        }))
        .unwrap();
        assert_eq!(cfg.providers.cascade.llm.base_url, "http://127.0.0.1:8000/v1");
        assert_eq!(cfg.providers.cascade.tts.protocol, TtsProtocol::OpenAi);
        assert_eq!(cfg.profiles[0].provider, ProviderKind::Cascade);
    }
}
