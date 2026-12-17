use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;

use axum::body::Body;

use axum::http::{header, StatusCode};
use axum::response::IntoResponse;

use axum::Json;

use regex::Regex;
use reqwest::Method;
use serde::{Deserialize, Serialize};

use tracing::{info, warn};

use xa_skill_sdk::{
    xa_skill, Action, AudioSource, AudioStore, Config, ConfigStore, CoreDynamicTriggersRequest,
    Triggers, Voice, VoiceAction,
};

const MAX_BUFFERED_AUDIO_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RulesConfig {
    #[serde(default)]
    rules: Vec<Rule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    enabled: bool,
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
    response: ResponseMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum ResponseMode {
    Local { actions: Vec<serde_json::Value> },
    Remote(Remote),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Remote {
    #[serde(default = "default_method")]
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub body_template: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub fallback_reply: String,
    #[serde(default)]
    pub ignore_response: bool,
    #[serde(default)]
    pub allow_udp: bool,
}

fn default_method() -> String {
    "POST".to_string()
}

fn default_timeout_ms() -> u64 {
    10_000
}

fn optional_text(text: Option<String>) -> Option<Vec<Action>> {
    Some(
        text.into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(Action::speak)
            .collect(),
    )
}

struct ActionPlan {
    actions: Vec<VoiceAction>,
    headers: HashMap<usize, HashMap<String, String>>,
}

impl ActionPlan {
    fn parse(raw: &str, allow_udp: bool) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(raw)?;
        let items = if value.get("actions").is_some() {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Batch {
                actions: Vec<serde_json::Value>,
            }
            serde_json::from_value::<Batch>(value)?.actions
        } else {
            vec![value]
        };
        let mut actions = Vec::new();
        let mut headers = HashMap::new();
        for (idx, mut item) in items.into_iter().enumerate() {
            if item["type"] == "play_audio" {
                if let Some(raw) = item
                    .get_mut("source")
                    .and_then(|v| v.as_object_mut())
                    .and_then(|obj| obj.remove("headers"))
                {
                    let fields: HashMap<String, String> = serde_json::from_value(raw)?;
                    for (key, val) in &fields {
                        header::HeaderName::from_bytes(key.as_bytes())?;
                        header::HeaderValue::from_str(val)?;
                    }
                    if !fields.is_empty() {
                        headers.insert(idx, fields);
                    }
                }
            }
            let action: VoiceAction = serde_json::from_value(item)?;
            if matches!(action, VoiceAction::SendUdp { .. }) {
                anyhow::ensure!(allow_udp, "此规则未允许发送 UDP 数据包");
            }
            if let VoiceAction::Audio { source, .. } | VoiceAction::PlayMedia { source, .. } =
                &action
            {
                let AudioSource::Url { url, direct: false } = source else {
                    anyhow::bail!("Webhook 仅支持由服务器中转的 URL 来源");
                };
                let url = reqwest::Url::parse(url)?;
                anyhow::ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && !url.path().starts_with("/audio/reply/"),
                    "音频地址无效"
                );
            }
            actions.push(action);
        }
        VoiceAction::validate_sequence(&actions).map_err(anyhow::Error::msg)?;
        Ok(Self { actions, headers })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseKind {
    Audio,
    Json,
    PlainText,
    Other,
}

fn classify_content_type(raw: &str) -> ResponseKind {
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("audio/") || mime == "application/octet-stream" {
        ResponseKind::Audio
    } else if mime == "application/json" || mime.ends_with("+json") {
        ResponseKind::Json
    } else if mime == "text/plain" {
        ResponseKind::PlainText
    } else {
        ResponseKind::Other
    }
}

struct CompiledRule {
    rule: Rule,
    compiled_regex: Vec<Regex>,
}

struct LoadedState {
    config: RulesConfig,
    compiled_rules: Vec<CompiledRule>,
    // One route per speaker. Only the server can mark a turn as in-session.
    routes: HashMap<String, (String, usize)>,
    // A newer voice turn or a config reload invalidates unfinished HTTP replies.
    latest: HashMap<String, String>,
}

#[derive(Clone)]
struct RulesSkill {
    state: Arc<RwLock<LoadedState>>,
    audio: AudioStore,
    http: reqwest::Client,
}

struct TemplateVars<'a> {
    rule_id: &'a str,
    device_id: &'a str,
    dialog_id: &'a str,
    session_id: &'a str,
    in_session: bool,
    text: &'a str,
    voiceprint_name: Option<&'a str>,
    captures: &'a [String],
}

struct PreparedRequest {
    method: Method,
    method_str: String,
    url: String,
    headers: HashMap<String, String>,
    body: Option<String>,
}

fn parse_http_method(raw: &str) -> Method {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Method::GET,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => Method::POST,
    }
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn json_escape_inner(s: &str) -> String {
    let serialized = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    serialized
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(&serialized)
        .to_string()
}

fn render(tpl: &str, vars: &TemplateVars<'_>, encode: fn(&str) -> String) -> String {
    static TOKENS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"\{\{(text|device_id|dialog_id|session_id|rule_id|voiceprint_name|in_session|match\.[0-9]+)\}\}").unwrap()
    });
    TOKENS
        .replace_all(tpl, |caps: &regex::Captures| {
            encode(match &caps[1] {
                "text" => vars.text,
                "device_id" => vars.device_id,
                "dialog_id" => vars.dialog_id,
                "session_id" => vars.session_id,
                "rule_id" => vars.rule_id,
                "voiceprint_name" => vars.voiceprint_name.unwrap_or(""),
                "in_session" => {
                    if vars.in_session {
                        "true"
                    } else {
                        "false"
                    }
                }
                k => k[6..]
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| vars.captures.get(i))
                    .map(String::as_str)
                    .unwrap_or(""),
            })
        })
        .into_owned()
}

