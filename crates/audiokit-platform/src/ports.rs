//! Fixed-size frame handoff. Endpoints are exclusive, preallocated and never cloned.
use audiokit::backend::CaptureRead;
use audiokit::spsc::{self, Consumer, Producer};
use audiokit::{
    AudioError, AudioFormat, AudioResult, ClockDomain, ClockTimestamp, SampleFrames,
    TimestampQuality,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

/// Raw backend flags; silence is not a missing/discontinuous block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureFlags {
    /// Backend explicitly reported silent samples.
    pub silent: bool,
    /// Sample continuity was lost at this frame boundary.
    pub discontinuity: bool,
    /// Backend timestamp was invalid; its numeric value is not trusted.
    pub timestamp_error: bool,
}

/// Maximum native device channel count carried inline by [`DeviceFrame`] (up to 7.1 surround).
///
/// Bounding each SPSC slot to 8 channels keeps [`DeviceFrame`] compact (~72 bytes vs 168 bytes
/// for 32 channels), cutting SPSC ring memory by ~2.3x and improving callback cache locality.
pub const MAX_DEVICE_CHANNELS: usize = 8;

/// One preallocated native sample frame. Unused channels remain zero.
#[derive(Debug, Clone, Copy)]
pub struct DeviceFrame {
    /// Native, post-conversion samples; only `format.channels()` are meaningful.
    pub samples: [f32; MAX_DEVICE_CHANNELS],
    /// Device sample cursor, not an encoded-packet sequence number.
    pub sample_position: u64,
    /// Raw backend clock nanoseconds. This is NOT a mapped host monotonic timestamp.
    pub device_timestamp_ns: Option<u64>,
    /// Host monotonic handoff time relative to this port's private origin, not presentation time.
    pub host_handoff_ns: Option<u64>,
    /// Native flags retained with the first frame of a block.
    pub flags: CaptureFlags,
}
impl Default for DeviceFrame {
    fn default() -> Self {
        Self {
            samples: [0.0; MAX_DEVICE_CHANNELS],
            sample_position: 0,
            device_timestamp_ns: None,
            host_handoff_ns: None,
            flags: CaptureFlags::default(),
        }
    }
}

/// Immutable counters without PCM or device identifiers.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct PortSnapshot {
    /// Total native callback invocations.
    pub callbacks: u64,
    /// Received/requested device frames, including silence and drops.
    pub device_frames: u64,
    /// Frames rejected because a bounded ring was full.
    pub dropped_frames: u64,
    /// Playback frames replaced by silence after startup.
    pub underrun_frames: u64,
    /// Explicit startup silence, separate from underrun.
    pub startup_frames: u64,
    /// Actual-playback reference frames lost to slow reference processing.
    pub reference_dropped_frames: u64,
    /// Maximum queued native frames.
    pub queue_high_water_frames: u64,
    /// Native xrun notifications, which do not automatically terminate the stream.
    pub xruns: u64,
    /// Nonzero error category indicates a terminal native backend failure.
    pub error_code: u8,
    /// Whether device/reference activity has been stopped.
    pub stopped: bool,
}

/// Port error code reported when OS audio permissions are denied.
pub const PORT_ERROR_PERMISSION_DENIED: u8 = 1;
/// Port error code reported when the audio hardware endpoint is unavailable or unplugged.
pub const PORT_ERROR_DEVICE_UNAVAILABLE: u8 = 2;
/// Port error code reported for unclassified native audio backend failures.
pub const PORT_ERROR_BACKEND: u8 = 3;
/// Port error code reported when an active stream is invalidated (e.g., OS default device switched).
pub const PORT_ERROR_STREAM_INVALIDATED: u8 = 4;

