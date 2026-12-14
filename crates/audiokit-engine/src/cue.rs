//! Integrated UI sound cue mixer targeting the render graph's `StreamKind::Other` bus.
//!
//! Mixing cues into `RenderGraph` keeps playback on a single OS output stream, applies master
//! true-peak protection, and automatically feeds UI cues into the playback AEC reference so
//! remote peers never hear mute/unmute confirmation tones echo back.

use crate::config::SoundCuePcm;
use audiokit::channel::map_channels;
use audiokit::resample::ResamplerConfig;
use audiokit::stream_resample::ContinuousResampler;
use audiokit::{AudioError, AudioFormat, AudioResult, ChannelLayout};
use std::sync::Arc;

/// Maximum number of overlapping UI sound cues mixed simultaneously.
pub const MAX_CONCURRENT_CUES: usize = 8;
const MAX_CACHED_CUES: usize = 16;

struct ActiveCue {
    samples: Arc<[f32]>,
    cursor: usize,
    gain: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CueCacheKey {
    ptr: usize,
    len: usize,
    sample_rate_hz: u32,
    channels: u8,
}

/// Stateful worker-owned cue mixer emitting render-rate interleaved PCM blocks without hot-path
/// allocations while mixing. Resampled cues are cached per `(source_buffer, output_format)` so
/// repeated UI sound cues (mute/unmute/join/leave) perform zero resampling or cloning on the
/// real-time audio worker.
pub struct CueMixer {
    output_format: AudioFormat,
    active: Vec<ActiveCue>,
    cache: Vec<(CueCacheKey, Arc<[f32]>)>,
}

impl CueMixer {
    /// Creates an empty cue mixer targeting `output_format`.
    pub fn new(output_format: AudioFormat) -> Self {
        Self {
            output_format,
            active: Vec::with_capacity(MAX_CONCURRENT_CUES),
            cache: Vec::with_capacity(MAX_CACHED_CUES),
        }
    }

    /// Returns `true` when at least one cue still has unplayed samples.
    pub fn has_active_cues(&self) -> bool {
        !self.active.is_empty()
    }

    /// Adapts `cue` to the render format (reusing cached adapted PCM when available) and queues
    /// it for immediate playback at `gain`.
    pub fn enqueue(&mut self, cue: &SoundCuePcm, gain: f32) -> AudioResult<()> {
        if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
            return Err(AudioError::InvalidConfig(
                "cue gain must be finite and in 0.0..=4.0".into(),
            ));
        }
        if gain <= 0.0001 || cue.samples.is_empty() {
            return Ok(());
        }

        let cache_key = CueCacheKey {
            ptr: cue.samples.as_ptr() as usize,
            len: cue.samples.len(),
            sample_rate_hz: cue.sample_rate_hz,
            channels: cue.channels,
        };
        let adapted = if let Some((_, cached)) = self.cache.iter().find(|(k, _)| *k == cache_key) {
            Arc::clone(cached)
        } else {
            let src_layout = match cue.channels {
                1 => ChannelLayout::Mono,
                2 => ChannelLayout::Stereo,
                n if n > 2 => ChannelLayout::Discrete(n),
                _ => {
                    return Err(AudioError::InvalidFrame(
                        "cue channel count must be positive".into(),
                    ));
                }
            };
            let src_format = AudioFormat::new(cue.sample_rate_hz, src_layout)?;
            src_format.frames_in(cue.samples.len())?;

            let converted: Arc<[f32]> = if src_format == self.output_format {
                Arc::clone(&cue.samples)
            } else {
                // 1. Map channels at source rate to match render channel layout.
                let mapped_format =
                    AudioFormat::new(cue.sample_rate_hz, self.output_format.layout())?;
                let mapped = map_channels(src_format, mapped_format, &cue.samples)?;

                // 2. Resample to render sample rate using AudioKit's anti-aliased continuous resampler.
                let resampled =
                    if mapped_format.sample_rate_hz() == self.output_format.sample_rate_hz() {
                        mapped
                    } else {
                        let mut resampler = ContinuousResampler::new(
                            mapped_format,
                            self.output_format,
                            10,
                            ResamplerConfig::default(),
                        )?;
                        let chunk_samples = mapped_format.sample_rate_hz() as usize / 10
                            * usize::from(mapped_format.channels());
                        let mut out = Vec::with_capacity(
                            (mapped.len() as u64 * u64::from(self.output_format.sample_rate_hz())
                                / u64::from(mapped_format.sample_rate_hz()))
                                as usize
                                + 512,
                        );
                        for chunk in
                            mapped.chunks(chunk_samples.max(usize::from(mapped_format.channels())))
                        {
                            resampler.push_into(chunk, &mut out)?;
                        }
                        out.extend(resampler.finish()?);
                        out
                    };
                Arc::from(resampled)
            };

            if self.cache.len() >= MAX_CACHED_CUES {
                self.cache.remove(0);
            }
            self.cache.push((cache_key, Arc::clone(&converted)));
            converted
        };

        if adapted.is_empty() {
            return Ok(());
        }
        if self.active.len() >= MAX_CONCURRENT_CUES {
            self.active.remove(0);
        }
        self.active.push(ActiveCue {
            samples: adapted,
            cursor: 0,
            gain,
        });
        Ok(())
    }

    /// Mixes active cues into `out` (overwriting `out`) scaled by `master_gain`.
    /// Returns `true` if any non-zero cue samples were written.
    pub fn render_into(&mut self, out: &mut [f32], master_gain: f32) -> bool {
        out.fill(0.0);
        if self.active.is_empty() {
            return false;
        }
        let scale = master_gain.clamp(0.0, 2.0);
        for cue in &mut self.active {
            let remaining = cue.samples.len().saturating_sub(cue.cursor);
            let n = remaining.min(out.len());
            let g = cue.gain * scale;
            let src = &cue.samples[cue.cursor..cue.cursor + n];
            for (dst, &s) in out[..n].iter_mut().zip(src.iter()) {
                *dst += s * g;
            }
            cue.cursor += n;
        }
        self.active.retain(|cue| cue.cursor < cue.samples.len());
        true
    }
}

/// Helper constructor creating a [`SoundCuePcm`] from an owned `Vec<f32>`.
pub fn cue_from_vec(sample_rate_hz: u32, channels: u8, samples: Vec<f32>) -> Arc<SoundCuePcm> {
    Arc::new(SoundCuePcm {
        sample_rate_hz,
        channels,
        samples: Arc::from(samples),
    })
}
