//! Short lookahead peak protection for capture and playback.
use super::FRAME_10MS;

const STEP: usize = FRAME_10MS / 5; // 2 ms at 48 kHz
const HOLD: usize = 10; // hold peaks across 20 ms, including low notes
const RELEASE: f32 = 0.02; // ~100 ms time constant, updated once per step

/// Delay one step so the gain can fall *before* a loud attack. All inputs
/// share one envelope. Keep them separate for the voice-only echo reference
/// and for clearing queued voices without interrupting a screen share.
pub(super) struct PeakLimiter<const INPUTS: usize> {
    ceiling: f32,
    pending: [[f32; STEP]; INPUTS],
    peaks: [f32; HOLD],
    cursor: usize,
    gain: f32,
}

impl<const INPUTS: usize> PeakLimiter<INPUTS> {
    pub(super) fn new(ceiling: f32) -> Self {
        Self {
            ceiling,
            pending: [[0.0; STEP]; INPUTS],
            peaks: [0.0; HOLD],
            cursor: 0,
            gain: 1.0,
        }
    }

    pub(super) fn clear_input(&mut self, input: usize) {
        self.pending[input].fill(0.0);
    }

    pub(super) fn process<const N: usize>(&mut self, mut inputs: [&mut [f32; N]; INPUTS]) {
        const { assert!(N.is_multiple_of(STEP)) };
        for start in (0..N).step_by(STEP) {
            let mut peak = 0.0f32;
            for i in start..start + STEP {
                let mut sum = 0.0;
                for input in &mut inputs {
                    let sample = &mut input[i];
                    if !sample.is_finite() {
                        *sample = 0.0;
                    }
                    // One input may be muted while the other is still buffered.
                    peak = peak.max(sample.abs());
                    sum += *sample;
                }
                peak = peak.max(sum.abs());
            }

            self.peaks[self.cursor] = peak;
            self.cursor = (self.cursor + 1) % HOLD;
            let held = self.peaks.iter().copied().fold(self.ceiling, f32::max);
            let target = self.ceiling / held;
            let next_gain = if target > self.gain + 0.00001 {
                self.gain + (target - self.gain) * RELEASE
            } else {
                target
            };

            // Both ramp endpoints include the pending block's peak in their
            // history. Interpolation therefore stays safe even at a boundary.
            let slope = (next_gain - self.gain) / STEP as f32;
            for (input, pending) in inputs.iter_mut().zip(&mut self.pending) {
                for (i, delayed) in pending.iter_mut().enumerate() {
                    let sample = &mut input[start + i];
                    let gain = self.gain + slope * i as f32;
                    *sample = std::mem::replace(delayed, *sample) * gain;
                }
            }
            self.gain = next_gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_signal_is_unchanged_including_the_last_sample() {
        let mut limiter = PeakLimiter::new(0.88);
        let original: [f32; FRAME_10MS] = std::array::from_fn(|i| (i as f32 * 0.1).cos() * 0.35);
        let mut data = original;
        let mut tail = [0.0; FRAME_10MS];
        limiter.process([&mut data]);
        limiter.process([&mut tail]);
        assert_eq!(&data[..STEP], &[0.0; STEP]);
        assert_eq!(&data[STEP..], &original[..FRAME_10MS - STEP]);
        assert_eq!(&tail[..STEP], &original[FRAME_10MS - STEP..]);
        assert!(tail[STEP..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn a_peak_on_either_side_of_a_boundary_is_bounded_and_gain_recovers() {
        for at in [0, 1, STEP - 1, STEP, STEP + 1, FRAME_10MS - 1] {
            let mut limiter = PeakLimiter::new(0.88);
            let mut previous = 0.0;
            let mut peak = 0.0f32;
            for frame in 0..80 {
                let mut voice = [0.1; FRAME_10MS];
                let mut screen = [0.0; FRAME_10MS];
                if frame == 1 {
                    screen[at] = 7.0;
                }
                limiter.process([&mut voice, &mut screen]);
                for (i, (&a, b)) in voice.iter().zip(screen).enumerate() {
                    peak = peak.max((a + b).abs());
                    // The constant voice lets us observe the shared gain ramp.
                    if frame > 0 || i > STEP {
                        assert!((a - previous).abs() <= 0.1 / STEP as f32 + 1e-6);
                    }
                    previous = a;
                }
            }
            assert!((peak - 0.88).abs() < 1e-5, "peak {peak} at {at}");
            assert!(previous > 0.0999);
        }
    }

    #[test]
    fn deafen_clears_only_voice_even_when_inputs_cancel() {
        let mut limiter = PeakLimiter::new(0.88);
        let mut voice = [2.0; STEP];
        let mut screen = [-2.0; STEP];
        limiter.process([&mut voice, &mut screen]);
        limiter.clear_input(0);
        limiter.process([&mut voice, &mut screen]);
        assert!(voice.iter().all(|&s| s == 0.0));
        assert!(screen.iter().all(|&s| (s + 0.88).abs() < 1e-6));
    }

    #[test]
    fn invalid_samples_do_not_poison_playback() {
        let mut limiter = PeakLimiter::new(0.88);
        let mut signal = [0.17; FRAME_10MS];
        signal[0..3].copy_from_slice(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
        limiter.process([&mut signal]);
        assert!(signal[..STEP + 3].iter().all(|&v| v == 0.0));
        assert!(signal[STEP + 3..].iter().all(|&v| v == 0.17));
    }
}
