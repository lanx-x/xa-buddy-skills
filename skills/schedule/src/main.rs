mod ics;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;

use axum::http::StatusCode;
use axum::response::IntoResponse;

use axum::Json;
use chrono::{Datelike, Local, NaiveDate, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use xa_skill_sdk::{xa_skill, Action, Config, ConfigStore, Cron, Executor, Voice};

use crate::ics::{occurrences_for_date, parse_ics, IcsEvent, ScheduleOccurrence};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IcsSubscription {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DailySummarySlot {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_summary_time")]
    time: String,
}

impl Default for DailySummarySlot {
    fn default() -> Self {
        Self {
            enabled: true,
            time: default_summary_time(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScheduleConfig {
    #[serde(default)]
    default_device_id: Option<String>,
    #[serde(default = "default_true")]
    daily_summary_enabled: bool,
    /// Legacy single time used as fallback when migrating older configs without per-day slots.
    #[serde(default = "default_summary_time")]
    daily_summary_time: String,
    /// Per-weekday (1 = Mon .. 7 = Sun) morning summary enable flag & HH:MM time.
    #[serde(default)]
    daily_summary_schedule: BTreeMap<u8, DailySummarySlot>,
    #[serde(default = "default_true")]
    remind_enabled: bool,
    #[serde(default = "default_remind_before")]
    remind_before_minutes: u32,
    #[serde(default)]
    ics_subscriptions: Vec<IcsSubscription>,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            default_device_id: None,
            daily_summary_enabled: true,
            daily_summary_time: default_summary_time(),
            daily_summary_schedule: default_summary_schedule(&default_summary_time()),
            remind_enabled: true,
            remind_before_minutes: default_remind_before(),
            ics_subscriptions: Vec::new(),
        }
    }
}

fn default_summary_schedule(fallback_time: &str) -> BTreeMap<u8, DailySummarySlot> {
    let time = if NaiveTime::parse_from_str(fallback_time.trim(), "%H:%M").is_ok() {
        fallback_time.trim().to_string()
    } else {
        default_summary_time()
    };
    (1u8..=7)
        .map(|d| {
            (
                d,
                DailySummarySlot {
                    enabled: true,
                    time: time.clone(),
                },
            )
        })
        .collect()
}

fn normalize_schedule_config(cfg: &mut ScheduleConfig) {
    let fallback = if NaiveTime::parse_from_str(cfg.daily_summary_time.trim(), "%H:%M").is_ok() {
        cfg.daily_summary_time.trim().to_string()
    } else {
        default_summary_time()
    };
    cfg.daily_summary_time = fallback.clone();
    cfg.daily_summary_schedule
        .retain(|d, _| (1..=7).contains(d));
    for d in 1u8..=7 {
        cfg.daily_summary_schedule
            .entry(d)
            .or_insert_with(|| DailySummarySlot {
                enabled: true,
                time: fallback.clone(),
            });
    }
}

fn default_true() -> bool {
    true
}

fn default_summary_time() -> String {
    "07:30".to_string()
}

fn default_remind_before() -> u32 {
    30
}

struct ScheduleShared {
    config: RwLock<ScheduleConfig>,
    /// Cached parsed ICS events keyed by subscription id -> (name, events)
    ics_cache: RwLock<HashMap<String, (String, Vec<IcsEvent>)>>,
    /// Fired reminder keys `(YYYY-MM-DD:event_id)` to avoid duplicate broadcasts
    fired: RwLock<HashSet<String>>,
    http: reqwest::Client,
}

impl ScheduleShared {
    fn new() -> Result<Arc<Self>> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Arc::new(Self {
            config: RwLock::new(ScheduleConfig::default()),
            ics_cache: RwLock::new(HashMap::new()),
            fired: RwLock::new(HashSet::new()),
            http,
        }))
    }

    async fn refresh_ics_all(&self) -> usize {
        let subs: Vec<IcsSubscription> = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.ics_subscriptions
                .iter()
                .filter(|s| s.enabled)
                .cloned()
                .collect()
        };

        let mut total_events = 0;
        let mut new_cache = HashMap::new();
        for sub in subs {
            let fetch_url = normalize_ics_url(&sub.url);
            match self.http.get(&fetch_url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(text) = resp.text().await {
                        let parsed = parse_ics(&text);
                        total_events += parsed.len();
                        new_cache.insert(sub.id.clone(), (sub.name.clone(), parsed));
                    }
                }
                Ok(resp) => {
                    warn!(sub_id = %sub.id, status = %resp.status(), "ICS fetch returned error status");
                }
                Err(err) => {
                    warn!(sub_id = %sub.id, error = %err.without_url(), "ICS fetch failed");
                }
            }
        }
        {
            let mut guard = self.ics_cache.write().unwrap_or_else(|e| e.into_inner());
            *guard = new_cache;
        }
        info!(events = total_events, "refreshed ICS subscriptions");
        total_events
    }

    fn events_for_date(&self, date: NaiveDate) -> Vec<ScheduleOccurrence> {
        let mut list = Vec::new();

        {
            let cache = self.ics_cache.read().unwrap_or_else(|e| e.into_inner());
            for (name, events) in cache.values() {
                list.extend(occurrences_for_date(events, date, name));
            }
        }

        list.sort_by(|a, b| {
            a.start_time
                .cmp(&b.start_time)
                .then_with(|| a.title.cmp(&b.title))
        });
        list
    }

    fn format_day_summary(&self, label: &str, date: NaiveDate) -> String {
        let items = self.events_for_date(date);
        if items.is_empty() {
            return format!("{label}没有安排任何日程。");
        }
        let mut parts = Vec::with_capacity(items.len());
        for it in &items {
            let loc = if it.location.trim().is_empty() {
                String::new()
            } else {
                format!("，地点{}", it.location)
            };
            if it.all_day {
                parts.push(format!("全天{}{}", it.title, loc));
            } else {
                parts.push(format!(
                    "{}{}{}",
                    format_spoken_time(&it.start_time),
                    it.title,
                    loc
                ));
            }
        }
        format!("{label}共有{}项安排：{}。", items.len(), parts.join("；"))
    }

    fn reminders(&self, now: chrono::DateTime<Local>) -> Option<(String, Vec<Action>)> {
        let mut messages = Vec::new();
        let today = now.date_naive();
        let today_iso = now.weekday().number_from_monday() as u8;
        let today_str = today.format("%Y-%m-%d").to_string();
        let now_hm = now.time().format("%H:%M").to_string();

        let (summary_enabled, today_slot, remind_enabled, lead_min, target_device) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            let slot = cfg
                .daily_summary_schedule
                .get(&today_iso)
                .cloned()
                .unwrap_or_else(|| DailySummarySlot {
                    enabled: true,
                    time: cfg.daily_summary_time.clone(),
                });
            (
                cfg.daily_summary_enabled,
                slot,
                cfg.remind_enabled,
                cfg.remind_before_minutes,
                cfg.default_device_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "default".to_string()),
            )
        };

        // Prune stale fired keys from previous days
        {
            let mut fired = self.fired.write().unwrap_or_else(|e| e.into_inner());
            fired.retain(|k| k.starts_with(&today_str));
        }

        // 1. Daily morning summary (per-weekday enabled + HH:MM)
        if summary_enabled && today_slot.enabled && now_hm == today_slot.time.trim() {
            let key = format!("{today_str}:daily_summary");
            let should_fire = {
                let mut fired = self.fired.write().unwrap_or_else(|e| e.into_inner());
                fired.insert(key)
            };
            if should_fire {
                let text = self.format_day_summary("早上好，今天", today);
                messages.push(text);
            }
        }

        // 2. Pre-event reminders (`lead_min` minutes before start_time, all days)
        if remind_enabled && lead_min != 0 {
            let items = self.events_for_date(today);
            let now_min = (now.time().hour() * 60 + now.time().minute()) as i32;
            for item in items {
                if item.all_day {
                    continue;
                }
                let Ok(start_t) = NaiveTime::parse_from_str(&item.start_time, "%H:%M") else {
                    continue;
                };
                let start_min = (start_t.hour() * 60 + start_t.minute()) as i32;
                let diff = start_min - now_min;
                if diff >= 0 && diff <= lead_min as i32 && diff >= (lead_min as i32 - 1).max(0) {
                    let key = format!("{today_str}:remind:{}", item.id);
                    let should_fire = {
                        let mut fired = self.fired.write().unwrap_or_else(|e| e.into_inner());
                        fired.insert(key)
                    };
                    if should_fire {
                        let loc = if item.location.trim().is_empty() {
                            String::new()
                        } else {
                            format!("，地点在{}", item.location)
                        };
                        let text = format!(
                            "日程提醒：{}分钟后，{}将开始{}{}",
                            lead_min,
                            format_spoken_time(&item.start_time),
                            item.title,
                            loc
                        );
                        messages.push(text);
                    }
                }
            }
        }
        (!messages.is_empty()).then(|| (target_device, vec![Action::speak(messages.join("。"))]))
    }
}

