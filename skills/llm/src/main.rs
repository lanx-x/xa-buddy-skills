use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::Json;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tracing::{info, warn};
use uuid::Uuid;
use xa_skill_sdk::{xa_skill, Action, Config, ConfigStore, Executor, Voice};

const DEFAULT_SYSTEM_PROMPT: &str = "你是部署在小爱音箱上的中文语音助手。请用简洁、自然、口语化的中文回答，控制在120字以内，不要使用Markdown符号或列表标记。";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmProvider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmConfig {
    #[serde(default)]
    pub default_provider: String,
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
    #[serde(default = "default_history_turns")]
    pub max_history_turns: usize,
    #[serde(default = "default_true")]
    pub multi_turn_enabled: bool,
    #[serde(default = "default_session_timeout_secs")]
    pub session_timeout_secs: u64,
    #[serde(default)]
    pub providers: Vec<LlmProvider>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            default_provider: String::new(),
            system_prompt: default_system_prompt(),
            max_history_turns: default_history_turns(),
            multi_turn_enabled: true,
            session_timeout_secs: default_session_timeout_secs(),
            providers: Vec::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_system_prompt() -> String {
    DEFAULT_SYSTEM_PROMPT.to_string()
}

fn default_history_turns() -> usize {
    6
}

fn default_session_timeout_secs() -> u64 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Clone, Serialize)]
struct ChatLogEntry {
    session_id: String,
    provider_id: String,
    provider_name: String,
    model: String,
    user: String,
    assistant: String,
}

#[derive(Clone)]
struct LlmShared {
    config: Arc<RwLock<LlmConfig>>,
    histories: Arc<RwLock<HashMap<String, Vec<ChatMessage>>>>,
    logs: Arc<RwLock<Vec<ChatLogEntry>>>,
    chat_tx: broadcast::Sender<ChatLogEntry>,
    http: reqwest::Client,
}

