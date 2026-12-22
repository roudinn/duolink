//! Voice capture, Opus transport, playback and local microphone tests.
//! WASAPI provides 48 kHz mono samples. DSP runs in 10 ms blocks,
//! with one Opus packet per 20 ms of audio.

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

mod limiter;
use limiter::PeakLimiter;

const RATE: u32 = 48_000;
const FRAME_10MS: usize = RNNOISE_FRAME; // 480 samples @ 48 kHz
const FRAME_20MS: usize = FRAME_10MS * 2; // 960 samples @ 48 kHz
const VOICE_BITRATE: u32 = 128_000;
const MIC_CEILING: f32 = 0.80; // reserve headroom for Opus reconstruction
const OUTPUT_CEILING: f32 = 0.80; // reserve ~2 dB inter-sample headroom for Windows SRC / APOs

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
    /// Softly ducks screen-share audio while anyone in the call is speaking.
    #[serde(default = "default_true")]
    pub ducking: bool,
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
            ducking: true,
        }
    }
}

/* -------------------------------------------------------------------- DSP */

/// First-order per-sample smoothing coefficient for time constant `tau_sec` at 48 kHz.
#[inline]
fn smooth_coeff(tau_sec: f32) -> f32 {
    1.0 - (-1.0 / (tau_sec * RATE as f32)).exp()
}
/// Second-order 120 Hz Butterworth high-pass filter @ 48 kHz: cuts headset-shell touches,
/// cable rubs, desk thumps, PC fan rumble and 50/60 Hz hum before neural suppression.
struct HighPass120 {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl HighPass120 {
    fn new() -> Self {
        Self {
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        // 2nd-order Butterworth HPF @ fc = 120 Hz, fs = 48000 Hz
        const B0: f32 = 0.98895;
        const B1: f32 = -1.97791;
        const B2: f32 = 0.98895;
        const A1: f32 = -1.97779;
        const A2: f32 = 0.97803;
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

/// Gentle 2nd-order Butterworth low-pass filter at 8.5 kHz (48 kHz sample rate).
/// Removes high-frequency USB/headset preamp and RNNoise residual hiss (>8.5 kHz)
/// while keeping speech consonants crystal clear.
struct LowPass8k5 {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl LowPass8k5 {
    fn new() -> Self {
        Self {
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        // 2nd-order Butterworth LPF @ fc = 8500 Hz, fs = 48000 Hz
        const B0: f32 = 0.1706932;
        const B1: f32 = 0.3413864;
        const B2: f32 = 0.1706932;
        const A1: f32 = -0.5410267;
        const A2: f32 = 0.2237993;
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

/// Direct Form I 2nd-order biquad filter (48 kHz, zero allocations).
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    fn peaking(fc: f32, q: f32, gain_db: f32) -> Self {
        let a = 10.0f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * fc / RATE as f32;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos_w0) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha / a) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn high_pass(fc: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * fc / RATE as f32;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() * std::f32::consts::FRAC_1_SQRT_2;
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + cos_w0) * 0.5 / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: (1.0 + cos_w0) * 0.5 / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn high_shelf(fc: f32, gain_db: f32) -> Self {
        let a = 10.0f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * fc / RATE as f32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * (sin_w0 * std::f32::consts::FRAC_1_SQRT_2);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        Self {
            b0: (a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha)) / a0,
            b1: (-2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0)) / a0,
            b2: (a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha)) / a0,
            a1: (2.0 * ((a - 1.0) - (a + 1.0) * cos_w0)) / a0,
            a2: ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    #[inline]
    fn tick(&mut self, x0: f32) -> f32 {
        let y0 = self.b0 * x0 + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x0;
        self.y2 = self.y1;
        self.y1 = y0;
        y0
    }
}

/// Transparent, zero-hiss vocal polish active in `Strong` mode:
/// subtle 2-band natural EQ (+1.0 dB warmth @ 160 Hz, -1.2 dB boxiness @ 380 Hz).
/// No high-frequency boost so sibilants and preamp hiss are never accentuated.
struct VoiceEnhancer {
    warmth: Biquad,
    mud_cut: Biquad,
}

impl VoiceEnhancer {
    fn new() -> Self {
        Self {
            warmth: Biquad::peaking(160.0, 0.80, 1.0),
            mud_cut: Biquad::peaking(380.0, 1.00, -1.2),
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            let x = self.warmth.tick(*s);
            *s = self.mud_cut.tick(x);
        }
    }
}

/// Search for a delayed copy of the actual playback signal, never infer echo
/// from the relative volume of two people. The reference is voice-only.
struct EchoSuppressor {
    reference: Vec<f32>,
    coarse: Vec<f32>,
    high_pass: HighPass120,
    last_idx: usize,
    last_gain: f32,
}

impl EchoSuppressor {
    const STRIDE: usize = 6; // search at 8 kHz, then refine at 48 kHz
    const HISTORY: usize = 27 * FRAME_10MS; // current frame + 260 ms of delay
    const XFADE: usize = 96; // 2 ms raised-cosine boundary crossfade (eliminates 100 Hz switching crackle)

    fn new() -> Self {
        Self {
            reference: vec![0.0; Self::HISTORY],
            coarse: vec![0.0; Self::HISTORY / Self::STRIDE],
            high_pass: HighPass120::new(),
            last_idx: 0,
            last_gain: 0.0,
        }
    }

    fn fade_out_previous(&mut self, near: &mut [f32; FRAME_10MS]) {
        if self.last_gain.abs() <= 1e-6 {
            self.last_gain = 0.0;
            return;
        }
        let prev_ref = &self.reference[self.last_idx..self.last_idx + Self::XFADE];
        for (i, (mic, &echo)) in near.iter_mut().take(Self::XFADE).zip(prev_ref).enumerate() {
            let w = 0.5 + 0.5 * (std::f32::consts::PI * i as f32 / Self::XFADE as f32).cos();
            *mic -= self.last_gain * echo * w;
        }
        self.last_gain = 0.0;
    }

    fn downsample(frame: &[f32], output: &mut [f32]) {
        for (src, dst) in frame.as_chunks::<{ Self::STRIDE }>().0.iter().zip(output) {
            *dst = src.iter().sum::<f32>() / Self::STRIDE as f32;
        }
    }

    /// Return the best normalized correlation squared, offset and signed gain.
    fn best_match(near: &[f32], history: &[f32]) -> (f32, usize, f32) {
        let power = near.iter().map(|x| x * x).sum::<f32>();
        let min_power = 0.006_f32.powi(2) * near.len() as f32;
        let mut best = (0.0, 0, 0.0);
        if power < 1e-8 {
            return best;
        }
        let mut energy = history[..near.len()].iter().map(|x| x * x).sum::<f32>();
        for (i, candidate) in history.windows(near.len()).enumerate() {
            if i > 0 {
                let added = candidate[near.len() - 1];
                let removed = history[i - 1];
                energy += added * added - removed * removed;
            }
            if energy < min_power {
                continue;
            }
            let dot = near.iter().zip(candidate).map(|(a, b)| a * b).sum::<f32>();
            let score = dot * dot / (energy * power);
            if score > best.0 {
                best = (score, i, dot / energy);
            }
        }
        best
    }

    fn process(&mut self, near: &mut [f32; FRAME_10MS], far: &[f32; FRAME_10MS]) {
        const SMALL: usize = FRAME_10MS / EchoSuppressor::STRIDE;
        self.reference.copy_within(FRAME_10MS.., 0);
        let last = &mut self.reference[Self::HISTORY - FRAME_10MS..];
        last.copy_from_slice(far);
        // Match the phase response already applied to the microphone.
        self.high_pass.process(last);
        self.coarse.copy_within(SMALL.., 0);
        Self::downsample(last, &mut self.coarse[Self::HISTORY / Self::STRIDE - SMALL..]);

        let mut small = [0.0; SMALL];
        Self::downsample(near, &mut small);
        let (score, offset, _) = Self::best_match(&small, &self.coarse);
        if score < 0.45 {
            self.fade_out_previous(near);
            return;
        }
        let center = offset * Self::STRIDE;
        let start = center.saturating_sub(Self::STRIDE);
        let end = (center + FRAME_10MS + Self::STRIDE).min(Self::HISTORY);
        let (score, offset, gain) = Self::best_match(near, &self.reference[start..end]);
        if score < 0.64 || gain.abs() > 0.95 {
            self.fade_out_previous(near);
            return;
        }
        // Subtract only the correlated component, crossfading smoothly across the
        // first 2 ms from the previous frame's tap so echo gating never clicks at
        // 10 ms boundaries when multiple speakers talk over each other.
        let new_idx = start + offset;
        let new_ref = &self.reference[new_idx..new_idx + FRAME_10MS];
        let had_prev = self.last_gain.abs() > 1e-6;
        let prev_idx = self.last_idx;
        let prev_gain = self.last_gain;
        for (i, mic) in near.iter_mut().enumerate() {
            if i < Self::XFADE {
                let w = 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / Self::XFADE as f32).cos();
                let old_e = if had_prev { prev_gain * self.reference[prev_idx + i] } else { 0.0 };
                let new_e = gain * new_ref[i];
                *mic -= old_e * (1.0 - w) + new_e * w;
            } else {
                *mic -= gain * new_ref[i];
            }
        }
        self.last_idx = new_idx;
        self.last_gain = gain;
    }
}

/// Estimates fraction of frame energy above ~300 Hz (human speech formants vs low-freq
/// headset-shell touches, cable rubs & desk thumps).
fn speech_band_ratio(samples: &[f32]) -> f32 {
    const ALPHA: f32 = 0.961; // 1st-order HPF @ ~300 Hz, fs = 48 kHz
    let mut prev_x = 0.0f32;
    let mut prev_y = 0.0f32;
    let mut total_e = 1e-12f32;
    let mut speech_e = 0.0f32;
    for &x in samples {
        let y = ALPHA * (prev_y + x - prev_x);
        prev_x = x;
        prev_y = y;
        total_e += x * x;
        speech_e += y * y;
    }
    (speech_e / total_e).clamp(0.0, 1.0)
}

/// Fast high-frequency transient suppressor (>2.2 kHz) that shaves sharp mouse clicks and
/// mechanical keyboard clacks even while the user is actively speaking, without touching
/// the warm vocal body (<2.2 kHz) so voice stays 100% natural and non-robotic.
struct ClickSuppressor {
    lp1: f32,
    lp2: f32,
    fast_env: f32,
    slow_env: f32,
    gain: f32,
}

impl ClickSuppressor {
    fn new() -> Self {
        Self {
            lp1: 0.0,
            lp2: 0.0,
            fast_env: 0.0,
            slow_env: 0.005,
            gain: 1.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        // Cascaded 2-pole LPF (~1.4 kHz @ 48 kHz) separates warm vocal body (`low`) from
        // sharp mechanical click/clack transients (`high = x - low`).
        const LP_ALPHA: f32 = 0.16;
        let fast_c = smooth_coeff(0.0005); // 0.5 ms: catches micro-clicks instantly
        let slow_c = smooth_coeff(0.035);  // 35 ms: tracks natural vocal consonant envelope
        let duck_atk = smooth_coeff(0.0003);
        let duck_rel = smooth_coeff(0.012);

        for s in samples.iter_mut() {
            let x = *s;
            self.lp1 += LP_ALPHA * (x - self.lp1);
            self.lp2 += LP_ALPHA * (self.lp1 - self.lp2);
            let low = self.lp2;
            let hp = x - low;

            let abs_hp = hp.abs();
            self.fast_env += (abs_hp - self.fast_env) * fast_c;
            // Only a real impulse may trigger: sibilants ("с", "ш", "ф") also
            // live in the high band but rise far slower than a 0.5 ms click.
            // The old 3.4x / 0.014 gate caught ordinary consonants and ducked
            // them, which made speech sound lispy and washed out.
            let is_click = self.fast_env > self.slow_env * 6.0 && self.fast_env > 0.04;
            if !is_click {
                self.slow_env += (abs_hp - self.slow_env) * slow_c;
                if self.slow_env < 0.004 {
                    self.slow_env = 0.004;
                }
            }

            let target_gain = if is_click {
                (self.slow_env / self.fast_env).clamp(0.25, 0.55)
            } else {
                1.0
            };
            let gc = if target_gain < self.gain { duck_atk } else { duck_rel };
            self.gain += (target_gain - self.gain) * gc;

            // Recombine untouched vocal body + de-clicked high band.
            *s = low + hp * self.gain;
        }
    }
}

/// Filters, speech gate and gain control for 10 ms microphone frames.
pub struct MicProcessor {
    hpf: HighPass120,
    lpf: LowPass8k5,
    declick: ClickSuppressor,
    enhancer: VoiceEnhancer,
    echo: EchoSuppressor,
    rnnoise: Box<DenoiseState<'static>>,
    gate_gain: f32,
    vad_smooth: f32,
    speech_streak: u8,
    hold_frames: u32,
    noise_floor: f32,
    speech_rms_ema: f32,
    agc_gain: f32,
    input_limiter: PeakLimiter<1>,
    output_limiter: PeakLimiter<1>,
}

impl MicProcessor {
    pub fn new() -> Self {
        Self {
            hpf: HighPass120::new(),
            lpf: LowPass8k5::new(),
            declick: ClickSuppressor::new(),
            enhancer: VoiceEnhancer::new(),
            echo: EchoSuppressor::new(),
            rnnoise: DenoiseState::new(),
            gate_gain: 0.0,
            vad_smooth: 0.0,
            speech_streak: 0,
            hold_frames: 0,
            noise_floor: 0.0015,
            speech_rms_ema: 0.035,
            agc_gain: 1.0,
            input_limiter: PeakLimiter::new(0.99),
            output_limiter: PeakLimiter::new(MIC_CEILING),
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
        // Keep invalid device values out of the stateful filters.
        for sample in frame.iter_mut() {
            if !sample.is_finite() {
                *sample = 0.0;
            }
        }
        // Measure raw >300 Hz speech-formant ratio BEFORE 120 Hz HPF strips low-frequency thumps:
        // headset-shell touches/bumps have massive <250 Hz energy (low ratio), whereas even quiet
        // human speech has strong formant energy >300 Hz.
        let raw_speech_ratio = speech_band_ratio(frame);

        self.hpf.process(frame);

        if prefs.aec {
            self.echo.process(frame, far_ref);
        }

        // Apply user mic gain before RNNoise/gate so quiet microphones trigger reliably.
        let user_gain = prefs.mic_gain.clamp(0.0, 2.5);
        if (user_gain - 1.0).abs() > 0.001 {
            for s in frame.iter_mut() {
                *s *= user_gain;
            }
        }

        // Shave sharp mouse/keyboard click transients BEFORE RNNoise in Strong mode so clicks
        // are never heard even while actively talking.
        if prefs.noise_mode == NoiseMode::Strong {
            self.declick.process(frame);
        }

        // RNNoise expects 16-bit scale, even though its samples are floats.
        // Control boosted peaks before conversion instead of clipping the waveform.
        let mut vad_prob = 1.0f32;
        if prefs.noise_mode != NoiseMode::Off {
            self.input_limiter.process([frame]);
            let mut scaled_in = [0.0f32; FRAME_10MS];
            let mut stage1_out = [0.0f32; FRAME_10MS];
            for (dst, &src) in scaled_in.iter_mut().zip(frame.iter()) {
                *dst = src * 32767.0;
            }
            vad_prob = self.rnnoise.process_frame(&mut stage1_out, &scaled_in);
            for (dst, &src) in frame.iter_mut().zip(stage1_out.iter()) {
                *dst = src / 32767.0;
            }
            self.lpf.process(frame);
            let vad_alpha = if vad_prob > self.vad_smooth { 0.55 } else { 0.14 };
            self.vad_smooth += (vad_prob - self.vad_smooth) * vad_alpha;
        } else {
            self.input_limiter.clear_input(0);
            self.vad_smooth = 1.0;
        }

        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_10MS as f32).sqrt();
        let db = if rms > 1e-6 { 20.0 * rms.log10() } else { -120.0 };

        // Near-field threshold derived from the user's own close-mic speech level:
        // quiet close-mic speech (~-51 dBFS / 0.0028 RMS) opens cleanly, while distant
        // more distant sounds attenuated by RNNoise stay below threshold.
        let near_field_open = (self.speech_rms_ema * 0.12).clamp(0.0028, 0.014);

        // Hysteresis gate: strict on OPENING (rejects headset bumps & distant TikTok),
        // gentle on HOLDING (preserves natural speech tails & quiet endings).
        let is_currently_open = self.hold_frames > 0;
        let triggered = if prefs.auto_sensitivity {
            if self.vad_smooth < 0.18 && rms < 0.015 {
                self.noise_floor = self.noise_floor * 0.97 + rms * 0.03;
            }
            let floor_thresh = (self.noise_floor * 2.3).clamp(0.0022, 0.012);
            match prefs.noise_mode {
                NoiseMode::Off => rms > floor_thresh,
                NoiseMode::Standard => {
                    if is_currently_open {
                        self.vad_smooth > 0.16 && rms > floor_thresh * 0.65
                    } else {
                        vad_prob > 0.28 && rms > floor_thresh.max(near_field_open * 0.65)
                    }
                }
                NoiseMode::Strong => {
                    let open_floor = floor_thresh.max(near_field_open);
                    if is_currently_open {
                        // Gentle hold so quiet speech and word endings never chop off.
                        self.vad_smooth > 0.16 && rms > open_floor * 0.32
                    } else {
                        // Balanced near-field open: 2 consecutive speech frames (20 ms) with neural
                        // confidence + raw pre-HPF speech-band (>300 Hz) formant check rejects
                        // headset-shell touches/thumps & distant background while catching quiet speech.
                        if vad_prob > 0.36 && rms > open_floor && raw_speech_ratio > 0.32 {
                            self.speech_streak = self.speech_streak.saturating_add(1);
                        } else {
                            self.speech_streak = 0;
                        }
                        self.speech_streak >= 2
                    }
                }
            }
        } else {
            let thresh_db = prefs.sensitivity_db.clamp(-60.0, -5.0);
            if prefs.noise_mode == NoiseMode::Strong && !is_currently_open {
                db >= thresh_db && vad_prob > 0.35
            } else {
                db >= thresh_db
            }
        };

        if triggered {
            self.hold_frames = 30; // 300 ms hangover (+ 160 ms smooth release = natural tails without open-mic hiss)
            // Adapt near-field speech level only on confident, loud close-mic speech.
            if vad_prob > 0.65 && rms > near_field_open * 1.15 {
                self.speech_rms_ema = self.speech_rms_ema * 0.97 + rms * 0.03;
            }
        } else if self.hold_frames > 0 {
            self.hold_frames -= 1;
            if self.hold_frames == 0 {
                self.speech_streak = 0;
            }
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

        if prefs.noise_mode == NoiseMode::Strong {
            self.enhancer.process(frame);
        }

        // Ramp AGC changes across the frame. Cap boost at 1.65x and relax toward 1.0 during
        // silence so quiet preamp/RNNoise hiss is never amplified across multi-user calls.
        let previous = self.agc_gain;
        if !prefs.agc {
            self.agc_gain = 1.0;
        } else if open && self.vad_smooth > 0.42 && rms > near_field_open * 1.1 {
            let desired = (0.13 / rms).clamp(0.45, 1.65);
            let rate = if desired < previous { 0.14 } else { 0.024 };
            self.agc_gain += (desired - previous) * rate;
        } else if !open {
            self.agc_gain += (1.0 - previous) * 0.015;
        }
        let slope = (self.agc_gain - previous) / FRAME_10MS as f32;
        for (i, sample) in frame.iter_mut().enumerate() {
            *sample *= previous + slope * i as f32;
        }
        self.output_limiter.process([frame]);
        if user_gain == 0.0 {
            self.output_limiter.clear_input(0);
            frame.fill(0.0);
            return (false, 0.0);
        }

        // Meter reflects post-gate audible signal so user sees clean silence on touches/background.
        let out_rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_10MS as f32).sqrt();
        let out_db = if out_rms > 1e-6 { 20.0 * out_rms.log10() } else { -120.0 };
        let meter = ((out_db + 60.0) / 60.0).clamp(0.0, 1.0);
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

/// Reduce only sustained, dominant sibilance on one decoded voice.
/// A parallel bell keeps the dry response exact outside those passages.
struct DeEsser {
    bell: Biquad,
    amount: f32,
}

impl DeEsser {
    fn new() -> Self {
        Self { bell: Biquad::peaking(4300.0, 0.75, -7.5), amount: 0.0 }
    }

    fn process(&mut self, pcm: &mut [f32; FRAME_20MS]) {
        const STEP: usize = FRAME_10MS / 5;
        let mut band = [0.0; STEP];
        for block in pcm.as_chunks_mut::<STEP>().0 {
            let mut total = 0.0;
            let mut bright = 0.0;
            for (diff, &sample) in band.iter_mut().zip(block.iter()) {
                *diff = sample - self.bell.tick(sample);
                total += sample * sample;
                bright += *diff * *diff;
            }
            let ratio = bright / (total + STEP as f32 * 0.0015_f32.powi(2));
            let target = ((ratio - 0.135) / 0.12).clamp(0.0, 1.0);
            let rate = if target > self.amount { 0.32 } else { 0.055 };
            let slope = (target - self.amount) * rate / STEP as f32;
            for (sample, diff) in block.iter_mut().zip(band) {
                self.amount += slope;
                *sample -= diff * self.amount;
            }
        }
    }
}

/// Dynamic high-shelf de-hiss on the summed voice bus when 2+ peers talk at once.
/// Uses a dedicated 4.5 kHz Butterworth HPF sidechain detector (immune to mid-band
/// phase-shift leakage) tracking both HF ratio and absolute 4.5–14 kHz buildup so
/// overlapping sibilants, RNNoise fizz and mic hiss never pierce the listener's ears,
/// while leaving solo speech and <3.5 kHz vocal body bit-exact.
struct MultiTalkerDeHiss {
    detector_hp: Biquad,
    shelf: Biquad,
    amount: f32,
}

impl MultiTalkerDeHiss {
    fn new() -> Self {
        Self {
            detector_hp: Biquad::high_pass(4500.0),
            shelf: Biquad::high_shelf(4200.0, -7.5),
            amount: 0.0,
        }
    }

    fn process(&mut self, pcm: &mut [f32; FRAME_20MS], multi_talk: bool) {
        const STEP: usize = FRAME_10MS / 5;
        let mut diff_buf = [0.0f32; STEP];
        for block in pcm.as_chunks_mut::<STEP>().0 {
            let mut total = 0.0f32;
            let mut hf = 0.0f32;
            for (diff, &sample) in diff_buf.iter_mut().zip(block.iter()) {
                let hp = self.detector_hp.tick(sample);
                *diff = sample - self.shelf.tick(sample);
                total += sample * sample;
                hf += hp * hp;
            }
            let target = if multi_talk {
                let ratio = hf / (total + STEP as f32 * 0.0012_f32.powi(2));
                let ratio_drive = ((ratio - 0.06) / 0.12).clamp(0.0, 1.0);
                // When 3-4 loud voices sum, total energy rises proportionally with HF energy,
                // keeping `ratio` flat even as absolute HF harshness doubles (+6 dB).
                // Track true >4.5 kHz RMS too so cumulative multi-talker harshness is always tamed.
                let hf_rms = (hf / STEP as f32).sqrt();
                let abs_drive = ((hf_rms - 0.025) / 0.055).clamp(0.0, 1.0);
                ratio_drive.max(abs_drive)
            } else {
                0.0
            };
            let rate = if target > self.amount { 0.25 } else { 0.045 };
            let slope = (target - self.amount) * rate / STEP as f32;
            for (sample, diff) in block.iter_mut().zip(diff_buf) {
                self.amount += slope;
                *sample -= diff * self.amount;
            }
        }
    }
}

fn voice_encoder() -> Result<Encoder, opusic_c::ErrorCode> {
    let mut encoder = Encoder::new(Channels::Mono, SampleRate::Hz48000, Application::Audio)?;
    encoder.set_bitrate(Bitrate::Value(VOICE_BITRATE))?;
    encoder.set_complexity(10)?;
    encoder.set_signal(Signal::Auto)?;
    encoder.set_inband_fec(InbandFec::Mode1)?;
    encoder.set_packet_loss(0)?;
    encoder.set_dtx(false)?;
    Ok(encoder)
}

// A permanent 10% loss hint forces hybrid coding even on clean links.
// Keep redundancy for relayed or lossy calls, with a hold to avoid mode chatter.
#[derive(Default)]
struct VoiceProtection {
    previous: HashMap<[u8; 32], (u64, u64)>,
    checked: Option<Instant>,
    protect_until: Option<Instant>,
    enabled: bool,
}

impl VoiceProtection {
    fn refresh(&mut self, mesh: &PeerMesh, peers: &[[u8; 32]], encoder: &mut Encoder) {
        let now = Instant::now();
        if self.checked.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return;
        }
        self.checked = Some(now);
        self.previous.retain(|key, _| peers.contains(key));
        for key in peers {
            let lossy = if let Some((sent, lost)) = mesh.voice_delivery(key) {
                self.previous.insert(*key, (sent, lost)).is_some_and(|(s, l)| {
                    let dropped = lost.saturating_sub(l);
                    dropped > 0 && dropped.saturating_mul(100) >= sent.saturating_sub(s)
                })
            } else {
                true
            };
            if lossy {
                self.protect_until = Some(now + Duration::from_secs(6));
            }
        }
        let protect = self.protect_until.is_some_and(|t| t > now);
        if protect != self.enabled && encoder.set_packet_loss(if protect { 10 } else { 0 }).is_ok() {
            self.enabled = protect;
        }
    }
}

/// UI only. Use the incoming level before the user's volume slider and keep
/// the ring lit through quiet syllables, short pauses and missing packets.
#[derive(Default)]
struct SpeechIndicator {
    last_voice: Option<Instant>,
}

impl SpeechIndicator {
    fn active(&self, now: Instant) -> bool {
        self.last_voice.is_some_and(|last| {
            now.saturating_duration_since(last) < Duration::from_millis(320)
        })
    }

    fn observe(&mut self, mean_square: f32, now: Instant) {
        let threshold = if self.active(now) { 0.0045 } else { 0.009 };
        if mean_square > threshold * threshold {
            self.last_voice = Some(now);
        }
    }
}

struct PeerAudio {
    decoder: Decoder,
    queue: BTreeMap<u32, Vec<u8>>,
    next_seq: Option<u32>,
    primed: bool,
    volume: f32,
    last_active: Instant,
    audible: bool,
    indicator: SpeechIndicator,
    de_esser: Option<DeEsser>,
    floor_gain: f32,
    last_sample: f32,
    waiting: u8,
    recovering: bool,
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
            last_active: Instant::now() - Duration::from_secs(10),
            audible: false,
            indicator: SpeechIndicator::default(),
            de_esser: Some(DeEsser::new()),
            floor_gain: 1.0,
            last_sample: 0.0,
            waiting: 0,
            recovering: false,
        })
    }

    fn reset_playout(&mut self) {
        self.queue.clear();
        self.primed = false;
        self.next_seq = None;
        self.waiting = 0;
        self.recovering = true;
        // Keep the speech hold across a short network stall. Mutes clear the peer.
        self.audible = false;
        self.floor_gain = 1.0;
        self.last_sample = 0.0;
        let _ = self.decoder.reset();
        if self.de_esser.is_some() {
            self.de_esser = Some(DeEsser::new());
        }
    }

    fn first_sequence(&self) -> Option<u32> {
        let anchor = self.next_seq.or_else(|| self.queue.keys().next().copied())?;
        self.queue.keys().copied().min_by_key(|s| s.wrapping_sub(anchor) as i32)
    }

    fn push(&mut self, seq: u32, data: Vec<u8>) {
        if let Some(expected) = self.next_seq {
            let diff = seq.wrapping_sub(expected) as i32;
            if self.last_active.elapsed() > Duration::from_secs(2)
                || diff > 20 || (diff < -50 && seq < 3)
            {
                self.reset_playout();
            } else if diff < 0 {
                return;
            }
        }
        // Duplicates (for example during a relay handover) do not extend
        // the playout deadline or overwrite an already queued frame.
        if self.queue.contains_key(&seq) { return; }
        self.queue.insert(seq, data);
        while self.queue.len() > 7 {
            let Some(first) = self.first_sequence() else { break };
            self.queue.remove(&first);
            self.next_seq = Some(first.wrapping_add(1));
            self.recovering = true;
        }
        self.last_active = Instant::now();
    }

    fn pop_20ms(&mut self, out: &mut [f32; FRAME_20MS]) -> bool {
        self.audible = false;
        if !self.primed {
            if self.queue.len() < 2
                && !(self.queue.len() == 1 && self.last_active.elapsed() >= Duration::from_millis(30))
            {
                self.last_sample = 0.0;
                return false;
            }
            self.primed = true;
            self.next_seq = self.first_sequence();
        }

        let Some(mut seq) = self.next_seq else {
            self.last_sample = 0.0;
            return false;
        };
        // An empty queue is not proof of packet loss. Bridge up to 40 ms
        // without moving the sequence cursor past audio still in flight.
        if self.queue.is_empty() {
            if self.waiting >= 2 || self.last_active.elapsed() >= Duration::from_millis(90) {
                self.reset_playout();
                return false;
            }
            self.waiting += 1;
            if self.decoder.decode_float_to_slice(&[], out, false).is_err() {
                self.reset_playout();
                return false;
            }
            if let Some(filter) = &mut self.de_esser {
                filter.process(out);
            }
            let base = self.volume * if self.de_esser.is_some() { self.floor_gain } else { 1.0 };
            let start = if self.waiting == 1 { 1.0 } else { 0.72 };
            let end = if self.waiting == 1 { 0.72 } else { 0.0 };
            for (i, sample) in out.iter_mut().enumerate() {
                *sample *= base * (start + (end - start) * i as f32 / FRAME_20MS as f32);
            }
            self.last_sample = out[FRAME_20MS - 1];
            // Always crossfade back into real audio after ANY PLC frame (including waiting == 1)
            // so the 0.72 -> 1.0 gain step and phase shift never produce an audible crackle.
            self.recovering = true;
            return true;
        }
        if self.waiting > 0 {
            // Skip exactly the frames already concealed, and only if a later
            // packet confirms the gap. A latency step instead expands the queue.
            if let Some(first) = self.first_sequence() {
                seq = seq.wrapping_add(first.wrapping_sub(seq).min(u32::from(self.waiting)));
            }
            self.waiting = 0;
            self.recovering = true;
        }

        // A longer confirmed hole is a discontinuity. Never synthesize a
        // string of repeated syllables while later audio waits in the queue.
        if !self.queue.contains_key(&seq)
            && let Some(first) = self.first_sequence()
            && first.wrapping_sub(seq) > 2
        {
            seq = first;
            self.recovering = true;
            let _ = self.decoder.reset();
        }
        let packet = self.queue.remove(&seq);
        let (data, fec): (&[u8], bool) = if let Some(pkt) = &packet {
            (pkt, false)
        } else if let Some(next) = self.queue.get(&seq.wrapping_add(1)) {
            self.recovering = true;
            (next, true)
        } else {
            self.recovering = true;
            (&[], false)
        };
        self.next_seq = Some(seq.wrapping_add(1));
        let Ok(n) = self.decoder.decode_float_to_slice(data, out, fec) else {
            self.recovering = true;
            self.last_sample = 0.0;
            return false;
        };
        out[n..].fill(0.0);
        if let Some(filter) = &mut self.de_esser {
            filter.process(out);
        }
        let gain = self.volume;
        let mut sum_sq = 0.0;
        for sample in &out[..n] {
            sum_sq += *sample * *sample;
        }
        let mean_square = sum_sq / FRAME_20MS as f32;
        // Soft noise-floor expander for remote voices (not screen audio):
        // smoothly silences sub -51 dBFS mic/RNNoise hiss tails when 3+ mics are open,
        // while leaving all speech (>= -50 dBFS / 0.003 RMS) bit-exact at gain 1.0.
        if self.de_esser.is_some() {
            let rms = mean_square.sqrt();
            let target = ((rms - 0.0012) / 0.0018).clamp(0.0, 1.0);
            let prev = self.floor_gain;
            let next = if target > prev { target } else { prev + (target - prev) * 0.30 };
            let slope = (next - prev) / FRAME_20MS as f32;
            for (i, sample) in out[..n].iter_mut().enumerate() {
                *sample *= gain * (prev + slope * i as f32);
            }
            self.floor_gain = next;
        } else {
            for sample in &mut out[..n] {
                *sample *= gain;
            }
        }
        if self.recovering {
            // 3 ms raised-cosine crossfade from `last_sample` eliminates step clicks
            // after jitter stalls, PLC/FEC frames, or queue drops.
            const XFADE: usize = 144;
            let prev = self.last_sample;
            for (i, sample) in out.iter_mut().take(XFADE).enumerate() {
                let w = 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / XFADE as f32).cos();
                *sample = prev * (1.0 - w) + *sample * w;
            }
            self.recovering = false;
        }
        self.last_sample = if n > 0 { out[n - 1] } else { 0.0 };
        // Don't let Opus loss concealment keep an absent speaker lit.
        if packet.is_some() {
            self.indicator.observe(mean_square, Instant::now());
        }
        self.audible = mean_square * gain * gain > 0.009_f32.powi(2);
        n > 0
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
    peer_screen_volumes: HashMap<[u8; 32], f32>,
    screen_volume: f32,
    duck_gain: f32,
    bus_gain: f32,
    multi_dehiss: MultiTalkerDeHiss,
    limiter: PeakLimiter<2>,
    /// Only play screen-share audio for the stream(s) the user is actively watching
    /// (supports split-view multi-stream while preventing unwanted background stream noise).
    watched_screens: HashSet<[u8; 32]>,
    far_ref: VecDeque<[f32; FRAME_10MS]>,
}

impl VoiceState {
    fn new(call_hash: u32, prefs: VoicePrefs, muted: bool, deafened: bool) -> Self {
        Self {
            prefs,
            peers: Vec::new(),
            call_hash,
            muted,
            deafened,
            ptt_pressed: false,
            peer_audio: HashMap::new(),
            peer_volumes: HashMap::new(),
            peer_mutes: HashSet::new(),
            screen_audio: HashMap::new(),
            peer_screen_volumes: HashMap::new(),
            screen_volume: 1.0,
            duck_gain: 1.0,
            bus_gain: 1.0,
            multi_dehiss: MultiTalkerDeHiss::new(),
            limiter: PeakLimiter::new(OUTPUT_CEILING),
            watched_screens: HashSet::new(),
            far_ref: VecDeque::with_capacity(8),
        }
    }

    fn set_controls(&mut self, muted: bool, deafened: bool) {
        self.muted = muted;
        self.deafened = deafened;
        if deafened {
            // Deafen only the voice channel. A watched stream has its own
            // volume control and must keep playing without a decoder reset.
            self.far_ref.clear();
            self.peer_audio.clear();
            self.limiter.clear_input(0);
        }
    }

    fn push_packet(&mut self, from: [u8; 32], screen: bool, hash: u32, seq: u32, data: &[u8]) {
        if self.call_hash != hash || (self.deafened && !screen) {
            return;
        }
        let (streams, volume) = if screen {
            if !self.watched_screens.contains(&from) {
                return;
            }
            let volume = self.peer_screen_volumes.get(&from).copied().unwrap_or(self.screen_volume);
            (&mut self.screen_audio, volume)
        } else {
            if self.peer_mutes.contains(&from) {
                return;
            }
            let volume = self.peer_volumes.get(&from).copied().unwrap_or(1.0);
            (&mut self.peer_audio, volume)
        };
        let audio = match streams.entry(from) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let Some(mut audio) = PeerAudio::new() else { return };
                if screen { audio.de_esser = None; }
                e.insert(audio)
            }
        };
        audio.volume = volume;
        audio.push(seq, data.to_vec());
    }