fn render_text(tpl: &str, vars: &TemplateVars<'_>) -> String {
    render(tpl, vars, str::to_owned)
}
fn render_url_template(tpl: &str, vars: &TemplateVars<'_>) -> String {
    render(tpl, vars, percent_encode_component)
}
fn render_body_template(tpl: &str, vars: &TemplateVars<'_>) -> String {
    if tpl.trim_start().starts_with(['{', '[']) {
        render(tpl, vars, json_escape_inner)
    } else {
        render_text(tpl, vars)
    }
}

fn local_actions(
    items: &[serde_json::Value],
    vars: Option<&TemplateVars<'_>>,
) -> Result<Vec<VoiceAction>> {
    let mut actions = Vec::new();
    for item in items {
        anyhow::ensure!(
            item.get("expect_reply").is_none(),
            "本地响应不支持连续对话，请切换到远端响应"
        );
        let mut action: VoiceAction = serde_json::from_value(item.clone())?;
        if let Some(vars) = vars {
            match &mut action {
                VoiceAction::Speak { text, .. } => *text = render_text(text, vars),
                VoiceAction::PlayMedia { title, .. } => *title = render_text(title, vars),
                _ => {}
            }
        }
        if let VoiceAction::Audio { source, .. } | VoiceAction::PlayMedia { source, .. } =
            &mut action
        {
            let AudioSource::Url { url, direct: false } = source else {
                anyhow::bail!("本地响应请使用服务器中转的音频 URL")
            };
            if let Some(vars) = vars {
                *url = render_url_template(url, vars)
            }
            let parsed = reqwest::Url::parse(url)?;
            anyhow::ensure!(
                matches!(parsed.scheme(), "http" | "https")
                    && parsed.has_host()
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                    && !parsed.path().starts_with("/audio/reply/"),
                "音频地址无效"
            );
        }
        actions.push(action);
    }
    VoiceAction::validate_non_voice(&actions).map_err(anyhow::Error::msg)?;
    Ok(actions)
}

fn prepare_request(rule: &Remote, vars: &TemplateVars<'_>) -> PreparedRequest {
    let method = parse_http_method(&rule.method);
    let method_str = method.as_str().to_string();
    let url = render_url_template(rule.url.trim(), vars);

    let (body, is_json_body) = if method == Method::GET {
        (None, false)
    } else if rule.body_template.trim().is_empty() {
        if method == Method::DELETE {
            (None, false)
        } else {
            let default_payload = serde_json::json!({
                "rule_id": vars.rule_id,
                "device_id": vars.device_id,
                "dialog_id": vars.dialog_id,
                "session_id": vars.session_id,
                "in_session": vars.in_session,
                "text": vars.text,
                "voiceprint_name": vars.voiceprint_name,
                "matches": vars.captures,
            });
            (Some(default_payload.to_string()), true)
        }
    } else {
        let rendered = render_body_template(&rule.body_template, vars);
        let is_json = serde_json::from_str::<serde_json::Value>(&rendered).is_ok();
        (Some(rendered), is_json)
    };

    let mut headers = rule.headers.clone();
    let has_content_type = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("content-type"));
    if body.is_some() && !has_content_type {
        headers.insert(
            "Content-Type".to_string(),
            if is_json_body {
                "application/json".to_string()
            } else {
                "text/plain; charset=utf-8".to_string()
            },
        );
    }

    PreparedRequest {
        method,
        method_str,
        url,
        headers,
        body,
    }
}

