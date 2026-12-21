use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::time::MissedTickBehavior;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use xa_skill_sdk::prelude::*;
use xa_skill_sdk::AudioSessionEvent;

const SAMPLE_RATE: u32 = 16_000;
const FRAME_MS: u64 = 20;
const FRAME_BYTES: usize = 320 * 2;
const START_NOISE_FLOOR: f32 = 0.012;
const CAPTURE_THRESHOLD_MIN: f32 = 0.035;
const BARGE_THRESHOLD_MIN: f32 = 0.04;
const SPEECH_CONFIRM_MS: u64 = 30;
const SILENCE_END_MS: u64 = 500;
const BARGE_IN_MS: u64 = 60;
const MAX_CAPTURE_BYTES: usize = SAMPLE_RATE as usize * 2 * 5;
const MIN_CAPTURE_BYTES: usize = 1_600;
/// Give the speaker AEC time to converge after playback starts before treating
/// residual speaker output as near-end speech (barge-in).
const PLAYBACK_START_GUARD: Duration = Duration::from_millis(850);
/// Ignore the speaker tail/reverb after the last queued output chunk was sent.
const PLAYBACK_END_GUARD: Duration = Duration::from_millis(500);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

struct DemoState {
    /// 20ms output chunks waiting to be sent to the speaker.
    playback: VecDeque<Vec<u8>>,
    playing: bool,
    capturing: bool,
    capture: Vec<u8>,
    pending_start: Vec<u8>,
    pending_peak_rms: f32,
    speech_run_ms: u64,
    last_speech_len: usize,
    capture_peak_rms: f32,
    silence_ms: u64,
    barge_ms: u64,
    noise_floor: f32,
    playback_source_rms: f32,
    echo_peak_rms: f32,
    echo_checked: bool,
    barge_suppressed: bool,
    guard_until: Instant,
    last_activity: Instant,
}

impl DemoState {
    fn new(now: Instant) -> Self {
        Self {
            playback: VecDeque::new(),
            playing: false,
            capturing: false,
            capture: Vec::new(),
            pending_start: Vec::new(),
            pending_peak_rms: 0.0,
            speech_run_ms: 0,
            last_speech_len: 0,
            capture_peak_rms: 0.0,
            silence_ms: 0,
            barge_ms: 0,
            noise_floor: START_NOISE_FLOOR,
            playback_source_rms: 0.0,
            echo_peak_rms: 0.0,
            echo_checked: false,
            barge_suppressed: false,
            guard_until: now,
            last_activity: now,
        }
    }

    #[cfg(test)]
    fn enqueue_tone(&mut self, freq: f32, duration_ms: u64, amplitude: f32) {
        let pcm = synthesize_tone(freq, duration_ms, amplitude);
        self.enqueue_pcm(&pcm);
    }

    fn enqueue_pcm(&mut self, pcm: &[u8]) {
        for chunk in pcm.chunks(FRAME_BYTES) {
            let even_len = chunk.len() & !1;
            if even_len > 0 {
                self.playback.push_back(chunk[..even_len].to_vec());
            }
        }
    }

    fn start_capture(&mut self, pcm: &[u8], rms: f32, now: Instant) {
        self.capturing = true;
        self.capture.clear();
        self.capture.extend_from_slice(pcm);
        self.pending_start.clear();
        self.pending_peak_rms = 0.0;
        self.last_speech_len = self.capture.len();
        self.capture_peak_rms = rms;
        self.silence_ms = 0;
        self.barge_ms = 0;
        self.last_activity = now;
    }

    fn finalize_capture(&mut self, now: Instant) {
        self.capturing = false;
        self.speech_run_ms = 0;
        self.capture.truncate(self.last_speech_len);
        let bytes = self.capture.len();
        if bytes < MIN_CAPTURE_BYTES {
            debug!(bytes, "ignored short audio fragment");
            self.capture.clear();
            self.silence_ms = 0;
            return;
        }
        let pcm = std::mem::take(&mut self.capture);
        let source_rms = self.capture_peak_rms;
        self.enqueue_pcm(&pcm);
        self.playing = !self.playback.is_empty();
        self.playback_source_rms = source_rms.max(0.02);
        self.echo_peak_rms = 0.0;
        self.echo_checked = false;
        self.barge_suppressed = false;
        self.silence_ms = 0;
        self.barge_ms = 0;
        self.guard_until = now + PLAYBACK_START_GUARD;
        self.last_activity = now;
        info!(
            bytes,
            source_rms = source_rms,
            queued_ms = self.playback.len() as u64 * FRAME_MS,
            "loopback utterance queued"
        );
    }

