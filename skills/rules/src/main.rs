use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use anyhow::Result;

use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::Json;

use regex::Regex;
use serde::{Deserialize, Serialize};

use tracing::{info, warn};

use xa_skill_sdk::{
    xa_skill, Action, AudioSource, Config, ConfigStore, CoreDynamicTriggersRequest, Skills,
    Triggers, Voice, VoiceAction,
};

const LEGACY_CONFIG_MESSAGE: &str =
    "旧版规则配置不再支持，请删除旧规则配置后重新配置，或删除并重新安装本技能";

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
    #[serde(default)]
    pub steps: Vec<serde_json::Value>,
    /// Legacy local/remote response mode. Never used for new rules; kept only so old
    /// configs can be recognized and rejected with an explicit upgrade hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<serde_json::Value>,
}

struct CompiledRule {
    rule: Rule,
    compiled_regex: Vec<Regex>,
}

struct LoadedState {
    config: RulesConfig,
    compiled_rules: Vec<CompiledRule>,
}

#[derive(Clone)]
struct RulesSkill {
    state: Arc<RwLock<LoadedState>>,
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

fn validate_http_fields(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let parsed = reqwest::Url::parse(url.trim())?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none(),
        "HTTP 请求地址无效"
    );
    for (key, value) in headers {
        header::HeaderName::from_bytes(key.as_bytes())?;
        header::HeaderValue::from_str(value)?;
    }
    Ok(())
}