fn build_http_request(
    http: &reqwest::Client,
    prepared: &PreparedRequest,
) -> reqwest::RequestBuilder {
    let mut builder = http.request(prepared.method.clone(), &prepared.url);

    for (k, v) in &prepared.headers {
        builder = builder.header(k, v);
    }

    if let Some(body) = &prepared.body {
        builder = builder.body(body.clone());
    }
    builder
}

impl RulesSkill {
    fn new(audio: AudioStore) -> Self {
        let http = reqwest::Client::builder()
            .read_timeout(Duration::from_secs(15))
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("build reqwest client");
        Self {
            state: Arc::new(RwLock::new(LoadedState {
                config: RulesConfig::default(),
                compiled_rules: Vec::new(),
                routes: HashMap::new(),
                latest: HashMap::new(),
            })),
            audio,
            http,
        }
    }

    fn compile(cfg: &RulesConfig) -> Result<Vec<CompiledRule>> {
        let mut ids = std::collections::HashSet::new();
        let mut compiled = Vec::new();
        for rule in &cfg.rules {
            anyhow::ensure!(
                !rule.id.trim().is_empty() && ids.insert(&rule.id),
                "规则 ID 不能为空或重复"
            );
            anyhow::ensure!(
                !rule.keywords.is_empty() || !rule.regex.is_empty(),
                "请填写触发条件"
            );
            anyhow::ensure!(
                rule.keywords
                    .iter()
                    .chain(&rule.regex)
                    .all(|k| !k.trim().is_empty()),
                "触发条件不能为空"
            );
            let compiled_regex = rule
                .regex
                .iter()
                .map(|r| Regex::new(r))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            match &rule.response {
                ResponseMode::Local { actions } => {
                    local_actions(actions, None)?;
                }
                ResponseMode::Remote(remote) => {
                    let url = reqwest::Url::parse(remote.url.trim())?;
                    anyhow::ensure!(
                        matches!(url.scheme(), "http" | "https") && url.has_host(),
                        "请填写 HTTP 或 HTTPS 地址"
                    );
                    anyhow::ensure!(
                        matches!(
                            remote.method.as_str(),
                            "POST" | "GET" | "DELETE" | "PUT" | "PATCH"
                        ),
                        "不支持的请求方法"
                    );
                    for (k, v) in &remote.headers {
                        header::HeaderName::from_bytes(k.as_bytes())?;
                        header::HeaderValue::from_str(v)?;
                    }
                }
            }
            if rule.enabled {
                compiled.push(CompiledRule {
                    rule: rule.clone(),
                    compiled_regex,
                });
            }
        }
        Ok(compiled)
    }

