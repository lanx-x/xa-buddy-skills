//! A standalone executable. The SDK generates main, the HTTP listener and authentication.
use xa_skill_sdk::prelude::*;

struct Greeting;

#[xa_skill]
impl Greeting {
    #[on_voice]
    async fn greet(&self, voice: Voice) -> Option<Vec<Action>> {
        match voice.text.as_str() {
            "你好" => Some(vec![Action::speak("要听音乐吗？").expect_reply()]),
            "不用" if voice.in_session => Some(vec![]),
            _ => None,
        }
    }

    #[post("/announce")]
    async fn announce(
        &self,
        executor: Executor,
        Json(device): Json<String>,
    ) -> Result<Json<ExecutionResult>> {
        let actions = vec![Action::set_volume(30), Action::speak("你好")];
        Ok(Json(executor.execute(&device, actions).await?))
    }
}
