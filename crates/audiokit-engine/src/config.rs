//! Configuration, command, packet, and telemetry contracts for `audiokit-engine`.

use audiokit::backend::VoiceProcessingStats;
use audiokit::graph::capture::CaptureGraphStats;
use audiokit::graph::receive::ReceiveStats;
use audiokit::{AudioError, PacketDuration, SourceKey, StreamEpoch, StreamKind};
use audiokit_codec_opus::OpusConfig;
use audiokit_platform::host::{AudioHostError, DesktopCaptureTarget};
use audiokit_platform::ports::PortSnapshot;
use audiokit_processing_sonora::{AudioProcessingOptions, NoiseSuppressionMode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

/// Maximum linear gain accepted for local input, master output, and desktop capture controls.
pub const MAX_LOCAL_GAIN: f32 = 2.0;

/// Default WebRTC RNN-VAD speech probability threshold (`0.0..=1.0`) for [`InputMode::VoiceActivity`].
pub const DEFAULT_SPEECH_PROBABILITY_THRESHOLD: f32 = 0.80;

const fn default_speech_probability_threshold() -> f32 {
    DEFAULT_SPEECH_PROBABILITY_THRESHOLD
}

/// Microphone transmission gating mode.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum InputMode {
    /// Automatic voice activity gate combining RMS energy hysteresis with optional WebRTC RNN-VAD
    /// speech classification.
    VoiceActivity {
        /// RMS activation threshold in dBFS (for example `-38.0`).
        enter_dbfs: f32,
        /// RMS deactivation threshold in dBFS (`<= enter_dbfs`, for example `-43.0`).
        exit_dbfs: f32,
        /// Hold time below deactivation criteria before closing the gate, in milliseconds.
        hangover_ms: f32,
        /// Minimum speech probability in `0.0..=1.0` required by the RNN speech classifier
        /// (defaults to `0.55`; set to `0.0` for pure RMS energy gating).
        #[serde(default = "default_speech_probability_threshold")]
        speech_probability_threshold: f32,
    },
    /// Manual push-to-talk gate controlled by UI/OS hotkey state.
    PushToTalk {
        /// Whether the push-to-talk key is currently held.
        active: bool,
    },
    /// Continuous open microphone (still respects [`EngineAudioSettings::mic_muted`]).
    AlwaysOn,
}

impl Default for InputMode {
    fn default() -> Self {
        Self::VoiceActivity {
            enter_dbfs: -38.0,
            exit_dbfs: -43.0,
            hangover_ms: 240.0,
            speech_probability_threshold: DEFAULT_SPEECH_PROBABILITY_THRESHOLD,
        }
    }
}

/// Neural/AI background noise suppression backend selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiNoiseSuppressionMode {
    /// Disable neural noise suppression.
    #[default]
    Off,
    /// Lightweight, low-latency RNNoise (`nnnoiseless`, 10 ms delay, minimal CPU).
    Rnnoise,
    /// Higher-quality full-band DeepFilterNet3 (`deep-filter-rt`, ~30 ms delay).
    DeepFilterNet,
}

/// Voice capture enhancement settings mapped onto Sonora APM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceDspSettings {
    /// Enables acoustic echo cancellation using the actual-consumed playback reference.
    pub aec_enabled: bool,
    /// Traditional background noise suppression aggressiveness.
    pub noise_suppression: NoiseSuppressionMode,
    /// Reserved neural/AI noise suppression backend selection (currently inactive).
    pub ai_noise_suppression: AiNoiseSuppressionMode,
    /// Enables high-pass filter for low-frequency rumble and DC removal.
    pub high_pass_filter: bool,
    /// Enables AGC2 fixed/digital gain control.
    pub agc_enabled: bool,
    /// Enables optional AGC2 adaptive digital gain controller.
    pub adaptive_gain: bool,
}

impl Default for VoiceDspSettings {
    fn default() -> Self {
        Self {
            aec_enabled: true,
            noise_suppression: NoiseSuppressionMode::Moderate,
            ai_noise_suppression: AiNoiseSuppressionMode::Off,
            high_pass_filter: true,
            agc_enabled: true,
            adaptive_gain: false,
        }
    }
}