/// Atomic callback counters and stop/error signals; contains no locks or owned errors.
#[derive(Default)]
pub struct PortTelemetry {
    callbacks: AtomicU64,
    frames: AtomicU64,
    dropped: AtomicU64,
    underrun: AtomicU64,
    startup: AtomicU64,
    reference_dropped: AtomicU64,
    high_water: AtomicU64,
    xruns: AtomicU64,
    error: AtomicU8,
    stopped: AtomicBool,
}
impl PortTelemetry {
    /// Reads a best-effort atomic snapshot; fields may span adjacent callbacks.
    pub fn snapshot(&self) -> PortSnapshot {
        PortSnapshot {
            callbacks: self.callbacks.load(Ordering::Relaxed),
            device_frames: self.frames.load(Ordering::Relaxed),
            dropped_frames: self.dropped.load(Ordering::Relaxed),
            underrun_frames: self.underrun.load(Ordering::Relaxed),
            startup_frames: self.startup.load(Ordering::Relaxed),
            reference_dropped_frames: self.reference_dropped.load(Ordering::Relaxed),
            queue_high_water_frames: self.high_water.load(Ordering::Relaxed),
            xruns: self.xruns.load(Ordering::Relaxed),
            error_code: self.error.load(Ordering::Acquire),
            stopped: self.stopped.load(Ordering::Acquire),
        }
    }
    /// Signals stop without dropping heap ownership from a callback.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
    /// Records an xrun notification without constructing an error string.
    pub fn record_xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
    }
    /// Publishes a stable numeric failure code; worker constructs the detailed host error.
    pub fn fail(&self, code: u8) {
        self.error.store(code.max(1), Ordering::Release);
    }
}

/// Worker-side capture/reference reader, preserving per-frame native metadata.
pub struct FrameReader {
    format: AudioFormat,
    consumer: Consumer<DeviceFrame>,
    telemetry: Arc<PortTelemetry>,
}
impl FrameReader {
    /// Returns the native format; channel mapping belongs to a worker graph.
    pub fn format(&self) -> AudioFormat {
        self.format
    }
    /// Pops one published native frame; no allocation or waiting.
    pub fn pop(&mut self) -> Option<DeviceFrame> {
        self.consumer.pop()
    }
    /// Returns a queue-depth snapshot in per-channel frames.
    pub fn queued_frames(&self) -> usize {
        self.consumer.len()
    }
    /// Returns shared PCM-free port telemetry.
    pub fn telemetry(&self) -> Arc<PortTelemetry> {
        Arc::clone(&self.telemetry)
    }
}