    /// Feed one canonical 16 kHz mono S16_LE uplink chunk.
    /// Returns `true` when full-duplex barge-in should cancel current playback.
    fn handle_uplink(&mut self, pcm: &[u8], now: Instant) -> bool {
        let even_len = pcm.len() & !1;
        if even_len == 0 {
            return false;
        }
        let pcm = &pcm[..even_len];
        let rms = pcm_rms(pcm);
        if now < self.guard_until {
            if self.playing {
                self.echo_peak_rms = self.echo_peak_rms.max(rms);
            }
            if rms < self.noise_floor {
                self.noise_floor = (self.noise_floor * 0.98 + rms * 0.02).clamp(0.0005, 0.08);
            }
            return false;
        }
        if self.playing {
            if !self.echo_checked {
                self.echo_checked = true;
                // Speaker AEC is expected to remove most of our own playback from the
                // uplink. If loud echo is still present after the start guard, degrade
                // to half-duplex for this playback rather than falsely barging in on
                // ourselves and re-capturing a truncated fragment.
                if self.echo_peak_rms > self.playback_source_rms * 0.20 {
                    self.barge_suppressed = true;
                    debug!(
                        echo_peak_rms = self.echo_peak_rms,
                        playback_source_rms = self.playback_source_rms,
                        "uncancelled playback echo detected; barge-in disabled for this output"
                    );
                }
            }
            if !self.barge_suppressed {
                let barge_threshold = (self.noise_floor * 6.0)
                    .max(BARGE_THRESHOLD_MIN)
                    .max(self.playback_source_rms * 0.35);
                if rms > barge_threshold {
                    self.barge_ms = self.barge_ms.saturating_add(pcm_duration_ms(pcm));
                    if self.barge_ms >= BARGE_IN_MS {
                        self.playback.clear();
                        self.playing = false;
                        self.start_capture(pcm, rms, now);
                        return true;
                    }
                } else {
                    self.barge_ms = 0;
                }
            }
            return false;
        }

        let duration_ms = pcm_duration_ms(pcm);
        let capture_threshold = (self.noise_floor * 3.0).max(CAPTURE_THRESHOLD_MIN);
        if self.capturing {
            if rms > capture_threshold {
                self.capture.extend_from_slice(pcm);
                self.speech_run_ms = self.speech_run_ms.saturating_add(duration_ms);
                if self.speech_run_ms >= SPEECH_CONFIRM_MS {
                    self.last_speech_len = self.capture.len();
                    self.capture_peak_rms = self.capture_peak_rms.max(rms);
                    self.silence_ms = 0;
                }
            } else {
                self.capture.extend_from_slice(pcm);
                self.speech_run_ms = 0;
                self.silence_ms = self.silence_ms.saturating_add(duration_ms);
            }
            if self.silence_ms >= SILENCE_END_MS || self.capture.len() >= MAX_CAPTURE_BYTES {
                self.finalize_capture(now);
            }
        } else if rms > capture_threshold {
            self.pending_start.extend_from_slice(pcm);
            self.pending_peak_rms = self.pending_peak_rms.max(rms);
            self.speech_run_ms = self.speech_run_ms.saturating_add(duration_ms);
            if self.speech_run_ms >= SPEECH_CONFIRM_MS {
                let pending = std::mem::take(&mut self.pending_start);
                let peak = self.pending_peak_rms;
                self.start_capture(&pending, peak, now);
                debug!(rms, threshold = capture_threshold, "speech started");
            }
        } else {
            self.pending_start.clear();
            self.pending_peak_rms = 0.0;
            self.speech_run_ms = 0;
            self.noise_floor = (self.noise_floor * 0.95 + rms * 0.05).clamp(0.002, 0.03);
        }
        false
    }
}

fn pcm_rms(pcm: &[u8]) -> f32 {
    if pcm.len() < 2 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for chunk in pcm.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
        sum += sample * sample;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64).sqrt() as f32
    }
}

fn pcm_duration_ms(pcm: &[u8]) -> u64 {
    let samples = (pcm.len() / 2) as u64;
    (samples * 1000 / SAMPLE_RATE as u64).max(1)
}