impl VoiceDspSettings {
    /// Returns the effective Sonora noise suppression mode.
    ///
    /// Neural noise suppression backends are currently disabled, so this returns
    /// [`Self::noise_suppression`] directly.
    pub const fn effective_sonora_noise_suppression(self) -> NoiseSuppressionMode {
        // Neural noise suppression backends are temporarily disabled.
        // match self.ai_noise_suppression {
        //     AiNoiseSuppressionMode::Off => self.noise_suppression,
        //     AiNoiseSuppressionMode::Rnnoise | AiNoiseSuppressionMode::DeepFilterNet => {
        //         NoiseSuppressionMode::Off
        //     }
        // }
        self.noise_suppression
    }

    /// Converts into [`AudioProcessingOptions`] for `SonoraProcessor`.
    pub const fn to_sonora_options(self) -> AudioProcessingOptions {
        AudioProcessingOptions {
            high_pass_filter: self.high_pass_filter,
            noise_suppression: self.effective_sonora_noise_suppression(),
            gain_controller2: self.agc_enabled,
            adaptive_gain: self.adaptive_gain,
        }
    }

    /// Returns `true` when all Sonora APM stages are inactive.
    pub const fn sonora_is_bypass(self) -> bool {
        !self.aec_enabled
            && !self.high_pass_filter
            && matches!(
                self.effective_sonora_noise_suppression(),
                NoiseSuppressionMode::Off
            )
            && !self.agc_enabled
    }

    /// Returns `true` when all enhancement stages are disabled and voice capture can bypass DSP.
    pub const fn is_bypass(self) -> bool {
        // Neural noise suppression backends are temporarily disabled.
        // self.sonora_is_bypass() && matches!(self.ai_noise_suppression, AiNoiseSuppressionMode::Off)
        self.sonora_is_bypass()
    }
}

/// Complete client-local audio configuration consumed by [`crate::AudioEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineAudioSettings {
    /// Selected input device endpoint ID (`None` = system default input).
    pub input_device_id: Option<String>,
    /// Selected output device endpoint ID (`None` = system default output).
    pub output_device_id: Option<String>,
    /// Local microphone capture linear gain (`0.0..=2.0`, where `1.0` = 100%).
    pub input_gain: f32,
    /// Local speaker/headphone master linear gain (`0.0..=2.0`, where `1.0` = 100%).
    pub output_gain: f32,
    /// Local desktop audio capture linear gain (`0.0..=2.0`, where `1.0` = 100%).
    pub desktop_capture_gain: f32,
    /// Whether local microphone transmission is muted.
    pub mic_muted: bool,
    /// Whether remote voice and desktop audio playback is deafened (UI cues still play).
    pub speaker_deafened: bool,
    /// Microphone transmission gate mode (VAD, PTT, or always-on).
    pub input_mode: InputMode,
    /// Encoded Opus packet duration for outbound voice/desktop streams.
    pub opus_ptime: PacketDuration,
    /// Opus codec configuration (voice/desktop bitrates, FEC, expected loss).
    pub opus: OpusConfig,
    /// Capture voice-enhancement settings (AEC3, NS, HPF, AGC2).
    pub dsp: VoiceDspSettings,
    /// Jitter buffer startup target in milliseconds (`20..=200`, default `40`).
    pub jitter_target_ms: u16,
    /// Static acoustic/hardware delay calibration added to playback queue depth for AEC, in ms.
    pub aec_delay_offset_ms: u32,
    /// Maximum encoded Opus packet payload budget in bytes (`1..=4000`, default `1200`).
    pub max_payload_bytes: usize,
}

impl Default for EngineAudioSettings {
    fn default() -> Self {
        Self {
            input_device_id: None,
            output_device_id: None,
            input_gain: 1.0,
            output_gain: 1.0,
            desktop_capture_gain: 1.0,
            mic_muted: false,
            speaker_deafened: false,
            input_mode: InputMode::default(),
            opus_ptime: PacketDuration::Ms20,
            opus: OpusConfig::default(),
            dsp: VoiceDspSettings::default(),
            jitter_target_ms: 40,
            aec_delay_offset_ms: 20,
            max_payload_bytes: 1200,
        }
    }
}