/// Native capture callback producer. A single backend callback owns it.
pub struct CaptureIngress {
    format: AudioFormat,
    producer: Producer<DeviceFrame>,
    telemetry: Arc<PortTelemetry>,
    cursor: u64,
    handoff_ns: Option<u64>,
}
impl CaptureIngress {
    /// Starts one callback's metadata accounting without allocating.
    pub fn begin_callback(&mut self) {
        self.begin_callback_at(None);
    }
    /// Supplies a host-monotonic handoff observation without pretending it is device capture time.
    pub fn begin_callback_at(&mut self, handoff_ns: Option<u64>) {
        self.handoff_ns = handoff_ns;
        self.telemetry.callbacks.fetch_add(1, Ordering::Relaxed);
    }
    /// Copies a complete native frame. Missing timestamps remain unavailable.
    /// On overflow the new frame is rejected; the sample cursor still advances.
    pub fn push(
        &mut self,
        samples: &[f32],
        timestamp_ns: Option<u64>,
        flags: CaptureFlags,
    ) -> bool {
        self.telemetry.frames.fetch_add(1, Ordering::Relaxed);
        if samples.len() != usize::from(self.format.channels())
            || !samples.iter().all(|s| s.is_finite())
        {
            self.telemetry.dropped.fetch_add(1, Ordering::Relaxed);
            self.cursor = self.cursor.wrapping_add(1);
            return false;
        }
        let mut frame = DeviceFrame {
            sample_position: self.cursor,
            device_timestamp_ns: timestamp_ns,
            host_handoff_ns: self.handoff_ns,
            flags,
            ..Default::default()
        };
        frame.samples[..samples.len()].copy_from_slice(samples);
        self.cursor = self.cursor.wrapping_add(1);
        let accepted = self.producer.push(frame);
        if !accepted {
            self.telemetry.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.telemetry
            .high_water
            .fetch_max(self.producer.len() as u64, Ordering::Relaxed);
        accepted
    }
    /// Applies an actual backend sample position (e.g. WASAPI device position).
    pub fn set_device_position(&mut self, position: u64) {
        self.cursor = position;
    }
    /// Returns the native format used for callback conversion.
    pub fn format(&self) -> AudioFormat {
        self.format
    }
    /// Returns a worker/error callback telemetry handle; clone outside sample callback.
    pub fn telemetry(&self) -> Arc<PortTelemetry> {
        Arc::clone(&self.telemetry)
    }
}

/// Creates fixed-capacity capture endpoints, rounding frame capacity up to a power of two.
pub fn capture_pair(
    format: AudioFormat,
    capacity_frames: usize,
) -> AudioResult<(CaptureIngress, FrameReader)> {
    if usize::from(format.channels()) > MAX_DEVICE_CHANNELS {
        return Err(AudioError::Unsupported(format!(
            "capture channel count {} exceeds MAX_DEVICE_CHANNELS ({MAX_DEVICE_CHANNELS})",
            format.channels()
        )));
    }
    if capacity_frames == 0 {
        return Err(AudioError::InvalidConfig(
            "capture capacity must be positive".into(),
        ));
    }
    let capacity = capacity_frames
        .checked_next_power_of_two()
        .ok_or_else(|| AudioError::ResourceExhausted("capture capacity overflow".into()))?;
    let (producer, consumer) = spsc::bounded(capacity, DeviceFrame::default())?;
    let telemetry = Arc::new(PortTelemetry::default());
    Ok((
        CaptureIngress {
            format,
            producer,
            telemetry: Arc::clone(&telemetry),
            cursor: 0,
            handoff_ns: None,
        },
        FrameReader {
            format,
            consumer,
            telemetry,
        },
    ))
}

/// Worker-side playback ingress. Writes are bounded; an unaccepted suffix is not silently lost.
pub struct FrameWriter {
    format: AudioFormat,
    producer: Producer<DeviceFrame>,
    telemetry: Arc<PortTelemetry>,
}
impl FrameWriter {
    /// Writes complete finite native PCM frames, accepting only a contiguous prefix.
    pub fn write(&mut self, pcm: &[f32]) -> AudioResult<SampleFrames> {
        if self.telemetry.snapshot().stopped {
            return Err(AudioError::Cancelled);
        }
        let _ = self.format.frames_in(pcm.len())?;
        if !pcm.iter().all(|s| s.is_finite()) {
            return Err(AudioError::InvalidFrame("non-finite playback PCM".into()));
        }
        let channels = usize::from(self.format.channels());
        let mut accepted = 0;
        for samples in pcm.chunks_exact(channels) {
            let mut frame = DeviceFrame::default();
            frame.samples[..channels].copy_from_slice(samples);
            if !self.producer.push(frame) {
                break;
            }
            accepted += 1;
        }
        // An unaccepted suffix is returned to the caller as backpressure for retry, not dropped.
        self.telemetry
            .high_water
            .fetch_max(self.producer.len() as u64, Ordering::Relaxed);
        Ok(SampleFrames::new(accepted))
    }
    /// Returns queue depth in per-channel native frames.
    pub fn queued_frames(&self) -> usize {
        self.producer.len()
    }
    /// Returns shared PCM-free telemetry.
    pub fn telemetry(&self) -> Arc<PortTelemetry> {
        Arc::clone(&self.telemetry)
    }
    /// Returns the native playback format.
    pub fn format(&self) -> AudioFormat {
        self.format
    }
}

/// Callback-owned playback consumer. Reference is published after native conversion.
pub struct PlaybackEgress {
    format: AudioFormat,
    consumer: Consumer<DeviceFrame>,
    reference: Producer<DeviceFrame>,
    telemetry: Arc<PortTelemetry>,
    prebuffer_frames: usize,
    started: bool,
    cursor: u64,
}
impl PlaybackEgress {
    /// Accounts one callback and evaluates startup once, not once per output frame.
    pub fn begin_callback(&mut self) {
        self.telemetry.callbacks.fetch_add(1, Ordering::Relaxed);
        if !self.started && self.consumer.len() >= self.prebuffer_frames {
            self.started = true;
        }
    }
    /// Consumes one frame or produces explicit startup/underrun silence.
    pub fn next_frame(&mut self, timestamp_ns: Option<u64>) -> DeviceFrame {
        let mut frame = if self.started {
            self.consumer.pop().unwrap_or_else(|| {
                self.telemetry.underrun.fetch_add(1, Ordering::Relaxed);
                DeviceFrame {
                    flags: CaptureFlags {
                        silent: true,
                        ..Default::default()
                    },
                    ..Default::default()
                }
            })
        } else {
            self.telemetry.startup.fetch_add(1, Ordering::Relaxed);
            DeviceFrame {
                flags: CaptureFlags {
                    silent: true,
                    ..Default::default()
                },
                ..Default::default()
            }
        };
        frame.sample_position = self.cursor;
        frame.device_timestamp_ns = timestamp_ns;
        self.cursor = self.cursor.wrapping_add(1);
        self.telemetry.frames.store(self.cursor, Ordering::Relaxed);
        frame
    }
    /// Publishes exactly what reached the device buffer, including quantization and silence.
    /// Caller converts native samples back to f32 before this copy-only operation.
    pub fn publish_reference(&mut self, frame: DeviceFrame) {
        if !self.reference.push(frame) {
            self.telemetry
                .reference_dropped
                .fetch_add(1, Ordering::Relaxed);
        }
    }
    /// Returns the native format used by the actual-device and virtual callback.
    pub fn format(&self) -> AudioFormat {
        self.format
    }
    /// Returns shared PCM-free port telemetry.
    pub fn telemetry(&self) -> Arc<PortTelemetry> {
        Arc::clone(&self.telemetry)
    }
}

/// Creates playback plus actual-consumed-reference ports. No AEC work runs in callbacks.
pub fn playback_pair(
    format: AudioFormat,
    capacity_frames: usize,
    prebuffer_frames: usize,
) -> AudioResult<(FrameWriter, PlaybackEgress, FrameReader)> {
    if usize::from(format.channels()) > MAX_DEVICE_CHANNELS {
        return Err(AudioError::Unsupported(format!(
            "playback channel count {} exceeds MAX_DEVICE_CHANNELS ({MAX_DEVICE_CHANNELS})",
            format.channels()
        )));
    }
    if capacity_frames == 0 || prebuffer_frames > capacity_frames {
        return Err(AudioError::InvalidConfig(
            "invalid playback capacity/prebuffer".into(),
        ));
    }
    let capacity = capacity_frames
        .checked_next_power_of_two()
        .ok_or_else(|| AudioError::ResourceExhausted("playback capacity overflow".into()))?;
    let (producer, consumer) = spsc::bounded(capacity, DeviceFrame::default())?;
    let (reference, reference_reader) = spsc::bounded(capacity, DeviceFrame::default())?;
    let telemetry = Arc::new(PortTelemetry::default());
    Ok((
        FrameWriter {
            format,
            producer,
            telemetry: Arc::clone(&telemetry),
        },
        PlaybackEgress {
            format,
            consumer,
            reference,
            telemetry: Arc::clone(&telemetry),
            prebuffer_frames,
            started: false,
            cursor: 0,
        },
        FrameReader {
            format,
            consumer: reference_reader,
            telemetry,
        },
    ))
}

/// Shared worker-side `CapturePort` reader state reused by CPAL, WASAPI process loopback, and
/// virtual headless capture ports so discontinuity/gap/timestamp semantics stay identical.
pub(crate) struct CapturePortAdapter {
    reader: FrameReader,
    pending: Option<DeviceFrame>,
    next_position: Option<u64>,
    domain: ClockDomain,
}

impl CapturePortAdapter {
    pub(crate) fn new(reader: FrameReader, domain: ClockDomain) -> Self {
        Self {
            reader,
            pending: None,
            next_position: None,
            domain,
        }
    }