    fn apply_config(&self, cfg: RulesConfig, compiled_rules: Vec<CompiledRule>) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.config = cfg;
        guard.compiled_rules = compiled_rules;
        guard.routes.clear();
        guard.latest.clear();
    }

    fn collect_dynamic_triggers(state: &Arc<RwLock<LoadedState>>) -> CoreDynamicTriggersRequest {
        let guard = state.read().unwrap_or_else(|e| e.into_inner());
        let mut keywords = Vec::new();
        let mut regex = Vec::new();
        for rule in guard.config.rules.iter().filter(|r| r.enabled) {
            for kw in &rule.keywords {
                let k = kw.trim();
                if !k.is_empty() && !keywords.iter().any(|existing| existing == k) {
                    keywords.push(k.to_string());
                }
            }
            for pat in &rule.regex {
                let p = pat.trim();
                if !p.is_empty() && !regex.iter().any(|existing| existing == p) {
                    regex.push(p.to_string());
                }
            }
        }
        CoreDynamicTriggersRequest { keywords, regex }
    }

    fn voice_rule(&self, req: &Voice) -> Option<(Rule, Vec<String>)> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        // An unrelated or stale follow-up must not consume a newer session.
        if req.in_session && state.routes.get(&req.device_id)?.0 != req.session_id {
            return None;
        }
        let previous = state.routes.remove(&req.device_id);
        state.latest.remove(&req.device_id);
        let (idx, captures) = if req.in_session {
            let (_, idx) = previous?;
            let rule = state.compiled_rules.get(idx)?;
            let groups = Self::match_rule(std::slice::from_ref(rule), &req.text)
                .map(|(_, g)| g)
                .unwrap_or_default();
            (idx, groups)
        } else {
            Self::match_rule(&state.compiled_rules, &req.text)?
        };
        let rule = state.compiled_rules[idx].rule.clone();
        if matches!(rule.response, ResponseMode::Remote(_)) {
            state
                .latest
                .insert(req.device_id.clone(), req.dialog_id.clone());
        }
        Some((rule, captures))
    }

    fn remember_followup(&self, req: &Voice, rule_id: &str) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.latest.get(&req.device_id) != Some(&req.dialog_id) {
            return;
        }
        if let Some(idx) = state
            .compiled_rules
            .iter()
            .position(|r| r.rule.id == rule_id)
        {
            state
                .routes
                .insert(req.device_id.clone(), (req.session_id.clone(), idx));
        }
    }

    fn match_rule(rules: &[CompiledRule], text: &str) -> Option<(usize, Vec<String>)> {
        for (idx, compiled) in rules.iter().enumerate() {
            if compiled
                .rule
                .keywords
                .iter()
                .any(|kw| !kw.is_empty() && text.contains(kw))
            {
                return Some((idx, Vec::new()));
            }
            for re in &compiled.compiled_regex {
                if let Some(caps) = re.captures(text) {
                    let groups = (0..caps.len())
                        .map(|i| {
                            caps.get(i)
                                .map(|m| m.as_str().to_string())
                                .unwrap_or_default()
                        })
                        .collect();
                    return Some((idx, groups));
                }
            }
        }
        None
    }

    fn action_reply(&self, mut plan: ActionPlan) -> Result<Option<Vec<Action>>> {
        // Only the skill sees upstream credentials. The server receives a stream ID.
        for (idx, headers) in plan.headers {
            if let VoiceAction::Audio { source, .. } = &mut plan.actions[idx] {
                let AudioSource::Url { url, .. } = source else {
                    anyhow::bail!("鉴权请求头仅适用于 URL 音频");
                };
                *source = self.audio.upstream(std::mem::take(url), headers)?;
            }
        }
        Ok(Some(plan.actions.into_iter().map(Action::from).collect()))
    }
}

#[xa_skill]
impl RulesSkill {
    #[init]
    fn initialize(audio: AudioStore) -> Self {
        Self::new(audio)
    }

    #[on_config_change]
    fn reload(&self, Config(cfg): Config<RulesConfig>) -> Result<()> {
        let compiled = Self::compile(&cfg)?;
        let rule_count = compiled.len();
        self.apply_config(cfg, compiled);
        info!(rules = rule_count, "voice rules loaded");
        Ok(())
    }

    #[triggers]
    fn dynamic_triggers(&self) -> CoreDynamicTriggersRequest {
        Self::collect_dynamic_triggers(&self.state)
    }