impl EngineAudioSettings {
    /// Validates all numeric bounds and sub-configurations before applying to the engine.
    pub fn validate(&self) -> Result<(), EngineError> {
        for (name, gain) in [
            ("input_gain", self.input_gain),
            ("output_gain", self.output_gain),
            ("desktop_capture_gain", self.desktop_capture_gain),
        ] {
            if !gain.is_finite() || !(0.0..=MAX_LOCAL_GAIN).contains(&gain) {
                return Err(EngineError::InvalidConfig(format!(
                    "{name} must be finite and in 0.0..={MAX_LOCAL_GAIN}"
                )));
            }
        }
        if let InputMode::VoiceActivity {
            enter_dbfs,
            exit_dbfs,
            hangover_ms,
            speech_probability_threshold,
        } = self.input_mode
            && (!enter_dbfs.is_finite()
                || !exit_dbfs.is_finite()
                || !hangover_ms.is_finite()
                || !speech_probability_threshold.is_finite()
                || !(-100.0..=0.0).contains(&enter_dbfs)
                || !(-100.0..=enter_dbfs).contains(&exit_dbfs)
                || !(0.0..=2000.0).contains(&hangover_ms)
                || !(0.0..=1.0).contains(&speech_probability_threshold))
        {
            return Err(EngineError::InvalidConfig(
                "invalid VAD enter/exit/hangover/speech_probability range".into(),
            ));
        }
        self.opus
            .validate()
            .map_err(|e| EngineError::InvalidConfig(e.to_string()))?;
        if !(20..=200).contains(&self.jitter_target_ms) {
            return Err(EngineError::InvalidConfig(
                "jitter_target_ms must be in 20..=200".into(),
            ));
        }
        if self.aec_delay_offset_ms > 500 {
            return Err(EngineError::InvalidConfig(
                "aec_delay_offset_ms must be <= 500".into(),
            ));
        }
        if !(64..=4000).contains(&self.max_payload_bytes) {
            return Err(EngineError::InvalidConfig(
                "max_payload_bytes must be in 64..=4000".into(),
            ));
        }
        Ok(())
    }
}

/// Pre-decoded interleaved floating-point PCM buffer for one UI sound cue.
#[derive(Debug, Clone)]
pub struct SoundCuePcm {
    /// Cue source sample rate in Hz.
    pub sample_rate_hz: u32,
    /// Interleaved channel count (`1` mono or `2` stereo).
    pub channels: u8,
    /// Normalized interleaved `f32` PCM samples.
    pub samples: Arc<[f32]>,
}

/// Encoded outbound packet produced by local microphone or desktop audio capture.
#[derive(Debug, Clone)]
pub struct OutboundPacket {
    /// Stream kind (`StreamKind::Voice` or `StreamKind::Desktop`).
    pub kind: StreamKind,
    /// Per-stream wrapping 16-bit sequence number.
    pub sequence: u16,
    /// Encoded packet duration.
    pub duration: PacketDuration,
    /// First encoded frame's sample cursor in the 48 kHz encoder clock.
    pub sample_position: u64,
    /// Complete Opus payload bytes ready for transport framing.
    pub payload: Vec<u8>,
}

/// Inbound encoded packet submitted by the network/SDK transport into the audio engine.
#[derive(Debug, Clone)]
pub struct InboundPacket {
    /// Remote participant and stream identifier.
    pub source: SourceKey,
    /// Remote stream epoch; a strictly newer epoch cleanly resets decoder/DSP history.
    pub epoch: StreamEpoch,
    /// Stream kind (`StreamKind::Voice` mono or `StreamKind::Desktop` stereo).
    pub kind: StreamKind,
    /// Per-source wrapping 16-bit sequence number.
    pub sequence: u16,
    /// Encoded packet duration.
    pub duration: PacketDuration,
    /// Host-monotonic arrival timestamp in nanoseconds (or `0` to let the engine stamp it).
    pub arrival_ns: u64,
    /// Encoded Opus payload bytes.
    pub payload: Vec<u8>,
}