fn local_actions(
    items: &[serde_json::Value],
    vars: Option<&TemplateVars<'_>>,
) -> Result<Vec<VoiceAction>> {
    let mut actions = Vec::new();
    for item in items {
        anyhow::ensure!(
            item.get("expect_reply").is_none(),
            "本地规则不支持连续对话，请移除 expect_reply"
        );
        let mut action: VoiceAction = serde_json::from_value(item.clone())?;
        if let Some(vars) = vars {
            match &mut action {
                VoiceAction::Speak { text, .. } => *text = render_text(text, vars),
                VoiceAction::PlayMedia { title, .. } => *title = render_text(title, vars),
                VoiceAction::InvokeSkill { text, .. } => *text = render_text(text, vars),
                VoiceAction::HttpRequest {
                    url,
                    headers,
                    body,
                    ..
                } => {
                    *url = render_url_template(url, vars);
                    *body = render_body_template(body, vars);
                    for value in headers.values_mut() {
                        *value = render_text(value, vars);
                    }
                }
                _ => {}
            }
            if let VoiceAction::HttpRequest { url, headers, .. } = &action {
                validate_http_fields(url, headers)?;
            }
        }
        if let VoiceAction::Audio { source, .. } | VoiceAction::PlayMedia { source, .. } =
            &mut action
        {
            let AudioSource::Url { url, direct: false } = source else {
                anyhow::bail!("规则音频请使用服务器中转的音频 URL");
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
    VoiceAction::validate_sequence(&actions).map_err(anyhow::Error::msg)?;
    Ok(actions)
}

impl RulesSkill {
    fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(LoadedState {
                config: RulesConfig::default(),
                compiled_rules: Vec::new(),
            })),
        }
    }

    fn compile(cfg: &RulesConfig) -> Result<Vec<CompiledRule>> {
        let mut ids = HashSet::new();
        let mut compiled = Vec::new();
        for rule in &cfg.rules {
            anyhow::ensure!(
                !rule.id.trim().is_empty() && ids.insert(&rule.id),
                "规则 ID 不能为空或重复"
            );
            anyhow::ensure!(!rule.response.is_some(), LEGACY_CONFIG_MESSAGE);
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
            anyhow::ensure!(!rule.steps.is_empty(), "请至少添加一个步骤");
            let compiled_regex = rule
                .regex
                .iter()
                .map(|r| Regex::new(r))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            local_actions(&rule.steps, None)?;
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
    }

    fn collect_dynamic_triggers(state: &Arc<RwLock<LoadedState>>) -> CoreDynamicTriggersRequest {
        let guard = state.read().unwrap_or_else(|e| e.into_inner());
        let mut keywords = Vec::new();
        let mut regex = Vec::new();
        for compiled in &guard.compiled_rules {
            for kw in &compiled.rule.keywords {
                let k = kw.trim();
                if !k.is_empty() && !keywords.iter().any(|existing| existing == k) {
                    keywords.push(k.to_string());
                }
            }
            for pat in &compiled.rule.regex {
                let p = pat.trim();
                if !p.is_empty() && !regex.iter().any(|existing| existing == p) {
                    regex.push(p.to_string());
                }
            }
        }
        CoreDynamicTriggersRequest { keywords, regex }
    }

    fn voice_rule(&self, req: &Voice) -> Option<(Rule, Vec<String>)> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let (idx, captures) = Self::match_rule(&state.compiled_rules, &req.text)?;
        Some((state.compiled_rules[idx].rule.clone(), captures))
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
}

#[xa_skill]
impl RulesSkill {
    #[init]
    fn initialize() -> Self {
        Self::new()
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
        let actions = local_actions(&rule.steps, Some(&vars))?;
        Ok(Some(actions.into_iter().map(Action::from).collect()))
    }

    #[get("/status")]
    async fn api_status(&self) -> impl IntoResponse {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        Json(serde_json::json!({
            "rule_count": guard.config.rules.len(),
            "rules": guard.config.rules,
        }))
    }

    #[get("/config")]
    async fn api_get_config(&self) -> impl IntoResponse {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        Json(guard.config.clone())
    }

    #[get("/skills")]
    async fn api_skills(&self, skills: Skills) -> impl IntoResponse {
        match skills.list().await {
            Ok(list) => Json(serde_json::json!({ "skills": list })).into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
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
                    Json(serde_json::json!({ "error": err.to_string() })),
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
                Json(serde_json::json!({ "error": "规则已保存，但触发词同步失败，请重新保存。" })),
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
        match local_actions(&rule.steps, Some(&vars)) {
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
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct TestRuleRequest {
    text: String,
    #[serde(default)]
    rule_id: Option<String>,
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_steps_and_legacy_config_is_rejected() {
        for steps in [
            json!([]),
            json!([{"type":"speak","text":"hi","expect_reply":{}}]),
            json!([{"type":"speak","text":"hi"},{"type":"set_volume","value":101}]),
            json!([{"type":"http_request","method":"TRACE","url":"http://example.local"}]),
            json!([{"type":"http_request","url":"http://example.local","retries":6}]),
            json!([{"type":"delay","duration_ms":0}]),
            json!([{"type":"play_media","source":{"type":"file","path":"a.mp3"}}]),
        ] {
            let cfg = serde_json::from_value(json!({
                "rules": [{"id":"a","enabled":false,"keywords":["a"],"steps":steps}]
            }))
            .unwrap();
            assert!(RulesSkill::compile(&cfg).is_err());
        }
        let legacy = serde_json::from_value::<RulesConfig>(json!({
            "rules": [{
                "id": "old", "enabled": true, "keywords": ["a"],
                "response": {"mode": "local", "actions": [{"type": "speak", "text": "hi"}]}
            }]
        }))
        .unwrap();
        let err = RulesSkill::compile(&legacy).err().unwrap().to_string();
        assert!(err.contains("旧版规则配置"), "{err}");
    }

    #[test]
    fn steps_support_invoke_and_http_templates() {
        let vars = TemplateVars {
            rule_id: "morning",
            device_id: "speaker",
            dialog_id: "dlg",
            session_id: "sess",
            in_session: false,
            text: "早安北京",
            voiceprint_name: None,
            captures: &["早安北京".into(), "北京".into()],
        };
        let steps = local_actions(
            &[
                json!({
                    "type": "invoke_skill",
                    "skill_id": "wol",
                    "text": "唤醒{{match.1}}"
                }),
                json!({
                    "type": "http_request",
                    "method": "POST",
                    "url": "http://example.local/switch?from={{match.1}}",
                    "headers": {"X-Device": "{{device_id}}"},
                    "body": "{\"text\": \"{{text}}\"}",
                    "retries": 2,
                    "response_mode": "auto"
                }),
                json!({"type": "delay", "duration_ms": 1200}),
            ],
            Some(&vars),
        )
        .unwrap();
        let value = serde_json::to_value(&steps).unwrap();
        assert_eq!(value[0]["text"], json!("唤醒北京"));
        assert_eq!(
            value[1]["url"],
            json!("http://example.local/switch?from=%E5%8C%97%E4%BA%AC")
        );
        assert_eq!(value[1]["headers"]["X-Device"], json!("speaker"));
        assert_eq!(value[1]["body"], json!("{\"text\": \"早安北京\"}"));
        assert_eq!(value[1]["retries"], json!(2));
        assert_eq!(value[1]["response_mode"], json!("auto"));
        assert_eq!(value[2], json!({"type":"delay","duration_ms":1200}));
        assert!(local_actions(
            &[json!({"type":"invoke_skill","skill_id":"","text":"播放"})],
            None
        )
        .is_err());
    }

    #[tokio::test]
    async fn first_enabled_rule_wins_and_preview_uses_steps() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("rules-steps-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("config.json");
        let cfg = json!({"rules":[
            {"id":"skip","enabled":false,"keywords":["查"],"steps":[{"type":"stop"}]},
            {"id":"first","enabled":true,"regex":["^查(.+)$"],"steps":[
                {"type":"set_volume","value":35},
                {"type":"speak","text":"城市 {{match.1}}"},
                {"type":"http_request","method":"GET","url":"http://example.local/{{match.1}}"}
            ]},
            {"id":"last","enabled":true,"keywords":["查"],"steps":[{"type":"speak","text":"last"}]}
        ]});
        std::fs::write(&path, cfg.to_string())?;
        let app = xa_skill_sdk::SkillTest::new::<RulesSkill>(&dir).await?;
        let voice =
            json!({"text":"查北京","device_id":"a","session_id":"s","dialog_id":"first"});
        let out = app.post("/invoke/voice", &voice).await?;
        assert_eq!(
            out["actions"],
            json!([
                {"type":"set_volume","value":35},
                {"type":"speak","text":"城市 北京"},
                {
                    "type":"http_request","method":"GET",
                    "url":"http://example.local/%E5%8C%97%E4%BA%AC",
                    "headers":{},"body":"","retries":0,"response_mode":"auto","allow_udp":false
                }
            ])
        );
        let preview = app
            .post("/api/test", json!({"text":"查北京","dry_run":true}))
            .await?;
        assert_eq!(preview["actions"], out["actions"]);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