impl LlmShared {
    fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to build LLM HTTP client")?;
        let (chat_tx, _) = broadcast::channel(64);
        Ok(Self {
            config: Arc::new(RwLock::new(LlmConfig::default())),
            histories: Arc::new(RwLock::new(HashMap::new())),
            logs: Arc::new(RwLock::new(Vec::new())),
            chat_tx,
            http,
        })
    }

    fn resolve_provider(&self, requested: Option<&str>) -> Result<LlmProvider> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        let enabled: Vec<&LlmProvider> = cfg.providers.iter().filter(|p| p.enabled).collect();
        if enabled.is_empty() {
            bail!("尚未配置已启用的大模型 Provider，请先在「大模型对话」中添加");
        }

        if let Some(req) = requested.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let norm = normalize_key(req);
            if let Some(p) = enabled.iter().find(|p| {
                normalize_key(&p.id) == norm
                    || normalize_key(&p.name) == norm
                    || p.aliases.iter().any(|a| normalize_key(a) == norm)
            }) {
                return Ok((*p).clone());
            }
            bail!("未找到名为 `{req}` 的已启用 Provider");
        }

        if !cfg.default_provider.trim().is_empty() {
            let def_norm = normalize_key(&cfg.default_provider);
            if let Some(p) = enabled.iter().find(|p| {
                normalize_key(&p.id) == def_norm
                    || normalize_key(&p.name) == def_norm
                    || p.aliases.iter().any(|a| normalize_key(a) == def_norm)
            }) {
                return Ok((*p).clone());
            }
        }

        Ok(enabled[0].clone())
    }

    /// Detects if a voice utterance explicitly names one of the configured providers,
    /// returning `(matched_provider, cleaned_prompt)`.
    fn extract_provider_from_utterance(&self, text: &str) -> (Option<LlmProvider>, String) {
        let trimmed = strip_leading_trigger(text.trim());
        let norm_trimmed = normalize_key(&trimmed);

        let providers: Vec<LlmProvider> = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.providers
                .iter()
                .filter(|p| p.enabled)
                .cloned()
                .collect()
        };

        for p in providers {
            let mut candidates = vec![p.name.clone(), p.id.clone()];
            candidates.extend(p.aliases.clone());
            // Match longer names first so "DeepSeek R1" beats "DeepSeek"
            candidates.sort_by(|a, b| b.len().cmp(&a.len()));

            for cand in candidates {
                let norm_cand = normalize_key(&cand);
                if norm_cand.is_empty() {
                    continue;
                }
                if norm_trimmed.starts_with(&norm_cand) {
                    let rest = strip_prefix_ignoring_case_and_space(&trimmed, &cand);
                    let cleaned = rest
                        .trim_start_matches(['，', ',', '：', ':', '、', '说', '问', '查', ' '])
                        .trim()
                        .to_string();
                    return (Some(p), if cleaned.is_empty() { trimmed } else { cleaned });
                }
            }
        }

        (None, trimmed)
    }

    async fn chat(
        &self,
        session_id: &str,
        provider_override: Option<&str>,
        user_text: &str,
    ) -> Result<(LlmProvider, String)> {
        let provider = self.resolve_provider(provider_override)?;
        let (global_sys, max_turns) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            (cfg.system_prompt.clone(), cfg.max_history_turns)
        };

        let sys_prompt = provider
            .system_prompt
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(&global_sys)
            .to_string();

        let mut messages = Vec::new();
        if !sys_prompt.is_empty() {
            messages.push(ChatMessage {
                role: "system".to_string(),
                content: sys_prompt,
            });
        }

        if max_turns > 0 {
            let hist = self.histories.read().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = hist.get(session_id) {
                let keep = max_turns * 2;
                let start = prev.len().saturating_sub(keep);
                messages.extend_from_slice(&prev[start..]);
            }
        }

        messages.push(ChatMessage {
            role: "user".to_string(),
            content: user_text.to_string(),
        });

        let endpoint = build_chat_completions_url(&provider.base_url);
        let mut payload = serde_json::json!({
            "model": provider.model,
            "messages": messages,
            "stream": false,
        });
        if let Some(temp) = provider.temperature {
            payload["temperature"] = serde_json::json!(temp);
        }
        if let Some(max_tok) = provider.max_tokens.filter(|&n| n > 0) {
            payload["max_tokens"] = serde_json::json!(max_tok);
        }

        let mut resp = self
            .send_chat_request(&endpoint, &provider.api_key, &payload, &provider.name)
            .await?;

        // Helpful fallback for LM Studio users who paste `.../api/v1` instead of `.../v1`
        if resp.status() == reqwest::StatusCode::NOT_FOUND
            && endpoint.ends_with("/api/v1/chat/completions")
        {
            let fallback_ep = endpoint.replace("/api/v1/chat/completions", "/v1/chat/completions");
            warn!(
                provider = %provider.id,
                "received 404 on /api/v1/chat/completions; retrying OpenAI-compatible /v1/chat/completions"
            );
            resp = self
                .send_chat_request(&fallback_ep, &provider.api_key, &payload, &provider.name)
                .await?;
        }

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(240).collect();
            bail!("大模型 `{}` 返回 HTTP {status}: {snippet}", provider.name);
        }

        let parsed: OpenAiChatResponse = resp
            .json()
            .await
            .with_context(|| format!("解析大模型 `{}` 响应失败", provider.name))?;

        let raw_reply = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        let reply = strip_think_tags(&raw_reply);
        if reply.is_empty() {
            bail!("大模型 `{}` 返回了空回复", provider.name);
        }

        // Update bounded session history
        if max_turns > 0 {
            let mut hist = self.histories.write().unwrap_or_else(|e| e.into_inner());
            let entry = hist.entry(session_id.to_string()).or_default();
            entry.push(ChatMessage {
                role: "user".to_string(),
                content: user_text.to_string(),
            });
            entry.push(ChatMessage {
                role: "assistant".to_string(),
                content: reply.clone(),
            });
            let max_msgs = max_turns * 2;
            if entry.len() > max_msgs {
                let drain = entry.len() - max_msgs;
                entry.drain(..drain);
            }
        }

        let log_entry = ChatLogEntry {
            session_id: session_id.to_string(),
            provider_id: provider.id.clone(),
            provider_name: provider.name.clone(),
            model: provider.model.clone(),
            user: user_text.to_string(),
            assistant: reply.clone(),
        };
        {
            let mut logs = self.logs.write().unwrap_or_else(|e| e.into_inner());
            logs.push(log_entry.clone());
            if logs.len() > 50 {
                let drain = logs.len() - 50;
                logs.drain(..drain);
            }
        }
        let _ = self.chat_tx.send(log_entry);

        info!(
            provider = %provider.id,
            model = %provider.model,
            reply_chars = reply.chars().count(),
            "completed LLM chat turn"
        );
        Ok((provider, reply))
    }

    async fn send_chat_request(
        &self,
        endpoint: &str,
        api_key: &str,
        payload: &serde_json::Value,
        provider_name: &str,
    ) -> Result<reqwest::Response> {
        let mut req = self.http.post(endpoint).json(payload);
        let key = api_key.trim();
        if !key.is_empty() {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        req.send()
            .await
            .map_err(|e| anyhow::anyhow!("请求大模型 `{provider_name}` 失败: {}", e.without_url()))
    }

    fn clear_history(&self, session_id: Option<&str>) {
        let mut hist = self.histories.write().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = session_id {
            hist.remove(id);
        } else {
            hist.clear();
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiChatResponse {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    #[serde(default)]
    content: Option<String>,
}

fn strip_think_tags(raw: &str) -> String {
    let mut s = raw.to_string();
    while let Some(start) = s.find("<think>") {
        if let Some(end_rel) = s[start..].find("</think>") {
            s.replace_range(start..start + end_rel + "</think>".len(), "");
        } else {
            break;
        }
    }
    s.trim().to_string()
}

fn build_chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

fn normalize_key(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_' | '·' | ',' | '，' | '。' | '.'))
        .collect()
}

fn strip_leading_trigger(text: &str) -> String {
    let mut s = text.trim();
    for prefix in [
        "请帮我问一下",
        "帮我问一下",
        "请帮我问问",
        "帮我问问",
        "请帮我问",
        "帮我问",
        "问一下",
        "问问",
        "请问",
        "请用",
        "请让",
        "帮我用",
        "帮我让",
        "用",
        "让",
        "问",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    s.to_string()
}

fn strip_prefix_ignoring_case_and_space(text: &str, prefix: &str) -> String {
    let target = normalize_key(prefix);
    let mut consumed_norm = String::new();
    for (idx, ch) in text.char_indices() {
        if consumed_norm == target {
            return text[idx..].to_string();
        }
        if !ch.is_whitespace() && !matches!(ch, '-' | '_' | '·' | ',' | '，' | '。' | '.') {
            consumed_norm.push_str(&ch.to_lowercase().to_string());
        }
        if consumed_norm == target {
            let next_idx = idx + ch.len_utf8();
            return text[next_idx..].to_string();
        }
    }
    String::new()
}

fn mask_key(key: &str) -> String {
    let k = key.trim();
    if k.is_empty() {
        return "未设置".to_string();
    }
    if k.len() <= 8 {
        "***".to_string()
    } else {
        format!("{}***{}", &k[..4], &k[k.len() - 4..])
    }
}

struct LlmSkill {
    shared: LlmShared,
}

impl LlmSkill {
    fn new() -> Result<Self> {
        Ok(Self {
            shared: LlmShared::new()?,
        })
    }
}

#[xa_skill]
impl LlmSkill {
    #[init]
    fn init() -> Result<Self> {
        Self::new()
    }

    #[on_config_change]
    fn configure(&self, Config(loaded): Config<LlmConfig>) -> Result<()> {
        let count = loaded.providers.len();
        {
            let mut guard = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = loaded;
        }
        info!(providers = count, "llm skill config loaded");
        Ok(())
    }

    #[on_voice]
    async fn on_voice(&self, req: Voice, store: ConfigStore) -> Result<Option<Vec<Action>>> {
        let text = req.text.trim();
        let (multi_turn, session_timeout_secs) = {
            let cfg = self.shared.config.read().unwrap_or_else(|e| e.into_inner());
            (
                cfg.multi_turn_enabled && cfg.max_history_turns > 0,
                cfg.session_timeout_secs.clamp(5, 300),
            )
        };

        let respond = |text: String, follow: bool| {
            let action = Action::speak(text);
            Some(vec![if follow {
                action.expect_reply_for(std::time::Duration::from_secs(session_timeout_secs))
            } else {
                action
            }])
        };
        // 0. Exit active multi-turn conversation
        if is_exit_conversation_command(text, req.in_session) {
            return Ok(respond("好的，已退出对话".to_string(), false));
        }

        // 1. Clear conversation context
        if text.contains("清空对话")
            || text.contains("重新开始对话")
            || text.contains("忘记刚才的对话")
        {
            self.shared.clear_history(Some(&req.device_id));
            return Ok(respond(
                if req.in_session && multi_turn {
                    "已清空对话上下文，请继续提问".to_string()
                } else {
                    "已清空当前对话上下文".to_string()
                },
                req.in_session && multi_turn,
            ));
        }

        // 2. Switch default provider by voice (e.g., "切换大模型到 DeepSeek")
        if text.contains("切换大模型") || text.contains("切换模型") {
            let providers = {
                let cfg = self.shared.config.read().unwrap_or_else(|e| e.into_inner());
                cfg.providers.clone()
            };
            let norm_text = normalize_key(text);
            if let Some(target) = providers.iter().find(|p| {
                p.enabled
                    && (norm_text.contains(&normalize_key(&p.name))
                        || norm_text.contains(&normalize_key(&p.id))
                        || p.aliases
                            .iter()
                            .any(|a| !a.is_empty() && norm_text.contains(&normalize_key(a))))
            }) {
                let updated = {
                    let mut cfg = self
                        .shared
                        .config
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    cfg.default_provider = target.id.clone();
                    cfg.clone()
                };
                store.save(&updated)?;
                return Ok(respond(
                    format!("已将默认大模型切换为 {}", target.name),
                    req.in_session && multi_turn,
                ));
            }
            return Ok(respond(
                "未找到对应的大模型，请先在控制台添加".to_string(),
                false,
            ));
        }

        // 3. Extract optional explicit provider + prompt
        let (explicit_provider, prompt) = self.shared.extract_provider_from_utterance(text);
        let prompt = if prompt.trim().is_empty() && req.in_session {
            text.to_string()
        } else {
            prompt
        };
        if prompt.trim().is_empty() {
            return Ok(None);
        }

        let explicit_id = explicit_provider.as_ref().map(|p| p.id.as_str());
        match self.shared.chat(&req.device_id, explicit_id, &prompt).await {
            Ok((_provider, reply)) => Ok(respond(reply, multi_turn)),
            Err(err) => {
                warn!(error = %err, "LLM voice chat failed");
                Ok(respond(format!("大模型调用失败：{}", err), false))
            }
        }
    }

    #[get("/providers")]
    async fn api_list_providers(&self) -> impl IntoResponse {
        let cfg = self.shared.config.read().unwrap_or_else(|e| e.into_inner());
        let providers: Vec<MaskedProvider> = cfg
            .providers
            .iter()
            .map(|p| MaskedProvider {
                id: p.id.clone(),
                name: p.name.clone(),
                aliases: p.aliases.clone(),
                base_url: p.base_url.clone(),
                api_key_masked: mask_key(&p.api_key),
                model: p.model.clone(),
                system_prompt: p.system_prompt.clone(),
                enabled: p.enabled,
                is_default: !cfg.default_provider.is_empty()
                    && normalize_key(&cfg.default_provider) == normalize_key(&p.id),
            })
            .collect();
        Json(serde_json::json!({
            "default_provider": cfg.default_provider,
            "system_prompt": cfg.system_prompt,
            "max_history_turns": cfg.max_history_turns,
            "multi_turn_enabled": cfg.multi_turn_enabled,
            "session_timeout_secs": cfg.session_timeout_secs,
            "providers": providers,
        }))
    }

    #[put("/settings")]
    async fn api_put_settings(
        &self,
        store: ConfigStore,
        Json(req): Json<PutSettingsReq>,
    ) -> impl IntoResponse {
        let updated = {
            let mut cfg = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(sp) = req.system_prompt {
                cfg.system_prompt = sp;
            }
            if let Some(turns) = req.max_history_turns {
                cfg.max_history_turns = turns.min(50);
            }
            if let Some(mt) = req.multi_turn_enabled {
                cfg.multi_turn_enabled = mt;
            }
            if let Some(secs) = req.session_timeout_secs {
                cfg.session_timeout_secs = secs.clamp(5, 300);
            }
            if let Some(dp) = req.default_provider {
                cfg.default_provider = dp.trim().to_string();
            }
            cfg.clone()
        };
        if let Err(err) = store.save(&updated) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Json(serde_json::json!({
            "ok": true,
            "default_provider": updated.default_provider,
            "system_prompt": updated.system_prompt,
            "max_history_turns": updated.max_history_turns,
            "multi_turn_enabled": updated.multi_turn_enabled,
            "session_timeout_secs": updated.session_timeout_secs,
        }))
        .into_response()
    }

    #[post("/providers")]
    async fn api_upsert_provider(
        &self,
        store: ConfigStore,
        Json(req): Json<UpsertProviderReq>,
    ) -> impl IntoResponse {
        let base_url = req.base_url.trim().trim_end_matches('/').to_string();
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "base_url 必须以 http:// 或 https:// 开头" })),
            )
                .into_response();
        }
        if req.name.trim().is_empty() || req.model.trim().is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "名称与模型名称不能为空" })),
            )
                .into_response();
        }

        let id = req
            .id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("llm-{}", &Uuid::new_v4().to_string()[..8]));

        let updated = {
            let mut cfg = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cfg.providers.iter_mut().find(|p| p.id == id) {
                existing.name = req.name.trim().to_string();
                existing.aliases = req.aliases;
                existing.base_url = base_url;
                if let Some(k) = req
                    .api_key
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                {
                    existing.api_key = k;
                }
                existing.model = req.model.trim().to_string();
                existing.system_prompt = req.system_prompt.filter(|s| !s.trim().is_empty());
                existing.enabled = req.enabled;
            } else {
                cfg.providers.push(LlmProvider {
                    id: id.clone(),
                    name: req.name.trim().to_string(),
                    aliases: req.aliases,
                    base_url,
                    api_key: req
                        .api_key
                        .map(|k| k.trim().to_string())
                        .unwrap_or_default(),
                    model: req.model.trim().to_string(),
                    system_prompt: req.system_prompt.filter(|s| !s.trim().is_empty()),
                    temperature: None,
                    max_tokens: None,
                    enabled: req.enabled,
                });
                if cfg.default_provider.is_empty() {
                    cfg.default_provider = id.clone();
                }
            }
            cfg.clone()
        };

        if let Err(err) = store.save(&updated) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Json(serde_json::json!({ "ok": true, "id": id })).into_response()
    }

    #[delete("/providers/{id}")]
    async fn api_delete_provider(
        &self,
        store: ConfigStore,
        Path(id): Path<String>,
    ) -> impl IntoResponse {
        let (removed, updated) = {
            let mut cfg = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let before = cfg.providers.len();
            cfg.providers.retain(|p| p.id != id);
            if cfg.default_provider == id {
                cfg.default_provider = cfg
                    .providers
                    .first()
                    .map(|p| p.id.clone())
                    .unwrap_or_default();
            }
            (cfg.providers.len() != before, cfg.clone())
        };
        if !removed {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": format!("provider `{id}` not found") })),
            )
                .into_response();
        }
        if let Err(err) = store.save(&updated) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Json(serde_json::json!({ "deleted": true })).into_response()
    }

    #[post("/providers/{id}/default")]
    async fn api_set_default_provider(
        &self,
        store: ConfigStore,
        Path(id): Path<String>,
    ) -> impl IntoResponse {
        let updated = {
            let mut cfg = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if !cfg.providers.iter().any(|p| p.id == id) {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "error": format!("provider `{id}` not found") })),
                )
                    .into_response();
            }
            cfg.default_provider = id.clone();
            cfg.clone()
        };
        if let Err(err) = store.save(&updated) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Json(serde_json::json!({ "ok": true, "default_provider": id })).into_response()
    }

    #[post("/chat")]
    async fn api_chat(&self, executor: Executor, Json(req): Json<ChatReq>) -> impl IntoResponse {
        if req.message.trim().is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "message must not be empty" })),
            )
                .into_response();
        }
        let session = req
            .session_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "web".to_string());

        match self
            .shared
            .chat(&session, req.provider_id.as_deref(), req.message.trim())
            .await
        {
            Ok((provider, reply)) => {
                if let Some(dev) = req.speak_device_id.filter(|s| !s.trim().is_empty()) {
                    if let Err(err) = executor
                        .execute(&dev, vec![Action::speak(reply.clone())])
                        .await
                    {
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(serde_json::json!({"error":err.to_string()})),
                        )
                            .into_response();
                    }
                }
                Json(serde_json::json!({
                    "ok": true,
                    "provider_id": provider.id,
                    "provider_name": provider.name,
                    "model": provider.model,
                    "reply": reply,
                }))
                .into_response()
            }
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }

    #[get("/events")]
    async fn api_chat_events(
        &self,
    ) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
        let rx = self.shared.chat_tx.subscribe();
        let stream = BroadcastStream::new(rx).filter_map(|msg| async move {
            match msg {
                Ok(entry) => {
                    let data = serde_json::to_string(&entry).ok()?;
                    Some(Ok(Event::default().event("chat_turn").data(data)))
                }
                Err(_) => None,
            }
        });
        Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
    }

    #[get("/history")]
    async fn api_get_history(&self, Query(q): Query<HistoryQuery>) -> impl IntoResponse {
        let logs = self.shared.logs.read().unwrap_or_else(|e| e.into_inner());
        let filtered: Vec<ChatLogEntry> = match q.session_id.as_deref().filter(|s| !s.is_empty()) {
            Some(sid) => logs
                .iter()
                .filter(|e| e.session_id == sid)
                .cloned()
                .collect(),
            None => logs.clone(),
        };
        Json(serde_json::json!({ "logs": filtered }))
    }

    #[delete("/history")]
    async fn api_clear_history(&self, Query(q): Query<HistoryQuery>) -> impl IntoResponse {
        self.shared.clear_history(q.session_id.as_deref());
        {
            let mut logs = self.shared.logs.write().unwrap_or_else(|e| e.into_inner());
            if let Some(sid) = q.session_id.as_deref().filter(|s| !s.is_empty()) {
                logs.retain(|e| e.session_id != sid);
            } else {
                logs.clear();
            }
        }
        Json(serde_json::json!({ "ok": true }))
    }
}
#[derive(Serialize)]
struct MaskedProvider {
    id: String,
    name: String,
    aliases: Vec<String>,
    base_url: String,
    api_key_masked: String,
    model: String,
    system_prompt: Option<String>,
    enabled: bool,
    is_default: bool,
}

