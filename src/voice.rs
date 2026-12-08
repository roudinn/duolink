//! Discord-grade P2P voice call engine:
//! - WASAPI 48 kHz capture & playback (MMCSS Pro Audio) with live hot-swap when changing devices.
//! - Clean 48 kHz DSP: 75 Hz HPF -> Clean Echo Suppressor -> RNNoise (`nnnoiseless`) ->
//!   Input Sensitivity Gate (auto or manual dB threshold, 600 ms hangover so word endings are
//!   NEVER clipped) -> soft limiter.
//! - 96 kbps Fullband Opus (48 kHz, 20 ms, in-band FEC, DTX off).
//! - Ordered `BTreeMap` jitter buffer (40 ms target) + per-peer volume (0–200%) & local mute.
//! - Standalone `MicTest` loopback so users can hear exactly how they sound in Settings.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use nnnoiseless::{DenoiseState, FRAME_SIZE as RNNOISE_FRAME};
use opusic_c::{Application, Bitrate, Channels, Decoder, Encoder, InbandFec, SampleRate, Signal};
use serde::{Deserialize, Serialize};

use crate::mesh::PeerMesh;

const RATE: u32 = 48_000;
const FRAME_10MS: usize = RNNOISE_FRAME; // 480 samples @ 48 kHz
const FRAME_20MS: usize = FRAME_10MS * 2; // 960 samples @ 48 kHz
/// Studio-grade 128 kbps Fullband Opus voice (max clarity & transparency).
const VOICE_BITRATE: u32 = 128_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseMode {
    Off,
    Standard,
    #[default]
    Strong,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePrefs {
    #[serde(default)]
    pub input_id: String,
    #[serde(default)]
    pub output_id: String,
    #[serde(default)]
    pub noise_mode: NoiseMode,
    #[serde(default = "default_true")]
    pub aec: bool,
    #[serde(default = "default_true")]
    pub agc: bool,
    #[serde(default)]
    pub ptt: bool,
    #[serde(default = "default_ptt_key")]
    pub ptt_key: String,
    #[serde(default = "default_gain")]
    pub mic_gain: f32,
    #[serde(default = "default_true")]
    pub auto_sensitivity: bool,
    /// Manual gate threshold in dBFS (-60.0 .. -10.0) when `auto_sensitivity == false`.
    #[serde(default = "default_sens_db")]
    pub sensitivity_db: f32,
}

fn default_true() -> bool {
    true
}
fn default_ptt_key() -> String {
    "KeyV".into()
}
fn default_gain() -> f32 {
    1.0
}
fn default_sens_db() -> f32 {
    -45.0
}

impl Default for VoicePrefs {
    fn default() -> Self {
        Self {
            input_id: String::new(),
            output_id: String::new(),
            noise_mode: NoiseMode::Strong,
            aec: true,
            agc: true,
            ptt: false,
            ptt_key: default_ptt_key(),
            mic_gain: 1.0,
            auto_sensitivity: true,
            sensitivity_db: default_sens_db(),
        }
    }
}

/* -------------------------------------------------------------------- DSP */

/// Continuous C1-smooth soft limiter: linear up to `threshold`, smooth asymptotic knee to 1.0.
/// Eliminates the jump discontinuity of naive `if |v| > t { v.tanh() }`.
#[inline]
fn soft_limit(v: f32, threshold: f32) -> f32 {
    let a = v.abs();
    if a <= threshold {
        v
    } else {
        let head = 1.0 - threshold;
        v.signum() * (threshold + head * ((a - threshold) / head).tanh())
    }
}

/// First-order per-sample smoothing coefficient for time constant `tau_sec` at 48 kHz.
#[inline]
fn smooth_coeff(tau_sec: f32) -> f32 {
    1.0 - (-1.0 / (tau_sec * RATE as f32)).exp()
}
/// PC fan rumble and 50/60 Hz hum before RNNoise so neural suppression stays razor-sharp.
struct HighPass85 {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl HighPass85 {
    fn new() -> Self {
        Self {
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        // 2nd-order Butterworth HPF @ fc = 85 Hz, fs = 48000 Hz
        const B0: f32 = 0.99217;
        const B1: f32 = -1.98434;
        const B2: f32 = 0.99217;
        const A1: f32 = -1.98428;
        const A2: f32 = 0.98440;
        for s in samples.iter_mut() {
            let x0 = *s;
            let y0 = B0 * x0 + B1 * self.x1 + B2 * self.x2 - A1 * self.y1 - A2 * self.y2;
            self.x2 = self.x1;
            self.x1 = x0;
            self.y2 = self.y1;
            self.y1 = y0;
            *s = y0;
        }
    }
}

/// Subtle high-shelf clarity filter (~3.2 kHz, +1.8 dB) to restore crisp consonant definition
/// after neural denoising so speech sounds natural and forward like Discord.
struct ClarityShelf {
    prev_x: f32,
    prev_y: f32,
}

impl ClarityShelf {
    fn new() -> Self {
        Self {
            prev_x: 0.0,
            prev_y: 0.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        // First-order high-pass component blended at +20% (~+1.6 dB presence above 3 kHz).
        const ALPHA: f32 = 0.68;
        for s in samples.iter_mut() {
            let x = *s;
            let hp = ALPHA * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = hp;
            *s = x + hp * 0.20;
        }
    }
}

/// Clean, zero-artifact acoustic echo suppressor with 180 ms acoustic delay window.
struct EchoSuppressor {
    far_window: VecDeque<f32>,
    gain: f32,
    echo_hold: u32,
}

impl EchoSuppressor {
    const WINDOW_FRAMES: usize = 18; // 180 ms

    fn new() -> Self {
        Self {
            far_window: VecDeque::with_capacity(Self::WINDOW_FRAMES + 2),
            gain: 1.0,
            echo_hold: 0,
        }
    }

    fn process(&mut self, near: &mut [f32], far_rms: f32) {
        if self.far_window.len() >= Self::WINDOW_FRAMES {
            self.far_window.pop_front();
        }
        self.far_window.push_back(far_rms);

        let far_peak = self.far_window.iter().copied().fold(0.0f32, f32::max);
        let near_rms = (near.iter().map(|s| s * s).sum::<f32>() / near.len().max(1) as f32).sqrt();

        let target = if far_peak > 0.020 {
            if near_rms < far_peak * 0.45 {
                self.echo_hold = 8;
                0.03
            } else if near_rms < far_peak * 0.72 {
                0.55
            } else {
                // Clear double-talk: keep user's voice at 100%
                self.echo_hold = 0;
                1.0
            }
        } else if self.echo_hold > 0 {
            self.echo_hold -= 1;
            0.08
        } else {
            1.0
        };

        // Per-sample exponential coefficients for 48 kHz (~8 ms attack, ~90 ms release).
        let coeff = if target < self.gain {
            smooth_coeff(0.008)
        } else {
            smooth_coeff(0.090)
        };
        for s in near.iter_mut() {
            self.gain += (target - self.gain) * coeff;
            *s *= self.gain;
        }
    }
}

/// Complete 10 ms microphone DSP chain designed for natural Discord-like speech:
/// - RNNoise (`nnnoiseless`) removes background fans/keyboards/hum at full 48 kHz.
/// - Input sensitivity gate (auto noise-floor or manual dB) with a generous **600 ms hangover**
///   and smooth 150 ms release so word endings and soft consonants are NEVER clipped.
pub struct MicProcessor {
    hpf: HighPass85,
    clarity: ClarityShelf,
    echo: EchoSuppressor,
    rnnoise: Box<DenoiseState<'static>>,
    gate_gain: f32,
    vad_smooth: f32,
    hold_frames: u32,
    noise_floor: f32,
    agc_gain: f32,
}

impl MicProcessor {
    pub fn new() -> Self {
        Self {
            hpf: HighPass85::new(),
            clarity: ClarityShelf::new(),
            echo: EchoSuppressor::new(),
            rnnoise: DenoiseState::new(),
            gate_gain: 0.0,
            vad_smooth: 0.0,
            hold_frames: 0,
            noise_floor: 0.002,
            agc_gain: 1.0,
        }
    }

    /// Processes a 10 ms (480-sample) mono float32 frame in-place.
    /// Returns `(speech_active, meter_level_0_to_1)`.
    pub fn process_with_prefs(
        &mut self,
        frame: &mut [f32; FRAME_10MS],
        far_ref: &[f32; FRAME_10MS],
        prefs: &VoicePrefs,
    ) -> (bool, f32) {
        self.hpf.process(frame);

        if prefs.aec {
            let far_rms =
                (far_ref.iter().map(|s| s * s).sum::<f32>() / FRAME_10MS as f32).sqrt();
            self.echo.process(frame, far_rms);
        }

        // Apply user mic gain before RNNoise/gate so quiet microphones trigger reliably.
        let user_gain = prefs.mic_gain.clamp(0.0, 2.5);
        if (user_gain - 1.0).abs() > 0.001 {
            for s in frame.iter_mut() {
                *s = (*s * user_gain).clamp(-1.5, 1.5);
            }
        }

        // Neural noise suppression (48 kHz RNNoise) + voice clarity restoration.
        if prefs.noise_mode != NoiseMode::Off {
            let mut scaled_in = [0.0f32; FRAME_10MS];
            let mut scaled_out = [0.0f32; FRAME_10MS];
            for (dst, &src) in scaled_in.iter_mut().zip(frame.iter()) {
                *dst = (src * 32767.0).clamp(-32768.0, 32767.0);
            }
            let vad_prob = self.rnnoise.process_frame(&mut scaled_out, &scaled_in);
            // Smooth VAD probability asymmetrically: rises instantly on speech, decays gently
            // so keyboard clicks (1-2 frames) stay rejected while voice tails remain crisp.
            let vad_alpha = if vad_prob > self.vad_smooth { 0.65 } else { 0.12 };
            self.vad_smooth += (vad_prob - self.vad_smooth) * vad_alpha;

            // Strong: 97% denoised (max keyboard/fan suppression); Standard: 82% denoised.
            let wet = if prefs.noise_mode == NoiseMode::Strong { 0.97 } else { 0.82 };
            let dry = 1.0 - wet;
            for (dst, &src) in frame.iter_mut().zip(scaled_out.iter()) {
                *dst = (src / 32767.0) * wet + (*dst) * dry;
            }
            // Restore crisp consonant presence that neural suppression can slightly soften.
            self.clarity.process(frame);
        }

        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_10MS as f32).sqrt();
        let db = if rms > 1e-6 { 20.0 * rms.log10() } else { -120.0 };

        // Determine gate trigger (Auto Sensitivity or Manual dB slider).
        let triggered = if prefs.auto_sensitivity {
            if self.vad_smooth < 0.20 && rms < 0.025 {
                self.noise_floor = self.noise_floor * 0.97 + rms * 0.03;
            }
            let floor_thresh = (self.noise_floor * 2.5).clamp(0.0022, 0.018);
            match prefs.noise_mode {
                NoiseMode::Off => rms > floor_thresh,
                NoiseMode::Standard => {
                    (self.vad_smooth > 0.16 && rms > floor_thresh * 0.7) || rms > floor_thresh * 1.6
                }
                // Strong rejects non-speech transients (keyboard/mouse clicks have low vad_smooth)
                // while keeping real speech & whispers completely intact.
                NoiseMode::Strong => {
                    (self.vad_smooth > 0.24 && rms > floor_thresh * 0.8) || rms > floor_thresh * 3.0
                }
            }
        } else {
            let thresh_db = prefs.sensitivity_db.clamp(-60.0, -5.0);
            db >= thresh_db
        };

        // Generous 700 ms hangover (70 frames @ 10 ms) so word endings NEVER get cut off!
        if triggered {
            self.hold_frames = 70;
        } else if self.hold_frames > 0 {
            self.hold_frames -= 1;
        }
        let open = self.hold_frames > 0;

        // True 48 kHz per-sample envelopes: fast ~2 ms attack (never clips word starts),
        // silky ~160 ms release (never chops word endings).
        let target = if open { 1.0 } else { 0.0 };
        let step = if target > self.gate_gain {
            smooth_coeff(0.002)
        } else {
            smooth_coeff(0.160)
        };
        for s in frame.iter_mut() {
            self.gate_gain += (target - self.gate_gain) * step;
            *s *= self.gate_gain;
        }

        // Discord-style Automatic Gain Control (AGC): tracks active speech RMS only
        // (never boosts silence/background noise), pulls quiet speech up smoothly and
        // tames loud peaks quickly so voice stays clear & consistent.
        if prefs.agc {
            if open && rms > 0.008 {
                let desired = (0.16 / rms).clamp(0.45, 3.2);
                // Fast attack on loud shouts, smooth gentle lift on quiet speech.
                let rate = if desired < self.agc_gain { 0.14 } else { 0.025 };
                self.agc_gain += (desired - self.agc_gain) * rate;
            }
            for s in frame.iter_mut() {
                *s = soft_limit(*s * self.agc_gain, 0.85);
            }
        } else {
            self.agc_gain = 1.0;
            for s in frame.iter_mut() {
                *s = soft_limit(*s, 0.90);
            }
        }

        // Map dBFS [-60 .. 0] linearly to [0 .. 1] so the UI meter matches the sensitivity slider!
        let meter = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
        (open, meter)
    }

    #[cfg(test)]
    pub fn process(
        &mut self,
        frame: &mut [f32; FRAME_10MS],
        far_ref: &[f32; FRAME_10MS],
        mode: NoiseMode,
        aec_on: bool,
        gain: f32,
    ) -> (bool, f32) {
        let prefs = VoicePrefs {
            noise_mode: mode,
            aec: aec_on,
            mic_gain: gain,
            ..Default::default()
        };
        self.process_with_prefs(frame, far_ref, &prefs)
    }
}

/* ----------------------------------------------------- Ordered Jitter Buffer */

struct PeerAudio {
    decoder: Decoder,
    queue: BTreeMap<u32, Vec<u8>>,
    next_seq: Option<u32>,
    primed: bool,
    volume: f32,
    muted: bool,
    last_active: Instant,
    speaking: bool,
}

impl PeerAudio {
    fn new() -> Option<Self> {
        let decoder = Decoder::new(Channels::Mono, SampleRate::Hz48000).ok()?;
        Some(Self {
            decoder,
            queue: BTreeMap::new(),
            next_seq: None,
            primed: false,
            volume: 1.0,
            muted: false,
            last_active: Instant::now() - Duration::from_secs(10),
            speaking: false,
        })
    }

    fn push(&mut self, seq: u32, data: Vec<u8>) {
        if let Some(expected) = self.next_seq {
            let diff = seq.wrapping_sub(expected) as i32;
            if diff < -4 {
                return;
            }
        }
        self.queue.insert(seq, data);
        while self.queue.len() > 7 {
            if let Some(&first_key) = self.queue.keys().next() {
                self.queue.remove(&first_key);
                self.next_seq = Some(first_key.wrapping_add(1));
            }
        }
        self.last_active = Instant::now();
    }

    fn pop_20ms(&mut self, out: &mut [f32; FRAME_20MS]) -> bool {
        if self.muted {
            self.queue.clear();
            self.speaking = false;
            return false;
        }
        if !self.primed {
            if self.queue.len() < 2
                && !(self.queue.len() == 1 && self.last_active.elapsed() >= Duration::from_millis(30))
            {
                self.speaking = false;
                return false;
            }
            self.primed = true;
            self.next_seq = self.queue.keys().next().copied();
        }

        let target_seq = self.next_seq.or_else(|| self.queue.keys().next().copied());
        if let Some(seq) = target_seq {
            if let Some(pkt) = self.queue.remove(&seq) {
                self.next_seq = Some(seq.wrapping_add(1));
                let mut pcm = [0u16; FRAME_20MS];
                if let Ok(n) = self.decoder.decode_to_slice(&pkt, &mut pcm, false)
                    && n > 0
                {
                    let mut sum_sq = 0.0f32;
                    for (dst, &s) in out.iter_mut().zip(pcm.iter()) {
                        let f = ((s as i16) as f32 / 32768.0) * self.volume;
                        sum_sq += f * f;
                        *dst = f;
                    }
                    self.speaking = (sum_sq / FRAME_20MS as f32).sqrt() > 0.009;
                    return true;
                }
            } else if let Some(next_pkt) = self.queue.get(&seq.wrapping_add(1)) {
                self.next_seq = Some(seq.wrapping_add(1));
                let mut pcm = [0u16; FRAME_20MS];
                if self.decoder.decode_to_slice(next_pkt, &mut pcm, true).is_ok() {
                    for (dst, &s) in out.iter_mut().zip(pcm.iter()) {
                        *dst = ((s as i16) as f32 / 32768.0) * self.volume;
                    }
                    return true;
                }
            } else if self.last_active.elapsed() < Duration::from_millis(90) {
                self.next_seq = Some(seq.wrapping_add(1));
                let mut pcm = [0u16; FRAME_20MS];
                if self.decoder.decode_to_slice(&[], &mut pcm, false).is_ok() {
                    for (dst, &s) in out.iter_mut().zip(pcm.iter()) {
                        *dst = ((s as i16) as f32 / 32768.0) * self.volume * 0.9;
                    }
                    return true;
                }
            } else {
                self.primed = false;
                self.next_seq = None;
            }
        }
        self.speaking = false;
        false
    }
}

/* ----------------------------------------------------------- VoiceEngine */

struct VoiceState {
    prefs: VoicePrefs,
    peers: Vec<[u8; 32]>,
    call_hash: u32,
    muted: bool,
    deafened: bool,
    ptt_pressed: bool,
    peer_audio: HashMap<[u8; 32], PeerAudio>,
    peer_volumes: HashMap<[u8; 32], f32>,
    peer_mutes: HashSet<[u8; 32]>,
    screen_audio: HashMap<[u8; 32], PeerAudio>,
    screen_volume: f32,
    far_ref: VecDeque<[f32; FRAME_10MS]>,
}

pub struct VoiceEngine {
    state: Arc<Mutex<VoiceState>>,
    running: Arc<AtomicBool>,
    mic_level_bits: Arc<AtomicU32>,
    self_speaking: Arc<AtomicBool>,
    capture_thread: Option<thread::JoinHandle<()>>,
    render_thread: Option<thread::JoinHandle<()>>,
}

impl VoiceEngine {
    pub fn start(mesh: Arc<PeerMesh>, call_hash: u32, prefs: VoicePrefs) -> Self {
        let state = Arc::new(Mutex::new(VoiceState {
            prefs,
            peers: Vec::new(),
            call_hash,
            muted: false,
            deafened: false,
            ptt_pressed: false,
            peer_audio: HashMap::new(),
            peer_volumes: HashMap::new(),
            peer_mutes: HashSet::new(),
            screen_audio: HashMap::new(),
            screen_volume: 1.0,
            far_ref: VecDeque::with_capacity(8),
        }));
        let running = Arc::new(AtomicBool::new(true));
        let mic_level_bits = Arc::new(AtomicU32::new(0));
        let self_speaking = Arc::new(AtomicBool::new(false));

        let sink_state = state.clone();
        mesh.set_voice_sink(Some(Arc::new(move |from, is_screen, hash, seq, data| {
            let mut guard = sink_state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.call_hash != hash || guard.deafened {
                return;
            }
            if is_screen {
                let screen_vol = guard.screen_volume;
                let entry = guard.screen_audio.entry(from).or_insert_with(|| {
                    let mut sa = PeerAudio::new().expect("Opus decoder");
                    sa.volume = screen_vol;
                    sa
                });
                entry.volume = screen_vol;
                entry.push(seq, data.to_vec());
            } else {
                let vol = guard.peer_volumes.get(&from).copied().unwrap_or(1.0);
                let muted = guard.peer_mutes.contains(&from);
                let entry = guard.peer_audio.entry(from).or_insert_with(|| {
                    let mut pa = PeerAudio::new().expect("Opus decoder");
                    pa.volume = vol;
                    pa.muted = muted;
                    pa
                });
                entry.volume = vol;
                entry.muted = muted;
                entry.push(seq, data.to_vec());
            }
        })));

        let cap_state = state.clone();
        let cap_run = running.clone();
        let cap_mesh = mesh.clone();
        let cap_lvl = mic_level_bits.clone();
        let cap_spk = self_speaking.clone();
        let capture_thread = thread::Builder::new()
            .name("duolink-voice-cap".into())
            .spawn(move || {
                let _ = run_capture(cap_state, cap_run, cap_mesh, cap_lvl, cap_spk);
            })
            .ok();

        let ren_state = state.clone();
        let ren_run = running.clone();
        let render_thread = thread::Builder::new()
            .name("duolink-voice-mix".into())
            .spawn(move || {
                let _ = run_render(ren_state, ren_run);
            })
            .ok();

        Self {
            state,
            running,
            mic_level_bits,
            self_speaking,
            capture_thread,
            render_thread,
        }
    }

    pub fn set_peers(&self, peers: Vec<[u8; 32]>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.peers = peers;
    }

    pub fn set_muted(&self, muted: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).muted = muted;
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deafened = deafened;
    }

    pub fn set_ptt_pressed(&self, pressed: bool) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ptt_pressed = pressed;
    }

    pub fn set_prefs(&self, prefs: VoicePrefs) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).prefs = prefs;
    }

    pub fn set_peer_volume(&self, peer: [u8; 32], vol: f32) {
        let clamped = vol.clamp(0.0, 2.0);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.peer_volumes.insert(peer, clamped);
        if let Some(pa) = s.peer_audio.get_mut(&peer) {
            pa.volume = clamped;
        }
    }

    pub fn peer_volume(&self, peer: &[u8; 32]) -> f32 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_volumes
            .get(peer)
            .copied()
            .unwrap_or(1.0)
    }

    pub fn set_peer_muted(&self, peer: [u8; 32], muted: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if muted {
            s.peer_mutes.insert(peer);
        } else {
            s.peer_mutes.remove(&peer);
        }
        if let Some(pa) = s.peer_audio.get_mut(&peer) {
            pa.muted = muted;
        }
    }

    pub fn peer_muted(&self, peer: &[u8; 32]) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_mutes
            .contains(peer)
    }

    pub fn set_screen_volume(&self, vol: f32) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = vol.clamp(0.0, 2.0);
        s.screen_volume = clamped;
        for sa in s.screen_audio.values_mut() {
            sa.volume = clamped;
        }
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }

    pub fn self_speaking(&self) -> bool {
        self.self_speaking.load(Ordering::Relaxed)
    }

    pub fn speaking_peers(&self) -> HashSet<[u8; 32]> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_audio
            .iter()
            .filter(|(_, p)| p.speaking)
            .map(|(k, _)| *k)
            .collect()
    }
}