    #[on_voice]
    async fn on_voice(&self, req: Voice) -> Result<Option<Vec<Action>>> {
        let Some((rule, captures)) = self.voice_rule(&req) else {
            return Ok(None);
        };

        let vars = TemplateVars {
            rule_id: &rule.id,
            device_id: &req.device_id,
            dialog_id: &req.dialog_id,
            session_id: &req.session_id,
            in_session: req.in_session,
            text: &req.text,
            voiceprint_name: (!req.voiceprint_name.is_empty())
                .then_some(req.voiceprint_name.as_str()),
            captures: &captures,
        };
        let remote = match &rule.response {
            ResponseMode::Local { actions } => {
                return Ok(Some(
                    local_actions(actions, Some(&vars))?
                        .into_iter()
                        .map(Action::from)
                        .collect(),
                ))
            }
            ResponseMode::Remote(remote) => remote,
        };
        let prepared = prepare_request(remote, &vars);
        let sanitized_target = sanitize_url_for_log(&prepared.url);
        info!(
            rule_id = %rule.id,
            method = %prepared.method_str,
            target = %sanitized_target,
            text = %req.text,
            captures = ?captures,
            "forwarding voice command to webhook"
        );

        let resp = tokio::time::timeout(
            Duration::from_millis(remote.timeout_ms.clamp(500, 60_000)),
            build_http_request(&self.http, &prepared).send(),
        )
        .await?
        .map_err(|err| {
            anyhow::anyhow!(
                "webhook `{}` ({} {}) failed: {}",
                rule.id,
                prepared.method_str,
                sanitized_target,
                err.without_url()
            )
        })?;

        let status = resp.status();
        if !status.is_success() {
            warn!(rule_id = %rule.id, status = %status, "webhook returned non-2xx");
            return Ok(Some(vec![Action::speak("外部服务调用失败")]));
        }

        let fallback = (!remote.fallback_reply.trim().is_empty())
            .then(|| remote.fallback_reply.trim().to_string());

        if remote.ignore_response || status == StatusCode::NO_CONTENT {
            info!(
                rule_id = %rule.id,
                status = %status,
                ignore_response = remote.ignore_response,
                "webhook succeeded without parsing response body"
            );
            return Ok(optional_text(fallback));
        }

        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let kind = classify_content_type(&content_type);

        match kind {
            ResponseKind::Audio => {
                let mime = if content_type.trim().is_empty() {
                    "audio/mpeg".to_string()
                } else {
                    content_type.clone()
                };
                // Keep the original response, including GET. A signed URL or generated
                // speech may only be fetched once.
                let entry = if resp
                    .content_length()
                    .is_some_and(|n| n > 0 && n <= MAX_BUFFERED_AUDIO_BYTES)
                {
                    self.audio.bytes(mime, resp.bytes().await?)?
                } else {
                    self.audio
                        .stream(mime, Body::from_stream(resp.bytes_stream()))?
                };
                Ok(Some(vec![Action::play_audio(entry)]))
            }
            ResponseKind::Json | ResponseKind::Other => {
                let body = resp.text().await?;
                if body.trim().is_empty() {
                    return Ok(optional_text(fallback));
                }
                match ActionPlan::parse(&body, remote.allow_udp) {
                    Ok(plan) => {
                        let follow = plan
                            .actions
                            .last()
                            .and_then(VoiceAction::reply_options)
                            .is_some();
                        let result = self.action_reply(plan)?;
                        if follow {
                            self.remember_followup(&req, &rule.id)
                        }
                        Ok(result)
                    }
                    Err(err) => {
                        warn!(rule_id=%rule.id,error=%err,"invalid webhook response");
                        Ok(optional_text(fallback.or_else(|| {
                            (kind == ResponseKind::Json)
                                .then(|| "外部服务返回格式不符合 Webhook 协议".into())
                        })))
                    }
                }
            }
            ResponseKind::PlainText => {
                let body = resp.text().await.unwrap_or_default();
                let trimmed = body.trim();
                let reply = if trimmed.is_empty() {
                    fallback
                } else {
                    Some(trimmed.to_string())
                };
                Ok(optional_text(reply))
            }
        }
    }

    #[get("/status")]
    async fn api_status(&self) -> impl IntoResponse {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let active_streams = self.audio.active_streams();
        Json(serde_json::json!({
            "rule_count": guard.config.rules.len(),
            "active_streams": active_streams,
            "rules": guard.config.rules,
        }))
    }

    #[get("/config")]
    async fn api_get_config(&self) -> impl IntoResponse {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        Json(guard.config.clone())
    }