#[derive(Debug, Deserialize)]
struct PutSettingsReq {
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    max_history_turns: Option<usize>,
    #[serde(default)]
    multi_turn_enabled: Option<bool>,
    #[serde(default)]
    session_timeout_secs: Option<u64>,
    #[serde(default)]
    default_provider: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpsertProviderReq {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    model: String,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct ChatReq {
    message: String,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    speak_device_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct HistoryQuery {
    #[serde(default)]
    session_id: Option<String>,
}

fn is_exit_conversation_command(text: &str, in_session: bool) -> bool {
    let trimmed = text.trim().trim_matches(|c: char| {
        matches!(c, '。' | '！' | '!' | '？' | '?' | '，' | ',' | '.' | ' ')
    });
    if trimmed.is_empty() {
        return false;
    }
    if matches!(
        trimmed,
        "退出对话" | "结束对话" | "停止对话" | "关闭对话" | "退出多轮对话" | "结束多轮对话"
    ) || trimmed.contains("退出对话")
        || trimmed.contains("结束对话")
        || trimmed.contains("停止对话")
    {
        return true;
    }
    if !in_session {
        return false;
    }
    matches!(
        trimmed,
        "退出"
            | "结束"
            | "再见"
            | "拜拜"
            | "不用了"
            | "没事了"
            | "好了"
            | "就这样"
            | "就这样吧"
            | "不聊了"
            | "谢谢"
            | "谢谢你"
            | "算了"
            | "退下"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn multi_turn_only_continues_when_requested() -> Result<()> {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let app = xa_skill_sdk::SkillTest::new::<LlmSkill>(&dir).await?;
        let voice = |text: &str, active: bool| serde_json::json!({"device_id":"speaker","session_id":"s","dialog_id":"turn","text":text,"in_session":active});
        for (text, active, follow) in [
            ("清空对话", true, true),
            ("清空对话", false, false),
            ("退出对话", true, false),
        ] {
            let out = app.post("/invoke/voice", voice(text, active)).await?;
            assert_eq!(
                out["actions"][0]["expect_reply"]["timeout_secs"].as_u64(),
                follow.then_some(10)
            );
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn default_config_enables_multi_turn() {
        let cfg: LlmConfig = serde_json::from_str("{}").unwrap();
        assert!(cfg.multi_turn_enabled);
        assert_eq!(cfg.session_timeout_secs, 10);
        assert_eq!(cfg.max_history_turns, 6);
    }

    #[test]
    fn detects_exit_conversation_commands() {
        assert!(is_exit_conversation_command("退出对话", false));
        assert!(is_exit_conversation_command("结束对话吧", false));
        assert!(!is_exit_conversation_command("谢谢", false));
        assert!(is_exit_conversation_command("谢谢。", true));
        assert!(is_exit_conversation_command("不用了", true));
        assert!(!is_exit_conversation_command(
            "谢谢你，再给我讲讲东京",
            true
        ));
    }

    #[test]
    fn builds_chat_completions_endpoint_cleanly() {
        assert_eq!(
            build_chat_completions_url("https://api.deepseek.com/v1/"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            build_chat_completions_url("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn extracts_explicit_provider_and_prompt() {
        let shared = LlmShared::new().unwrap();
        {
            let mut cfg = shared.config.write().unwrap();
            cfg.providers.push(LlmProvider {
                id: "deepseek".into(),
                name: "DeepSeek".into(),
                aliases: vec!["深度求索".into(), "DS".into()],
                base_url: "https://api.deepseek.com/v1".into(),
                api_key: String::new(),
                model: "deepseek-chat".into(),
                system_prompt: None,
                temperature: None,
                max_tokens: None,
                enabled: true,
            });
        }
        let (p, prompt) = shared.extract_provider_from_utterance("问一下 deep seek 量子计算是什么");
        assert_eq!(p.unwrap().id, "deepseek");
        assert_eq!(prompt, "量子计算是什么");

        let (p2, prompt2) = shared.extract_provider_from_utterance("用深度求索讲个笑话");
        assert_eq!(p2.unwrap().id, "deepseek");
        assert_eq!(prompt2, "讲个笑话");
    }
}