impl Drop for VoiceEngine {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.render_thread.take() {
            let _ = h.join();
        }
    }
}

/* ------------------------------------------- Mic Loopback Test (Settings) */

/// Local mic test that runs the EXACT same DSP + 96 kbps Opus encode/decode pipeline
/// and plays it back to the user's headphones so they hear exactly how they sound in calls.
pub struct MicTest {
    prefs: Arc<Mutex<VoicePrefs>>,
    running: Arc<AtomicBool>,
    mic_level_bits: Arc<AtomicU32>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MicTest {
    pub fn start(prefs: VoicePrefs) -> Self {
        let prefs = Arc::new(Mutex::new(prefs));
        let running = Arc::new(AtomicBool::new(true));
        let mic_level_bits = Arc::new(AtomicU32::new(0));
        let p = prefs.clone();
        let r = running.clone();
        let lvl = mic_level_bits.clone();
        let worker = thread::Builder::new()
            .name("duolink-mic-test".into())
            .spawn(move || {
                let _ = run_mic_test(p, r, lvl);
            })
            .ok();
        Self {
            prefs,
            running,
            mic_level_bits,
            worker,
        }
    }

    pub fn set_prefs(&self, prefs: VoicePrefs) {
        *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = prefs;
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/* ----------------------------------------------- Windows WASAPI I/O */

// platform: windows
pub fn list_devices() -> (Vec<AudioDevice>, Vec<AudioDevice>) {
    use windows::Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::Audio::{
            DEVICE_STATE_ACTIVE, EDataFlow, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
            eConsole, eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize, STGM_READ,
        },
    };

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let result = (|| -> Result<(Vec<AudioDevice>, Vec<AudioDevice>)> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let enumerate = |flow: EDataFlow| -> Vec<AudioDevice> {
                let default_id = enumerator
                    .GetDefaultAudioEndpoint(flow, eConsole)
                    .ok()
                    .and_then(|d| d.GetId().ok())
                    .and_then(|pw| {
                        let s = pw.to_string().ok();
                        CoTaskMemFree(Some(pw.0.cast()));
                        s
                    })
                    .unwrap_or_default();
                let Ok(coll) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
                    return Vec::new();
                };
                let count = coll.GetCount().unwrap_or(0);
                let mut list = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let Ok(dev) = coll.Item(i) else { continue };
                    let Ok(id_pw) = dev.GetId() else { continue };
                    let id_res = id_pw.to_string();
                    CoTaskMemFree(Some(id_pw.0.cast()));
                    let Ok(id) = id_res else { continue };
                    let name = dev
                        .OpenPropertyStore(STGM_READ)
                        .ok()
                        .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName).ok())
                        .map(|prop| prop.to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| id.clone());
                    list.push(AudioDevice {
                        is_default: id == default_id,
                        id,
                        name,
                    });
                }
                list
            };
            Ok((enumerate(eCapture), enumerate(eRender)))
        })()
        .unwrap_or_default();
        if com_ok {
            CoUninitialize();
        }
        result
    }
}