/// Runtime lifecycle state of [`crate::AudioEngine`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EngineLifecycleState {
    /// Standby outside any voice channel: microphone is closed, worker parks on a condvar with
    /// zero idle wakeups, and playback opens lazily only while playing UI sound cues.
    #[default]
    Standby,
    /// Attached to an active voice channel. When `listen_only` is `true`, microphone open failed
    /// (missing hardware or denied OS permission) and playback continues uninterrupted.
    Active {
        /// `true` when microphone capture is unavailable and only playback is running.
        listen_only: bool,
    },
}

/// Hardware stream direction reported in [`EngineEvent::DeviceLost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineDeviceDirection {
    /// Microphone capture stream.
    Input,
    /// Speaker / headphone playback stream.
    Output,
    /// Desktop or process-tree loopback capture stream.
    DesktopLoopback,
}

/// Structured lifecycle and hardware health events pushed from [`crate::AudioEngine`] to an
/// injected [`EngineEventSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    /// Engine transitioned between standby, active full-duplex, and active listen-only states.
    LifecycleChanged(EngineLifecycleState),
    /// Microphone open failed while attaching a voice session; engine degraded to listen-only.
    CaptureDegraded {
        /// Human-readable OS or host failure detail.
        reason: String,
    },
    /// An active hardware stream reported a terminal device-lost / callback failure.
    DeviceLost {
        /// Which stream direction failed.
        direction: EngineDeviceDirection,
        /// Human-readable backend failure detail.
        reason: String,
    },
    /// Local desktop audio loopback capture stopped (explicitly, on failed start, or because the
    /// target exited).
    DesktopCaptureEnded {
        /// `Some(reason)` when startup failed or capture was terminated by target exit / backend
        /// failure; `None` on explicit stop or session detach.
        reason: Option<String>,
    },
    /// Recoverable command or pipeline error (for example invalid settings or reopen failure).
    Error(String),
}

/// Push-mode runtime callback interface injected into [`crate::AudioEngine`].
///
/// Methods are called from the dedicated audio worker thread and MUST remain fast and nonblocking
/// (for example `try_send` into a Tokio channel or updating a latest-only UI watch cell).
pub trait EngineEventSink: Send + Sync + 'static {
    /// Delivers one encoded outbound voice or desktop Opus packet immediately upon creation.
    fn on_outbound_packet(&self, _packet: OutboundPacket) {}
    /// Delivers a latest-only telemetry and speaking-activity snapshot (~30 Hz while active).
    fn on_telemetry(&self, _telemetry: EngineTelemetry) {}
    /// Delivers a structured lifecycle, degradation, device-lost, or error event.
    fn on_event(&self, _event: EngineEvent) {}
}

/// Fire-and-forget control commands dispatched from a client runtime to [`crate::AudioEngine`].
#[derive(Debug, Clone)]
pub enum EngineCommand {
    /// Enters active voice-channel mode: opens playback and microphone (degrading gracefully to
    /// [`EngineLifecycleState::Active { listen_only: true }`] if microphone capture is unavailable).
    AttachSession,
    /// Leaves the active voice channel: closes microphone and desktop capture, clears remote
    /// sources, and returns to [`EngineLifecycleState::Standby`].
    DetachSession,
    /// Applies updated local audio settings (gains, mute/deafen, VAD/PTT, devices, DSP, ptime).
    UpdateSettings(EngineAudioSettings),
    /// Fast path for updating push-to-talk active state without resending full settings.
    SetPttActive(bool),
    /// Applies server-side moderation mute state independently from the user's local mute toggle.
    SetServerMute {
        /// When `true`, suppresses outbound microphone voice transmission.
        voice_muted: bool,
        /// When `true`, suppresses outbound desktop audio transmission.
        desktop_muted: bool,
    },
    /// Sets local playback gain (`0.0..=2.0`) and mute override for one remote source/stream.
    SetRemoteSourceGain {
        /// Target participant and stream key.
        key: SourceKey,
        /// Linear gain multiplier (`0.0..=2.0`).
        gain: f32,
        /// Whether this source is locally muted.
        locally_muted: bool,
    },
    /// Retires and removes a remote participant/stream immediately (for example on channel leave).
    RemoveRemoteSource(SourceKey),
    /// Starts local desktop audio capture targeting a system endpoint or OS process tree.
    StartDesktopCapture(DesktopCaptureTarget),
    /// Stops active local desktop audio capture.
    StopDesktopCapture,
    /// Plays a decoded UI sound cue through the engine's `StreamKind::Other` mix bus.
    PlayCue {
        /// Pre-decoded cue PCM buffer.
        cue: Arc<SoundCuePcm>,
        /// Linear cue gain multiplier (`0.0..=2.0`).
        gain: f32,
    },
    /// Dynamically updates outbound Opus voice bitrate in bits/second (congestion control).
    SetVoiceBitrateBps(u32),
    /// Dynamically updates outbound Opus desktop audio bitrate in bits/second (congestion control).
    SetDesktopBitrateBps(u32),
    /// Forces immediate reopening of the configured input or output audio hardware stream (for
    /// example after an OS hot-plug or default-device change where the device ID remained `None`).
    ReopenDevice(EngineDeviceDirection),
}

