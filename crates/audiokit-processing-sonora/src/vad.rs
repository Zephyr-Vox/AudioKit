//! Pure-Rust WebRTC RNN speech activity detector powered by `sonora-agc2`.
//!
//! Classifies 10 ms mono floating-point PCM frames (`[-1.0, 1.0]`) into speech probabilities
//! in `[0.0, 1.0]` without heap allocations during steady-state analysis, distinguishing human
//! voice from stationary background noise (fans, room hum, microphone self-noise).

use audiokit::{AudioError, AudioResult};
use sonora_agc2::common::{MAX_ABS_FLOAT_S16_VALUE, MIN_FLOAT_S16_VALUE};
use sonora_agc2::vad_wrapper::VoiceActivityDetectorWrapper;

const MAX_POSITIVE_FLOAT_S16: f32 = MAX_ABS_FLOAT_S16_VALUE - 1.0;

/// Stateful 10 ms mono RNN speech probability estimator.
#[derive(Debug)]
pub struct SonoraSpeechVad {
    sample_rate_hz: u32,
    frame_samples: usize,
    vad: VoiceActivityDetectorWrapper,
    s16_scratch: Vec<f32>,
}

impl SonoraSpeechVad {
    /// Creates a speech detector for 10 ms mono quanta at 8, 16, 32, or 48 kHz.
    pub fn new(sample_rate_hz: u32) -> AudioResult<Self> {
        if ![8_000, 16_000, 32_000, 48_000].contains(&sample_rate_hz) {
            return Err(AudioError::Unsupported(
                "SonoraSpeechVad requires 8/16/32/48 kHz mono PCM".into(),
            ));
        }
        let frame_samples = (sample_rate_hz / 100) as usize;
        let backend = sonora_simd::detect_backend();
        let vad = VoiceActivityDetectorWrapper::new(backend, sample_rate_hz as i32);
        Ok(Self {
            sample_rate_hz,
            frame_samples,
            vad,
            s16_scratch: vec![0.0; frame_samples],
        })
    }

    /// Returns the required sample count for one 10 ms mono analysis frame.
    pub const fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    /// Resets internal RNN and resampler history (for example between voice sessions).
    pub fn reset(&mut self) {
        let backend = sonora_simd::detect_backend();
        self.vad = VoiceActivityDetectorWrapper::new(backend, self.sample_rate_hz as i32);
    }

    /// Analyzes one 10 ms mono normalized `f32` frame (`[-1.0, 1.0]`) and returns speech
    /// probability in `[0.0, 1.0]` with zero heap allocations.
    pub fn analyze_10ms(&mut self, mono_f32: &[f32]) -> AudioResult<f32> {
        if mono_f32.len() != self.frame_samples {
            return Err(AudioError::InvalidFrame(format!(
                "SonoraSpeechVad expected {} samples (10 ms), got {}",
                self.frame_samples,
                mono_f32.len()
            )));
        }
        for (dst, &sample) in self.s16_scratch.iter_mut().zip(mono_f32.iter()) {
            if !sample.is_finite() {
                return Err(AudioError::InvalidFrame(
                    "SonoraSpeechVad expects finite PCM samples".into(),
                ));
            }
            *dst = (sample * MAX_ABS_FLOAT_S16_VALUE)
                .clamp(MIN_FLOAT_S16_VALUE, MAX_POSITIVE_FLOAT_S16);
        }
        let prob = self.vad.analyze(&self.s16_scratch);
        Ok(if prob.is_finite() {
            prob.clamp(0.0, 1.0)
        } else {
            0.0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn lcg_noise(count: usize, amplitude: f32) -> Vec<f32> {
        let mut state: u64 = 0x5EED_CAFE_BABE_1234;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 32) as f32 / u32::MAX as f32) * 2.0 - 1.0;
                unit * amplitude
            })
            .collect()
    }

    /// Synthesizes a pitched harmonic vocal vowel ("aa") modulated at syllable rate (~4 Hz).
    fn vowel_like_signal(sample_rate: u32, frames: usize) -> Vec<f32> {
        let sr = sample_rate as f32;
        let f0 = 155.0_f32;
        (0..frames)
            .map(|n| {
                let t = n as f32 / sr;
                // Modulate with syllabic envelope and vowel formant harmonic weights.
                let env = 0.55 + 0.45 * (TAU * 3.5 * t).sin().max(0.0);
                let mut sum = 0.0_f32;
                for h in 1..=14 {
                    let freq = f0 * h as f32;
                    let f1 = (-((freq - 700.0) / 140.0).powi(2)).exp();
                    let f2 = 0.7 * (-((freq - 1250.0) / 220.0).powi(2)).exp();
                    let w = (0.15 + f1 + f2) / (h as f32).sqrt();
                    sum += w * (TAU * freq * t).sin();
                }
                (sum * 0.14 * env).clamp(-0.9, 0.9)
            })
            .collect()
    }

    #[test]
    fn silence_and_stationary_room_noise_score_low_while_voiced_formants_score_high() {
        let mut vad = SonoraSpeechVad::new(48_000).unwrap();

        // 1. Exact silence returns 0.0.
        let silence = vec![0.0_f32; 480];
        for _ in 0..10 {
            assert_eq!(vad.analyze_10ms(&silence).unwrap(), 0.0);
        }

        // 2. Stationary broadband room/fan noise at ~-32 dBFS must stay low on average and never
        //    sustain 3 consecutive speech frames above the default 0.55 speech threshold.
        let noise = lcg_noise(480 * 40, 0.045);
        let mut sum_noise_prob = 0.0_f32;
        let mut noise_frames = 0_u32;
        let mut streak = 0_u32;
        let mut max_streak = 0_u32;
        for (i, frame) in noise.as_chunks::<480>().0.iter().enumerate() {
            let p = vad.analyze_10ms(frame).unwrap();
            if i >= 5 {
                sum_noise_prob += p;
                noise_frames += 1;
                if p >= 0.55 {
                    streak += 1;
                    max_streak = max_streak.max(streak);
                } else {
                    streak = 0;
                }
            }
        }
        let mean_noise_prob = sum_noise_prob / noise_frames as f32;
        assert!(
            mean_noise_prob < 0.35 && max_streak == 0,
            "stationary broadband noise falsely scored as speech: mean={mean_noise_prob}, max_streak={max_streak}"
        );

        // 3. Harmonic vowel-like voice signal must reach high sustained speech probability.
        vad.reset();
        let voice = vowel_like_signal(48_000, 480 * 40);
        let mut max_voice_prob = 0.0_f32;
        let mut voice_streak = 0_u32;
        let mut max_voice_streak = 0_u32;
        for frame in voice.as_chunks::<480>().0 {
            let p = vad.analyze_10ms(frame).unwrap();
            max_voice_prob = max_voice_prob.max(p);
            if p >= 0.55 {
                voice_streak += 1;
                max_voice_streak = max_voice_streak.max(voice_streak);
            } else {
                voice_streak = 0;
            }
        }
        assert!(
            max_voice_prob >= 0.70 && max_voice_streak >= 3,
            "voiced formant signal scored too low: max_prob={max_voice_prob}, max_streak={max_voice_streak}"
        );
    }

    #[test]
    fn rejects_invalid_sample_rate_length_and_non_finite_pcm() {
        assert!(SonoraSpeechVad::new(44_100).is_err());
        let mut vad = SonoraSpeechVad::new(48_000).unwrap();
        assert!(vad.analyze_10ms(&[0.0; 240]).is_err());
        let mut bad = vec![0.0_f32; 480];
        bad[10] = f32::NAN;
        assert!(vad.analyze_10ms(&bad).is_err());
    }
}