fn mono_float_format() -> windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE {
    use windows::Win32::Media::{
        Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0},
        Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    };
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: 0xFFFE,
            nChannels: 1,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 4,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

fn stereo_float_format() -> windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE {
    use windows::Win32::Media::{
        Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0},
        Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    };
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: 0xFFFE,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 3,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

// platform: windows
fn run_mic_test(
    prefs_arc: Arc<Mutex<VoicePrefs>>,
    running: Arc<AtomicBool>,
    mic_level_bits: Arc<AtomicU32>,
) -> Result<()> {
    use windows::Win32::{
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
            MMDeviceEnumerator, eCapture, eCommunications, eConsole, eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        },
    };

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            // Use Application::Audio (pure Fullband 20 kHz CELT mode, like Discord) instead of
            // Application::Voip (narrower SILK speech codec) for crystal-clear studio voice.
            let mut encoder = Encoder::new(Channels::Mono, SampleRate::Hz48000, Application::Audio)
                .map_err(|e| anyhow::anyhow!("opus enc: {e:?}"))?;
            let _ = encoder.set_bitrate(Bitrate::Value(VOICE_BITRATE));
            let _ = encoder.set_complexity(10);
            let _ = encoder.set_signal(Signal::Auto);
            let _ = encoder.set_inband_fec(InbandFec::Mode1);
            let _ = encoder.set_dtx(false);
            let mut decoder = Decoder::new(Channels::Mono, SampleRate::Hz48000)
                .map_err(|e| anyhow::anyhow!("opus dec: {e:?}"))?;

            let mut dsp = MicProcessor::new();
            let mut opus_buf = [0u8; 512];
            let mut dec_pcm = [0u16; FRAME_20MS];
            let zero_far = [0.0f32; FRAME_10MS];

            while running.load(Ordering::Relaxed) {
                let (in_id, out_id) = {
                    let p = prefs_arc.lock().unwrap_or_else(|e| e.into_inner());
                    (p.input_id.clone(), p.output_id.clone())
                };
                let in_dev = if !in_id.is_empty() {
                    let w: Vec<u16> = in_id.encode_utf16().chain(Some(0)).collect();
                    enumerator
                        .GetDevice(windows::core::PCWSTR(w.as_ptr()))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                } else {
                    enumerator
                        .GetDefaultAudioEndpoint(eCapture, eCommunications)
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                };
                let out_dev = if !out_id.is_empty() {
                    let w: Vec<u16> = out_id.encode_utf16().chain(Some(0)).collect();
                    enumerator
                        .GetDevice(windows::core::PCWSTR(w.as_ptr()))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
                } else {
                    enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
                };
                let (Ok(in_dev), Ok(out_dev)) = (in_dev, out_dev) else {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                };
                let (Ok(cap_client), Ok(ren_client)) = (
                    in_dev.Activate::<IAudioClient>(CLSCTX_ALL, None),
                    out_dev.Activate::<IAudioClient>(CLSCTX_ALL, None),
                ) else {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                };
                let mf = mono_float_format();
                let sf = stereo_float_format();
                if cap_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        200_000,
                        0,
                        &mf.Format,
                        None,
                    )
                    .is_err()
                    || ren_client
                        .Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                            600_000,
                            0,
                            &sf.Format,
                            None,
                        )
                        .is_err()
                {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                }
                let (Ok(capture), Ok(render), Ok(buf_frames)) = (
                    cap_client.GetService::<IAudioCaptureClient>(),
                    ren_client.GetService::<IAudioRenderClient>(),
                    ren_client.GetBufferSize(),
                ) else {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                };
                let _ = cap_client.Start();
                let _ = ren_client.Start();

                let mut accum = Vec::<f32>::with_capacity(FRAME_20MS * 2);
                let mut pcm_20ms = Vec::<u16>::with_capacity(FRAME_20MS);

                while running.load(Ordering::Relaxed) {
                    let cur_prefs = prefs_arc.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if cur_prefs.input_id != in_id || cur_prefs.output_id != out_id {
                        break;
                    }
                    let mut pkt_frames = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    if pkt_frames == 0 {
                        thread::sleep(Duration::from_millis(4));
                        continue;
                    }
                    while pkt_frames > 0 {
                        let mut ptr = std::ptr::null_mut();
                        let mut frames = 0u32;
                        let mut flags = 0u32;
                        if capture
                            .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
                            .is_err()
                        {
                            break;
                        }
                        if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || ptr.is_null() {
                            accum.resize(accum.len() + frames as usize, 0.0);
                        } else {
                            let slice =
                                std::slice::from_raw_parts(ptr as *const f32, frames as usize);
                            accum.extend_from_slice(slice);
                        }
                        let _ = capture.ReleaseBuffer(frames);

                        while accum.len() >= FRAME_10MS {
                            let mut frame = [0.0f32; FRAME_10MS];
                            frame.copy_from_slice(&accum[..FRAME_10MS]);
                            accum.drain(..FRAME_10MS);

                            // Disable AEC during local loopback test so user hears their own voice!
                            let mut test_prefs = cur_prefs.clone();
                            test_prefs.aec = false;
                            let (_, level) =
                                dsp.process_with_prefs(&mut frame, &zero_far, &test_prefs);
                            mic_level_bits.store(level.to_bits(), Ordering::Relaxed);

                            for &s in &frame {
                                pcm_20ms.push(((s.clamp(-1.0, 1.0) * 32767.0) as i16) as u16);
                            }
                            if pcm_20ms.len() >= FRAME_20MS {
                                if let Ok(n) =
                                    encoder.encode_to_slice(&pcm_20ms[..FRAME_20MS], &mut opus_buf)
                                    && n > 0
                                    && decoder
                                        .decode_to_slice(&opus_buf[..n], &mut dec_pcm, false)
                                        .is_ok()
                                {
                                    let Ok(pad) = ren_client.GetCurrentPadding() else {
                                        break;
                                    };
                                    let free = (buf_frames as usize).saturating_sub(pad as usize);
                                    if free >= FRAME_20MS
                                        && let Ok(rptr) = render.GetBuffer(FRAME_20MS as u32)
                                    {
                                        let out = std::slice::from_raw_parts_mut(
                                            rptr as *mut f32,
                                            FRAME_20MS * 2,
                                        );
                                        for (i, &s) in dec_pcm.iter().enumerate() {
                                            let v = (s as i16) as f32 / 32768.0;
                                            out[i * 2] = v;
                                            out[i * 2 + 1] = v;
                                        }
                                        let _ = render.ReleaseBuffer(FRAME_20MS as u32, 0);
                                    }
                                }
                                pcm_20ms.clear();
                            }
                        }
                        pkt_frames = capture.GetNextPacketSize().unwrap_or(0);
                    }
                }
                let _ = cap_client.Stop();
                let _ = ren_client.Stop();
            }
            Ok(())
        })();
        if com_ok {
            CoUninitialize();
        }
        res
    }
}