#[cfg(test)]
fn synthesize_tone(freq: f32, duration_ms: u64, amplitude: f32) -> Vec<u8> {
    let samples = (SAMPLE_RATE as u64 * duration_ms / 1000).max(1) as usize;
    let fade = (samples / 8).max(1);
    let mut out = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let t = i as f32 / SAMPLE_RATE as f32;
        let edge = if i < fade {
            i as f32 / fade as f32
        } else if i >= samples - fade {
            (samples - 1 - i) as f32 / fade as f32
        } else {
            1.0
        };
        let value = (2.0 * std::f32::consts::PI * freq * t).sin() * amplitude * edge;
        let sample = (value.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

struct SessionEntry {
    device_id: String,
    duplex: &'static str,
    stop_tx: watch::Sender<bool>,
}

struct SessionGuard {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    session_id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
    }
}

struct RealtimeDemo {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl RealtimeDemo {
    fn request_stop_all(&self) -> usize {
        let senders: Vec<watch::Sender<bool>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|entry| entry.stop_tx.clone())
            .collect();
        let count = senders.len();
        for tx in senders {
            let _ = tx.send(true);
        }
        count
    }
}

const START_KEYWORD: &str = "开始实时对话";

#[xa_skill]
impl RealtimeDemo {
    #[init]
    async fn new() -> Result<Self> {
        Ok(Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    #[on_voice]
    fn voice(&self, req: Voice) -> Option<Vec<Action>> {
        if req.in_session {
            return None;
        }
        let text = req.text.trim();
        if text.contains(START_KEYWORD) {
            return Some(vec![Action::open_audio_session()]);
        }
        None
    }

    #[on_audio_session]
    async fn audio(&self, mut session: AudioSession) -> Result<()> {
        let duplex = session.duplex();
        let duplex_label = match duplex {
            AudioDuplex::Full => "full",
            AudioDuplex::Half => "half",
        };
        let session_id = session.session_id().to_string();
        let device_id = session.device_id().to_string();
        let (stop_tx, mut stop_rx) = watch::channel(false);
        {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    session_id.clone(),
                    SessionEntry {
                        device_id: device_id.clone(),
                        duplex: duplex_label,
                        stop_tx,
                    },
                );
        }
        let _guard = SessionGuard {
            sessions: Arc::clone(&self.sessions),
            session_id: session_id.clone(),
        };
        let writer = session.writer();
        info!(
            %session_id,
            %device_id,
            ?duplex,
            "realtime demo audio session started"
        );
        session.configure_output(SAMPLE_RATE, 1, "S16_LE").await?;

        let mut state = DemoState::new(Instant::now());

        let mut interval = tokio::time::interval(Duration::from_millis(FRAME_MS));
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        info!(%session_id, "realtime demo stop requested; ending session");
                        let _ = writer.end().await;
                        break;
                    }
                }
                event = session.recv() => {
                    match event {
                        Some(AudioSessionEvent::Pcm(pcm)) => {
                            let now = Instant::now();
                            if state.handle_uplink(&pcm, now) {
                                info!("barge-in detected; cancelling playback and capturing new utterance");
                                if let Err(err) = writer.cancel_output().await {
                                    warn!(error = %err, "failed to cancel audio output");
                                    break;
                                }
                            }
                        }
                        Some(AudioSessionEvent::Control(value)) => {
                            debug!(%value, "audio session control frame");
                            if value.get("type").and_then(|v| v.as_str()) == Some("session.end") {
                                break;
                            }
                        }
                        Some(AudioSessionEvent::Closed) | None => break,
                    }
                }
                _ = interval.tick() => {
                    if state.playing {
                        if let Some(chunk) = state.playback.pop_front() {
                            if let Err(err) = writer.send_pcm(chunk).await {
                                warn!(error = %err, "failed to send loopback PCM");
                                break;
                            }
                        }
                        if state.playback.is_empty() {
                            if let Err(err) = writer.output_done().await {
                                warn!(error = %err, "failed to mark output done");
                                break;
                            }
                            state.playing = false;
                            state.barge_ms = 0;
                            let now = Instant::now();
                            state.guard_until = now + PLAYBACK_END_GUARD;
                            state.last_activity = now;
                        }
                    }
                    if !state.playing
                        && !state.capturing
                        && state.last_activity.elapsed() >= IDLE_TIMEOUT
                    {
                        info!("realtime demo idle timeout; ending session");
                        let _ = writer.end().await;
                        break;
                    }
                }
            }
        }
        info!(%session_id, "realtime demo audio session closed");
        Ok(())
    }

    #[get("/status")]
    async fn status(&self) -> Json<serde_json::Value> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sessions: Vec<serde_json::Value> = guard
            .iter()
            .map(|(session_id, entry)| {
                serde_json::json!({
                    "session_id": session_id,
                    "device_id": entry.device_id,
                    "duplex": entry.duplex,
                })
            })
            .collect();
        Json(serde_json::json!({
            "active": !sessions.is_empty(),
            "sessions": sessions,
        }))
    }

    #[post("/stop")]
    async fn stop(&self) -> Json<serde_json::Value> {
        let stopped = self.request_stop_all();
        info!(stopped, "realtime demo stop requested via panel");
        Json(serde_json::json!({ "ok": true, "stopped": stopped }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loud_frame() -> Vec<u8> {
        synthesize_tone(440.0, 20, 0.22)
    }

    fn silent_frame() -> Vec<u8> {
        vec![0u8; FRAME_BYTES]
    }

    #[test]
    fn rms_and_tone_helpers_work() {
        assert_eq!(pcm_rms(&silent_frame()), 0.0);
        let loud = loud_frame();
        assert_eq!(loud.len(), FRAME_BYTES);
        assert!(pcm_rms(&loud) > 0.1);
        assert_eq!(pcm_duration_ms(&loud), 20);
        let tone = synthesize_tone(880.0, 100, 0.1);
        assert_eq!(tone.len(), 1600 * 2);
    }

    #[test]
    fn captures_speech_then_queues_loopback_after_silence() {
        let start = Instant::now();
        let mut state = DemoState::new(start);
        let loud = loud_frame();
        let silent = silent_frame();
        let mut now = start + Duration::from_secs(1);
        assert!(!state.handle_uplink(&loud, now));
        now += Duration::from_millis(20);
        assert!(!state.handle_uplink(&loud, now));
        assert!(state.capturing);
        for _ in 0..10 {
            now += Duration::from_millis(20);
            assert!(!state.handle_uplink(&loud, now));
        }
        for _ in 0..25 {
            now += Duration::from_millis(20);
            state.handle_uplink(&silent, now);
        }
        assert!(!state.capturing);
        assert!(state.playing);
        assert!(!state.playback.is_empty());
        // Leading marker tone + captured frames.
        assert!(state.playback.len() > 10);
    }

    #[test]
    fn speech_during_playback_triggers_barge_in_cancel() {
        let start = Instant::now();
        let mut state = DemoState::new(start);
        state.enqueue_tone(880.0, 1000, 0.12);
        state.playing = true;
        state.playback_source_rms = 0.08;
        state.guard_until = start;
        let loud = loud_frame();
        let mut now = start + Duration::from_secs(1);
        assert!(!state.handle_uplink(&loud, now));
        now += Duration::from_millis(20);
        assert!(!state.handle_uplink(&loud, now));
        now += Duration::from_millis(20);
        assert!(state.handle_uplink(&loud, now));
        assert!(!state.playing);
        assert!(state.playback.is_empty());
        assert!(state.capturing);
    }

    #[test]
    fn playback_start_guard_ignores_early_echo() {
        let start = Instant::now();
        let mut state = DemoState::new(start);
        state.enqueue_tone(880.0, 1000, 0.12);
        state.playing = true;
        state.playback_source_rms = 0.08;
        state.guard_until = start + PLAYBACK_START_GUARD;
        let loud = loud_frame();
        let mut now = start + Duration::from_millis(100);
        for _ in 0..10 {
            assert!(!state.handle_uplink(&loud, now));
            now += Duration::from_millis(20);
        }
        assert!(state.playing);
        assert!(!state.capturing);
        // Loud un-cancelled echo during the guard degrades to half-duplex for this
        // playback instead of letting the speaker barge in on itself.
        now = start + PLAYBACK_START_GUARD + Duration::from_millis(100);
        for _ in 0..10 {
            assert!(!state.handle_uplink(&loud, now));
            now += Duration::from_millis(20);
        }
        assert!(state.playing);
        assert!(!state.capturing);
    }

    #[test]
    fn speech_after_clean_guard_can_barge_in() {
        let start = Instant::now();
        let mut state = DemoState::new(start);
        state.enqueue_tone(880.0, 1000, 0.12);
        state.playing = true;
        state.playback_source_rms = 0.08;
        state.guard_until = start + PLAYBACK_START_GUARD;
        let silent = silent_frame();
        let mut now = start + Duration::from_millis(100);
        for _ in 0..40 {
            assert!(!state.handle_uplink(&silent, now));
            now += Duration::from_millis(20);
        }
        let loud = loud_frame();
        now = start + PLAYBACK_START_GUARD + Duration::from_millis(100);
        for _ in 0..4 {
            if state.handle_uplink(&loud, now) {
                break;
            }
            now += Duration::from_millis(20);
        }
        assert!(!state.playing);
        assert!(state.capturing);
    }

    #[test]
    fn silence_below_threshold_does_not_start_capture() {
        let start = Instant::now();
        let mut state = DemoState::new(start);
        let silent = silent_frame();
        for i in 0..50 {
            assert!(!state.handle_uplink(&silent, start + Duration::from_millis(i * 20)));
        }
        assert!(!state.capturing);
        assert!(!state.playing);
        assert!(state.playback.is_empty());
    }
}
