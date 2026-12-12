//! Demand-driven sample-cursor mixing. There is no second packet jitter/startup wait here.
use super::GraphState;
use crate::activity::{ActivityConfig, ActivityDetector};
use crate::diagnostics::{AudioDiagnosticsConfig, AudioFrameMetrics, AudioSignalAnalyzer};
use crate::limiter::{LimiterConfig, LimiterFrameMetrics, MasterLimiter};
use crate::mix::{MAX_SOURCE_VOLUME, MixConfig, SourceGainSmoother};
use crate::resample::PcmClockDriftCorrector;
use crate::resample::ResamplerConfig;
use crate::resample_format::ResampleBlockFormat;
use crate::stream_resample::ContinuousResampler;
use crate::{
    AudioError, AudioFormat, AudioResult, ChannelLayout, SourceKey, StreamEpoch, StreamKind,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Render policy shared by production hosts and future test scenarios.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RenderGraphConfig {
    /// Device/render PCM, independent of encoded source channel counts.
    pub format: AudioFormat,
    /// Explicit simultaneous source/stream admission cap, 1..=128.
    pub max_sources: usize,
    /// Per-source decoded FIFO cap in milliseconds, 40..=500, including rate staging.
    pub max_source_queue_ms: u16,
    /// Maximum demand serviced by one call, 1..=60 milliseconds.
    pub max_render_ms: u16,
    /// Accepted source gain fade, default 50 ms.
    pub gain: MixConfig,
    /// Energy/hysteresis/hangover activity, not packet-presence normalization.
    pub activity: ActivityConfig,
    /// Shared resampler profile used by each isolated source.
    pub resampler: ResamplerConfig,
    /// Source-stage protection, with independent lookahead accounted in metrics.
    pub source_limiter: LimiterConfig,
    /// Final master protection after bus summation; does not quantize PCM.
    pub master_limiter: LimiterConfig,
    /// Power-normalization coefficient smoothing time in milliseconds, 0.1..=100.
    pub normalization_smoothing_ms: f32,
    /// Absolute per-source rate correction cap in ppm, 0..=1000; zero disables correction.
    pub max_source_clock_correction_ppm: u16,
}
impl Default for RenderGraphConfig {
    fn default() -> Self {
        Self {
            format: AudioFormat::new(48_000, ChannelLayout::Stereo).expect("valid default"),
            max_sources: 32,
            max_source_queue_ms: 160,
            max_render_ms: 20,
            gain: MixConfig::default(),
            activity: ActivityConfig::default(),
            resampler: ResamplerConfig::default(),
            source_limiter: LimiterConfig {
                ceiling_dbfs: -3.0,
                lookahead_ms: 1.5,
                attack_ms: 0.5,
                ..Default::default()
            },
            master_limiter: LimiterConfig {
                lookahead_ms: 2.0,
                ..Default::default()
            },
            normalization_smoothing_ms: 5.0,
            max_source_clock_correction_ppm: 500,
        }
    }
}
impl RenderGraphConfig {
    /// Validates all nodes before allocation or source admission.
    pub fn validate(self) -> AudioResult<Self> {
        if !(1..=128).contains(&self.max_sources)
            || !(40..=500).contains(&self.max_source_queue_ms)
            || !(1..=60).contains(&self.max_render_ms)
            || self.max_source_queue_ms < self.max_render_ms
            || u64::from(self.format.sample_rate_hz()) * u64::from(self.max_render_ms) < 1000
            || !self.normalization_smoothing_ms.is_finite()
            || !(0.1..=100.0).contains(&self.normalization_smoothing_ms)
            || self.max_source_clock_correction_ppm > 1000
        {
            return Err(AudioError::InvalidConfig(
                "invalid render graph capacity/demand/smoothing".into(),
            ));
        }
        self.gain
            .validate()
            .map_err(|e| AudioError::InvalidConfig(e.to_string()))?;
        self.activity.validate()?;
        self.resampler
            .validate()
            .map_err(|e| AudioError::InvalidConfig(e.to_string()))?;
        self.source_limiter
            .validate()
            .map_err(|e| AudioError::InvalidConfig(e.to_string()))?;
        self.master_limiter
            .validate()
            .map_err(|e| AudioError::InvalidConfig(e.to_string()))?;
        Ok(self)
    }
}

/// Explicit source registration. Format/epoch changes require replacement, never implicit reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRegistration {
    /// Opaque host-owned source and stream identity.
    pub key: SourceKey,
    /// Restart/reconnect generation owning codec and DSP state.
    pub epoch: StreamEpoch,
    /// Decoder PCM; voice remains mono until render channel mapping.
    pub format: AudioFormat,
    /// Separates speech and desktop normalization buses; no automatic ducking.
    pub kind: StreamKind,
}