struct ScheduleSkill {
    shared: Arc<ScheduleShared>,
}

impl ScheduleSkill {
    fn new() -> Result<Self> {
        Ok(Self {
            shared: ScheduleShared::new()?,
        })
    }
}

#[xa_skill]
impl ScheduleSkill {
    #[init]
    fn initialize() -> Result<Self> {
        Self::new()
    }

    #[on_config_change]
    fn reload(&self, Config(mut loaded): Config<ScheduleConfig>) -> Result<()> {
        normalize_schedule_config(&mut loaded);
        let subs = loaded.ics_subscriptions.len();
        {
            let mut guard = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = loaded;
        }
        info!(subs, "schedule skill config loaded");

        let shared = self.shared.clone();
        tokio::spawn(async move {
            shared.refresh_ics_all().await;
        });
        Ok(())
    }

    #[on_cron("refresh_ics")]
    async fn refresh_ics(&self) {
        self.shared.refresh_ics_all().await;
    }

    #[on_cron("check_reminders")]
    fn check_reminders(&self, cron: Cron) -> Result<Option<(String, Vec<Action>)>> {
        let now = chrono::DateTime::parse_from_rfc3339(&cron.triggered_at)?.with_timezone(&Local);
        Ok(self.shared.reminders(now))
    }

    #[on_voice]
    async fn on_voice(&self, req: Voice) -> Result<Option<Vec<Action>>> {
        let text = req.text.trim();
        let today = Local::now().date_naive();

        if text.contains("明天") || text.contains("明日") {
            let tomorrow = today + chrono::Duration::days(1);
            return Ok(Some(vec![Action::speak(
                self.shared.format_day_summary("明天", tomorrow),
            )]));
        }

        if text.contains("下一个") || text.contains("下一项") {
            let now_hm = Local::now().time().format("%H:%M").to_string();
            let items = self.shared.events_for_date(today);
            let next = items
                .into_iter()
                .find(|it| !it.all_day && it.start_time > now_hm);
            let reply = match next {
                Some(it) => {
                    let loc = if it.location.trim().is_empty() {
                        String::new()
                    } else {
                        format!("，地点{}", it.location)
                    };
                    format!("下一项日程是{}的{}{}", it.start_time, it.title, loc)
                }
                None => "今天剩余时间没有更多日程了。".to_string(),
            };
            return Ok(Some(vec![Action::speak(reply)]));
        }

        if text.contains("今天")
            || text.contains("今日")
            || text.contains("日程")
            || text.contains("安排")
        {
            return Ok(Some(vec![Action::speak(
                self.shared.format_day_summary("今天", today),
            )]));
        }

        Ok(None)
    }

