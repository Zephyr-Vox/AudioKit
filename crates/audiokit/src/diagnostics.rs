//! Platform-independent signal measurements, not an audibility classifier.

use thiserror::Error;

const TRUE_PEAK_TAPS_PER_PHASE: usize = 64;
pub(crate) const TRUE_PEAK_GROUP_DELAY_FRAMES: usize = TRUE_PEAK_TAPS_PER_PHASE / 2;
const TRUE_PEAK_OVERSAMPLING: usize = 4;
const TRUE_PEAK_KAISER_BETA: f64 = 4.5;

struct TruePeakKernel {
    phases: [[f32; TRUE_PEAK_TAPS_PER_PHASE]; TRUE_PEAK_OVERSAMPLING],
    /// Conservative upper bound on `max_phase sum_i |w[phase][i]|`, used to prove when a
    /// quiet sliding window cannot exceed a limiter's detector ceiling.
    l1_bound: f32,
}

fn bessel_i0(x: f64) -> f64 {
    let half_x = x * 0.5;
    let mut sum = 1.0_f64;
    let mut term = 1.0_f64;
    for k in 1..=24 {
        term *= half_x / k as f64;
        let sq = term * term;
        sum += sq;
        if sq <= sum * 1e-16 {
            break;
        }
    }
    sum
}

fn true_peak_kernel() -> &'static TruePeakKernel {
    use std::{f64::consts::PI, sync::OnceLock};
    static KERNEL: OnceLock<TruePeakKernel> = OnceLock::new();
    KERNEL.get_or_init(|| {
        let mut phases = [[0.0_f32; TRUE_PEAK_TAPS_PER_PHASE]; TRUE_PEAK_OVERSAMPLING];
        let denom = bessel_i0(TRUE_PEAK_KAISER_BETA);
        let half_span = (TRUE_PEAK_TAPS_PER_PHASE - 1) as f64 * 0.5;
        let mut max_l1 = 1.0_f64;
        for (phase, taps) in phases.iter_mut().enumerate() {
            let mut tmp = [0.0_f64; TRUE_PEAK_TAPS_PER_PHASE];
            for (tap, coefficient) in tmp.iter_mut().enumerate() {
                let distance = tap as f64
                    - (TRUE_PEAK_TAPS_PER_PHASE / 2 - 1) as f64
                    - phase as f64 / TRUE_PEAK_OVERSAMPLING as f64;
                let sinc = if distance.abs() < 1e-12 {
                    1.0
                } else {
                    (PI * distance).sin() / (PI * distance)
                };
                let norm = ((tap as f64 - half_span) / half_span).clamp(-1.0, 1.0);
                let window = bessel_i0(TRUE_PEAK_KAISER_BETA * (1.0 - norm * norm).sqrt()) / denom;
                *coefficient = sinc * window;
            }
            let sum = tmp.iter().sum::<f64>();
            for coefficient in tmp.iter_mut() {
                *coefficient /= sum;
            }
            tmp.reverse();
            let mut l1 = 0.0_f64;
            for (dst, &src) in taps.iter_mut().zip(tmp.iter()) {
                let w = src as f32;
                *dst = w;
                l1 += f64::from(w.abs());
            }
            if phase > 0 {
                max_l1 = max_l1.max(l1);
            }
        }
        TruePeakKernel {
            phases,
            // Add small safety margin for f32 accumulation rounding.
            l1_bound: (max_l1 * 1.0005) as f32,
        }
    })
}

pub(crate) type TruePeakPhases = [[f32; TRUE_PEAK_TAPS_PER_PHASE]; TRUE_PEAK_OVERSAMPLING];

pub(crate) fn true_peak_phases_ref() -> &'static TruePeakPhases {
    &true_peak_kernel().phases
}

pub(crate) fn true_peak_l1_bound() -> f32 {
    true_peak_kernel().l1_bound
}

pub(crate) const TRUE_PEAK_WINDOW_FRAMES: usize = TRUE_PEAK_TAPS_PER_PHASE;

