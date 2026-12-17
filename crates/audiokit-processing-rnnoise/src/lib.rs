//! Pure-Rust RNNoise (`nnnoiseless`) neural noise suppression backend for AudioKit.
//!
//! Operates synchronously on 48 kHz mono 10 ms quanta (480 samples) with zero steady-state heap
//! allocations. Intended to run on the dedicated audio worker thread after linear acoustic echo
//! cancellation (AEC3) and before voice-activity gating / Opus encoding.

use audiokit::backend::{VoiceProcessingStats, VoiceProcessor};
use audiokit::{AudioError, AudioFormat, AudioResult, ChannelLayout, SampleFrames};
use nnnoiseless::DenoiseState;

const REQUIRED_SAMPLE_RATE_HZ: u32 = 48_000;
const FRAME_SAMPLES: usize = DenoiseState::FRAME_SIZE;
const S16_SCALE: f32 = 32_768.0;
const S16_MAX_POSITIVE: f32 = 32_767.0;
const S16_MIN_NEGATIVE: f32 = -32_768.0;
const INV_S16_SCALE: f32 = 1.0 / S16_SCALE;

/// Stateful, single-worker RNNoise neural denoiser implementing [`VoiceProcessor`].
pub struct RnnoiseProcessor {
    capture_format: AudioFormat,
    render_format: AudioFormat,
    state: Box<DenoiseState<'static>>,
    in_scratch: [f32; FRAME_SAMPLES],
    out_scratch: [f32; FRAME_SAMPLES],
    last_vad_probability: Option<f32>,
}

impl std::fmt::Debug for RnnoiseProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RnnoiseProcessor")
            .field("capture_format", &self.capture_format)
            .field("render_format", &self.render_format)
            .field("last_vad_probability", &self.last_vad_probability)
            .finish()
    }
}

impl RnnoiseProcessor {
    /// Creates a new RNNoise processor for 48 kHz mono 10 ms capture frames.
    ///
    /// `render_format` is retained solely to satisfy the [`VoiceProcessor`] contract; RNNoise
    /// performs single-channel capture denoising and ignores playback reference audio.
    pub fn new(capture_format: AudioFormat, render_format: AudioFormat) -> AudioResult<Self> {
        if capture_format.sample_rate_hz() != REQUIRED_SAMPLE_RATE_HZ
            || capture_format.layout() != ChannelLayout::Mono
        {
            return Err(AudioError::Unsupported(
                "RnnoiseProcessor requires 48 kHz mono PCM".into(),
            ));
        }
        Ok(Self {
            capture_format,
            render_format,
            state: DenoiseState::new(),
            in_scratch: [0.0; FRAME_SAMPLES],
            out_scratch: [0.0; FRAME_SAMPLES],
            last_vad_probability: None,
        })
    }

    /// Returns the most recent RNNoise internal voice-activity probability in `[0.0, 1.0]`.
    pub const fn last_vad_probability(&self) -> Option<f32> {
        self.last_vad_probability
    }
}

impl VoiceProcessor for RnnoiseProcessor {
    fn capture_format(&self) -> AudioFormat {
        self.capture_format
    }

    fn render_format(&self) -> AudioFormat {
        self.render_format
    }

    fn process_capture(&mut self, pcm: &mut [f32]) -> AudioResult<()> {
        if pcm.len() != FRAME_SAMPLES {
            return Err(AudioError::InvalidFrame(format!(
                "RnnoiseProcessor 10 ms quantum expected {FRAME_SAMPLES} samples, got {}",
                pcm.len()
            )));
        }
        for (dst, &sample) in self.in_scratch.iter_mut().zip(pcm.iter()) {
            if !sample.is_finite() || sample.abs() > 1.0 {
                return Err(AudioError::InvalidFrame(
                    "RnnoiseProcessor expects finite PCM in -1..=1".into(),
                ));
            }
            *dst = (sample * S16_SCALE).clamp(S16_MIN_NEGATIVE, S16_MAX_POSITIVE);
        }

        let vad_prob = self
            .state
            .process_frame(&mut self.out_scratch, &self.in_scratch);
        self.last_vad_probability = vad_prob.is_finite().then(|| vad_prob.clamp(0.0, 1.0));

        for (dst, &sample) in pcm.iter_mut().zip(self.out_scratch.iter()) {
            *dst = if sample.is_finite() {
                (sample * INV_S16_SCALE).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        Ok(())
    }

    fn analyze_render(&mut self, _pcm: &[f32]) -> AudioResult<()> {
        Ok(())
    }

    fn set_delay_ms(&mut self, _delay_ms: u32) -> AudioResult<()> {
        Ok(())
    }

    fn statistics(&self) -> VoiceProcessingStats {
        VoiceProcessingStats::default()
    }

    fn algorithmic_delay(&self) -> Option<SampleFrames> {
        Some(SampleFrames::new(FRAME_SAMPLES as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono_48k() -> AudioFormat {
        AudioFormat::new(48_000, ChannelLayout::Mono).unwrap()
    }

    fn stereo_48k() -> AudioFormat {
        AudioFormat::new(48_000, ChannelLayout::Stereo).unwrap()
    }

    /// Synthesizes stationary pink-like room/fan noise (1-pole low-pass filtered broadband noise).
    fn room_fan_noise(count: usize, amplitude: f32) -> Vec<f32> {
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        let mut lp = 0.0_f32;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let white = ((state >> 32) as f32 / u32::MAX as f32) * 2.0 - 1.0;
                lp = 0.85 * lp + 0.15 * white;
                (lp * amplitude).clamp(-1.0, 1.0)
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
        (sum_sq / samples.len().max(1) as f32).sqrt()
    }

    #[test]
    fn rejects_unsupported_formats_and_invalid_frames() {
        let fmt_44k = AudioFormat::new(44_100, ChannelLayout::Mono).unwrap();
        assert!(RnnoiseProcessor::new(fmt_44k, stereo_48k()).is_err());
        assert!(RnnoiseProcessor::new(stereo_48k(), stereo_48k()).is_err());

        let mut proc = RnnoiseProcessor::new(mono_48k(), stereo_48k()).unwrap();
        assert_eq!(proc.algorithmic_delay(), Some(SampleFrames::new(480)));
        assert!(proc.process_capture(&mut [0.0; 240]).is_err());

        let mut bad = vec![0.0_f32; 480];
        bad[42] = f32::NAN;
        assert!(proc.process_capture(&mut bad).is_err());

        bad[42] = 1.5;
        assert!(proc.process_capture(&mut bad).is_err());
    }

    #[test]
    fn attenuates_stationary_room_noise_and_keeps_finite_bounds() {
        let mut proc = RnnoiseProcessor::new(mono_48k(), stereo_48k()).unwrap();
        let noise = room_fan_noise(480 * 60, 0.25);
        let in_rms = rms(&noise[480 * 20..]);
        let mut out = Vec::with_capacity(noise.len());

        for frame in noise.as_chunks::<480>().0 {
            let mut block = frame.to_vec();
            proc.process_capture(&mut block).unwrap();
            assert!(block.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            out.extend_from_slice(&block);
        }

        let out_rms = rms(&out[480 * 20..]);
        assert!(
            out_rms < in_rms * 0.55,
            "expected significant noise attenuation, in_rms={in_rms}, out_rms={out_rms}"
        );
        assert!(proc.last_vad_probability().is_some());
    }
}