/// One source's decision and protection metrics, without PCM content.
#[derive(Debug, Clone, Serialize)]
pub struct SourceRenderMetrics {
    /// Opaque source key for per-run anonymization by the diagnostic exporter.
    pub key: SourceKey,
    /// State-owning epoch.
    pub epoch: StreamEpoch,
    /// Energy-activity decision after gain, distinct from receiving a packet.
    pub active: bool,
    /// Filtered RMS dBFS; None denotes exact zero power.
    pub envelope_dbfs: Option<f64>,
    /// Applied final sample's source gain.
    pub gain: f32,
    /// Frames missing from an already-started source, not startup/EOF silence.
    pub missing_frames: u64,
    /// Queued decoded frames remaining after this demand.
    pub queue_frames: u64,
    /// Source limiter protection and delay metrics.
    pub limiter: LimiterFrameMetrics,
    /// Applied pre-limiter linked-channel source correction, in ppm.
    pub clock_correction_ppm: i32,
    /// Fixed-ratio converter group delay in the render clock, not worker CPU duration.
    pub resampler_delay_frames: u64,
    /// PCM awaiting a complete rate-correction quantum, in render-clock frames.
    pub rate_staging_frames: u64,
    /// Cumulative zeros added only to complete the final rate-correction quantum at EOF.
    pub rate_eof_padding_frames: u64,
}

/// Disjoint children of source_processing_ns, summed across sources for one demand.
/// Allocation and validation inside each region are included; allocator cost is not isolated.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceExecutionProfile {
    /// PCM allocation/zero fill and decoded FIFO extraction.
    pub queue_read_ns: u64,
    /// Production gain ramp, including configuration validation.
    pub gain_ns: u64,
    /// Energy detector and active/mute decision.
    pub activity_ns: u64,
    /// Complete source limiter call, including output allocation and detector/envelope work.
    pub limiter_ns: u64,
    /// Render-rate format construction and channel mapping/allocation.
    pub channel_map_ns: u64,
}

/// Optional worker substage timers. Decoder/admission timers are
/// supplied by ReceiveGraph and are outside render's execution_ns.
/// Source child timers are nested: never add them again to source_processing_ns.
/// Timer overhead is included, so these observations are not a CPU deadline guarantee.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RenderExecutionProfile {
    /// FIFO extraction, gain/activity, source protection and channel expansion, summed across sources.
    pub source_processing_ns: u64,
    /// Disjoint subregions nested inside source_processing_ns, not extra execution time.
    pub source_stages: SourceExecutionProfile,
    /// Bus accumulation and final normalization/summation.
    pub mix_ns: u64,
    /// Master protection and copying its result.
    pub master_limiter_ns: u64,
    /// Pre/post-master signal analysis.
    pub signal_analysis_ns: u64,
    /// Receiver decoder calls, including FEC/PLC; None for render-only demand.
    pub decode_ns: Option<u64>,
    /// Receiver PCM admission/resampling/rate correction; None for render-only demand.
    pub pcm_admission_ns: Option<u64>,
}
fn elapsed_ns(start: std::time::Instant) -> u64 {
    start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

/// One render call's common cursor and stage measurements.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RenderMetrics {
    /// First rendered frame's device-clock cursor.
    pub sample_position: u64,
    /// Complete device-clock frames returned.
    pub frames: u64,
    /// Energy-active speech source count; silence is excluded.
    pub active_voice: usize,
    /// Energy-active desktop/media source count, independent of speech count.
    pub active_desktop: usize,
    /// Pre-master floating mix measurement, retaining overdrive.
    pub pre_master: AudioFrameMetrics,
    /// Post-master final floating measurement.
    pub post_master: AudioFrameMetrics,
    /// Master protection, including lookahead and clamp counts.
    pub master_limiter: LimiterFrameMetrics,
    /// Measured worker execution only; excludes device buffers, transport and artifact I/O.
    pub execution_ns: u64,
    /// None unless the worker explicitly enables detailed timing; no PCM/state changes.
    pub execution_profile: Option<RenderExecutionProfile>,
    /// Per-source gain/activity/queue/protection trace.
    pub sources: Vec<SourceRenderMetrics>,
}

/// Compact exact-capacity ring buffer with slice-copy bulk push/pop (zero power-of-two bloat).
struct SampleRing {
    buf: Vec<f32>,
    head: usize,
    len: usize,
}