/// Runtime-adjustable thresholds used by signal diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct AudioDiagnosticsConfig {
    /// Minimum same-channel sample delta considered a discontinuity candidate, in Q15 units.
    ///
    /// The default is 16,384 (half scale). Set to `0` to disable discontinuity
    /// candidate counting. This heuristic is intended to locate suspicious
    /// transitions; it does not prove that a listener would hear a click.
    pub discontinuity_threshold_q15: u16,
}

impl Default for AudioDiagnosticsConfig {
    fn default() -> Self {
        Self {
            discontinuity_threshold_q15: 16_384,
        }
    }
}

/// A measurement of one interleaved audio frame, including floating-point mix stages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct AudioFrameMetrics {
    /// Sampling rate of the measured frame, in hertz.
    pub sample_rate_hz: u32,
    /// Number of interleaved channels in the measured frame.
    pub channels: u8,
    /// Number of interleaved samples in the frame, across all channels.
    pub samples: u64,
    /// Largest absolute sample magnitude in Q15 units; values above 32,768 are retained.
    pub peak_q15: u32,
    /// Estimated 4x oversampled true peak in Q15 units.
    pub true_peak_q15: u32,
    /// Frame RMS amplitude in Q15 units, rounded down to an integer.
    pub rms_q15: u32,
    /// Samples at or above unity; this is not proof of audible clipping.
    pub full_scale_samples: u64,
    /// Same-channel adjacent sample jumps above the configured threshold.
    pub discontinuity_candidates: u64,
    /// Threshold used to count discontinuity candidates, in Q15 units.
    pub discontinuity_threshold_q15: u16,
}

/// Cumulative measurements for one named pipeline stage.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct AudioSignalStats {
    /// Number of frames observed by this stage.
    pub frames: u64,
    /// Total number of interleaved samples observed by this stage.
    pub samples: u64,
    /// Sample rate of the most recently observed frame, in hertz.
    pub last_sample_rate_hz: u32,
    /// Channel count of the most recently observed frame.
    pub last_channels: u8,
    /// Highest frame peak observed in Q15 units, including values above digital full scale.
    pub max_peak_q15: u32,
    /// Highest estimated 4x oversampled true peak observed in Q15 units.
    pub max_true_peak_q15: u32,
    /// Highest per-frame RMS observed, in Q15 units.
    pub max_frame_rms_q15: u32,
    /// Total samples at or above unity.
    pub full_scale_samples: u64,
    /// Total same-channel adjacent sample jumps above the configured threshold.
    pub discontinuity_candidates: u64,
    /// Threshold used for the most recently observed frame, in Q15 units.
    pub last_discontinuity_threshold_q15: u16,
}

impl AudioSignalStats {
    /// Adds one frame measurement using saturating counters and returns its stage-local index.
    pub fn record_frame(&mut self, metrics: AudioFrameMetrics) -> u64 {
        self.frames = self.frames.saturating_add(1);
        self.samples = self.samples.saturating_add(metrics.samples);
        self.last_sample_rate_hz = metrics.sample_rate_hz;
        self.last_channels = metrics.channels;
        self.last_discontinuity_threshold_q15 = metrics.discontinuity_threshold_q15;
        self.max_peak_q15 = self.max_peak_q15.max(metrics.peak_q15);
        self.max_true_peak_q15 = self.max_true_peak_q15.max(metrics.true_peak_q15);
        self.max_frame_rms_q15 = self.max_frame_rms_q15.max(metrics.rms_q15);
        self.full_scale_samples = self
            .full_scale_samples
            .saturating_add(metrics.full_scale_samples);
        self.discontinuity_candidates = self
            .discontinuity_candidates
            .saturating_add(metrics.discontinuity_candidates);
        self.frames.saturating_sub(1)
    }
}

/// Invalid PCM shape errors returned by [`AudioSignalAnalyzer`].
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum AudioAnalysisError {
    /// The frame has no valid sample rate or channel layout.
    #[error("PCM sample rate and channel count must be positive")]
    InvalidFormat,
    /// The sample count does not contain complete interleaved channel groups.
    #[error("PCM sample count is not divisible by its channel count")]
    IncompleteInterleavedFrame,
    /// A floating-point sample was NaN or infinite.
    #[error("audio sample is not finite")]
    NonFiniteSample,
}

