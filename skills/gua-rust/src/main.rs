use xa_skill_sdk::prelude::*;

#[derive(Default)]
struct GuaSkill;

#[xa_skill]
impl GuaSkill {
    #[init]
    fn init() -> Self {
        Self
    }

    #[on_voice]
    fn on_voice(&self, req: Voice) -> Option<Vec<Action>> {
        let text = req.text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let text = text.trim_end_matches(['。', '！', '？', '!', '?', '.']);
        if req.in_session {
            return matches!(text, "我问你这瓜保熟吗" | "我问你,这瓜保熟吗" | "我问你，这瓜保熟吗")
                .then(|| vec![Action::play_audio(Audio::file("seg2.mp3"))]);
        }
        (text == "这瓜保熟吗").then(|| {
            vec![Action::play_audio(Audio::file("seg1.mp3")).expect_reply()]
        })
    }
}