    fn mix_20ms(&mut self, mix: &mut [f32; FRAME_20MS]) -> bool {
        mix.fill(0.0);
        let mut any = false;
        let mut samples = [0.0; FRAME_20MS];
        let mut active_voices = 0u32;
        if !self.deafened {
            for peer in self.peer_audio.values_mut() {
                if peer.pop_20ms(&mut samples) {
                    any = true;
                    if peer.audible {
                        active_voices += 1;
                    }
                    for (dst, src) in mix.iter_mut().zip(&samples) {
                        *dst += src;
                    }
                }
            }
        }
        // Smooth multi-talker bus auto-leveler BEFORE de-hiss & peak limiter:
        // leaves solo and normal 2-person talk bit-exact at gain 1.0, while gently
        // cushioning 3+ simultaneous speakers or loud overlapping peaks so the
        // brickwall peak limiter never pumps/modulates harshly on every consonant.
        let prev_bus = self.bus_gain;
        let target_bus = if active_voices >= 2 {
            let bus_rms = (mix.iter().map(|v| v * v).sum::<f32>() / FRAME_20MS as f32).sqrt();
            let count_scale = if active_voices >= 3 {
                (2.0 / active_voices as f32).sqrt().clamp(0.58, 1.0)
            } else {
                1.0
            };
            let rms_scale = if active_voices >= 3 {
                if bus_rms > 0.20 { (0.20 / bus_rms).powf(0.55).clamp(0.52, 1.0) } else { 1.0 }
            } else if bus_rms > 0.24 {
                (0.24 / bus_rms).powf(0.45).clamp(0.68, 1.0)
            } else {
                1.0
            };
            count_scale.min(rms_scale)
        } else {
            1.0
        };
        let bus_alpha = if target_bus < self.bus_gain { 0.30 } else { 0.08 };
        self.bus_gain += (target_bus - self.bus_gain) * bus_alpha;
        if (self.bus_gain - 1.0).abs() < 1e-4 && (prev_bus - 1.0).abs() < 1e-4 {
            self.bus_gain = 1.0;
        } else {
            let bus_slope = (self.bus_gain - prev_bus) / FRAME_20MS as f32;
            for (i, sample) in mix.iter_mut().enumerate() {
                *sample *= prev_bus + bus_slope * i as f32;
            }
        }
        self.multi_dehiss.process(mix, active_voices >= 2);
        let prev_duck = self.duck_gain;
        if self.deafened || self.watched_screens.is_empty() {
            self.duck_gain = 1.0;
        } else {
            let energy = mix.iter().map(|v| v * v).sum::<f32>() / FRAME_20MS as f32;
            let speaking = energy.sqrt() > 0.012 || self.peer_audio.values().any(|p| p.audible);
            let target = if self.prefs.ducking && speaking { 0.42 } else { 1.0 };
            let alpha = if target < self.duck_gain { 0.35 } else { 0.06 };
            self.duck_gain += (target - self.duck_gain) * alpha;
        }
        let mut screens = [0.0; FRAME_20MS];
        for watched in &self.watched_screens {
            if let Some(stream) = self.screen_audio.get_mut(watched)
                && stream.pop_20ms(&mut samples)
            {
                any = true;
                for (dst, src) in screens.iter_mut().zip(&samples) {
                    *dst += src;
                }
            }
        }
        if self.watched_screens.is_empty() {
            self.limiter.clear_input(1);
        } else {
            let slope = (self.duck_gain - prev_duck) / FRAME_20MS as f32;
            for (i, sample) in screens.iter_mut().enumerate() {
                *sample *= prev_duck + slope * i as f32;
            }
        }

        // Limit the complete mix with one shared gain. Save only its actual
        // voice component for echo cancellation, with matching level and delay.
        self.limiter.process([mix, &mut screens]);
        for chunk in mix.as_chunks::<FRAME_10MS>().0 {
            if self.far_ref.len() >= 8 {
                self.far_ref.pop_front();
            }
            self.far_ref.push_back(*chunk);
        }
        for (dst, screen) in mix.iter_mut().zip(screens) {
            *dst += screen;
        }
        any || mix.iter().any(|&s| s != 0.0)
    }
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
    pub fn start(
        mesh: Arc<PeerMesh>, call_hash: u32, prefs: VoicePrefs, muted: bool, deafened: bool,
    ) -> Self {
        let state = Arc::new(Mutex::new(VoiceState::new(call_hash, prefs, muted, deafened)));
        let running = Arc::new(AtomicBool::new(true));
        let mic_level_bits = Arc::new(AtomicU32::new(0));
        let self_speaking = Arc::new(AtomicBool::new(false));

        let sink_state = state.clone();
        mesh.set_voice_sink(Some(Arc::new(move |from, is_screen, hash, seq, data| {
            sink_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_packet(from, is_screen, hash, seq, data);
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
        let active: HashSet<[u8; 32]> = peers.iter().copied().collect();
        s.peer_audio.retain(|k, _| active.contains(k));
        s.screen_audio.retain(|k, _| active.contains(k));
        s.peers = peers;
    }

    pub fn set_controls(&self, muted: bool, deafened: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.set_controls(muted, deafened);
        if muted || deafened {
            self.self_speaking.store(false, Ordering::Relaxed);
            self.mic_level_bits.store(0, Ordering::Relaxed);
        }
    }

    pub fn set_ptt_pressed(&self, pressed: bool) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ptt_pressed = pressed;
    }

    pub fn set_prefs(&self, prefs: VoicePrefs) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.prefs.ptt != prefs.ptt {
            state.ptt_pressed = false;
        }
        state.prefs = prefs;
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
            // Drop old packets and the activity timer before the next unmute.
            s.peer_audio.remove(&peer);
        } else {
            s.peer_mutes.remove(&peer);
        }
    }

    pub fn peer_muted(&self, peer: &[u8; 32]) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_mutes
            .contains(peer)
    }