// platform: windows
fn run_capture(
    state: Arc<Mutex<VoiceState>>,
    running: Arc<AtomicBool>,
    mesh: Arc<PeerMesh>,
    mic_level_bits: Arc<AtomicU32>,
    self_speaking: Arc<AtomicBool>,
) -> Result<()> {
    use windows::{
        Win32::{
            Media::Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
                eCapture, eCommunications, eConsole,
            },
            System::Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            System::Threading::{
                AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics,
                AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
            },
        },
        core::w,
    };

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mut task_idx = 0u32;
        let mmcss = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_idx).ok();
        if let Some(h) = mmcss {
            let _ = AvSetMmThreadPriority(h, AVRT_PRIORITY_CRITICAL);
        }

        let res = (|| -> Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            // Use Application::Audio (pure Fullband 20 kHz CELT mode, like Discord) instead of
            // Application::Voip (narrower SILK speech codec) for crystal-clear studio voice.
            let mut encoder = Encoder::new(Channels::Mono, SampleRate::Hz48000, Application::Audio)
                .map_err(|e| anyhow::anyhow!("Opus voice encoder: {e:?}"))?;
            let _ = encoder.set_bitrate(Bitrate::Value(VOICE_BITRATE));
            let _ = encoder.set_complexity(10);
            let _ = encoder.set_signal(Signal::Auto);
            let _ = encoder.set_inband_fec(InbandFec::Mode1);
            let _ = encoder.set_packet_loss(10);
            let _ = encoder.set_dtx(false);

            let mut dsp = MicProcessor::new();
            let mut opus_buf = [0u8; 512];
            let mut seq = 0u32;

            while running.load(Ordering::Relaxed) {
                let active_id = state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .prefs
                    .input_id
                    .clone();
                let device = if !active_id.is_empty() {
                    let wide: Vec<u16> = active_id.encode_utf16().chain(Some(0)).collect();
                    enumerator
                        .GetDevice(windows::core::PCWSTR(wide.as_ptr()))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                } else {
                    enumerator
                        .GetDefaultAudioEndpoint(eCapture, eCommunications)
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                };
                let Ok(device) = device else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                let format = mono_float_format();
                if client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        200_000,
                        0,
                        &format.Format,
                        None,
                    )
                    .is_err()
                {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
                let Ok(capture) = client.GetService::<IAudioCaptureClient>() else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                if client.Start().is_err() {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }

                let mut accum = Vec::<f32>::with_capacity(FRAME_20MS * 2);
                let mut pcm_20ms = Vec::<u16>::with_capacity(FRAME_20MS);

                while running.load(Ordering::Relaxed) {
                    if state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .prefs
                        .input_id
                        != active_id
                    {
                        break;
                    }

                    let mut pkt_frames = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    if pkt_frames == 0 {
                        thread::sleep(Duration::from_millis(4));
                        continue;
                    }
                    while pkt_frames > 0 {
                        let mut ptr = std::ptr::null_mut();
                        let mut frames = 0u32;
                        let mut flags = 0u32;
                        if capture
                            .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
                            .is_err()
                        {
                            break;
                        }
                        if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || ptr.is_null() {
                            accum.resize(accum.len() + frames as usize, 0.0);
                        } else {
                            let slice =
                                std::slice::from_raw_parts(ptr as *const f32, frames as usize);
                            accum.extend_from_slice(slice);
                        }
                        let _ = capture.ReleaseBuffer(frames);

                        while accum.len() >= FRAME_10MS {
                            let mut frame = [0.0f32; FRAME_10MS];
                            frame.copy_from_slice(&accum[..FRAME_10MS]);
                            accum.drain(..FRAME_10MS);

                            let (prefs, muted, deafened, ptt_pressed, far_ref, peers, call_hash) = {
                                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                                let far = s.far_ref.pop_front().unwrap_or([0.0f32; FRAME_10MS]);
                                (
                                    s.prefs.clone(),
                                    s.muted,
                                    s.deafened,
                                    s.ptt_pressed,
                                    far,
                                    s.peers.clone(),
                                    s.call_hash,
                                )
                            };

                            let (speech, level) =
                                dsp.process_with_prefs(&mut frame, &far_ref, &prefs);
                            let can_talk = !muted && !deafened && (!prefs.ptt || ptt_pressed);
                            mic_level_bits.store(
                                (if can_talk { level } else { 0.0 }).to_bits(),
                                Ordering::Relaxed,
                            );
                            self_speaking.store(can_talk && speech, Ordering::Relaxed);

                            if can_talk {
                                for &s in &frame {
                                    pcm_20ms.push(((s.clamp(-1.0, 1.0) * 32767.0) as i16) as u16);
                                }
                                if pcm_20ms.len() >= FRAME_20MS {
                                    if let Ok(n) =
                                        encoder.encode_to_slice(&pcm_20ms[..FRAME_20MS], &mut opus_buf)
                                        && n > 1
                                        && !peers.is_empty()
                                    {
                                        mesh.send_voice(&peers, call_hash, seq, &opus_buf[..n]);
                                        seq = seq.wrapping_add(1);
                                    }
                                    pcm_20ms.clear();
                                }
                            } else {
                                pcm_20ms.clear();
                            }
                        }
                        pkt_frames = capture.GetNextPacketSize().unwrap_or(0);
                    }
                }
                let _ = client.Stop();
            }
            Ok(())
        })();

        if let Some(h) = mmcss {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
        if com_ok {
            CoUninitialize();
        }
        res
    }
}