    #[put("/config")]
    async fn api_put_config(
        &self,
        store: ConfigStore,
        publisher: Triggers,
        Json(cfg): Json<RulesConfig>,
    ) -> impl IntoResponse {
        let compiled = match Self::compile(&cfg) {
            Ok(r) => r,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error":err.to_string()})),
                )
                    .into_response()
            }
        };
        if let Err(err) = store.save(&cfg) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        let count = compiled.len();
        self.apply_config(cfg.clone(), compiled);
        let triggers = RulesSkill::collect_dynamic_triggers(&self.state);
        if let Err(err) = publisher.update(&triggers).await {
            warn!(error = %err, "failed to sync dynamic triggers to core");
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({"error":"规则已保存，但触发词同步失败，请重新保存。"})),
            )
                .into_response();
        }
        info!(rules = count, "voice rules updated via panel");
        Json(cfg).into_response()
    }

    #[post("/test")]
    async fn api_test_rule(&self, Json(req): Json<TestRuleRequest>) -> impl IntoResponse {
        let text = req.text.trim().to_string();
        if text.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "请输入测试语音文本" })),
            )
                .into_response();
        }

        let matched = if let Some(rid) = req.rule_id.as_deref().filter(|s| !s.trim().is_empty()) {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            guard
                .compiled_rules
                .iter()
                .find(|c| c.rule.id == rid)
                .map(|c| {
                    let mut caps = Vec::new();
                    for re in &c.compiled_regex {
                        if let Some(m) = re.captures(&text) {
                            caps = (0..m.len())
                                .map(|i| {
                                    m.get(i).map(|g| g.as_str().to_string()).unwrap_or_default()
                                })
                                .collect();
                            break;
                        }
                    }
                    (c.rule.clone(), caps)
                })
        } else {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            RulesSkill::match_rule(&state.compiled_rules, &text)
                .map(|(idx, captures)| (state.compiled_rules[idx].rule.clone(), captures))
        };

        let Some((rule, captures)) = matched else {
            return Json(serde_json::json!({
                "matched": false,
                "message": "未命中任何已启用的规则",
            }))
            .into_response();
        };

        // A saved rule can change in another panel between preview and confirmation.
        if let Some(expected) = req.expected_rule {
            if expected != serde_json::json!(&rule) {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "匹配规则已变化，请重新测试"})),
                )
                    .into_response();
            }
        }

        let vars = TemplateVars {
            rule_id: &rule.id,
            device_id: "panel-test",
            dialog_id: "test-dialog",
            session_id: "test-session",
            in_session: false,
            text: &text,
            voiceprint_name: None,
            captures: &captures,
        };
        let remote = match &rule.response {
            ResponseMode::Local { actions } => {
                return match local_actions(actions, Some(&vars)) {
                    Ok(actions) => Json(serde_json::json!({
                        "matched": true,
                        "dry_run": true,
                        "rule": rule,
                        "captures": captures,
                        "actions": actions,
                    }))
                    .into_response(),
                    Err(err) => (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": err.to_string()
                        })),
                    )
                        .into_response(),
                };
            }
            ResponseMode::Remote(remote) => remote,
        };
        let prepared = prepare_request(remote, &vars);

        let req_preview = serde_json::json!({
            "method": prepared.method_str,
            "url": prepared.url,
            "headers": prepared.headers,
            "body": prepared.body,
        });

        if req.dry_run {
            return Json(serde_json::json!({
                "matched": true,
                "dry_run": true,
                "rule": rule,
                "captures": captures,
                "request": req_preview,
            }))
            .into_response();
        }

        match build_http_request(&self.http, &prepared)
            .timeout(Duration::from_millis(remote.timeout_ms.clamp(500, 60_000)))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let ok = resp.status().is_success();
                let content_type = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let content_length = resp.content_length();
                let kind = classify_content_type(&content_type);

                if remote.ignore_response {
                    let fallback = (ok && !remote.fallback_reply.trim().is_empty())
                        .then(|| remote.fallback_reply.trim().to_string());
                    let raw_preview = if kind == ResponseKind::Audio {
                        None
                    } else {
                        Some(truncate(&resp.text().await.unwrap_or_default(), 500))
                    };
                    return Json(serde_json::json!({
                        "matched": true,
                        "ok": ok,
                        "status": status,
                        "content_type": content_type,
                        "response_kind": "ignored",
                        "reply": fallback,
                        "raw_body": raw_preview,
                        "rule": rule,
                        "captures": captures,
                        "request": req_preview,
                    }))
                    .into_response();
                }

                if kind == ResponseKind::Audio {
                    let mode =
                        if content_length.is_some_and(|l| l > 0 && l <= MAX_BUFFERED_AUDIO_BYTES) {
                            "短时缓存，支持分段读取"
                        } else {
                            "边收边播"
                        };
                    return Json(serde_json::json!({
                        "matched": true,
                        "ok": ok,
                        "status": status,
                        "content_type": content_type,
                        "response_kind": "audio",
                        "stream_preview": {
                            "mode": mode,
                            "content_length": content_length,
                        },
                        "rule": rule,
                        "captures": captures,
                        "request": req_preview,
                    }))
                    .into_response();
                }

                let raw_body = resp.text().await.unwrap_or_default();
                let fallback = (ok && !remote.fallback_reply.trim().is_empty())
                    .then(|| remote.fallback_reply.trim().to_string());

                let (actions, reply, parse_error) = match kind {
                    ResponseKind::Json => {
                        if raw_body.trim().is_empty() {
                            (None, fallback, None)
                        } else {
                            match ActionPlan::parse(&raw_body, remote.allow_udp) {
                                Ok(parsed) => (Some(parsed.actions), None, None),
                                Err(err) => {
                                    (None, None, Some(format!("JSON 不符合动作协议：{err}")))
                                }
                            }
                        }
                    }
                    ResponseKind::PlainText => {
                        let trimmed = raw_body.trim();
                        (
                            None,
                            if trimmed.is_empty() {
                                fallback
                            } else {
                                Some(trimmed.to_string())
                            },
                            None,
                        )
                    }
                    _ => {
                        if let Ok(parsed) = ActionPlan::parse(&raw_body, remote.allow_udp) {
                            (Some(parsed.actions), None, None)
                        } else {
                            (None, fallback, None)
                        }
                    }
                };

                // The parsed preview already omits audio credentials. Do not echo
                // them a second time through the raw response field.
                let preview = if actions.is_some() || parse_error.is_some() {
                    "[请查看解析结果，原始动作可能包含鉴权信息]"
                } else {
                    &raw_body
                };
                Json(serde_json::json!({
                    "matched": true,
                    "ok": ok,
                    "status": status,
                    "content_type": content_type,
                    "response_kind": format!("{kind:?}").to_lowercase(),
                    "actions": actions,
                    "reply": reply,
                    "parse_error": parse_error,
                    "raw_body": truncate(preview, 2000),
                    "rule": rule,
                    "captures": captures,
                    "request": req_preview,
                }))
                .into_response()
            }
            Err(err) => Json(serde_json::json!({
                "matched": true,
                "ok": false,
                "rule": rule,
                "captures": captures,
                "request": req_preview,
                "error": err.without_url().to_string(),
            }))
            .into_response(),
        }
    }
}
#[derive(Debug, Deserialize)]
struct TestRuleRequest {
    text: String,
    #[serde(default)]
    rule_id: Option<String>,
    dry_run: bool,
    expected_rule: Option<serde_json::Value>,
}