    pub fn set_peer_screen_volume(&self, peer: [u8; 32], vol: f32) {
        let clamped = vol.clamp(0.0, 2.0);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.peer_screen_volumes.insert(peer, clamped);
        if let Some(sa) = s.screen_audio.get_mut(&peer) {
            sa.volume = clamped;
        }
    }

    pub fn peer_screen_volume(&self, peer: &[u8; 32]) -> f32 {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.peer_screen_volumes
            .get(peer)
            .copied()
            .unwrap_or(s.screen_volume)
    }

    pub fn set_watched_screen(&self, peer: Option<[u8; 32]>) {
        let mut set = HashSet::new();
        if let Some(p) = peer {
            set.insert(p);
        }
        self.set_watched_screens(set);
    }

    pub fn set_watched_screens(&self, peers: HashSet<[u8; 32]>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.watched_screens != peers {
            s.watched_screens = peers;
            let VoiceState {
                screen_audio,
                watched_screens,
                ..
            } = &mut *s;
            for (&k, sa) in screen_audio.iter_mut() {
                if !watched_screens.contains(&k) {
                    sa.reset_playout();
                }
            }
        }
    }

    pub fn reset_peer_screen_audio(&self, peer: &[u8; 32]) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.screen_audio.remove(peer);
    }

    pub fn set_screen_volume(&self, vol: f32) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = vol.clamp(0.0, 2.0);
        let VoiceState {
            screen_audio,
            peer_screen_volumes,
            screen_volume,
            ..
        } = &mut *s;
        *screen_volume = clamped;
        for (peer, sa) in screen_audio.iter_mut() {
            if !peer_screen_volumes.contains_key(peer) {
                sa.volume = clamped;
            }
        }
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }

    pub fn self_speaking(&self) -> bool {
        self.self_speaking.load(Ordering::Relaxed)
    }

    pub fn speaking_peers(&self) -> HashSet<[u8; 32]> {
        let now = Instant::now();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_audio
            .iter()
            .filter(|(_, p)| p.indicator.active(now))
            .map(|(k, _)| *k)
            .collect()
    }

    pub fn peer_recently_active(&self, peer: &[u8; 32], max_age: Duration) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_audio
            .get(peer)
            .is_some_and(|p| p.last_active.elapsed() <= max_age)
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