/// Stateful, allocation-bounded analyzer for signed-16 PCM and normalized f32 mix audio.
///
/// The analyzer retains only the previous sample for each channel so it can
/// count frame-boundary jumps without comparing unrelated channels. Call
/// [`reset_history`](Self::reset_history) after a known discontinuity.
#[derive(Debug, Clone)]
pub struct AudioSignalAnalyzer {
    config: AudioDiagnosticsConfig,
    previous_samples: Vec<Option<i64>>,
    true_peak_estimator: TruePeakEstimator,
    true_peak_history_stale: bool,
    previous_sample_rate_hz: Option<u32>,
}

impl AudioSignalAnalyzer {
    /// Creates an analyzer using the supplied discontinuity threshold.
    pub fn new(config: AudioDiagnosticsConfig) -> Self {
        Self {
            config,
            previous_samples: Vec::new(),
            true_peak_estimator: TruePeakEstimator::new(0),
            true_peak_history_stale: false,
            previous_sample_rate_hz: None,
        }
    }

    /// Replaces the threshold and clears boundary history when its value changes.
    pub fn set_config(&mut self, config: AudioDiagnosticsConfig) {
        if self.config != config {
            self.reset_history();
        }
        self.config = config;
    }

    /// Clears frame-boundary history, for example after a sequence gap or device restart.
    pub fn reset_history(&mut self) {
        self.previous_samples.fill(None);
        self.true_peak_estimator.reset(self.previous_samples.len());
        self.true_peak_history_stale = false;
        self.previous_sample_rate_hz = None;
    }

    /// Measures peak, RMS, full-scale samples, and abrupt same-channel transitions.
    ///
    /// RMS is computed with an integer square root so the result is stable across
    /// platforms. This pass performs no allocation unless the channel layout changes.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame has a zero sample rate/channel count or an
    /// incomplete interleaved sample group.
    pub fn observe_i16_frame(
        &mut self,
        samples: &[i16],
        sample_rate_hz: u32,
        channels: u8,
    ) -> Result<AudioFrameMetrics, AudioAnalysisError> {
        let channel_count = usize::from(channels);
        if sample_rate_hz == 0 || channel_count == 0 {
            return Err(AudioAnalysisError::InvalidFormat);
        }
        if !samples.len().is_multiple_of(channel_count) {
            return Err(AudioAnalysisError::IncompleteInterleavedFrame);
        }
        self.prepare_layout(sample_rate_hz, channel_count);

        let mut peak_q15 = 0_u32;
        let mut true_peak_q15 = 0_u32;
        let mut full_scale_samples = 0_u64;
        let mut discontinuity_candidates = 0_u64;
        let mut sum_squares = 0_u128;
        let threshold = u32::from(self.config.discontinuity_threshold_q15);

        for (index, sample) in samples.iter().copied().enumerate() {
            let channel = index % channel_count;
            true_peak_q15 = true_peak_q15.max(amplitude_to_q15(f64::from(
                self.true_peak_estimator.observe_sample(
                    f32::from(sample) / 32_768.0,
                    channel,
                    channel_count,
                ),
            )));
            let magnitude = i64::from(sample).unsigned_abs();
            peak_q15 = peak_q15.max(magnitude.min(u64::from(u32::MAX)) as u32);
            sum_squares = sum_squares.saturating_add(u128::from(magnitude) * u128::from(magnitude));
            if sample == i16::MIN || sample == i16::MAX {
                full_scale_samples = full_scale_samples.saturating_add(1);
            }

            if threshold > 0
                && let Some(previous) = self.previous_samples[channel]
            {
                let delta = (i64::from(sample) - previous).unsigned_abs();
                if delta >= u64::from(threshold) {
                    discontinuity_candidates = discontinuity_candidates.saturating_add(1);
                }
            }
            self.previous_samples[channel] = Some(i64::from(sample));
        }

        true_peak_q15 = true_peak_q15.max(peak_q15);
        let rms_q15 = if samples.is_empty() {
            0
        } else {
            integer_sqrt(sum_squares / samples.len() as u128).min(u128::from(u32::MAX)) as u32
        };

        Ok(AudioFrameMetrics {
            sample_rate_hz,
            channels,
            samples: samples.len() as u64,
            peak_q15,
            true_peak_q15,
            rms_q15,
            full_scale_samples,
            discontinuity_candidates,
            discontinuity_threshold_q15: self.config.discontinuity_threshold_q15,
        })
    }