    #[get("/today")]
    async fn api_today(&self) -> impl IntoResponse {
        let today = Local::now().date_naive();
        let tomorrow = today + chrono::Duration::days(1);
        Json(serde_json::json!({
            "today": today.format("%Y-%m-%d").to_string(),
            "today_events": self.shared.events_for_date(today),
            "tomorrow": tomorrow.format("%Y-%m-%d").to_string(),
            "tomorrow_events": self.shared.events_for_date(tomorrow),
        }))
    }

    #[get("/config")]
    async fn api_get_config(&self) -> impl IntoResponse {
        let cfg = self
            .shared
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Json(cfg)
    }

    #[put("/config")]
    async fn api_put_config(
        &self,
        store: ConfigStore,
        Json(mut cfg): Json<ScheduleConfig>,
    ) -> impl IntoResponse {
        normalize_schedule_config(&mut cfg);
        for (day, slot) in &cfg.daily_summary_schedule {
            if NaiveTime::parse_from_str(slot.time.trim(), "%H:%M").is_err() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": format!("day {day} summary time `{}` must be HH:MM", slot.time)
                    })),
                )
                    .into_response();
            }
        }
        if let Err(err) = store.save(&cfg) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        {
            let mut guard = self
                .shared
                .config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = cfg.clone();
        }
        let shared = self.shared.clone();
        tokio::spawn(async move {
            shared.refresh_ics_all().await;
        });
        Json(cfg).into_response()
    }

    #[post("/ics/refresh")]
    async fn api_refresh_ics(&self) -> impl IntoResponse {
        let count = self.shared.refresh_ics_all().await;
        Json(serde_json::json!({ "ok": true, "events": count }))
    }

    #[post("/test-summary")]
    async fn api_test_summary(
        &self,
        executor: Executor,
        body: Option<Json<TestSummaryReq>>,
    ) -> impl IntoResponse {
        let req = body.map(|b| b.0).unwrap_or_default();
        let target = req
            .device_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.shared
                    .config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .default_device_id
                    .clone()
            })
            .unwrap_or_else(|| "default".to_string());
        let today = Local::now().date_naive();
        let text = self.shared.format_day_summary("今天", today);

        match executor
            .execute(&target, vec![Action::speak(text.clone())])
            .await
        {
            Ok(_) => {
                Json(serde_json::json!({"ok":true,"text":text,"accepted":true})).into_response()
            }
            Err(e) if e.is::<xa_skill_sdk::DndActive>() => Json(serde_json::json!({
                "ok": true, "text": text, "accepted": false, "skipped_reason": "dnd_active"
            }))
            .into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response(),
        }
    }
}
#[derive(Debug, Deserialize, Default)]
struct TestSummaryReq {
    #[serde(default)]
    device_id: Option<String>,
}