/// Latest-only diagnostic and speaking-activity projection exported by [`crate::AudioEngine`].
#[derive(Debug, Clone, Default)]
pub struct EngineTelemetry {
    /// Current engine lifecycle state (standby, active duplex, or active listen-only).
    pub lifecycle: EngineLifecycleState,
    /// Whether the local user's microphone gate is currently transmitting speech.
    pub local_speaking: bool,
    /// Filtered local microphone RMS level in dBFS (`None` on exact silence).
    pub local_input_dbfs: Option<f32>,
    /// Latest local RNN-VAD speech probability in `0.0..=1.0` (`None` outside hybrid VAD mode).
    pub local_speech_probability: Option<f32>,
    /// Whether server moderation is currently suppressing outbound voice transmission.
    pub server_voice_muted: bool,
    /// Whether server moderation is currently suppressing outbound desktop audio transmission.
    pub server_desktop_muted: bool,
    /// All remote sources currently detected as energy-active in the render mixer.
    pub active_remote_sources: Vec<SourceKey>,
    /// Active remote voice (`StreamKind::Voice`) sources for participant speaking indicators.
    pub active_voice_sources: Vec<SourceKey>,
    /// Filtered post-gain RMS loudness in dBFS for audible remote voice (`StreamKind::Voice`)
    /// sources, matching heard participant volume (muted or silent sources are omitted).
    pub remote_voice_levels: Vec<(SourceKey, f32)>,
    /// Active remote desktop audio (`StreamKind::Desktop`) sources for screen/audio indicators.
    pub active_desktop_sources: Vec<SourceKey>,
    /// Most recent capture worker block execution duration in microseconds.
    pub capture_cpu_us: u64,
    /// Most recent render worker block execution duration in microseconds.
    pub render_cpu_us: u64,
    /// Cumulative receive/jitter/decoder statistics.
    pub receive_stats: ReceiveStats,
    /// Cumulative microphone capture/encoding statistics.
    pub capture_stats: CaptureGraphStats,
    /// Latest Sonora voice processing / AEC statistics.
    pub aec_stats: VoiceProcessingStats,
    /// Latest microphone port callback snapshot, if open.
    pub capture_port: Option<PortSnapshot>,
    /// Latest playback port callback snapshot, if open.
    pub playback_port: Option<PortSnapshot>,
    /// Latest desktop loopback port callback snapshot, if open.
    pub desktop_port: Option<PortSnapshot>,
    /// Whether local desktop audio sharing capture is currently active.
    pub desktop_capture_active: bool,
    /// Most recent recoverable or terminal engine error message, if any.
    pub last_error: Option<String>,
}

/// Errors returned during engine setup or synchronous DSP operations.
#[derive(Debug, Error)]
pub enum EngineError {
    /// One or more configuration fields are invalid.
    #[error("invalid engine configuration: {0}")]
    InvalidConfig(String),
    /// Underlying core DSP or graph error.
    #[error(transparent)]
    Audio(#[from] AudioError),
    /// Underlying native/virtual audio host error.
    #[error(transparent)]
    Host(#[from] AudioHostError),
    /// Worker thread startup or communication failure.
    #[error("audio engine worker failed: {0}")]
    Worker(String),
}