    /// Lightweight sample-domain measurement for production render hot paths.
    ///
    /// Computes exact `peak_q15`, `rms_q15`, `full_scale_samples`, and `discontinuity_candidates`
    /// without running the 4x 128-tap `f64` true-peak FIR filter (setting `true_peak_q15 = peak_q15`).
    pub fn observe_f32_frame_fast(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u8,
    ) -> Result<AudioFrameMetrics, AudioAnalysisError> {
        let channel_count = usize::from(channels);
        if sample_rate_hz == 0 || channel_count == 0 {
            return Err(AudioAnalysisError::InvalidFormat);
        }
        if !samples.len().is_multiple_of(channel_count) {
            return Err(AudioAnalysisError::IncompleteInterleavedFrame);
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(AudioAnalysisError::NonFiniteSample);
        }
        self.prepare_layout_fast(sample_rate_hz, channel_count);

        let mut peak_q15 = 0_u32;
        let mut full_scale_samples = 0_u64;
        let mut discontinuity_candidates = 0_u64;
        let mut sum_squares = 0_u128;
        let threshold = u64::from(self.config.discontinuity_threshold_q15);

        for frame in samples.chunks_exact(channel_count) {
            for (channel, &sample) in frame.iter().enumerate() {
                let q15 = (f64::from(sample) * 32_768.0)
                    .round()
                    .clamp(-f64::from(u32::MAX), f64::from(u32::MAX))
                    as i64;
                let magnitude = q15.unsigned_abs().min(u64::from(u32::MAX));
                peak_q15 = peak_q15.max(magnitude as u32);
                sum_squares =
                    sum_squares.saturating_add(u128::from(magnitude) * u128::from(magnitude));
                if sample.abs() >= 1.0 {
                    full_scale_samples = full_scale_samples.saturating_add(1);
                }
                if threshold > 0
                    && let Some(previous) = self.previous_samples[channel]
                    && (q15 - previous).unsigned_abs() >= threshold
                {
                    discontinuity_candidates = discontinuity_candidates.saturating_add(1);
                }
                self.previous_samples[channel] = Some(q15);
            }
        }

        let rms_q15 = if samples.is_empty() {
            0
        } else {
            integer_sqrt(sum_squares / samples.len() as u128).min(u128::from(u32::MAX)) as u32
        };
        Ok(AudioFrameMetrics {
            sample_rate_hz,
            channels,
            samples: samples.len() as u64,
            peak_q15,
            true_peak_q15: peak_q15,
            rms_q15,
            full_scale_samples,
            discontinuity_candidates,
            discontinuity_threshold_q15: self.config.discontinuity_threshold_q15,
        })
    }

