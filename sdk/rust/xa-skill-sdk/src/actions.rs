use super::*;

/// An SDK action is checked when the entire list is returned or submitted.
/// Invalid builder combinations fail the invocation before any side effects.
#[derive(Debug)]
pub struct Action(std::result::Result<VoiceAction, &'static str>);

impl From<VoiceAction> for Action {
    fn from(action: VoiceAction) -> Self {
        Self(Ok(action))
    }
}
impl Action {
    pub fn speak(text: impl Into<String>) -> Self {
        VoiceAction::Speak {
            text: text.into(),
            voice: None,
            expect_reply: None,
        }
        .into()
    }

    /// Attach a native TTS voice id to a `speak` action. Fails during validation on
    /// non-speak actions or empty voice ids.
    pub fn with_voice(self, voice: impl Into<String>) -> Self {
        let voice = voice.into();
        Self(self.0.and_then(|mut action| {
            match &mut action {
                VoiceAction::Speak { voice: slot, .. } => {
                    let trimmed = voice.trim();
                    if trimmed.is_empty() {
                        return Err("voice must not be empty");
                    }
                    *slot = Some(trimmed.to_string());
                    Ok(action)
                }
                _ => Err("voice requires speak"),
            }
        }))
    }

    /// Request a bidirectional audio session with this skill. Only valid as the sole
    /// action of a voice response and requires the `realtime_audio` permission.
    pub fn open_audio_session() -> Self {
        VoiceAction::OpenAudioSession {}.into()
    }
    pub fn play_audio(source: Audio) -> Self {
        VoiceAction::Audio {
            source,
            expect_reply: None,
        }
        .into()
    }
    pub fn play_media(source: Audio) -> Self {
        VoiceAction::PlayMedia {
            source,
            title: String::new(),
            duration_sec: None,
            seek_ms: None,
            resumable: true,
        }
        .into()
    }
    pub fn send_udp(packet: UdpDatagram, via: Option<String>) -> Self {
        VoiceAction::SendUdp { packet, via }.into()
    }
    pub fn pause() -> Self {
        VoiceAction::Pause {}.into()
    }
    pub fn resume() -> Self {
        VoiceAction::Resume {}.into()
    }
    pub fn stop() -> Self {
        VoiceAction::Stop {}.into()
    }
    pub fn set_volume(value: u8) -> Self {
        VoiceAction::SetVolume { value }.into()
    }
    pub fn invoke_skill(skill_id: impl Into<String>, text: impl Into<String>) -> Self {
        VoiceAction::InvokeSkill {
            skill_id: skill_id.into(),
            text: text.into(),
        }
        .into()
    }
    pub fn expect_reply(self) -> Self {
        self.follow_up(None)
    }
    pub fn expect_reply_for(self, timeout: Duration) -> Self {
        self.follow_up(Some(timeout.as_secs()))
    }
    fn follow_up(self, timeout_secs: Option<u64>) -> Self {
        Self(self.0.and_then(|mut action| {
            match &mut action {
                VoiceAction::Speak { expect_reply, .. }
                | VoiceAction::Audio { expect_reply, .. } => {
                    *expect_reply = Some(ExpectReply { timeout_secs })
                }
                _ => return Err("expect_reply requires speak or play_audio"),
            }
            Ok(action)
        }))
    }
}

pub(crate) fn wire(actions: Vec<Action>) -> Result<Vec<VoiceAction>> {
    actions
        .into_iter()
        .map(|a| a.0.map_err(anyhow::Error::msg))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invoke_skill_builder_roundtrips() {
        let response =
            voice_result(Some(vec![Action::invoke_skill("radio", "播放中国之声")])).unwrap();
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({
                "handled": true,
                "actions": [{"type":"invoke_skill","skill_id":"radio","text":"播放中国之声"}]
            })
        );
        let invalid = voice_result(Some(vec![Action::invoke_skill("", "x")]));
        assert!(invalid.is_err());
    }

    #[test]
    fn speak_voice_builders_roundtrip() {
        let response = voice_result(Some(vec![
            Action::speak("你好").with_voice(" XiaoMi_M88 ").expect_reply(),
        ]))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({
                "handled": true,
                "actions": [{
                    "type": "speak",
                    "text": "你好",
                    "voice": "XiaoMi_M88",
                    "expect_reply": {}
                }]
            })
        );
        let plain = voice_result(Some(vec![Action::speak("你好")])).unwrap();
        assert!(serde_json::to_value(&plain).unwrap()["actions"][0]
            .get("voice")
            .is_none());
        assert!(voice_result(Some(vec![Action::pause().with_voice("XiaoMi_M88")])).is_err());
        assert!(voice_result(Some(vec![Action::speak("你好").with_voice("  ")])).is_err());
    }

    #[test]
    fn open_audio_session_builder_is_sole_voice_action() {
        let response = voice_result(Some(vec![Action::open_audio_session()])).unwrap();
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({
                "handled": true,
                "actions": [{"type": "open_audio_session"}]
            })
        );
        assert!(voice_result(Some(vec![
            Action::open_audio_session(),
            Action::speak("hi"),
        ]))
        .is_err());
        assert!(cron_result(Some((
            "default".into(),
            vec![Action::open_audio_session()]
        )))
        .is_err());
    }
}

pub fn voice_result(value: Option<Vec<Action>>) -> Result<VoiceInvokeResponse> {
    let Some(actions) = value else {
        return Ok(VoiceInvokeResponse::default());
    };
    let actions = wire(actions)?;
    if !actions.is_empty() {
        VoiceAction::validate_sequence(&actions).map_err(anyhow::Error::msg)?;
    }
    Ok(VoiceInvokeResponse {
        handled: true,
        actions,
    })
}

pub trait CronOutput {
    fn into_response(self) -> Option<(String, Vec<Action>)>;
}
impl CronOutput for () {
    fn into_response(self) -> Option<(String, Vec<Action>)> {
        None
    }
}
impl CronOutput for Option<(String, Vec<Action>)> {
    fn into_response(self) -> Self {
        self
    }
}
pub fn cron_result(value: impl CronOutput) -> Result<CronInvokeResponse> {
    let Some((id, actions)) = value.into_response() else {
        return Ok(CronInvokeResponse::default());
    };
    anyhow::ensure!(!id.trim().is_empty(), "cron target required");
    let actions = wire(actions)?;
    VoiceAction::validate_non_voice(&actions).map_err(anyhow::Error::msg)?;
    Ok(CronInvokeResponse {
        device_id: Some(id),
        actions,
    })
}