    pub(crate) fn format(&self) -> AudioFormat {
        self.reader.format()
    }

    pub(crate) fn telemetry(&self) -> Arc<PortTelemetry> {
        self.reader.telemetry()
    }

    pub(crate) fn read_device_frame(&mut self) -> Option<DeviceFrame> {
        self.pending.take().or_else(|| self.reader.pop())
    }

    #[cfg_attr(
        not(any(
            feature = "native-cpal",
            all(windows, feature = "windows-process-loopback")
        )),
        allow(dead_code)
    )]
    pub(crate) fn queued_frames(&self) -> usize {
        self.reader.queued_frames() + usize::from(self.pending.is_some())
    }

    pub(crate) fn read_into(
        &mut self,
        output: &mut [f32],
        error_detail: impl FnOnce() -> String,
    ) -> AudioResult<Option<CaptureRead>> {
        let format = self.reader.format();
        format.frames_in(output.len())?;
        if output.is_empty() {
            return Ok(None);
        }
        if self.reader.telemetry().snapshot().error_code != 0 {
            return Err(AudioError::DeviceLost(error_detail()));
        }
        let Some(first) = self.read_device_frame() else {
            return Ok(None);
        };
        let gap = self
            .next_position
            .map(|p| first.sample_position.saturating_sub(p))
            .unwrap_or(0);
        let channels = usize::from(format.channels());
        output[..channels].copy_from_slice(&first.samples[..channels]);
        let mut frames = 1_u64;
        let mut next = first.sample_position.wrapping_add(1);
        for destination in output[channels..].chunks_exact_mut(channels) {
            let Some(frame) = self.reader.pop() else {
                break;
            };
            if frame.sample_position != next || frame.flags.discontinuity {
                self.pending = Some(frame);
                break;
            }
            destination.copy_from_slice(&frame.samples[..channels]);
            frames += 1;
            next = next.wrapping_add(1);
        }
        self.next_position = Some(next);
        let quality = if first.host_handoff_ns.is_some() {
            TimestampQuality::Estimated
        } else {
            TimestampQuality::Unavailable
        };
        Ok(Some(CaptureRead {
            frames: SampleFrames::new(frames),
            gap_before: SampleFrames::new(gap),
            timestamp: ClockTimestamp {
                domain: self.domain,
                sample_position: first.sample_position,
                monotonic_ns: first.host_handoff_ns,
                quality,
                uncertainty_ns: None,
            },
        }))
    }
}