    /// Measures normalized floating-point interleaved audio, including values above unity.
    pub fn observe_f32_frame(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u8,
    ) -> Result<AudioFrameMetrics, AudioAnalysisError> {
        let channel_count = usize::from(channels);
        if sample_rate_hz == 0 || channel_count == 0 {
            return Err(AudioAnalysisError::InvalidFormat);
        }
        if !samples.len().is_multiple_of(channel_count) {
            return Err(AudioAnalysisError::IncompleteInterleavedFrame);
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(AudioAnalysisError::NonFiniteSample);
        }
        self.prepare_layout(sample_rate_hz, channel_count);

        let mut peak_q15 = 0_u32;
        let mut true_peak_q15 = 0_u32;
        let mut full_scale_samples = 0_u64;
        let mut discontinuity_candidates = 0_u64;
        let mut sum_squares = 0_u128;
        let threshold = u64::from(self.config.discontinuity_threshold_q15);

        for (index, sample) in samples.iter().copied().enumerate() {
            let q15 = (f64::from(sample) * 32_768.0)
                .round()
                .clamp(-f64::from(u32::MAX), f64::from(u32::MAX)) as i64;
            let magnitude = q15.unsigned_abs().min(u64::from(u32::MAX));
            let channel = index % channel_count;
            true_peak_q15 = true_peak_q15.max(amplitude_to_q15(f64::from(
                self.true_peak_estimator
                    .observe_sample(sample, channel, channel_count),
            )));
            peak_q15 = peak_q15.max(magnitude as u32);
            sum_squares = sum_squares.saturating_add(u128::from(magnitude) * u128::from(magnitude));
            if sample.abs() >= 1.0 {
                full_scale_samples = full_scale_samples.saturating_add(1);
            }
            if threshold > 0
                && let Some(previous) = self.previous_samples[channel]
                && (q15 - previous).unsigned_abs() >= threshold
            {
                discontinuity_candidates = discontinuity_candidates.saturating_add(1);
            }
            self.previous_samples[channel] = Some(q15);
        }

        true_peak_q15 = true_peak_q15.max(peak_q15);
        let rms_q15 = if samples.is_empty() {
            0
        } else {
            integer_sqrt(sum_squares / samples.len() as u128).min(u128::from(u32::MAX)) as u32
        };
        Ok(AudioFrameMetrics {
            sample_rate_hz,
            channels,
            samples: samples.len() as u64,
            peak_q15,
            true_peak_q15,
            rms_q15,
            full_scale_samples,
            discontinuity_candidates,
            discontinuity_threshold_q15: self.config.discontinuity_threshold_q15,
        })
    }

    fn prepare_layout_fast(&mut self, sample_rate_hz: u32, channels: usize) {
        if self.previous_samples.len() != channels {
            self.previous_samples = vec![None; channels];
        } else if self.previous_sample_rate_hz != Some(sample_rate_hz) {
            self.previous_samples.fill(None);
        }
        self.true_peak_history_stale = true;
        self.previous_sample_rate_hz = Some(sample_rate_hz);
    }

    fn prepare_layout(&mut self, sample_rate_hz: u32, channels: usize) {
        if self.previous_samples.len() != channels
            || self.true_peak_estimator.history.len() != channels
        {
            self.previous_samples = vec![None; channels];
            self.true_peak_estimator.reset(channels);
            self.true_peak_history_stale = false;
        } else if self.previous_sample_rate_hz != Some(sample_rate_hz) {
            self.previous_samples.fill(None);
            self.true_peak_estimator.reset(channels);
            self.true_peak_history_stale = false;
        } else if self.true_peak_history_stale {
            self.true_peak_estimator.reset(channels);
            self.true_peak_history_stale = false;
        }
        self.previous_sample_rate_hz = Some(sample_rate_hz);
    }
}

/// Stateful 4x, 32-tap-per-phase Kaiser-sinc reconstruction shared by diagnostics and the limiter.
#[derive(Debug, Clone)]
pub(crate) struct TruePeakEstimator {
    history: Vec<[f32; TRUE_PEAK_TAPS_PER_PHASE * 2]>,
    cursor: usize,
}

impl TruePeakEstimator {
    pub(crate) fn new(channels: usize) -> Self {
        // Initialize outside the sample path; observe only reads immutable coefficients.
        let _ = true_peak_kernel();
        Self {
            history: vec![[0.0; TRUE_PEAK_TAPS_PER_PHASE * 2]; channels],
            cursor: 0,
        }
    }

    pub(crate) fn reset(&mut self, channels: usize) {
        if self.history.len() != channels {
            self.history = vec![[0.0; TRUE_PEAK_TAPS_PER_PHASE * 2]; channels];
        } else {
            self.history.fill([0.0; TRUE_PEAK_TAPS_PER_PHASE * 2]);
        }
        self.cursor = 0;
    }

