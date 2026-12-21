use axum::{body::Body, http::Request};
use serde_json::{json, Value};
use xa_skill_sdk::{prelude::*, SkillTest};

struct Sample(std::sync::RwLock<String>);

#[xa_skill]
impl Sample {
    #[init]
    async fn new() -> Result<Self> {
        Ok(Self(Default::default()))
    }

    #[on_config_change]
    fn load(&self, Config(value): Config<String>) {
        *self.0.write().unwrap() = value;
    }

    #[on_voice]
    async fn voice(&self, req: Voice) -> Result<Option<Vec<Action>>> {
        Ok(match req.text.as_str() {
            "pass" => None,
            "quiet" => Some(vec![]),
            "invalid" => Some(vec![Action::pause().expect_reply()]),
            "sequence" => Some(vec![Action::speak("wait").expect_reply(), Action::pause()]),
            _ => Some(vec![Action::speak(self.0.read().unwrap().clone())
                .expect_reply_for(Duration::from_secs(25))]),
        })
    }

    #[on_event]
    fn event(&self, _: Event) -> Vec<Action> {
        vec![Action::pause()]
    }

    #[on_media]
    fn media(&self, _: MediaEvent) -> Option<Action> {
        Some(Action::play_media(Audio::file("next.mp3")))
    }

    #[on_audio_session]
    async fn audio(&self, mut session: AudioSession) -> Result<()> {
        while let Some(event) = session.recv().await {
            match event {
                AudioSessionEvent::Pcm(pcm) => {
                    session.send_pcm(pcm).await?;
                    session.output_done().await?;
                }
                AudioSessionEvent::Control(_) => {}
                AudioSessionEvent::Closed => break,
            }
        }
        Ok(())
    }

    #[on_cron("first")]
    fn first(&self) -> Result<()> {
        Ok(())
    }

    #[on_cron("second")]
    fn second(&self, cron: Cron) -> Option<(String, Vec<Action>)> {
        Some(("default".into(), vec![Action::speak(cron.cron_id)]))
    }

    #[post("/save")]
    fn save(&self, store: ConfigStore, Json(text): Json<String>) -> Result<Json<bool>> {
        store.save(&text)?;
        Ok(Json(true))
    }
}

#[tokio::test]
async fn macro_routes_use_the_wire_contract() -> Result<()> {
    let temp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let app = SkillTest::new::<Sample>(&temp).await?;
    let req = Request::post("/api/save").body(Body::empty())?;
    assert_eq!(app.request(req).await.status(), 401);
    app.post("/api/save", "hello").await?;
    app.post("/config/reload", json!({})).await?;
    let voice = |text: &str| json!({"text":text,"device_id":"d","session_id":"s","dialog_id":"t"});
    assert_eq!(
        app.post("/invoke/voice", voice("pass")).await?,
        json!({"handled":false})
    );
    assert_eq!(
        app.post("/invoke/voice", voice("quiet")).await?,
        json!({"handled":true})
    );
    assert_eq!(
        app.post("/invoke/voice", voice("ask")).await?,
        json!({"handled":true,"actions":[{"type":"speak","text":"hello","expect_reply":{"timeout_secs":25}}]})
    );
    for text in ["invalid", "sequence"] {
        assert!(app.post("/invoke/voice", voice(text)).await.is_err());
    }
    let cron = |id: &str| json!({"cron_id":id,"triggered_at":"2026-01-01T00:00:00Z"});
    assert_eq!(
        app.post("/invoke/cron", cron("first")).await?,
        json!({"actions":[]})
    );
    assert_eq!(
        app.post("/invoke/cron", cron("second")).await?,
        json!({"device_id":"default","actions":[{"type":"speak","text":"second"}]})
    );
    assert!(app.post("/invoke/cron", cron("unknown")).await.is_err());
    let media = app
        .post(
            "/invoke/media",
            json!({"device_id":"d","session_id":"m","event":"track_finished"}),
        )
        .await?;
    assert_eq!(media["actions"][0]["type"], "play_media");
    assert!(app.post("/invoke/media",json!({"device_id":"d","session_id":"m","event":"focus_lost","reason":"stopped_by_user"})).await.is_err());
    let event: Value = app
        .post(
            "/invoke/event",
            json!({"device_id":"d","event":"finished","status":"idle"}),
        )
        .await?;
    assert_eq!(event, json!({"actions":[{"type":"pause"}]}));
    std::fs::write(temp.join("config.json"), "bad json")?;
    assert!(app.post("/config/reload", json!({})).await.is_err());
    assert_eq!(
        app.post("/invoke/voice", voice("ask")).await?["actions"][0]["text"],
        "hello"
    );
    std::fs::remove_dir_all(temp)?;
    Ok(())
}