/// Time-bounded startup attach fader for virtual loopback streams (e.g. Windows 11
/// `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`) that emit ~31 ms of ±1 LSB attach silence followed by
/// an abrupt mid-waveform step. After the bounded attach window elapses, passes all samples
/// (including very quiet audio) through bit-exact with zero amplitude gating.
#[cfg_attr(
    not(all(windows, feature = "windows-process-loopback")),
    allow(dead_code)
)]
pub(crate) struct StartupAttachFader {
    window_remaining_frames: u64,
    fade_total_frames: usize,
    fade_progress: usize,
    resolved: bool,
}

#[cfg_attr(
    not(all(windows, feature = "windows-process-loopback")),
    allow(dead_code)
)]
impl StartupAttachFader {
    const NOISE_FLOOR: f32 = 2.0 / 32_768.0; // ±2 LSB (~-84 dBFS)

    pub(crate) fn new(sample_rate_hz: u32, attach_window_ms: u16, fade_ms: u16) -> Self {
        let window_remaining_frames =
            u64::from(sample_rate_hz) * u64::from(attach_window_ms) / 1_000;
        let fade_total_frames =
            ((u64::from(sample_rate_hz) * u64::from(fade_ms)) / 1_000).max(1) as usize;
        Self {
            window_remaining_frames,
            fade_total_frames,
            fade_progress: 0,
            resolved: false,
        }
    }

    pub(crate) fn apply_frame(&mut self, samples: &mut [f32], silent_flag: bool) {
        if !self.resolved {
            if self.window_remaining_frames > 0 {
                self.window_remaining_frames -= 1;
                if silent_flag || samples.iter().all(|s| s.abs() <= Self::NOISE_FLOOR) {
                    samples.fill(0.0);
                    return;
                }
                // First real audio onset inside the attach window: smoothly ramp in from 0.
                self.resolved = true;
            } else {
                // Attach window elapsed cleanly: pass all subsequent audio through untouched.
                self.resolved = true;
                self.fade_progress = self.fade_total_frames;
                return;
            }
        }
        if self.fade_progress < self.fade_total_frames {
            let gain = self.fade_progress as f32 / self.fade_total_frames as f32;
            for sample in samples {
                *sample *= gain;
            }
            self.fade_progress += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_attach_fader_smooths_initial_step_and_passes_quiet_audio_after_window() {
        let mut fader = StartupAttachFader::new(48_000, 100, 10);
        // Simulate 32 ms of ±1 LSB virtual loopback attach silence.
        for _ in 0..1_536 {
            let mut frame = [1.0 / 32_768.0, -1.0 / 32_768.0];
            fader.apply_frame(&mut frame, false);
            assert_eq!(frame, [0.0, 0.0]);
        }
        // Abrupt mid-waveform step to +0.5 must ramp smoothly over 10 ms (480 frames).
        let mut prev = 0.0_f32;
        let mut max_step = 0.0_f32;
        for _ in 0..600 {
            let mut frame = [0.5_f32, 0.5_f32];
            fader.apply_frame(&mut frame, false);
            max_step = max_step.max((frame[0] - prev).abs());
            prev = frame[0];
        }
        assert!(max_step < 0.005, "attach step was not smoothed: {max_step}");
        assert!((prev - 0.5).abs() < 1e-6);

        // Separate stream with continuous quiet -70 dBFS audio: once the 100 ms window expires,
        // quiet audio must pass through bit-exact without permanent amplitude gating.
        let mut quiet_fader = StartupAttachFader::new(48_000, 100, 10);
        for _ in 0..4_800 {
            let mut frame = [0.0, 0.0];
            quiet_fader.apply_frame(&mut frame, true);
        }
        let mut quiet = [3.0e-4_f32, -3.0e-4_f32]; // ~ -70 dBFS
        quiet_fader.apply_frame(&mut quiet, false);
        assert_eq!(quiet, [3.0e-4_f32, -3.0e-4_f32]);
    }
}