fn sanitize_url_for_log(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("unknown");
            match u.port() {
                Some(p) => format!("{}://{host}:{p}", u.scheme()),
                None => format!("{}://{host}", u.scheme()),
            }
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_regex_capture_groups_in_url_and_json_body() {
        let captures = vec!["查一下北京天气".to_string(), "北京\"朝阳\"".to_string()];
        let vars = TemplateVars {
            rule_id: "r1",
            device_id: "lx06",
            dialog_id: "d1",
            session_id: "s1",
            in_session: false,
            text: "查一下北京天气",
            voiceprint_name: None,
            captures: &captures,
        };
        assert_eq!(
            render_url_template("{{session_id}}?follow={{in_session}}", &vars),
            "s1?follow=false"
        );
        let follow_up = TemplateVars {
            in_session: true,
            ..vars
        };
        let body = render_body_template(
            r#"{"id":"{{session_id}}","follow":{{in_session}}}"#,
            &follow_up,
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"id":"s1","follow":true})
        );
        let url = render_url_template(
            "http://10.0.0.2/q?city={{match.1}}&unused={{match.2}}",
            &vars,
        );
        assert!(url.starts_with("http://10.0.0.2/q?city=%E5%8C%97%E4%BA%AC%22"));
        assert!(url.ends_with("&unused="));

        let body = render_body_template(r#"{"city":"{{match.1}}"}"#, &vars);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["city"], "北京\"朝阳\"");
    }

    #[test]
    fn action_plan_validates_every_step_and_keeps_credentials_local() {
        let plan = ActionPlan::parse(r#"{"actions":[
            {"type":"set_volume","value":0},
            {"type":"play_audio","source":{"type":"url","url":"http://example.local/test","headers":{"Authorization":"test-secret"}}},
            {"type":"resume"}
        ]}"#, false).unwrap();
        assert_eq!(plan.headers[&1]["Authorization"], "test-secret");
        assert!(!serde_json::to_string(&plan.actions)
            .unwrap()
            .contains("test-secret"));
        for bad in [
            r#"{"actions":[]}"#,
            r#"{"type":"control","action":"volume"}"#,
            r#"{"type":"play","url":"https://example.local"}"#,
            r#"{"type":"pause","value":42}"#,
            r#"{"type":"set_volume","value":101}"#,
            r#"{"type":"audio","url":"https://example.local/test"}"#,
            r#"{"type":"play_audio","source":{"type":"url","url":"file:///etc/test"}}"#,
            r#"{"type":"play_audio","source":{"type":"stream","id":"private"}}"#,
            r#"{"type":"play_media","source":{"type":"file","path":"secret"}}"#,
            r#"{"type":"play_media","source":{"type":"url","url":"https://example.local/test","direct":true}}"#,
            r#"{"actions":[{"type":"play_media","source":{"type":"url","url":"https://example.local/test"}},{"type":"pause"}]}"#,
            r#"{"actions":[{"type":"stop"},{"type":"pause"}]}"#,
        ] {
            assert!(ActionPlan::parse(bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn webhook_actions_use_protocol_fields_and_require_udp_opt_in() {
        let raw = r#"{"actions":[
            {"type":"send_udp","via":"server","packet":{"address":"192.168.1.10","port":9000,"payload":[0,255]}},
            {"type":"play_media","source":{"type":"url","url":"https://example.local/live","direct":false},"title":"Live","duration_sec":42,"seek_ms":500,"resumable":false}
        ]}"#;
        assert!(ActionPlan::parse(raw, false).is_err());
        let plan = ActionPlan::parse(raw, true).unwrap();
        assert_eq!(
            plan.actions,
            serde_json::from_value::<Vec<VoiceAction>>(
                serde_json::from_str::<serde_json::Value>(raw).unwrap()["actions"].clone()
            )
            .unwrap()
        );
    }

    #[test]
    fn classifies_content_types() {
        assert_eq!(classify_content_type("audio/mpeg"), ResponseKind::Audio);
        assert_eq!(
            classify_content_type("audio/wav; charset=binary"),
            ResponseKind::Audio
        );
        assert_eq!(
            classify_content_type("application/octet-stream"),
            ResponseKind::Audio
        );
        assert_eq!(
            classify_content_type("application/json; charset=utf-8"),
            ResponseKind::Json
        );
        assert_eq!(
            classify_content_type("text/plain; charset=utf-8"),
            ResponseKind::PlainText
        );
        assert_eq!(classify_content_type("text/html"), ResponseKind::Other);
    }
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn invalid_local_actions_fail_even_when_disabled() {
        for actions in [
            json!([]),
            json!([{"type":"speak","text":"hi","expect_reply":{}}]),
            json!([{"type":"play_audio","source":{"type":"url","url":"https://example.local/a.mp3"},"expect_reply":null}]),
            json!([{"type":"speak","text":"hi"},{"type":"set_volume","value":101}]),
        ] {
            let cfg=serde_json::from_value(json!({"rules":[{"id":"a","enabled":false,"keywords":["a"],"response":{"mode":"local","actions":actions}}]})).unwrap();
            assert!(RulesSkill::compile(&cfg).is_err());
        }
    }
    #[tokio::test]
    async fn remote_preview_and_stale_confirmation() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("rules-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let cfg = json!({"rules":[{"id":"weather","enabled":true,"regex":["^天气(.+)$"],
            "response":{"mode":"remote","url":"https://example.local/{{match.1}}"}}]});
        std::fs::write(dir.join("config.json"), cfg.to_string())?;
        let app = xa_skill_sdk::SkillTest::new::<RulesSkill>(&dir).await?;
        let preview = app
            .post("/api/test", json!({"text":"天气abc","dry_run":true}))
            .await?;
        assert_eq!(preview["request"]["url"], "https://example.local/abc");
        assert_eq!(preview["rule"]["id"], "weather");
        let mut stale = preview["rule"].clone();
        stale["response"]["url"] = json!("https://example.local/old");
        let result = app
            .post(
                "/api/test",
                json!({"text":"天气abc","dry_run":false,"expected_rule":stale}),
            )
            .await;
        assert!(result.unwrap_err().to_string().contains("409"));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn first_enabled_rule_wins_and_local_cannot_follow_up() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("config.json");
        let cfg = json!({"rules":[
            {"id":"skip","enabled":false,"keywords":["查"],"response":{"mode":"local","actions":[{"type":"stop"}]}},
            {"id":"first","enabled":true,"regex":["^查(.+)$"],"response":{"mode":"local","actions":[{"type":"set_volume","value":35},{"type":"speak","text":"城市 {{match.1}}"}]}},
            {"id":"last","enabled":true,"keywords":["查"],"response":{"mode":"remote","url":"https://example.local/"}}]});
        std::fs::write(&path, cfg.to_string())?;
        let app = xa_skill_sdk::SkillTest::new::<RulesSkill>(&dir).await?;
        let mut voice =
            json!({"text":"查北京","device_id":"a","session_id":"s","dialog_id":"first"});
        let out = app.post("/invoke/voice", &voice).await?;
        assert_eq!(
            out["actions"],
            json!([{"type":"set_volume","value":35},{"type":"speak","text":"城市 北京"}])
        );
        let preview = app
            .post("/api/test", json!({"text":"查北京","dry_run":true}))
            .await?;
        assert_eq!(preview["actions"], out["actions"]);
        voice["in_session"] = json!(true);
        assert_eq!(
            app.post("/invoke/voice", &voice).await?,
            json!({"handled":false})
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