    /// Updates the mirrored history ring without running the polyphase FIR.
    ///
    /// Used when the caller has mathematically proven the sliding window cannot exceed the
    /// limiter's detector ceiling, preserving bit-exact history for subsequent hot transients.
    #[inline]
    pub(crate) fn push_sample(&mut self, sample: f32, channel: usize, channels: usize) {
        let cursor = self.cursor;
        let history = &mut self.history[channel];
        history[cursor] = sample;
        history[cursor + TRUE_PEAK_TAPS_PER_PHASE] = sample;
        if channel + 1 == channels {
            self.cursor = (cursor + 1) & (TRUE_PEAK_TAPS_PER_PHASE - 1);
        }
    }

    /// Advances the history ring over a contiguous quiet interleaved slice in O(min(frames, 32)).
    #[inline]
    pub(crate) fn push_quiet_interleaved(&mut self, samples: &[f32], channels: usize) {
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }
        let skip = frames.saturating_sub(TRUE_PEAK_TAPS_PER_PHASE);
        if skip > 0 {
            self.cursor = (self.cursor + skip) & (TRUE_PEAK_TAPS_PER_PHASE - 1);
        }
        for frame in samples[skip * channels..].chunks_exact(channels) {
            let cursor = self.cursor;
            for (channel, &sample) in frame.iter().enumerate() {
                let history = &mut self.history[channel];
                history[cursor] = sample;
                history[cursor + TRUE_PEAK_TAPS_PER_PHASE] = sample;
            }
            self.cursor = (cursor + 1) & (TRUE_PEAK_TAPS_PER_PHASE - 1);
        }
    }

    #[inline]
    pub(crate) fn observe_sample(&mut self, sample: f32, channel: usize, channels: usize) -> f32 {
        self.observe_sample_with_phases(sample, channel, channels, true_peak_phases_ref())
    }

    #[inline]
    pub(crate) fn observe_sample_with_phases(
        &mut self,
        sample: f32,
        channel: usize,
        channels: usize,
        phases: &TruePeakPhases,
    ) -> f32 {
        let cursor = self.cursor;
        let history = &mut self.history[channel];
        history[cursor] = sample;
        history[cursor + TRUE_PEAK_TAPS_PER_PHASE] = sample;
        // Mirrored history makes every FIR window contiguous: no per-tap modulo.
        // Phase zero is an exact delayed sample, not an undelayed ingress sample.
        let window = &history[cursor + 1..cursor + 1 + TRUE_PEAK_TAPS_PER_PHASE];
        let mut peak = window[TRUE_PEAK_TAPS_PER_PHASE / 2].abs();
        for phase in &phases[1..] {
            // 8-wide independent accumulators vectorize cleanly onto SSE/AVX2/NEON f32 SIMD.
            let mut sums = [0.0_f32; 8];
            for (samples, weights) in window
                .as_chunks::<8>()
                .0
                .iter()
                .zip(phase.as_chunks::<8>().0)
            {
                for lane in 0..8 {
                    sums[lane] += samples[lane] * weights[lane];
                }
            }
            let interpolated = (sums[0] + sums[1])
                + (sums[2] + sums[3])
                + (sums[4] + sums[5])
                + (sums[6] + sums[7]);
            peak = peak.max(interpolated.abs());
        }
        if channel + 1 == channels {
            self.cursor = (cursor + 1) & (TRUE_PEAK_TAPS_PER_PHASE - 1);
        }
        peak
    }
}

/// Returns the floor of the square root without floating-point platform variance.
fn integer_sqrt(value: u128) -> u128 {
    if value < 2 {
        return value;
    }
    let mut estimate = value;
    let mut next = estimate.div_ceil(2);
    while next < estimate {
        estimate = next;
        next = (estimate + value / estimate) / 2;
    }
    estimate
}

fn amplitude_to_q15(amplitude: f64) -> u32 {
    (amplitude * 32_768.0)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}
