//! Pure-Rust DeepFilterNet3 (`deep-filter-rt` / `tract`) neural noise suppression backend for
//! AudioKit.
//!
//! Operates synchronously on 48 kHz mono 10 ms quanta (480 samples) using the embedded
//! DeepFilterNet3 full-band model (~30 ms algorithmic delay). Intended to run on the dedicated
//! audio worker thread after linear acoustic echo cancellation (AEC3) and before voice-activity
//! gating / Opus encoding.

use audiokit::backend::{VoiceProcessingStats, VoiceProcessor};
use audiokit::{AudioError, AudioFormat, AudioResult, ChannelLayout, SampleFrames};
use deep_filter_rt::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};

const REQUIRED_SAMPLE_RATE_HZ: u32 = 48_000;
const FRAME_SAMPLES: usize = 480;

/// Stateful, single-worker DeepFilterNet3 neural denoiser implementing [`VoiceProcessor`].
pub struct DeepFilterProcessor {
    capture_format: AudioFormat,
    render_format: AudioFormat,
    model: DfTract,
    out_scratch: [f32; FRAME_SAMPLES],
    last_local_snr_db: Option<f32>,
}

impl std::fmt::Debug for DeepFilterProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeepFilterProcessor")
            .field("capture_format", &self.capture_format)
            .field("render_format", &self.render_format)
            .field("delay_frames", &self.model.delay())
            .field("last_local_snr_db", &self.last_local_snr_db)
            .finish()
    }
}

impl DeepFilterProcessor {
    /// Creates a new DeepFilterNet3 processor for 48 kHz mono 10 ms capture frames using the
    /// embedded full-band model.
    ///
    /// `render_format` is retained solely to satisfy the [`VoiceProcessor`] contract; DeepFilterNet
    /// performs single-channel capture denoising and ignores playback reference audio.
    pub fn new(capture_format: AudioFormat, render_format: AudioFormat) -> AudioResult<Self> {
        if capture_format.sample_rate_hz() != REQUIRED_SAMPLE_RATE_HZ
            || capture_format.layout() != ChannelLayout::Mono
        {
            return Err(AudioError::Unsupported(
                "DeepFilterProcessor requires 48 kHz mono PCM".into(),
            ));
        }

        let model = DfTract::new(DfParams::default(), &RuntimeParams::default_with_ch(1))
            .map_err(|err| AudioError::Processing(format!("DeepFilterNet3 init failed: {err}")))?;
        if model.sr != REQUIRED_SAMPLE_RATE_HZ as usize || model.hop_size != FRAME_SAMPLES {
            return Err(AudioError::InvalidConfig(format!(
                "unexpected DeepFilterNet3 model format: sr={} hop_size={}",
                model.sr, model.hop_size
            )));
        }

        Ok(Self {
            capture_format,
            render_format,
            model,
            out_scratch: [0.0; FRAME_SAMPLES],
            last_local_snr_db: None,
        })
    }

    /// Returns the most recent per-frame local SNR estimate in dB reported by DeepFilterNet3.
    pub const fn last_local_snr_db(&self) -> Option<f32> {
        self.last_local_snr_db
    }
}

impl VoiceProcessor for DeepFilterProcessor {
    fn capture_format(&self) -> AudioFormat {
        self.capture_format
    }

    fn render_format(&self) -> AudioFormat {
        self.render_format
    }

    fn process_capture(&mut self, pcm: &mut [f32]) -> AudioResult<()> {
        if pcm.len() != FRAME_SAMPLES {
            return Err(AudioError::InvalidFrame(format!(
                "DeepFilterProcessor 10 ms quantum expected {FRAME_SAMPLES} samples, got {}",
                pcm.len()
            )));
        }
        if pcm.iter().any(|s| !s.is_finite() || s.abs() > 1.0) {
            return Err(AudioError::InvalidFrame(
                "DeepFilterProcessor expects finite PCM in -1..=1".into(),
            ));
        }

        let noisy = ArrayView2::from_shape((1, FRAME_SAMPLES), pcm).map_err(|err| {
            AudioError::Processing(format!("DeepFilter input view failed: {err}"))
        })?;
        let enhanced = ArrayViewMut2::from_shape((1, FRAME_SAMPLES), &mut self.out_scratch)
            .map_err(|err| {
                AudioError::Processing(format!("DeepFilter output view failed: {err}"))
            })?;

        let lsnr = self.model.process(noisy, enhanced).map_err(|err| {
            AudioError::Processing(format!("DeepFilterNet3 process failed: {err}"))
        })?;
        self.last_local_snr_db = lsnr.is_finite().then_some(lsnr);

        for (dst, &sample) in pcm.iter_mut().zip(self.out_scratch.iter()) {
            *dst = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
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
        Some(SampleFrames::new(self.model.delay() as u64))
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

    fn lcg_noise(count: usize, amplitude: f32) -> Vec<f32> {
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 32) as f32 / u32::MAX as f32) * 2.0 - 1.0;
                unit * amplitude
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
        assert!(DeepFilterProcessor::new(fmt_44k, stereo_48k()).is_err());
        assert!(DeepFilterProcessor::new(stereo_48k(), stereo_48k()).is_err());

        let mut proc = DeepFilterProcessor::new(mono_48k(), stereo_48k()).unwrap();
        assert_eq!(proc.algorithmic_delay(), Some(SampleFrames::new(1440)));
        assert!(proc.process_capture(&mut [0.0; 240]).is_err());

        let mut bad = vec![0.0_f32; 480];
        bad[42] = f32::NAN;
        assert!(proc.process_capture(&mut bad).is_err());

        bad[42] = 1.5;
        assert!(proc.process_capture(&mut bad).is_err());
    }

    #[test]
    fn attenuates_stationary_broadband_noise_and_keeps_finite_bounds() {
        let mut proc = DeepFilterProcessor::new(mono_48k(), stereo_48k()).unwrap();
        let noise = lcg_noise(480 * 40, 0.08);
        let in_rms = rms(&noise[480 * 10..]);
        let mut out = Vec::with_capacity(noise.len());

        for frame in noise.as_chunks::<480>().0 {
            let mut block = frame.to_vec();
            proc.process_capture(&mut block).unwrap();
            assert!(block.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            out.extend_from_slice(&block);
        }

        let out_rms = rms(&out[480 * 10..]);
        assert!(
            out_rms < in_rms * 0.25,
            "expected significant DeepFilterNet3 noise attenuation, in_rms={in_rms}, out_rms={out_rms}"
        );
        assert!(proc.last_local_snr_db().is_some());
    }
}