/// Local mic test that runs the same DSP and Opus pipeline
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

/// RAII 1 ms Windows multimedia timer resolution guard.
/// Without `timeBeginPeriod(1)`, `thread::sleep(2..4 ms)` sleeps 15.625 ms on Windows,
/// causing periodic WASAPI buffer underruns (crackling) and bursty capture jitter.
struct TimePeriodGuard(bool);

impl TimePeriodGuard {
    fn new() -> Self {
        let ok = unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) } == 0;
        Self(ok)
    }
}

impl Drop for TimePeriodGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows_sys::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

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
        let _timer = TimePeriodGuard::new();
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let mut encoder = voice_encoder().map_err(|e| anyhow::anyhow!("opus enc: {e:?}"))?;
            let mut de_esser = DeEsser::new();
            let mut decoder = Decoder::new(Channels::Mono, SampleRate::Hz48000)
                .map_err(|e| anyhow::anyhow!("opus dec: {e:?}"))?;

            let mut dsp = MicProcessor::new();
            let mut opus_buf = [0u8; 512];
            let mut dec_pcm = [0.0; FRAME_20MS];
            let mut monitor_limiter = PeakLimiter::new(OUTPUT_CEILING);
            let zero_far = [0.0f32; FRAME_10MS];
            let default_cap_changed = Arc::new(AtomicBool::new(false));
            let default_ren_changed = Arc::new(AtomicBool::new(false));
            let _watcher = VoiceDeviceWatcherGuard::register(
                &enumerator,
                Some(default_cap_changed.clone()),
                Some(default_ren_changed.clone()),
            );

            while running.load(Ordering::Relaxed) {
                default_cap_changed.store(false, Ordering::Release);
                default_ren_changed.store(false, Ordering::Release);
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
                        600_000,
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
                let mut pcm_20ms = Vec::<f32>::with_capacity(FRAME_20MS);

                'session: while running.load(Ordering::Relaxed) {
                    let cur_prefs = prefs_arc.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if cur_prefs.input_id != in_id
                        || cur_prefs.output_id != out_id
                        || (in_id.is_empty() && default_cap_changed.load(Ordering::Acquire))
                        || (out_id.is_empty() && default_ren_changed.load(Ordering::Acquire))
                    {
                        break 'session;
                    }
                    let mut pkt_frames = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(_) => break 'session,
                    };
                    if pkt_frames == 0 {
                        thread::sleep(Duration::from_millis(2));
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
                            break 'session;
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

                            pcm_20ms.extend_from_slice(&frame);
                            if pcm_20ms.len() >= FRAME_20MS {
                                let encoded_ok = encoder
                                    .encode_float_to_slice(&pcm_20ms[..FRAME_20MS], &mut opus_buf)
                                    .ok()
                                    .filter(|&n| n > 0)
                                    .is_some_and(|n| {
                                        decoder
                                            .decode_float_to_slice(&opus_buf[..n], &mut dec_pcm, false)
                                            .is_ok_and(|samples| samples == FRAME_20MS)
                                    });
                                pcm_20ms.clear();
                                if encoded_ok {
                                    let Ok(pad) = ren_client.GetCurrentPadding() else {
                                        break 'session;
                                    };
                                    let free = (buf_frames as usize).saturating_sub(pad as usize);
                                    if free >= FRAME_20MS {
                                        let Ok(rptr) = render.GetBuffer(FRAME_20MS as u32) else {
                                            break 'session;
                                        };
                                        let out = std::slice::from_raw_parts_mut(
                                            rptr as *mut f32,
                                            FRAME_20MS * 2,
                                        );
                                        de_esser.process(&mut dec_pcm);
                                        monitor_limiter.process([&mut dec_pcm]);
                                        for (i, &v) in dec_pcm.iter().enumerate() {
                                            out[i * 2] = v;
                                            out[i * 2 + 1] = v;
                                        }
                                        if render.ReleaseBuffer(FRAME_20MS as u32, 0).is_err() {
                                            break 'session;
                                        }
                                    }
                                }
                            }
                        }
                        pkt_frames = match capture.GetNextPacketSize() {
                            Ok(n) => n,
                            Err(_) => break 'session,
                        };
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
        let _timer = TimePeriodGuard::new();
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mut task_idx = 0u32;
        let mmcss = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_idx).ok();
        if let Some(h) = mmcss {
            let _ = AvSetMmThreadPriority(h, AVRT_PRIORITY_CRITICAL);
        }

        let res = (|| -> Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            let mut encoder = voice_encoder().map_err(|e| anyhow::anyhow!("opus enc: {e:?}"))?;
            let mut protection = VoiceProtection::default();
            let mut dsp = MicProcessor::new();
            let mut opus_buf = [0u8; 512];
            let mut seq = 0u32;
            let default_cap_changed = Arc::new(AtomicBool::new(false));
            let _watcher = VoiceDeviceWatcherGuard::register(
                &enumerator,
                Some(default_cap_changed.clone()),
                None,
            );

            while running.load(Ordering::Relaxed) {
                default_cap_changed.store(false, Ordering::Release);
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
                        600_000,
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
                let mut pcm_20ms = Vec::<f32>::with_capacity(FRAME_20MS);
                let mut silent_packets: u8 = 0;

                'cap_session: while running.load(Ordering::Relaxed) {
                    if state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .prefs
                        .input_id
                        != active_id
                        || (active_id.is_empty() && default_cap_changed.load(Ordering::Acquire))
                    {
                        break 'cap_session;
                    }

                    let mut pkt_frames = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(_) => break 'cap_session,
                    };
                    if pkt_frames == 0 {
                        thread::sleep(Duration::from_millis(2));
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
                            break 'cap_session;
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

                            let can_talk = !muted && !deafened && (!prefs.ptt || ptt_pressed);
                            // A muted sample must never enter a delayed filter and
                            // reach the encoder when the user resumes talking.
                            if !can_talk {
                                frame.fill(0.0);
                            }
                            let (speech, level) =
                                dsp.process_with_prefs(&mut frame, &far_ref, &prefs);
                            mic_level_bits.store(
                                (if can_talk { level } else { 0.0 }).to_bits(),
                                Ordering::Relaxed,
                            );
                            self_speaking.store(can_talk && speech, Ordering::Relaxed);

                            if can_talk {
                                pcm_20ms.extend_from_slice(&frame);
                                if pcm_20ms.len() >= FRAME_20MS {
                                    let is_silent = !speech && dsp.gate_gain < 0.0005;
                                    if is_silent {
                                        silent_packets = silent_packets.saturating_add(1);
                                    } else {
                                        silent_packets = 0;
                                    }
                                    // Send up to 3 trailing zero frames so receivers flush cleanly
                                    // to silence, then pause transmitting until speech resumes.
                                    if silent_packets <= 3 {
                                        protection.refresh(&mesh, &peers, &mut encoder);
                                        if let Ok(n) =
                                            encoder.encode_float_to_slice(&pcm_20ms[..FRAME_20MS], &mut opus_buf)
                                            && n > 1
                                            && !peers.is_empty()
                                        {
                                            mesh.send_voice(&peers, call_hash, seq, &opus_buf[..n]);
                                            seq = seq.wrapping_add(1);
                                        }
                                    }
                                    pcm_20ms.clear();
                                }
                            } else {
                                dsp.output_limiter.clear_input(0);
                                silent_packets = 4;
                                pcm_20ms.clear();
                            }
                        }
                        pkt_frames = match capture.GetNextPacketSize() {
                            Ok(n) => n,
                            Err(_) => break 'cap_session,
                        };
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
        let _timer = TimePeriodGuard::new();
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
            let default_ren_changed = Arc::new(AtomicBool::new(false));
            let _watcher = VoiceDeviceWatcherGuard::register(
                &enumerator,
                None,
                Some(default_ren_changed.clone()),
            );

            while running.load(Ordering::Relaxed) {
                default_ren_changed.store(false, Ordering::Release);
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
                        800_000,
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

                // Keep 30–50 ms of buffered audio ahead of the DAC inside the 80 ms ring:
                // low voice latency while completely immune to 15–25 ms Windows scheduler stalls.
                let target_pad = (FRAME_20MS + FRAME_10MS).min(buf_frames.saturating_sub(FRAME_20MS));

                while running.load(Ordering::Relaxed) {
                    if active_id.is_empty() && default_ren_changed.load(Ordering::Acquire) {
                        break;
                    }

                    let padding = match client.GetCurrentPadding() {
                        Ok(p) => p as usize,
                        Err(_) => break,
                    };
                    let free = buf_frames.saturating_sub(padding);
                    if padding > target_pad || free < FRAME_20MS {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }

                    // Decode and mix BEFORE locking WASAPI's render buffer so GetBuffer -> ReleaseBuffer
                    // holds the hardware audio buffer for microseconds only.
                    let (device_changed, any) = {
                        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                        if s.prefs.output_id != active_id {
                            (true, false)
                        } else {
                            (false, s.mix_20ms(&mut mix))
                        }
                    };
                    if device_changed {
                        break;
                    }

                    let Ok(ptr) = render.GetBuffer(FRAME_20MS as u32) else { break };
                    let out = std::slice::from_raw_parts_mut(ptr as *mut f32, FRAME_20MS * 2);
                    if any {
                        for (stereo, sample) in out.as_chunks_mut::<2>().0.iter_mut().zip(&mix) {
                            stereo.fill(*sample);
                        }
                    } else {
                        out.fill(0.0);
                    }
                    if render.ReleaseBuffer(FRAME_20MS as u32, 0).is_err() {
                        break;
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

#[windows::core::implement(windows::Win32::Media::Audio::IMMNotificationClient)]
struct VoiceDeviceWatcher {
    cap_changed: Option<Arc<AtomicBool>>,
    ren_changed: Option<Arc<AtomicBool>>,
}

impl windows::Win32::Media::Audio::IMMNotificationClient_Impl for VoiceDeviceWatcher_Impl {
    fn OnDeviceStateChanged(
        &self,
        _: &windows::core::PCWSTR,
        _: windows::Win32::Media::Audio::DEVICE_STATE,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: windows::Win32::Media::Audio::EDataFlow,
        role: windows::Win32::Media::Audio::ERole,
        _: &windows::core::PCWSTR,
    ) -> windows::core::Result<()> {
        use windows::Win32::Media::Audio::{eCapture, eCommunications, eConsole, eRender};
        if flow == eCapture
            && (role == eCommunications || role == eConsole)
            && let Some(ref f) = self.cap_changed
        {
            f.store(true, Ordering::Release);
        }
        if flow == eRender
            && (role == eConsole || role == eCommunications)
            && let Some(ref f) = self.ren_changed
        {
            f.store(true, Ordering::Release);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _: &windows::core::PCWSTR,
        _: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

struct VoiceDeviceWatcherGuard {
    enumerator: windows::Win32::Media::Audio::IMMDeviceEnumerator,
    client: windows::Win32::Media::Audio::IMMNotificationClient,
    registered: bool,
}

impl VoiceDeviceWatcherGuard {
    fn register(
        enumerator: &windows::Win32::Media::Audio::IMMDeviceEnumerator,
        cap_changed: Option<Arc<AtomicBool>>,
        ren_changed: Option<Arc<AtomicBool>>,
    ) -> Self {
        let client: windows::Win32::Media::Audio::IMMNotificationClient = VoiceDeviceWatcher {
            cap_changed,
            ren_changed,
        }
        .into();
        let registered = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_ok();
        Self {
            enumerator: enumerator.clone(),
            client,
            registered,
        }
    }
}

impl Drop for VoiceDeviceWatcherGuard {
    fn drop(&mut self) {
        if self.registered {
            unsafe {
                let _ = self
                    .enumerator
                    .UnregisterEndpointNotificationCallback(&self.client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus_tone(hz: f32, level: f32) -> Vec<Vec<u8>> {
        let mut encoder = Encoder::new(Channels::Mono, SampleRate::Hz48000, Application::Audio).unwrap();
        encoder.set_bitrate(Bitrate::Value(VOICE_BITRATE)).unwrap();
        (0..6).map(|frame| {
            let samples: [u16; FRAME_20MS] = std::array::from_fn(|i| {
                (tone(frame * FRAME_20MS + i, hz) * level * 32767.0) as i16 as u16
            });
            let mut buf = [0u8; 512];
            let n = encoder.encode_to_slice(&samples, &mut buf).unwrap();
            buf[..n].to_vec()
        }).collect()
    }

    #[test]
    fn two_opus_voices_keep_their_solo_levels() {
        let mut quiet = VoiceState::new(42, VoicePrefs::default(), false, false);
        let mut loud = VoiceState::new(42, VoicePrefs::default(), false, false);
        let mut both = VoiceState::new(42, VoicePrefs::default(), false, false);
        for (peer, single, packets) in [
            ([1; 32], &mut quiet, opus_tone(425.0, 0.03)),
            ([2; 32], &mut loud, opus_tone(761.0, 0.3)),
        ] {
            for (seq, packet) in packets.iter().enumerate() {
                single.push_packet(peer, false, 42, seq as u32, packet);
                both.push_packet(peer, false, 42, seq as u32, packet);
            }
        }
        for _ in 0..6 {
            let mut a = [0.0; FRAME_20MS];
            let mut b = a;
            let mut sum = a;
            assert!(quiet.mix_20ms(&mut a) && loud.mix_20ms(&mut b) && both.mix_20ms(&mut sum));
            assert!(a.iter().any(|s| s.abs() > 0.015));
            assert!(b.iter().any(|s| s.abs() > 0.15));
            for i in 0..FRAME_20MS {
                assert!((sum[i] - b[i] - a[i]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn loud_opus_mix_preserves_both_tones_without_clipping() {
        let mut state = VoiceState::new(42, VoicePrefs::default(), false, false);
        let tones = [(400.0, 0.82), (900.0, 0.73)];
        for (index, (hz, level)) in tones.iter().enumerate() {
            for (seq, packet) in opus_tone(*hz, *level).iter().enumerate() {
                state.push_packet([index as u8; 32], false, 42, seq as u32, packet);
            }
        }
        let mut output = Vec::new();
        for block in 0..6 {
            let mut samples = [0.0; FRAME_20MS];
            assert!(state.mix_20ms(&mut samples));
            if block >= 3 {
                output.extend(samples);
            }
        }
        // Whole periods of each tone. Project out both fundamentals, including
        // their phase shifts through Opus. Clipping creates extra frequencies.
        let n = output.len() as f64;
        let power = output.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / n;
        let amplitudes = tones.map(|(hz, _)| {
            let (mut x, mut y) = (0.0, 0.0);
            for (i, &s) in output.iter().enumerate() {
                let angle = std::f64::consts::TAU * f64::from(hz) * i as f64 / f64::from(RATE);
                x += f64::from(s) * angle.cos();
                y += f64::from(s) * angle.sin();
            }
            x.hypot(y) * 2.0 / n
        });
        let wanted = amplitudes.iter().map(|a| a * a / 2.0).sum::<f64>();
        let residual = ((power - wanted).max(0.0) / power).sqrt();
        let peak = output.iter().fold(0.0f32, |p, v| p.max(v.abs()));
        eprintln!("Opus mix: peak={peak:.5}, amplitudes={amplitudes:.5?}, residual={:.3}%", residual * 100.0);
        assert!(residual < 0.025);
        assert!((amplitudes[0] / amplitudes[1] - 0.82 / 0.73).abs() < 0.04);
        assert!(peak > 0.65 && peak <= 0.90);
    }

    #[test]
    fn watched_stream_keeps_playing_through_mute_and_deafen() {
        let mut state = VoiceState::new(42, VoicePrefs::default(), false, false);
        let mut reference = VoiceState::new(42, VoicePrefs::default(), false, false);
        let peer = [7; 32];
        let packets = opus_tone(810.0, 0.2);
        for s in [&mut state, &mut reference] {
            s.watched_screens.insert(peer);
            s.peer_volumes.insert(peer, 0.7);
            s.peer_screen_volumes.insert(peer, 0.4);
            s.push_packet(peer, true, 42, 0, &packets[0]);
        }
        let controls = [(false, false), (true, false), (true, true), (false, true), (false, false)];
        for (i, (mute, deafen)) in controls.into_iter().enumerate() {
            state.set_controls(mute, deafen);
            if deafen {
                state.push_packet(peer, false, 42, i as u32, &packets[i]);
                assert!(state.peer_audio.is_empty());
            }
            let mut actual = [0.0; FRAME_20MS];
            let mut expected = actual;
            for (s, out) in [(&mut state, &mut actual), (&mut reference, &mut expected)] {
                s.push_packet(peer, true, 42, (i + 1) as u32, &packets[i + 1]);
                assert!(s.mix_20ms(out));
            }
            assert!(actual.iter().any(|s| s.abs() > 0.05));
            assert_eq!(actual, expected);
        }
        assert_eq!(state.peer_volumes[&peer], 0.7);
        assert_eq!(state.screen_audio[&peer].volume, 0.4);
    }

    #[test]
    fn speaking_ring_bridges_syllables_but_expires_in_silence() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut ring = SpeechIndicator::default();
        ring.observe(0.006_f32.powi(2), start);
        assert!(!ring.active(start), "background noise must not open the ring");
        ring.observe(0.012_f32.powi(2), at(20));
        for ms in (20..=300).step_by(20) {
            ring.observe(0.0, at(ms));
            assert!(ring.active(at(ms)), "blink at {ms} ms");
        }
        ring.observe(0.006_f32.powi(2), at(320));
        assert!(ring.active(at(620)), "a quiet syllable extends the hold");
        assert!(!ring.active(at(640)));
    }

    #[test]
    fn speaking_ring_ignores_volume_and_does_not_follow_missing_packets() {
        let mut state = VoiceState::new(42, VoicePrefs::default(), false, false);
        let peer = [7; 32];
        state.peer_volumes.insert(peer, 0.02);
        let packets = opus_tone(425.0, 0.06);
        for i in [0, 2] {
            state.push_packet(peer, false, 42, i as u32, &packets[i]);
        }
        let mut out = [0.0; FRAME_20MS];
        assert!(state.mix_20ms(&mut out));
        let first = state.peer_audio[&peer].indicator.last_voice.unwrap();
        assert!(!state.peer_audio[&peer].audible);
        assert!(state.mix_20ms(&mut out)); // missing frame, FEC
        assert_eq!(state.peer_audio[&peer].indicator.last_voice, Some(first));
        assert!(state.mix_20ms(&mut out));
        let last = state.peer_audio[&peer].indicator.last_voice;
        assert!(state.mix_20ms(&mut out)); // loss concealment
        assert!(state.mix_20ms(&mut out));
        state.mix_20ms(&mut out); // playout resets but the UI hold is independent
        assert!(!state.peer_audio[&peer].primed);
        assert_eq!(state.peer_audio[&peer].indicator.last_voice, last);
        state.set_controls(true, true);
        assert!(state.peer_audio.is_empty());
        state.peer_mutes.insert(peer);
        state.set_controls(false, false);
        state.push_packet(peer, false, 42, 3, &packets[3]);
        assert!(state.peer_audio.is_empty());
    }

    #[test]
    fn mic_handles_quiet_to_loud_transitions_at_max_gain() {
        for mode in [NoiseMode::Off, NoiseMode::Standard, NoiseMode::Strong] {
            let mut dsp = MicProcessor::new();
            let mut prefs = VoicePrefs {
                noise_mode: mode,
                mic_gain: 2.5,
                aec: false,
                ..VoicePrefs::default()
            };
            let mut peak = 0.0f32;
            for block in 0..95 {
                let mut frame = std::array::from_fn(|i| {
                    let t = block * FRAME_10MS + i;
                    let level = if (52..56).contains(&block) || block >= 80 { 0.95 } else { 0.018 };
                    level * (0.32 * tone(t, 165.0) + 0.23 * tone(t, 330.0)
                        + 0.2 * tone(t, 495.0) + 0.15 * tone(t, 825.0) + 0.1 * tone(t, 1155.0))
                });
                if block == 75 {
                    prefs.agc = false;
                }
                let (_, meter) = dsp.process_with_prefs(&mut frame, &[0.0; FRAME_10MS], &prefs);
                assert!(meter.is_finite());
                for sample in frame {
                    assert!(sample.abs() <= MIC_CEILING + 1e-6);
                    peak = peak.max(sample.abs());
                }
            }
            eprintln!("{mode:?} microphone: peak={peak:.5}");
            assert!(peak > 0.1);
            prefs.mic_gain = 0.0;
            let mut frame = [0.8; FRAME_10MS];
            assert_eq!(dsp.process_with_prefs(&mut frame, &[0.0; FRAME_10MS], &prefs), (false, 0.0));
            assert_eq!(frame, [0.0; FRAME_10MS]);
        }
    }

    #[test]
    fn loud_voices_and_stream_share_headroom_and_keep_a_voice_only_reference() {
        let prefs = VoicePrefs { ducking: false, ..Default::default() };
        let mut state = VoiceState::new(42, prefs, false, false);
        let peer = [7; 32];
        state.watched_screens.insert(peer);
        state.screen_volume = 2.0;
        state.peer_volumes.insert(peer, 2.0);
        let packets = opus_tone(425.0, 0.8);
        for (i, packet) in packets.iter().enumerate() {
            for screen in [true, false] {
                state.push_packet(peer, screen, 42, i as u32, packet);
            }
        }
        let mut out = [0.0; FRAME_20MS];
        for i in 0..6 {
            if i == 3 {
                state.set_controls(true, true);
            }
            assert!(state.mix_20ms(&mut out));
            let reference = state.far_ref.drain(..).flatten();
            let factor = if i < 3 { 0.5 } else { 0.0 };
            assert!(out.iter().any(|v| v.abs() > 0.3));
            for (voice, &total) in reference.zip(&out) {
                assert!(total.abs() <= OUTPUT_CEILING + 1e-6);
                assert!((voice - factor * total).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn delayed_voice_is_not_discarded_after_an_underrun() {
        let packets = opus_tone(440.0, 0.1);
        let mut pa = PeerAudio::new().unwrap();
        let mut out = [0.0; FRAME_20MS];
        pa.push(21, packets[1].clone());
        pa.push(20, packets[0].clone());
        pa.push(20, vec![0]);
        assert_eq!(pa.queue[&20], packets[0]);
        for _ in 0..3 {
            assert!(pa.pop_20ms(&mut out));
        }
        assert_eq!(pa.next_seq, Some(22));
        pa.push(22, packets[2].clone());
        assert!(pa.pop_20ms(&mut out));
        assert_eq!(pa.next_seq, Some(23));
        assert_eq!(pa.waiting, 0);
        assert!(pa.pop_20ms(&mut out));
        assert!(pa.pop_20ms(&mut out));
        assert!(out[FRAME_20MS - 1].abs() < 0.001);
        assert!(!pa.pop_20ms(&mut out));
        assert!(!pa.primed);
    }

    #[test]
    fn voice_wraparound_single_gap_and_burst_loss_recover() {
        let packets = opus_tone(440.0, 0.1);
        let mut pa = PeerAudio::new().unwrap();
        let mut out = [0.0; FRAME_20MS];
        pa.push(0, packets[1].clone());
        pa.push(u32::MAX, packets[0].clone());
        assert!(pa.pop_20ms(&mut out));
        assert_eq!(pa.next_seq, Some(0));
        assert!(pa.pop_20ms(&mut out));
        pa.push(2, packets[3].clone());
        assert!(pa.pop_20ms(&mut out));
        assert_eq!(pa.next_seq, Some(2));
        assert!(pa.pop_20ms(&mut out));
        let prev_last = out[FRAME_20MS - 1];
        pa.push(17, packets[4].clone());
        assert!(pa.pop_20ms(&mut out));
        assert_eq!(pa.next_seq, Some(18));
        assert!(
            (out[0] - prev_last).abs() < 1e-6,
            "burst-loss recovery should crossfade smoothly from previous sample: prev={prev_last}, first={}",
            out[0]
        );
    }

    #[test]
    fn sibilance_filter_leaves_lower_voice_frequencies_alone() {
        for (freq, min, max) in [(400.0, 0.99, 1.01), (4300.0, 0.35, 0.55)] {
            let mut filter = DeEsser::new();
            for frame in 0..5 {
                let mut pcm = std::array::from_fn(|i| tone(frame * FRAME_20MS + i, freq) * 0.1);
                let before = pcm.iter().map(|s| s * s).sum::<f32>();
                filter.process(&mut pcm);
                if frame == 4 {
                    let ratio = (pcm.iter().map(|s| s * s).sum::<f32>() / before).sqrt();
                    assert!((min..max).contains(&ratio), "{freq} Hz gain {ratio}");
                }
            }
        }
    }

    #[test]
    fn peer_audio_drops_late_packets_without_zombie_keys() {
        let mut pa = PeerAudio::new().expect("opus decoder");
        pa.push(10, vec![1, 2, 3]);
        pa.push(11, vec![4, 5, 6]);
        let mut out = [0.0f32; FRAME_20MS];
        let _ = pa.pop_20ms(&mut out); // advances next_seq to 11
        pa.push(9, vec![9, 9, 9]); // late packet behind next_seq must be dropped
        assert!(!pa.queue.contains_key(&9));
        assert_eq!(pa.next_seq, Some(11));
    }

    #[test]
    fn mic_processor_suppresses_stationary_noise_and_echo() {
        let mut proc = MicProcessor::new();
        let far = [0.25f32; FRAME_10MS];
        let mut near = [0.08f32; FRAME_10MS];
        let (_, lvl) = proc.process(&mut near, &far, NoiseMode::Strong, true, 1.0);
        assert!(lvl < 0.25, "expected echo/noise suppression, got level={lvl}");
    }

    fn tone(sample: usize, hz: f32) -> f32 {
        (std::f32::consts::TAU * hz * sample as f32 / RATE as f32).sin()
    }

    #[test]
    fn quiet_speech_survives_two_louder_simultaneous_speakers() {
        let mut with_echo_control = MicProcessor::new();
        let mut solo = MicProcessor::new();
        let prefs = VoicePrefs::default();
        let mut energy = 0.0;
        let mut baseline = 0.0;
        for frame in 0..60 {
            let at = frame * FRAME_10MS;
            let far = std::array::from_fn(|i| {
                0.18 * tone(at + i, 320.0) + 0.13 * tone(at + i, 713.0)
            });
            let mut voice = std::array::from_fn(|i| {
                let t = at + i;
                0.009 * tone(t, 165.0) + 0.008 * tone(t, 330.0)
                    + 0.007 * tone(t, 495.0) + 0.005 * tone(t, 825.0)
                    + 0.003 * tone(t, 1155.0)
            });
            let mut reference = voice;
            solo.process_with_prefs(&mut reference, &[0.0; FRAME_10MS], &prefs);
            with_echo_control.process_with_prefs(&mut voice, &far, &prefs);
            energy += voice.iter().map(|x| x * x).sum::<f32>();
            baseline += reference.iter().map(|x| x * x).sum::<f32>();
        }
        assert!(baseline > 0.01);
        assert!(energy >= baseline * 0.95, "double talk: {energy}, solo: {baseline}");
    }

    #[test]
    fn delayed_echo_is_removed_without_muting_overlapping_voice() {
        // Non-frame-aligned echo, inverted phase, then a quieter local voice.
        let delay = FRAME_10MS * 12 + 37;
        let playback = |i| 0.2 * tone(i, 327.0) + 0.13 * tone(i, 711.0)
            + 0.09 * tone(i, 1547.0) + 0.06 * tone(i, 2803.0);
        let mut echo = EchoSuppressor::new();
        let mut mic_filter = HighPass120::new();
        let mut local_filter = HighPass120::new();
        let mut residual = 0.0;
        let mut original = 0.0;
        let mut kept = 0.0;
        let mut speech = 0.0;
        for f in 0..52 {
            let at = f * FRAME_10MS;
            let far = std::array::from_fn(|i| playback(at + i));
            let mut local: [f32; FRAME_10MS] = std::array::from_fn(|i| {
                if f < 32 { 0.0 } else { 0.012 * tone(at + i, 1080.0) }
            });
            let mut mic = std::array::from_fn(|i| {
                local[i] - (at + i).checked_sub(delay).map_or(0.0, playback) * 0.31
            });
            mic_filter.process(&mut mic);
            local_filter.process(&mut local);
            if (16..32).contains(&f) {
                original += mic.iter().map(|x| x * x).sum::<f32>();
            }
            echo.process(&mut mic, &far);
            if (16..32).contains(&f) {
                residual += mic.iter().map(|x| x * x).sum::<f32>();
            } else if f >= 32 {
                kept += mic.iter().zip(local).map(|(x, y)| x * y).sum::<f32>();
                speech += local.iter().map(|x| x * x).sum::<f32>();
            }
        }
        assert!(residual < original * 0.01, "echo: {residual} / {original}");
        assert!((kept / speech - 1.0).abs() < 0.05, "speech: {kept} / {speech}");
    }

    #[test]
    fn rejects_loud_headset_bump_and_shell_touch() {
        let mut proc = MicProcessor::new();
        let zero_far = [0.0f32; FRAME_10MS];
        let prefs = VoicePrefs {
            noise_mode: NoiseMode::Strong,
            auto_sensitivity: true,
            agc: true,
            ..Default::default()
        };
        // Simulate touching/tapping the headset shell: loud 90 Hz thump + brief impulse.
        for f_idx in 0..5 {
            let mut bump = [0.0f32; FRAME_10MS];
            for (i, s) in bump.iter_mut().enumerate() {
                let t = (f_idx * FRAME_10MS + i) as f32 / RATE as f32;
                let thump = (2.0 * std::f32::consts::PI * 90.0 * t).sin() * 0.45;
                let rub = if i < 60 { 0.35 * ((i as f32 * 0.9).sin()) } else { 0.0 };
                *s = thump + rub;
            }
            let (open, lvl) = proc.process_with_prefs(&mut bump, &zero_far, &prefs);
            assert!(!open, "headset bump frame {f_idx} must NOT open mic gate");
            assert!(lvl < 0.15, "headset bump output should stay silent, got level={lvl}");
        }
    }

    #[test]
    fn rejects_distant_background_audio_without_agc_boost() {
        let mut proc = MicProcessor::new();
        let zero_far = [0.0f32; FRAME_10MS];
        let prefs = VoicePrefs {
            noise_mode: NoiseMode::Strong,
            auto_sensitivity: true,
            agc: true,
            ..Default::default()
        };
        // Simulate very quiet distant phone/TikTok audio (RMS ~ 0.002) across 10 frames.
        for f_idx in 0..10 {
            let mut bg = [0.0f32; FRAME_10MS];
            for (i, s) in bg.iter_mut().enumerate() {
                let t = (f_idx * FRAME_10MS + i) as f32 / RATE as f32;
                *s = 0.0022 * (2.0 * std::f32::consts::PI * 320.0 * t).sin()
                    + 0.0014 * (2.0 * std::f32::consts::PI * 950.0 * t).sin();
            }
            let (open, _) = proc.process_with_prefs(&mut bg, &zero_far, &prefs);
            assert!(!open, "distant quiet background must NOT open mic gate");
        }
        assert!(
            (proc.agc_gain - 1.0).abs() < 0.05,
            "AGC must not amplify distant background, got agc_gain={}",
            proc.agc_gain
        );
    }

    #[test]
    fn opens_cleanly_for_quiet_close_mic_speech() {
        let mut proc = MicProcessor::new();
        let zero_far = [0.0f32; FRAME_10MS];
        let prefs = VoicePrefs {
            noise_mode: NoiseMode::Strong,
            auto_sensitivity: true,
            agc: true,
            ..Default::default()
        };
        // Simulate quiet close-mic voiced vowel (~0.009 RMS, rich harmonic spectrum 160..1440 Hz).
        let mut ever_opened = false;
        for f_idx in 0..16 {
            let mut speech = [0.0f32; FRAME_10MS];
            for (i, s) in speech.iter_mut().enumerate() {
                let t = (f_idx * FRAME_10MS + i) as f32 / RATE as f32;
                let f0 = 165.0;
                *s = 0.006 * (2.0 * std::f32::consts::PI * f0 * t).sin()
                    + 0.005 * (2.0 * std::f32::consts::PI * f0 * 2.0 * t).sin()
                    + 0.004 * (2.0 * std::f32::consts::PI * f0 * 3.0 * t).sin()
                    + 0.003 * (2.0 * std::f32::consts::PI * f0 * 5.0 * t).sin()
                    + 0.002 * (2.0 * std::f32::consts::PI * f0 * 7.0 * t).sin();
            }
            let (open, _) = proc.process_with_prefs(&mut speech, &zero_far, &prefs);
            if open {
                ever_opened = true;
            }
        }
        assert!(ever_opened, "quiet close-mic speech should open the gate cleanly");
    }

    #[test]
    fn click_suppressor_tames_mouse_and_keyboard_spikes_during_speech() {
        let mut declick = ClickSuppressor::new();
        // Warm up with smooth 220 Hz vocal tone (0.08 amplitude)
        let mut frame = [0.0f32; FRAME_10MS];
        for _ in 0..5 {
            for (i, s) in frame.iter_mut().enumerate() {
                let t = i as f32 / RATE as f32;
                *s = 0.08 * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
            }
            declick.process(&mut frame);
        }
        // Inject a sharp 4 kHz mechanical click spike (amplitude 0.65) on top of speech
        let mut with_click = [0.0f32; FRAME_10MS];
        for (i, s) in with_click.iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            let voice = 0.08 * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
            let click = if (100..220).contains(&i) {
                0.65 * (2.0 * std::f32::consts::PI * 4200.0 * t).sin()
            } else {
                0.0
            };
            *s = voice + click;
        }
        let peak_before = with_click[120..220]
            .iter()
            .map(|x| x.abs())
            .fold(0.0f32, f32::max);
        declick.process(&mut with_click);
        let peak_after = with_click[140..220]
            .iter()
            .map(|x| x.abs())
            .fold(0.0f32, f32::max);
        assert!(
            peak_after < peak_before * 0.45,
            "click spike should be heavily attenuated during speech: before={peak_before}, after={peak_after}"
        );
    }

    #[test]
    fn multi_talker_dehiss_tames_hf_hiss_without_affecting_voice_body() {
        let mut dehiss = MultiTalkerDeHiss::new();
        let mut body_ratio = 0.0f32;
        for frame in 0..6 {
            let mut pcm = std::array::from_fn(|i| tone(frame * FRAME_20MS + i, 500.0) * 0.15);
            let before = pcm.iter().map(|s| s * s).sum::<f32>();
            dehiss.process(&mut pcm, true);
            if frame == 5 {
                body_ratio = (pcm.iter().map(|s| s * s).sum::<f32>() / before).sqrt();
            }
        }
        assert!((0.99..=1.01).contains(&body_ratio), "voice body altered: {body_ratio}");

        let mut dehiss_hf = MultiTalkerDeHiss::new();
        let mut hf_ratio = 1.0f32;
        for frame in 0..8 {
            let mut pcm = std::array::from_fn(|i| tone(frame * FRAME_20MS + i, 7800.0) * 0.08);
            let before = pcm.iter().map(|s| s * s).sum::<f32>();
            dehiss_hf.process(&mut pcm, true);
            if frame == 7 {
                hf_ratio = (pcm.iter().map(|s| s * s).sum::<f32>() / before).sqrt();
            }
        }
        assert!(hf_ratio < 0.65, "expected HF hiss attenuation when multiple speakers overlap, got {hf_ratio}");
    }

    #[test]
    fn four_loud_simultaneous_speakers_with_jitter_stay_smooth_and_click_free() {
        let mut state = VoiceState::new(42, VoicePrefs::default(), false, false);
        let speakers: [([u8; 32], f32, f32, f32); 4] = [
            ([1; 32], 240.0, 5600.0, 1.4),
            ([2; 32], 310.0, 6400.0, 1.3),
            ([3; 32], 410.0, 7200.0, 1.2),
            ([4; 32], 520.0, 6100.0, 1.25),
        ];

        // Encode 12 frames (240 ms) of voiced body + bright multi-talker hiss/sibilance per speaker.
        let mut encoded = Vec::new();
        for &(peer, body_hz, hiss_hz, vol) in &speakers {
            state.peer_volumes.insert(peer, vol);
            let mut enc = voice_encoder().unwrap();
            let mut pkts = Vec::new();
            for frame in 0..12usize {
                let pcm: [f32; FRAME_20MS] = std::array::from_fn(|i| {
                    let t = frame * FRAME_20MS + i;
                    0.28 * tone(t, body_hz) + 0.16 * tone(t, body_hz * 2.0) + 0.14 * tone(t, hiss_hz)
                });
                let mut buf = [0u8; 512];
                let n = enc.encode_float_to_slice(&pcm, &mut buf).unwrap();
                pkts.push(buf[..n].to_vec());
            }
            encoded.push((peer, pkts));
        }

        // Prime 2 packets for each peer, then feed remaining frames while injecting
        // a 1-packet jitter stall on peer 0 (frame 4) and peer 2 (frame 6) to exercise
        // waiting == 1 -> real-packet recovery under full 4-speaker load.
        for (peer, pkts) in &encoded {
            state.push_packet(*peer, false, 42, 0, &pkts[0]);
            state.push_packet(*peer, false, 42, 1, &pkts[1]);
        }

        let mut prev_tail = 0.0f32;
        let mut max_boundary_jump = 0.0f32;
        let mut peak = 0.0f32;
        for step in 0..10usize {
            // Feed next packets (delaying peer 0 on step 2 -> causes empty queue on step 4,
            // and peer 2 on step 4 -> causes empty queue on step 6).
            let seq = (step + 2) as u32;
            for (idx, (peer, pkts)) in encoded.iter().enumerate() {
                if (idx == 0 && step == 2) || (idx == 2 && step == 4) {
                    continue;
                }
                if (idx == 0 && step == 3) || (idx == 2 && step == 5) {
                    // Delayed packet arrives 1 tick late alongside the next packet.
                    state.push_packet(*peer, false, 42, seq - 1, &pkts[(seq - 1) as usize]);
                }
                if (seq as usize) < pkts.len() {
                    state.push_packet(*peer, false, 42, seq, &pkts[seq as usize]);
                }
            }

            let mut out = [0.0f32; FRAME_20MS];
            assert!(state.mix_20ms(&mut out));
            if step >= 2 {
                let boundary_jump = (out[0] - prev_tail).abs();
                max_boundary_jump = max_boundary_jump.max(boundary_jump);
            }
            for &s in &out {
                assert!(s.is_finite());
                assert!(
                    s.abs() <= OUTPUT_CEILING + 1e-5,
                    "4-speaker mix clipped past OUTPUT_CEILING: {s}"
                );
                peak = peak.max(s.abs());
            }
            prev_tail = out[FRAME_20MS - 1];
        }

        assert!(peak > 0.35, "4-speaker mix should stay clearly audible, got peak={peak}");
        assert!(
            state.bus_gain < 0.85,
            "multi-talker auto-leveler should cushion 4 loud speakers, got bus_gain={}",
            state.bus_gain
        );
        assert!(
            state.multi_dehiss.amount > 0.25,
            "multi-talker de-hiss should engage on 4 overlapping bright voices, got amount={}",
            state.multi_dehiss.amount
        );
        assert!(
            max_boundary_jump < 0.22,
            "jitter recovery under 4-speaker load created a crackle spike: max_boundary_jump={max_boundary_jump}"
        );
    }

    #[test]
    fn echo_suppressor_transitions_smoothly_without_boundary_clicks() {
        let delay = FRAME_10MS * 8;
        let playback = |i: usize| 0.35 * tone(i, 380.0) + 0.25 * tone(i, 890.0);
        let mut echo = EchoSuppressor::new();
        let mut mic_hpf = HighPass120::new();
        let mut prev_tail = 0.0f32;
        let mut max_transition_jump = 0.0f32;

        for f in 0..24usize {
            let at = f * FRAME_10MS;
            let far = std::array::from_fn(|i| playback(at + i));
            // Frames 10..15: pure echo -> EchoSuppressor locks on and cancels.
            // Frame 16+: sudden loud double-talk (uncorrelated) -> EchoSuppressor disengages.
            let mut mic = std::array::from_fn(|i| {
                let echo_sig = (at + i).checked_sub(delay).map_or(0.0, playback) * 0.55;
                if f >= 16 {
                    // Start local voice smoothly at 0 so any step jump is purely from EchoSuppressor!
                    let ramp = if f == 16 { (i as f32 / 96.0).min(1.0) } else { 1.0 };
                    echo_sig + ramp * 0.30 * tone(at + i, 1230.0)
                } else {
                    echo_sig
                }
            });
            mic_hpf.process(&mut mic);
            echo.process(&mut mic, &far);
            if f == 16 {
                max_transition_jump = (mic[0] - prev_tail).abs();
            }
            prev_tail = mic[FRAME_10MS - 1];
        }

        assert!(
            max_transition_jump < 0.05,
            "EchoSuppressor disengage produced a boundary click: jump={max_transition_jump}"
        );
    }
}