impl SampleRing {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: vec![0.0; capacity],
            head: 0,
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn reserve_additional(&mut self, additional: usize) {
        let needed = self.len + additional;
        if needed <= self.buf.len() {
            return;
        }
        let new_cap = needed.max(self.buf.len().saturating_mul(2));
        let mut next = vec![0.0; new_cap];
        let cap = self.buf.len();
        if cap > 0 && self.len > 0 {
            let first = self.len.min(cap - self.head);
            next[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
            let rest = self.len - first;
            if rest > 0 {
                next[first..self.len].copy_from_slice(&self.buf[..rest]);
            }
        }
        self.buf = next;
        self.head = 0;
    }

    #[inline]
    fn push_slice(&mut self, data: &[f32]) {
        if data.is_empty() {
            return;
        }
        self.reserve_additional(data.len());
        let cap = self.buf.len();
        let tail = (self.head + self.len) % cap;
        let first = data.len().min(cap - tail);
        self.buf[tail..tail + first].copy_from_slice(&data[..first]);
        let rest = data.len() - first;
        if rest > 0 {
            self.buf[..rest].copy_from_slice(&data[first..]);
        }
        self.len += data.len();
    }

    #[inline]
    fn pop_into(&mut self, dst: &mut [f32]) -> usize {
        let count = self.len.min(dst.len());
        if count == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let first = count.min(cap - self.head);
        dst[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let rest = count - first;
        if rest > 0 {
            dst[first..count].copy_from_slice(&self.buf[..rest]);
        }
        self.head = (self.head + count) % cap;
        self.len -= count;
        count
    }
}

struct Source {
    registration: SourceRegistration,
    converter: ContinuousResampler,
    fifo: SampleRing,
    activity: ActivityDetector,
    gain: SourceGainSmoother,
    target_gain: f32,
    limiter: MasterLimiter,
    started: bool,
    finished: bool,
    rate_fifo: VecDeque<f32>,
    rate_shape: ResampleBlockFormat,
    corrector: Option<PcmClockDriftCorrector>,
    quantum_samples: usize,
    clock_ppm: i32,
    rate_eof_padding_frames: u64,
}

/// One worker-owned render graph. Arrival submits PCM; only render demand advances the cursor.
pub struct RenderGraph {
    config: RenderGraphConfig,
    sources: BTreeMap<SourceKey, Source>,
    cursor: u64,
    voice_normalization: f32,
    desktop_normalization: f32,
    master: MasterLimiter,
    pre: AudioSignalAnalyzer,
    post: AudioSignalAnalyzer,
    state: GraphState,
    drain_remaining: u64,
    execution_profiling: bool,
    detailed_signal_analysis: bool,
    voice_bus: Vec<f32>,
    desktop_bus: Vec<f32>,
    other_bus: Vec<f32>,
    source_pcm_scratch: Vec<f32>,
    resample_scratch: Vec<f32>,
    rate_quantum_scratch: Vec<f32>,
}
fn processing(error: impl std::fmt::Display) -> AudioError {
    AudioError::Processing(error.to_string())
}
impl RenderGraph {
    /// Constructs the shared render owner with no sources or startup buffering.
    pub fn new(config: RenderGraphConfig) -> AudioResult<Self> {
        let config = config.validate()?;
        let master = MasterLimiter::new(
            config.format.sample_rate_hz(),
            config.format.channels(),
            config.master_limiter,
        )
        .map_err(processing)?;
        let max_render_frames = ((u64::from(config.format.sample_rate_hz())
            * u64::from(config.max_render_ms))
            / 1000) as usize;
        let max_bus_samples =
            max_render_frames.saturating_mul(usize::from(config.format.channels()));
        let max_source_scratch = max_bus_samples.max(max_render_frames.saturating_mul(2));
        let max_quantum_samples =
            (config.format.sample_rate_hz() as usize / 100 + 1).saturating_mul(2);
        Ok(Self {
            config,
            sources: BTreeMap::new(),
            cursor: 0,
            voice_normalization: 1.0,
            desktop_normalization: 1.0,
            master,
            pre: AudioSignalAnalyzer::new(AudioDiagnosticsConfig::default()),
            post: AudioSignalAnalyzer::new(AudioDiagnosticsConfig::default()),
            state: GraphState::Running,
            drain_remaining: 0,
            execution_profiling: false,
            detailed_signal_analysis: false,
            voice_bus: vec![0.0; max_bus_samples],
            desktop_bus: vec![0.0; max_bus_samples],
            other_bus: vec![0.0; max_bus_samples],
            source_pcm_scratch: vec![0.0; max_source_scratch],
            resample_scratch: Vec::with_capacity(max_quantum_samples * 14),
            rate_quantum_scratch: Vec::with_capacity(max_quantum_samples),
        })
    }
    /// Returns the validated shared policy, including both limiter delays.
    pub fn config(&self) -> RenderGraphConfig {
        self.config
    }
    /// Enables worker-side substage timers. Disabled by default to avoid per-source clock reads.
    /// Changing this observation policy does not reset histories or alter PCM.
    pub fn set_execution_profiling(&mut self, enabled: bool) {
        self.execution_profiling = enabled;
    }
    /// Enables full 4x oversampled true-peak measurement on pre/post master diagnostics.
    ///
    /// Disabled by default so production render paths avoid running two extra 128-tap `f64`
    /// diagnostic FIR filters on every block while retaining exact sample-peak, RMS, and
    /// discontinuity metrics. Master true-peak protection itself is unaffected.
    pub fn set_detailed_signal_analysis(&mut self, enabled: bool) {
        self.detailed_signal_analysis = enabled;
    }
    /// Returns whether full 4x oversampled pre/post master signal diagnostics are enabled.
    pub const fn detailed_signal_analysis(&self) -> bool {
        self.detailed_signal_analysis
    }
    /// Returns the cursor advanced exclusively by actual render demand.
    pub fn sample_position(&self) -> u64 {
        self.cursor
    }
    /// Returns graph lifecycle state.
    pub fn state(&self) -> GraphState {
        self.state
    }
    /// Returns currently admitted source/stream count.
    pub fn source_count(&self) -> usize {
        self.sources.len()
    }
    pub(super) fn reset_output_history(&mut self) -> AudioResult<()> {
        self.master = MasterLimiter::new(
            self.config.format.sample_rate_hz(),
            self.config.format.channels(),
            self.config.master_limiter,
        )
        .map_err(processing)?;
        self.pre = AudioSignalAnalyzer::new(AudioDiagnosticsConfig::default());
        self.post = AudioSignalAnalyzer::new(AudioDiagnosticsConfig::default());
        self.voice_normalization = 1.0;
        self.desktop_normalization = 1.0;
        Ok(())
    }
    fn build_source(&self, registration: SourceRegistration) -> AudioResult<Source> {
        if (registration.kind == StreamKind::Voice && registration.format.channels() != 1)
            || (registration.kind == StreamKind::Desktop && registration.format.channels() != 2)
        {
            return Err(AudioError::InvalidConfig(
                "voice source must be mono; desktop stereo".into(),
            ));
        }
        let resampled = AudioFormat::new(
            self.config.format.sample_rate_hz(),
            registration.format.layout(),
        )?;
        let shape = ResampleBlockFormat::new(resampled.sample_rate_hz(), resampled.channels(), 10)?;
        // Exact-sized ring covers max render demand + 10 ms jitter cushion with zero power-of-two
        // bloat; `rate_fifo` and `corrector` stay unallocated until nonzero clock drift occurs.
        let max_render_frames = ((u64::from(self.config.format.sample_rate_hz())
            * u64::from(self.config.max_render_ms))
            / 1000) as usize;
        let fifo_frames = max_render_frames.saturating_add(shape.frame_samples);
        let fifo_capacity = fifo_frames * usize::from(registration.format.channels());
        Ok(Source {
            registration,
            converter: ContinuousResampler::new(
                registration.format,
                resampled,
                10,
                self.config.resampler,
            )?,
            fifo: SampleRing::with_capacity(fifo_capacity),
            activity: ActivityDetector::new(self.config.activity)?,
            gain: SourceGainSmoother::default(),
            target_gain: 1.0,
            limiter: MasterLimiter::new_sample_peak(
                self.config.format.sample_rate_hz(),
                registration.format.channels(),
                self.config.source_limiter,
            )
            .map_err(processing)?,
            started: false,
            finished: false,
            rate_fifo: VecDeque::new(),
            rate_shape: shape,
            corrector: None,
            quantum_samples: shape.interleaved_samples(),
            clock_ppm: 0,
            rate_eof_padding_frames: 0,
        })
    }
    /// Registers an isolated source; an existing key requires an explicit epoch replacement.
    pub fn register(&mut self, registration: SourceRegistration) -> AudioResult<()> {
        if self.state != GraphState::Running {
            return Err(AudioError::Cancelled);
        }
        if self.sources.contains_key(&registration.key) {
            return Err(AudioError::InvalidConfig(
                "source already registered".into(),
            ));
        }
        if self.sources.len() >= self.config.max_sources {
            return Err(AudioError::ResourceExhausted(
                "render source admission cap".into(),
            ));
        }
        let source = self.build_source(registration)?;
        self.sources.insert(registration.key, source);
        Ok(())
    }
    /// Replaces DSP state for a new epoch while preserving the host's target gain/mute policy.
    pub fn replace_source(&mut self, registration: SourceRegistration) -> AudioResult<()> {
        if self
            .sources
            .get(&registration.key)
            .is_some_and(|s| s.registration.epoch == registration.epoch)
        {
            return Err(AudioError::InvalidConfig(
                "replacement must use a new epoch".into(),
            ));
        }
        self.reset_source(registration)
    }
    pub(super) fn reset_source(&mut self, registration: SourceRegistration) -> AudioResult<()> {
        if self.state != GraphState::Running {
            return Err(AudioError::Cancelled);
        }
        let Some(previous) = self.sources.get(&registration.key) else {
            return self.register(registration);
        };
        let target_gain = previous.target_gain;
        let mut source = self.build_source(registration)?;
        source.target_gain = target_gain;
        self.sources.insert(registration.key, source);
        Ok(())
    }
    /// Removes all state for an expired/aborted source; the scheduler owns retirement policy.
    pub fn remove_source(&mut self, key: SourceKey) {
        self.sources.remove(&key);
    }
    /// Applies a validated target at a worker block boundary. Gain retargeting remains continuous.
    pub fn set_gain(&mut self, key: SourceKey, gain: f32) -> AudioResult<()> {
        if !gain.is_finite() || !(0.0..=MAX_SOURCE_VOLUME).contains(&gain) {
            return Err(AudioError::InvalidConfig("invalid source gain".into()));
        }
        let source = self
            .sources
            .get_mut(&key)
            .ok_or_else(|| AudioError::InvalidConfig("unregistered gain source".into()))?;
        source.target_gain = gain;
        Ok(())
    }
    /// Returns a source's render-clock FIFO watermark, never an interleaved sample count.
    pub fn queued_frames(&self, key: SourceKey) -> Option<usize> {
        self.sources
            .get(&key)
            .map(|s| s.fifo.len() / usize::from(s.registration.format.channels()))
    }
    /// Applies a bounded source-clock ratio before source/master protection, never after it.
    /// The receiver owns inferred-clock quality and disturbance gating.
    pub fn set_clock_correction(&mut self, key: SourceKey, ppm: i32) -> AudioResult<()> {
        let source = self
            .sources
            .get_mut(&key)
            .ok_or_else(|| AudioError::InvalidConfig("unregistered clock source".into()))?;
        let cap = i32::from(self.config.max_source_clock_correction_ppm);
        if !(-cap..=cap).contains(&ppm) {
            return Err(AudioError::InvalidConfig(
                "source clock correction exceeds cap".into(),
            ));
        }
        if ppm != 0 && source.corrector.is_none() {
            source.corrector = Some(PcmClockDriftCorrector::new(
                source.rate_shape,
                self.config.max_source_clock_correction_ppm,
            )?);
        }
        source.clock_ppm = ppm;
        Ok(())
    }
    /// Submits at most 120 ms finite PCM to one registered source/epoch. No render occurs here.
    /// Magnitudes above 64 full-scale are rejected as invalid numeric input before DSP state changes.
    pub fn push_pcm(&mut self, key: SourceKey, epoch: StreamEpoch, pcm: &[f32]) -> AudioResult<()> {
        if self.state != GraphState::Running {
            return Err(AudioError::Cancelled);
        }
        let source = self
            .sources
            .get_mut(&key)
            .ok_or_else(|| AudioError::InvalidConfig("unregistered render source".into()))?;
        if source.registration.epoch != epoch || source.finished {
            return Err(AudioError::InvalidFrame(
                "stale/finished render epoch".into(),
            ));
        }
        let input_frames = source.registration.format.frames_in(pcm.len())?.get();
        if input_frames * 1000 > u64::from(source.registration.format.sample_rate_hz()) * 120
            || !pcm.iter().all(|v| v.is_finite() && v.abs() <= 64.0)
        {
            return Err(AudioError::InvalidFrame(
                "invalid/budget-exceeding source PCM".into(),
            ));
        }
        let predicted = (input_frames * u64::from(self.config.format.sample_rate_hz()))
            .div_ceil(u64::from(source.registration.format.sample_rate_hz()));
        let queued = source.fifo.len() as u64 / u64::from(source.registration.format.channels())
            + source.rate_fifo.len() as u64 / u64::from(source.registration.format.channels());
        let cap = u64::from(self.config.format.sample_rate_hz())
            * u64::from(self.config.max_source_queue_ms)
            / 1000;
        // Include one filter block of previously withheld samples in the preflight bound.
        let withheld = source
            .converter
            .pending_input_frames()
            .saturating_mul(u64::from(self.config.format.sample_rate_hz()))
            .div_ceil(u64::from(source.registration.format.sample_rate_hz()));
        if queued + predicted + withheld + u64::from(self.config.format.sample_rate_hz()) / 100 + 2
            > cap
        {
            return Err(AudioError::ResourceExhausted(
                "source PCM FIFO capacity".into(),
            ));
        }
        self.resample_scratch.clear();
        source
            .converter
            .push_into(pcm, &mut self.resample_scratch)?;
        Self::push_rate_samples(
            source,
            &self.resample_scratch,
            &mut self.rate_quantum_scratch,
            self.config.max_source_clock_correction_ppm,
        )?;
        Ok(())
    }
    fn push_rate_samples(
        source: &mut Source,
        mut input: &[f32],
        scratch: &mut Vec<f32>,
        max_ppm: u16,
    ) -> AudioResult<()> {
        // Zero-delay passthrough when clock correction is inactive and no prior rate remainder
        // is staged: eliminates 10 ms quantum staging latency and Slip copy overhead at 0 ppm.
        if source.clock_ppm == 0 && source.rate_fifo.is_empty() {
            source.fifo.push_slice(input);
            return Ok(());
        }
        let quantum = source.quantum_samples;
        if !source.rate_fifo.is_empty() {
            let needed = quantum.saturating_sub(source.rate_fifo.len());
            if input.len() < needed {
                source.rate_fifo.extend(input.iter().copied());
                return Ok(());
            }
            let (prefix, rest) = input.split_at(needed);
            scratch.clear();
            if scratch.capacity() < quantum {
                scratch.reserve(quantum - scratch.len());
            }
            while let Some(sample) = source.rate_fifo.pop_front() {
                scratch.push(sample);
            }
            scratch.extend_from_slice(prefix);
            let corrector = match source.corrector.as_mut() {
                Some(c) => c,
                None => source
                    .corrector
                    .insert(PcmClockDriftCorrector::new(source.rate_shape, max_ppm)?),
            };
            let corrected = corrector.process_f32_ref(scratch, source.clock_ppm)?;
            source.fifo.push_slice(corrected);
            input = rest;
            // If clock correction returned to 0 ppm and the staged remainder is now flushed,
            // forward the rest directly without staging another quantum.
            if source.clock_ppm == 0 {
                source.fifo.push_slice(input);
                return Ok(());
            }
        }
        let corrector = match source.corrector.as_mut() {
            Some(c) => c,
            None => source
                .corrector
                .insert(PcmClockDriftCorrector::new(source.rate_shape, max_ppm)?),
        };
        while input.len() >= quantum {
            let (block, rest) = input.split_at(quantum);
            let corrected = corrector.process_f32_ref(block, source.clock_ppm)?;
            source.fifo.push_slice(corrected);
            input = rest;
        }
        if !input.is_empty() {
            source.rate_fifo.extend(input.iter().copied());
        }
        Ok(())
    }
    fn release_rate_quanta(
        source: &mut Source,
        scratch: &mut Vec<f32>,
        max_ppm: u16,
    ) -> AudioResult<()> {
        if source.rate_fifo.len() < source.quantum_samples {
            return Ok(());
        }
        let corrector = match source.corrector.as_mut() {
            Some(c) => c,
            None => source
                .corrector
                .insert(PcmClockDriftCorrector::new(source.rate_shape, max_ppm)?),
        };
        while source.rate_fifo.len() >= source.quantum_samples {
            scratch.clear();
            if scratch.capacity() < source.quantum_samples {
                scratch.reserve(source.quantum_samples - scratch.len());
            }
            for _ in 0..source.quantum_samples {
                scratch.push(source.rate_fifo.pop_front().expect("complete rate quantum"));
            }
            let corrected = corrector.process_f32_ref(scratch, source.clock_ppm)?;
            source.fifo.push_slice(corrected);
        }
        Ok(())
    }
    /// Services a bounded exact device demand on the common sample cursor; missing source PCM is zero.
    /// Speech/media power normalization is separate, and correlated peaks remain limiter-protected.
    pub fn render_into(&mut self, output: &mut [f32]) -> AudioResult<RenderMetrics> {
        let mut metrics = RenderMetrics::default();
        self.render_into_with_metrics(output, &mut metrics)?;
        Ok(metrics)
    }
    /// Services a bounded exact device demand into `output`, reusing `metrics_out` buffers so the
    /// steady-state render path performs zero heap allocations.
    pub fn render_into_with_metrics(
        &mut self,
        output: &mut [f32],
        metrics_out: &mut RenderMetrics,
    ) -> AudioResult<()> {
        self.render_demand_into(output, false, metrics_out)?;
        if self.state == GraphState::Draining {
            self.drain_remaining = self.drain_remaining.saturating_sub(metrics_out.frames);
            if self.drain_remaining == 0 {
                self.state = GraphState::Stopped;
            }
        }
        Ok(())
    }
    pub(super) fn render_demand_into(
        &mut self,
        output: &mut [f32],
        eof: bool,
        metrics_out: &mut RenderMetrics,
    ) -> AudioResult<()> {
        let started = std::time::Instant::now();
        if self.state == GraphState::Stopped {
            return Err(AudioError::Cancelled);
        }
        let frames = self.config.format.frames_in(output.len())?.get();
        if frames == 0
            || frames * 1000
                > u64::from(self.config.format.sample_rate_hz())
                    * u64::from(self.config.max_render_ms)
        {
            return Err(AudioError::InvalidFrame(
                "render demand exceeds configured block budget or is empty".into(),
            ));
        }
        let end = self
            .cursor
            .checked_add(frames)
            .ok_or_else(|| AudioError::ResourceExhausted("render cursor overflow".into()))?;
        let out_len = output.len();
        if self.voice_bus.len() < out_len {
            self.voice_bus.resize(out_len, 0.0);
            self.desktop_bus.resize(out_len, 0.0);
            self.other_bus.resize(out_len, 0.0);
        }
        let voice = &mut self.voice_bus[..out_len];
        let desktop = &mut self.desktop_bus[..out_len];
        let other = &mut self.other_bus[..out_len];
        voice.fill(0.0);
        desktop.fill(0.0);
        other.fill(0.0);

        let mut active_voice = 0;
        let mut active_desktop = 0;
        metrics_out.sources.clear();
        if metrics_out.sources.capacity() < self.sources.len() {
            metrics_out
                .sources
                .reserve(self.sources.len() - metrics_out.sources.len());
        }
        let mut profile = self
            .execution_profiling
            .then(RenderExecutionProfile::default);
        let pcm_scratch = &mut self.source_pcm_scratch;
        for source in self.sources.values_mut() {
            let source_started = self.execution_profiling.then(std::time::Instant::now);
            let queue_started = self.execution_profiling.then(std::time::Instant::now);
            let source_channels = source.registration.format.channels();
            let source_samples = frames as usize * usize::from(source_channels);
            if pcm_scratch.len() < source_samples {
                pcm_scratch.resize(source_samples, 0.0);
            }
            let pcm = &mut pcm_scratch[..source_samples];
            let available = source.fifo.pop_into(pcm);
            pcm[available..].fill(0.0);
            if let (Some(p), Some(start)) = (&mut profile, queue_started) {
                p.source_stages.queue_read_ns = p
                    .source_stages
                    .queue_read_ns
                    .saturating_add(elapsed_ns(start));
            }
            let gain_started = self.execution_profiling.then(std::time::Instant::now);
            source
                .gain
                .apply_interleaved(
                    pcm,
                    source_channels,
                    self.config.format.sample_rate_hz(),
                    source.target_gain,
                    self.config.gain,
                )
                .map_err(processing)?;
            if let (Some(p), Some(start)) = (&mut profile, gain_started) {
                p.source_stages.gain_ns = p.source_stages.gain_ns.saturating_add(elapsed_ns(start));
            }
            let activity_started = self.execution_profiling.then(std::time::Instant::now);
            let active = source.activity.observe(
                pcm,
                source_channels,
                self.config.format.sample_rate_hz(),
            )? && (source.target_gain > 0.0 || source.gain.current_gain() > 0.0);
            if let (Some(p), Some(start)) = (&mut profile, activity_started) {
                p.source_stages.activity_ns = p
                    .source_stages
                    .activity_ns
                    .saturating_add(elapsed_ns(start));
            }
            let limiter_started = self.execution_profiling.then(std::time::Instant::now);
            let limiter = source
                .limiter
                .process_interleaved_in_place(pcm)
                .map_err(processing)?;
            if let (Some(p), Some(start)) = (&mut profile, limiter_started) {
                p.source_stages.limiter_ns =
                    p.source_stages.limiter_ns.saturating_add(elapsed_ns(start));
            }
            let channel_started = self.execution_profiling.then(std::time::Instant::now);
            // Mono speech stays mono through gain/activity/protection. Expand directly into bus.
            let source_format = AudioFormat::new(
                self.config.format.sample_rate_hz(),
                source.registration.format.layout(),
            )?;
            let bus = match source.registration.kind {
                StreamKind::Voice => {
                    active_voice += usize::from(active);
                    &mut *voice
                }
                StreamKind::Desktop => {
                    active_desktop += usize::from(active);
                    &mut *desktop
                }
                StreamKind::Other => &mut *other,
            };
            crate::channel::accumulate_mapped_into(source_format, self.config.format, pcm, bus)?;
            if let (Some(p), Some(start)) = (&mut profile, source_started) {
                if let Some(channel_start) = channel_started {
                    p.source_stages.channel_map_ns = p
                        .source_stages
                        .channel_map_ns
                        .saturating_add(elapsed_ns(channel_start));
                }
                p.source_processing_ns = p.source_processing_ns.saturating_add(elapsed_ns(start));
            }
            let db = source.activity.envelope_dbfs();
            metrics_out.sources.push(SourceRenderMetrics {
                key: source.registration.key,
                epoch: source.registration.epoch,
                active,
                envelope_dbfs: db.is_finite().then_some(db),
                gain: source.gain.current_gain(),
                missing_frames: if source.started && self.state == GraphState::Running && !eof {
                    (source_samples - available) as u64 / u64::from(source_channels)
                } else {
                    0
                },
                queue_frames: source.fifo.len() as u64 / u64::from(source_channels),
                limiter,
                clock_correction_ppm: source.clock_ppm,
                resampler_delay_frames: source.converter.accounting().delay_frames as u64,
                rate_staging_frames: source.rate_fifo.len() as u64 / u64::from(source_channels),
                rate_eof_padding_frames: source.rate_eof_padding_frames,
            });
            source.started |= available > 0;
        }
        let mix_started = self.execution_profiling.then(std::time::Instant::now);
        let alpha = 1.0
            - (-1000.0
                / self.config.format.sample_rate_hz() as f32
                / self.config.normalization_smoothing_ms)
                .exp();
        let voice_target = 1.0 / (active_voice.max(1) as f32).sqrt();
        let desktop_target = 1.0 / (active_desktop.max(1) as f32).sqrt();
        let channels = usize::from(self.config.format.channels());
        for start in (0..out_len).step_by(channels) {
            self.voice_normalization += (voice_target - self.voice_normalization) * alpha;
            self.desktop_normalization += (desktop_target - self.desktop_normalization) * alpha;
            for index in start..start + channels {
                output[index] = voice[index] * self.voice_normalization
                    + desktop[index] * self.desktop_normalization
                    + other[index];
            }
        }
        if let (Some(p), Some(start)) = (&mut profile, mix_started) {
            p.mix_ns = p.mix_ns.saturating_add(elapsed_ns(start));
        }
        let analysis_started = self.execution_profiling.then(std::time::Instant::now);
        let pre_master = if self.detailed_signal_analysis {
            self.pre.observe_f32_frame(
                output,
                self.config.format.sample_rate_hz(),
                self.config.format.channels(),
            )
        } else {
            self.pre.observe_f32_frame_fast(
                output,
                self.config.format.sample_rate_hz(),
                self.config.format.channels(),
            )
        }
        .map_err(processing)?;
        if let (Some(p), Some(start)) = (&mut profile, analysis_started) {
            p.signal_analysis_ns = elapsed_ns(start);
        }
        let master_started = self.execution_profiling.then(std::time::Instant::now);
        let master_limiter = self
            .master
            .process_interleaved_in_place(output)
            .map_err(processing)?;
        if let (Some(p), Some(start)) = (&mut profile, master_started) {
            p.master_limiter_ns = elapsed_ns(start);
        }
        let analysis_started = self.execution_profiling.then(std::time::Instant::now);
        let post_master = if self.detailed_signal_analysis {
            self.post.observe_f32_frame(
                output,
                self.config.format.sample_rate_hz(),
                self.config.format.channels(),
            )
        } else {
            self.post.observe_f32_frame_fast(
                output,
                self.config.format.sample_rate_hz(),
                self.config.format.channels(),
            )
        }
        .map_err(processing)?;
        if let (Some(p), Some(start)) = (&mut profile, analysis_started) {
            p.signal_analysis_ns = p.signal_analysis_ns.saturating_add(elapsed_ns(start));
        }
        metrics_out.sample_position = self.cursor;
        metrics_out.frames = frames;
        metrics_out.active_voice = active_voice;
        metrics_out.active_desktop = active_desktop;
        metrics_out.pre_master = pre_master;
        metrics_out.post_master = post_master;
        metrics_out.master_limiter = master_limiter;
        metrics_out.execution_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        metrics_out.execution_profile = profile;
        self.cursor = end;
        Ok(())
    }
    /// Begins an explicit finite drain: resampler tails plus source and master lookahead are retained.
    pub fn begin_drain(&mut self) -> AudioResult<()> {
        if self.state != GraphState::Running {
            return Ok(());
        }
        let rate_scratch = &mut self.rate_quantum_scratch;
        let max_ppm = self.config.max_source_clock_correction_ppm;
        for source in self.sources.values_mut() {
            let tail = source.converter.finish()?;
            if source.clock_ppm == 0 && source.rate_fifo.is_empty() {
                source.fifo.push_slice(&tail);
            } else {
                source.rate_fifo.extend(tail);
                if !source.rate_fifo.is_empty() {
                    let remainder = source.rate_fifo.len() % source.quantum_samples;
                    if remainder != 0 {
                        source.rate_eof_padding_frames += (source.quantum_samples - remainder)
                            as u64
                            / u64::from(source.registration.format.channels());
                        source
                            .rate_fifo
                            .extend(std::iter::repeat_n(0.0, source.quantum_samples - remainder));
                    }
                }
                Self::release_rate_quanta(source, rate_scratch, max_ppm)?;
            }
            source.finished = true;
        }
        let queued = self
            .sources
            .values()
            .map(|s| s.fifo.len() as u64 / u64::from(s.registration.format.channels()))
            .max()
            .unwrap_or(0);
        let source_delay = self
            .sources
            .values()
            .map(|s| s.limiter.lookahead_frames() as u64)
            .max()
            .unwrap_or(0);
        let master_delay = self.master.lookahead_frames() as u64;
        self.drain_remaining = if self.cursor == 0 && queued == 0 {
            0
        } else {
            queued
                + source_delay
                + master_delay
                + crate::diagnostics::TRUE_PEAK_GROUP_DELAY_FRAMES as u64
        };
        self.state = if self.drain_remaining == 0 {
            GraphState::Stopped
        } else {
            GraphState::Draining
        };
        Ok(())
    }
    /// Copies a bounded drain prefix, returning per-channel frames; zero means completed.
    pub fn drain_into(&mut self, output: &mut [f32]) -> AudioResult<u64> {
        self.begin_drain()?;
        let capacity = self.config.format.frames_in(output.len())?.get();
        let budget = u64::from(self.config.format.sample_rate_hz())
            * u64::from(self.config.max_render_ms)
            / 1000;
        let frames = capacity.min(self.drain_remaining).min(budget);
        if frames == 0 {
            return Ok(0);
        }
        let samples = usize::try_from(frames)
            .map_err(|_| AudioError::ResourceExhausted("drain overflow".into()))?
            * usize::from(self.config.format.channels());
        self.render_into(&mut output[..samples])?;
        Ok(frames)
    }
    /// Discards all source queues/DSP immediately and makes stop idempotent.
    pub fn abort(&mut self) {
        self.sources.clear();
        self.drain_remaining = 0;
        self.state = GraphState::Stopped;
    }
}