fn format_spoken_time(hhmm: &str) -> String {
    if let Some((h_str, m_str)) = hhmm.trim().split_once(':') {
        if let (Ok(h), Ok(m)) = (h_str.parse::<u32>(), m_str.parse::<u32>()) {
            return if m == 0 {
                format!("{h}点整")
            } else {
                format!("{h}点{m}分")
            };
        }
    }
    hhmm.to_string()
}

fn normalize_ics_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("webcal://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("WEBCAL://") {
        format!("https://{rest}")
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_uses_scheduled_time_and_fires_once_per_day() {
        let skill = ScheduleSkill::new().unwrap();
        let today = Local::now().date_naive();
        let at = today
            .and_hms_opt(7, 30, 0)
            .unwrap()
            .and_local_timezone(Local)
            .earliest()
            .unwrap();
        let tick = |now: chrono::DateTime<Local>| Cron {
            cron_id: "check_reminders".into(),
            triggered_at: now.to_rfc3339(),
        };
        let (device, actions) = skill.check_reminders(tick(at)).unwrap().unwrap();
        assert_eq!(device, "default");
        assert_eq!(actions.len(), 1);
        assert!(skill
            .check_reminders(tick(at + chrono::Duration::seconds(30)))
            .unwrap()
            .is_none());
    }

    #[test]
    fn formats_spoken_time_accurately() {
        assert_eq!(format_spoken_time("17:00"), "17点整");
        assert_eq!(format_spoken_time("08:30"), "8点30分");
        assert_eq!(format_spoken_time("00:05"), "0点5分");
    }
}