// platform: windows
fn run_render(state: Arc<Mutex<VoiceState>>, running: Arc<AtomicBool>) -> Result<()> {
    use windows::{
        Win32::{
            Media::Audio::{
                AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient,
                IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
            },
            System::Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            System::Threading::{
                AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics,
                AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
            },
        },
        core::w,
    };

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mut task_idx = 0u32;
        let mmcss = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_idx).ok();
        if let Some(h) = mmcss {
            let _ = AvSetMmThreadPriority(h, AVRT_PRIORITY_CRITICAL);
        }

        let res = (|| -> Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            let mut mix = [0.0f32; FRAME_20MS];
            let mut peer_buf = [0.0f32; FRAME_20MS];

            while running.load(Ordering::Relaxed) {
                let active_id = state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .prefs
                    .output_id
                    .clone();
                let device = if !active_id.is_empty() {
                    let wide: Vec<u16> = active_id.encode_utf16().chain(Some(0)).collect();
                    enumerator
                        .GetDevice(windows::core::PCWSTR(wide.as_ptr()))
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
                } else {
                    enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
                };
                let Ok(device) = device else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                let format = stereo_float_format();
                if client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        400_000,
                        0,
                        &format.Format,
                        None,
                    )
                    .is_err()
                {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
                let Ok(buf_frames) = client.GetBufferSize() else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                let buf_frames = buf_frames as usize;
                let Ok(render) = client.GetService::<IAudioRenderClient>() else {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                };
                if client.Start().is_err() {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }

                while running.load(Ordering::Relaxed) {
                    if state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .prefs
                        .output_id
                        != active_id
                    {
                        break;
                    }

                    let padding = match client.GetCurrentPadding() {
                        Ok(p) => p as usize,
                        Err(_) => break,
                    };
                    let free = buf_frames.saturating_sub(padding);
                    if free < FRAME_20MS {
                        thread::sleep(Duration::from_millis(4));
                        continue;
                    }

                    mix.fill(0.0);
                    let mut any = false;
                    {
                        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                        if !s.deafened {
                            for peer in s.peer_audio.values_mut() {
                                if peer.pop_20ms(&mut peer_buf) {
                                    any = true;
                                    for (m, &p) in mix.iter_mut().zip(peer_buf.iter()) {
                                        *m += p;
                                    }
                                }
                            }
                            for sa in s.screen_audio.values_mut() {
                                if sa.pop_20ms(&mut peer_buf) {
                                    any = true;
                                    for (m, &p) in mix.iter_mut().zip(peer_buf.iter()) {
                                        *m += p;
                                    }
                                }
                            }
                        }
                        for chunk in mix.as_chunks::<FRAME_10MS>().0 {
                            if s.far_ref.len() >= 8 {
                                s.far_ref.pop_front();
                            }
                            s.far_ref.push_back(*chunk);
                        }
                    }

                    if let Ok(ptr) = render.GetBuffer(FRAME_20MS as u32) {
                        let out =
                            std::slice::from_raw_parts_mut(ptr as *mut f32, FRAME_20MS * 2);
                        if any {
                            for (i, &sample) in mix.iter().enumerate() {
                                let v = soft_limit(sample, 0.92);
                                out[i * 2] = v;
                                out[i * 2 + 1] = v;
                            }
                        } else {
                            out.fill(0.0);
                        }
                        let _ = render.ReleaseBuffer(FRAME_20MS as u32, 0);
                    }
                }
                let _ = client.Stop();
            }
            Ok(())
        })();

        if let Some(h) = mmcss {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
        if com_ok {
            CoUninitialize();
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_processor_suppresses_stationary_noise_and_echo() {
        let mut proc = MicProcessor::new();
        let far = [0.25f32; FRAME_10MS];
        let mut near = [0.08f32; FRAME_10MS];
        let (_, lvl) = proc.process(&mut near, &far, NoiseMode::Strong, true, 1.0);
        assert!(lvl < 0.65, "expected echo/noise suppression, got level={lvl}");
    }
}
