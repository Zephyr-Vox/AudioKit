//! Deterministic, single-worker duplex voice, desktop loopback, AEC reference, and cue session.

use crate::config::{
    EngineAudioSettings, EngineError, EngineLifecycleState, EngineTelemetry, InboundPacket,
    InputMode, OutboundPacket, SoundCuePcm,
};
use crate::cue::CueMixer;
use audiokit::activity::{ActivityConfig, ActivityDetector};
use audiokit::backend::{AudioEncoder, VoiceProcessor};
use audiokit::channel::map_channels_into;
use audiokit::graph::capture::{CaptureGraph, CaptureGraphConfig, CaptureGraphStats};
use audiokit::graph::capture_pcm::{CapturePcmConfig, CapturePcmGraph};
use audiokit::graph::receive::{
    JitterBufferConfig, PacketOutcome, ReceiveGraph, ReceiveGraphConfig,
};
use audiokit::graph::render::{RenderGraphConfig, RenderMetrics, SourceRegistration};
use audiokit::mix::{MAX_SOURCE_VOLUME, MixConfig, SourceGainSmoother};
use audiokit::resample::ResamplerConfig;
use audiokit::stream_resample::ContinuousResampler;
use audiokit::{
    AudioError, AudioFormat, AudioResult, ChannelLayout, SourceId, SourceKey, StreamEpoch,
    StreamId, StreamKind,
};
use audiokit_codec_opus::{OpusDecoder, OpusEncoder, OpusProfile};
// Neural noise suppression backends are temporarily disabled and unreferenced.
// use crate::config::AiNoiseSuppressionMode;
// use audiokit::SampleFrames;
// use audiokit::backend::VoiceProcessingStats;
// use audiokit_processing_deepfilter::DeepFilterProcessor;
// use audiokit_processing_rnnoise::RnnoiseProcessor;
use audiokit_processing_sonora::{SonoraProcessor, SonoraSpeechVad};
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

const CODEC_SAMPLE_RATE_HZ: u32 = 48_000;
const SPEECH_QUANTUM_SAMPLES: usize = (CODEC_SAMPLE_RATE_HZ / 100) as usize;
const SPEECH_ONSET_FRAMES: u8 = 3;
const SPEECH_EXIT_PROB_RATIO: f32 = 0.50;
const GATE_FADE_MS: u16 = 8;
const GAIN_FADE_MS: u16 = 20;

fn cue_source_key() -> SourceKey {
    SourceKey {
        source: SourceId::new(u64::MAX).expect("nonzero cue source id"),
        stream: StreamId::new(u16::MAX).expect("nonzero cue stream id"),
    }
}

const CUE_EPOCH: StreamEpoch = StreamEpoch(1);

/// Describes which subsystems (if any) must be reopened or rebuilt after applying new settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettingsUpdateOutcome {
    /// Selected input device changed and must be reopened by the worker.
    pub reopen_input_device: bool,
    /// Selected output device changed and must be reopened by the worker.
    pub reopen_output_device: bool,
    /// Microphone DSP or packet duration changed and `CaptureGraph` was rebuilt.
    pub rebuilt_mic_capture: bool,
    /// Desktop packet duration changed and desktop `CaptureGraph` was rebuilt.
    pub rebuilt_desktop_capture: bool,
}

#[derive(Debug, Clone, Copy)]
struct RemoteGainState {
    gain: f32,
    locally_muted: bool,
}

impl Default for RemoteGainState {
    fn default() -> Self {
        Self {
            gain: 1.0,
            locally_muted: false,
        }
    }
}

/// Zero-allocation 10 ms hybrid speech gate combining `ActivityDetector` energy gating with
/// WebRTC RNN-VAD (`SonoraSpeechVad`) onset confirmation and hangover.
struct HybridSpeechGate {
    vad: SonoraSpeechVad,
    fifo: VecDeque<f32>,
    quantum: [f32; SPEECH_QUANTUM_SAMPLES],
    last_probability: Option<f32>,
    consecutive_speech_frames: u8,
    gate_open: bool,
    below_ms: f64,
}

impl HybridSpeechGate {
    fn new() -> AudioResult<Self> {
        Ok(Self {
            vad: SonoraSpeechVad::new(CODEC_SAMPLE_RATE_HZ)?,
            fifo: VecDeque::with_capacity(SPEECH_QUANTUM_SAMPLES * 4),
            quantum: [0.0; SPEECH_QUANTUM_SAMPLES],
            last_probability: None,
            consecutive_speech_frames: 0,
            gate_open: false,
            below_ms: 0.0,
        })
    }

    fn observe(
        &mut self,
        pcm_48k_mono: &[f32],
        energy_active: bool,
        enter_prob: f32,
        hangover_ms: f32,
    ) -> AudioResult<bool> {
        self.fifo.extend(pcm_48k_mono.iter().copied());
        let exit_prob = enter_prob * SPEECH_EXIT_PROB_RATIO;
        let hold_ms = f64::from(hangover_ms);
        while self.fifo.len() >= SPEECH_QUANTUM_SAMPLES {
            for slot in &mut self.quantum {
                *slot = self.fifo.pop_front().expect("complete 10 ms quantum");
            }
            let prob = self.vad.analyze_10ms(&self.quantum)?;
            self.last_probability = Some(prob);
            if !self.gate_open {
                if energy_active && prob >= enter_prob {
                    self.consecutive_speech_frames =
                        self.consecutive_speech_frames.saturating_add(1);
                    if self.consecutive_speech_frames >= SPEECH_ONSET_FRAMES {
                        self.gate_open = true;
                        self.below_ms = 0.0;
                    }
                } else {
                    self.consecutive_speech_frames = 0;
                }
            } else if energy_active && prob >= exit_prob {
                self.below_ms = 0.0;
            } else {
                self.below_ms += 10.0;
                if self.below_ms >= hold_ms {
                    self.gate_open = false;
                    self.consecutive_speech_frames = 0;
                    self.below_ms = 0.0;
                }
            }
        }
        Ok(self.gate_open)
    }

    fn reset_gate(&mut self) {
        self.fifo.clear();
        self.last_probability = None;
        self.consecutive_speech_frames = 0;
        self.gate_open = false;
        self.below_ms = 0.0;
    }

    fn reset_full(&mut self) {
        self.reset_gate();
        self.vad.reset();
    }

    const fn last_probability(&self) -> Option<f32> {
        self.last_probability
    }
}

/// Deterministic, single-worker duplex audio DSP owner.
///
/// Owns microphone capture + Sonora APM + Opus encoding, optional desktop loopback capture +
/// stereo Opus encoding, multi-source Opus receive/jitter/mixing + master true-peak limiting,
/// integrated UI sound cues (`StreamKind::Other`), and smooth anti-click gain/mute/VAD/PTT gating.
pub struct VoiceSessionCore {
    settings: EngineAudioSettings,
    mic_input_format: AudioFormat,
    playback_format: AudioFormat,
    aec_reference_format: AudioFormat,

    mic_frontend: CapturePcmGraph,
    mic_encoder: OpusEncoder,
    mic_packet_samples: usize,
    mic_packet_fifo: VecDeque<f32>,
    mic_packet_pcm: Vec<f32>,
    mic_packet_buffer: Vec<u8>,
    mic_tx_active: bool,
    mic_encoded_frames: u64,
    mic_packets: u64,
    mic_encoding_ns: u64,
    mic_seq: u16,
    mic_input_gain: SourceGainSmoother,
    mic_gate_gain: SourceGainSmoother,
    mic_vad: ActivityDetector,
    mic_vad_dbfs: Option<f32>,
    mic_speech_gate: HybridSpeechGate,
    local_speaking: bool,
    server_voice_muted: bool,
    server_desktop_muted: bool,
    mic_scratch: Vec<f32>,
    mic_post_scratch: Vec<f32>,

    desktop_input_format: Option<AudioFormat>,
    desktop_capture: Option<CaptureGraph>,
    desktop_seq: u16,
    desktop_input_gain: SourceGainSmoother,
    desktop_scratch: Vec<f32>,

    receive: ReceiveGraph,
    remote_gains: BTreeMap<SourceKey, RemoteGainState>,
    remote_kinds: BTreeMap<SourceKey, StreamKind>,
    cue_mixer: CueMixer,
    cue_source_registered: bool,
    cue_tail_blocks: u8,
    cue_scratch: Vec<f32>,
    render_metrics: RenderMetrics,

    ref_resampler: ContinuousResampler,
    ref_mapped_scratch: Vec<f32>,
    ref_resampled_scratch: Vec<f32>,
    ref_fifo: VecDeque<f32>,
    ref_quantum_scratch: Vec<f32>,

    last_capture_cpu_us: u64,
    last_render_cpu_us: u64,
    active_remote_sources: Vec<SourceKey>,
    active_voice_sources: Vec<SourceKey>,
    remote_voice_levels: Vec<(SourceKey, f32)>,
    active_desktop_sources: Vec<SourceKey>,
}

impl VoiceSessionCore {
    /// Creates a new duplex session for the negotiated native microphone and playback formats.
    pub fn new(
        mic_input_format: AudioFormat,
        playback_format: AudioFormat,
        settings: EngineAudioSettings,
    ) -> Result<Self, EngineError> {
        settings.validate()?;
        let aec_reference_format = AudioFormat::new(CODEC_SAMPLE_RATE_HZ, ChannelLayout::Stereo)?;
        let mic_frontend = build_mic_frontend(mic_input_format, aec_reference_format, &settings)?;
        let (mic_encoder, mic_packet_samples) = build_mic_encoder(&settings)?;
        let receive = build_receive_graph(playback_format, &settings)?;

        let ref_mapped_fmt =
            AudioFormat::new(playback_format.sample_rate_hz(), ChannelLayout::Stereo)?;
        let ref_resampler = ContinuousResampler::new(
            ref_mapped_fmt,
            aec_reference_format,
            10,
            ResamplerConfig::default(),
        )?;
        let ref_quantum_samples = (CODEC_SAMPLE_RATE_HZ as usize / 100) * 2;
        let mic_vad = build_vad_detector(settings.input_mode)?;
        let mic_speech_gate = HybridSpeechGate::new()?;

        Ok(Self {
            settings,
            mic_input_format,
            playback_format,
            aec_reference_format,
            mic_frontend,
            mic_encoder,
            mic_packet_samples,
            mic_packet_fifo: VecDeque::with_capacity(mic_packet_samples.saturating_mul(4)),
            mic_packet_pcm: vec![0.0; mic_packet_samples],
            mic_packet_buffer: vec![0; 4000],
            mic_tx_active: false,
            mic_encoded_frames: 0,
            mic_packets: 0,
            mic_encoding_ns: 0,
            mic_seq: 0,
            mic_input_gain: SourceGainSmoother::default(),
            mic_gate_gain: SourceGainSmoother::default(),
            mic_vad,
            mic_vad_dbfs: None,
            mic_speech_gate,
            local_speaking: false,
            server_voice_muted: false,
            server_desktop_muted: false,
            mic_scratch: Vec::with_capacity(4800),
            mic_post_scratch: Vec::with_capacity(4800),
            desktop_input_format: None,
            desktop_capture: None,
            desktop_seq: 0,
            desktop_input_gain: SourceGainSmoother::default(),
            desktop_scratch: Vec::with_capacity(9600),
            receive,
            remote_gains: BTreeMap::new(),
            remote_kinds: BTreeMap::new(),
            cue_mixer: CueMixer::new(playback_format),
            cue_source_registered: false,
            cue_tail_blocks: 0,
            cue_scratch: Vec::with_capacity(1920),
            render_metrics: RenderMetrics::default(),
            ref_resampler,
            ref_mapped_scratch: Vec::with_capacity(4800),
            ref_resampled_scratch: Vec::with_capacity(4800),
            ref_fifo: VecDeque::with_capacity(ref_quantum_samples * 8),
            ref_quantum_scratch: vec![0.0; ref_quantum_samples],
            last_capture_cpu_us: 0,
            last_render_cpu_us: 0,
            active_remote_sources: Vec::with_capacity(32),
            active_voice_sources: Vec::with_capacity(32),
            remote_voice_levels: Vec::with_capacity(32),
            active_desktop_sources: Vec::with_capacity(8),
        })
    }

    /// Returns the currently active engine settings.
    pub fn settings(&self) -> &EngineAudioSettings {
        &self.settings
    }

    /// Returns the native playback format rendered by this session.
    pub const fn playback_format(&self) -> AudioFormat {
        self.playback_format
    }

    /// Returns the native microphone capture format accepted by this session.
    pub const fn mic_input_format(&self) -> AudioFormat {
        self.mic_input_format
    }

    /// Returns whether desktop audio loopback encoding is currently attached.
    pub fn is_desktop_capture_active(&self) -> bool {
        self.desktop_capture.is_some()
    }

    /// Returns `true` while any UI sound cue or its limiter lookahead tail is still draining.
    pub fn has_active_cue_audio(&self) -> bool {
        self.cue_mixer.has_active_cues() || self.cue_source_registered
    }

    /// Rebinds the microphone capture pipeline after reopening a new input hardware device.
    pub fn set_mic_input_format(&mut self, format: AudioFormat) -> Result<(), EngineError> {
        let frontend = build_mic_frontend(format, self.aec_reference_format, &self.settings)?;
        self.mic_frontend = frontend;
        self.mic_input_format = format;
        self.mic_input_gain = SourceGainSmoother::default();
        self.clear_capture_activity();
        Ok(())
    }

    /// Rebinds the receive/render pipeline after reopening a new output hardware device.
    ///
    /// When the new output device negotiates the same [`AudioFormat`], existing remote Opus
    /// decoders and mix tracks are preserved cleanly without dropouts while Sonora AEC3 and the
    /// playback reference FIFO are reset for the changed acoustic path.
    pub fn set_playback_format(&mut self, format: AudioFormat) -> Result<(), EngineError> {
        let new_mic_frontend = if self.settings.dsp.aec_enabled {
            Some(build_mic_frontend(
                self.mic_input_format,
                self.aec_reference_format,
                &self.settings,
            )?)
        } else {
            None
        };

        if format != self.playback_format {
            let receive = build_receive_graph(format, &self.settings)?;
            let ref_mapped_fmt = AudioFormat::new(format.sample_rate_hz(), ChannelLayout::Stereo)?;
            let ref_resampler = ContinuousResampler::new(
                ref_mapped_fmt,
                self.aec_reference_format,
                10,
                ResamplerConfig::default(),
            )?;
            self.receive = receive;
            self.ref_resampler = ref_resampler;
            self.playback_format = format;
            self.cue_mixer = CueMixer::new(format);
            self.cue_source_registered = false;
            self.cue_tail_blocks = 0;
        }

        if let Some(frontend) = new_mic_frontend {
            self.mic_frontend = frontend;
        }
        self.ref_fifo.clear();
        Ok(())
    }

    /// Attaches a local desktop audio loopback encoder for `input_format`.
    pub fn start_desktop_capture(&mut self, input_format: AudioFormat) -> Result<(), EngineError> {
        let graph = build_desktop_capture(input_format, &self.settings)?;
        self.desktop_input_format = Some(input_format);
        self.desktop_capture = Some(graph);
        self.desktop_input_gain = SourceGainSmoother::default();
        Ok(())
    }

    /// Stops and drains local desktop audio loopback capture, returning any final tail packets.
    pub fn stop_desktop_capture(&mut self) -> Result<Vec<OutboundPacket>, EngineError> {
        let Some(mut graph) = self.desktop_capture.take() else {
            return Ok(Vec::new());
        };
        self.desktop_input_format = None;
        let mut out = Vec::new();
        for pkt in graph.finish()? {
            let seq = self.desktop_seq;
            self.desktop_seq = self.desktop_seq.wrapping_add(1);
            out.push(OutboundPacket {
                kind: StreamKind::Desktop,
                sequence: seq,
                duration: self.settings.opus_ptime,
                sample_position: pkt.sample_position,
                payload: pkt.payload,
            });
        }
        Ok(out)
    }

    /// Applies updated settings atomically, hot-applying gains/mute/deafen/VAD/PTT/bitrate and
    /// receive jitter policy without glitches and rebuilding only affected sub-graphs when DSP
    /// topology or packet framing changes. On error, previous settings and DSP state remain intact.
    pub fn update_settings(
        &mut self,
        next: EngineAudioSettings,
    ) -> Result<SettingsUpdateOutcome, EngineError> {
        next.validate()?;
        let prev = &self.settings;
        let mut outcome = SettingsUpdateOutcome {
            reopen_input_device: prev.input_device_id != next.input_device_id,
            reopen_output_device: prev.output_device_id != next.output_device_id,
            ..Default::default()
        };

        // 1. Validate and build all fallible replacements before mutating any state on `self`.
        let new_mic_vad = if vad_params_changed(prev.input_mode, next.input_mode) {
            Some(build_vad_detector(next.input_mode)?)
        } else {
            None
        };

        let needs_mic_frontend_rebuild = prev.dsp != next.dsp;
        let needs_mic_encoder_rebuild = prev.opus_ptime != next.opus_ptime
            || prev.opus.in_band_fec != next.opus.in_band_fec
            || prev.opus.expected_packet_loss_percent != next.opus.expected_packet_loss_percent
            || prev.max_payload_bytes != next.max_payload_bytes;
        let needs_desktop_rebuild = prev.opus_ptime != next.opus_ptime
            || prev.opus.in_band_fec != next.opus.in_band_fec
            || prev.opus.expected_packet_loss_percent != next.opus.expected_packet_loss_percent
            || prev.max_payload_bytes != next.max_payload_bytes;
        let needs_receive_policy_update = prev.jitter_target_ms != next.jitter_target_ms
            || prev.opus.in_band_fec != next.opus.in_band_fec
            || prev.max_payload_bytes != next.max_payload_bytes;

        let new_mic_frontend = if needs_mic_frontend_rebuild {
            Some(build_mic_frontend(
                self.mic_input_format,
                self.aec_reference_format,
                &next,
            )?)
        } else {
            None
        };
        let new_mic_encoder = if needs_mic_encoder_rebuild {
            Some(build_mic_encoder(&next)?)
        } else {
            None
        };
        let new_desktop_capture = match (self.desktop_input_format, needs_desktop_rebuild) {
            (Some(desktop_fmt), true) => Some(build_desktop_capture(desktop_fmt, &next)?),
            _ => None,
        };

        let voice_bitrate_update = if new_mic_encoder.is_none()
            && prev.opus.voice_bitrate_kbps != next.opus.voice_bitrate_kbps
        {
            let effective = audiokit_codec_opus::effective_config_for_payload(
                next.opus,
                next.max_payload_bytes,
                next.opus_ptime,
                false,
            )?;
            Some(u32::from(effective.voice_bitrate_kbps) * 1_000)
        } else {
            None
        };
        let desktop_bitrate_update = if self.desktop_capture.is_some()
            && new_desktop_capture.is_none()
            && prev.opus.desktop_bitrate_kbps != next.opus.desktop_bitrate_kbps
        {
            let effective = audiokit_codec_opus::effective_config_for_payload(
                next.opus,
                next.max_payload_bytes,
                next.opus_ptime,
                true,
            )?;
            Some(u32::from(effective.desktop_bitrate_kbps) * 1_000)
        } else {
            None
        };

        // 2. Apply atomic ReceiveGraph policy update before committing any state.
        let prev_receive_policy = (
            JitterBufferConfig {
                target_ms: prev.jitter_target_ms,
                in_band_fec: prev.opus.in_band_fec,
            },
            prev.max_payload_bytes,
        );
        if needs_receive_policy_update {
            self.receive.update_policy(
                JitterBufferConfig {
                    target_ms: next.jitter_target_ms,
                    in_band_fec: next.opus.in_band_fec,
                },
                next.max_payload_bytes,
            )?;
        }

        // 3. Apply live bitrate updates (validated against payload budget above) before commit,
        //    rolling back ReceiveGraph policy if the codec rejects a live bitrate update.
        let bitrate_result: AudioResult<()> = (|| {
            if let Some(bps) = voice_bitrate_update {
                self.mic_encoder.set_target_bitrate_bps(bps)?;
            }
            if let Some(bps) = desktop_bitrate_update
                && let Some(cap) = self.desktop_capture.as_mut()
            {
                cap.set_target_bitrate_bps(bps)?;
            }
            Ok(())
        })();
        if let Err(err) = bitrate_result {
            if needs_receive_policy_update {
                let _ = self
                    .receive
                    .update_policy(prev_receive_policy.0, prev_receive_policy.1);
            }
            return Err(err.into());
        }

        // 4. Commit all validated state transitions atomically.
        let gains_changed =
            prev.output_gain != next.output_gain || prev.speaker_deafened != next.speaker_deafened;
        let mode_variant_changed =
            std::mem::discriminant(&prev.input_mode) != std::mem::discriminant(&next.input_mode);

        if let Some(vad) = new_mic_vad {
            self.mic_vad = vad;
        }
        if let Some(frontend) = new_mic_frontend {
            self.mic_frontend = frontend;
            outcome.rebuilt_mic_capture = true;
        }
        if let Some((encoder, packet_samples)) = new_mic_encoder {
            self.mic_encoder = encoder;
            self.mic_packet_samples = packet_samples;
            self.mic_packet_fifo.clear();
            self.mic_packet_pcm.resize(packet_samples, 0.0);
            self.mic_tx_active = false;
            outcome.rebuilt_mic_capture = true;
        }
        if let Some(desktop_cap) = new_desktop_capture {
            self.desktop_capture = Some(desktop_cap);
            outcome.rebuilt_desktop_capture = true;
        }
        self.settings = next;
        if mode_variant_changed {
            self.local_speaking = false;
            self.mic_speech_gate.reset_gate();
        }
        self.reconcile_local_speaking();

        if gains_changed {
            self.sync_all_remote_gains();
        }
        Ok(outcome)
    }

    /// Updates Push-to-Talk active state cleanly without rebuilding any pipeline.
    pub fn set_ptt_active(&mut self, active: bool) {
        if let InputMode::PushToTalk { active: slot } = &mut self.settings.input_mode {
            *slot = active;
            if !active {
                self.local_speaking = false;
            }
        }
    }

    /// Applies server-side moderation mute state independently from the user's local mute toggle.
    pub fn set_server_mute(&mut self, voice_muted: bool, desktop_muted: bool) {
        self.server_voice_muted = voice_muted;
        self.server_desktop_muted = desktop_muted;
        if voice_muted {
            self.local_speaking = false;
            self.mic_speech_gate.reset_gate();
        }
    }

    /// Clears local microphone speaking, speech-VAD, and capture framing state immediately (used
    /// when capture hardware is lost, capture processing errors, or a voice session detaches).
    pub fn clear_capture_activity(&mut self) {
        self.local_speaking = false;
        self.mic_vad_dbfs = None;
        self.mic_speech_gate.reset_full();
        self.mic_packet_fifo.clear();
        self.mic_tx_active = false;
    }

    /// Retires all active remote sources (for example when detaching from a voice channel) while
    /// preserving local playback settings and cached UI sound cues.
    pub fn clear_remote_sources(&mut self) {
        let keys: Vec<SourceKey> = self.remote_kinds.keys().copied().collect();
        for key in keys {
            self.receive.remove_source(key);
        }
        self.remote_gains.clear();
        self.remote_kinds.clear();
        self.active_remote_sources.clear();
        self.active_voice_sources.clear();
        self.remote_voice_levels.clear();
        self.active_desktop_sources.clear();
        self.clear_capture_activity();
        self.ref_fifo.clear();
    }

    fn reconcile_local_speaking(&mut self) {
        let blocked = self.settings.mic_muted
            || self.server_voice_muted
            || matches!(
                self.settings.input_mode,
                InputMode::PushToTalk { active: false }
            );
        if blocked {
            self.local_speaking = false;
            self.mic_speech_gate.reset_gate();
        }
    }

    /// Dynamically updates outbound Opus voice bitrate in bits/second without resetting codec state.
    pub fn set_voice_bitrate_bps(&mut self, bits_per_second: u32) -> AudioResult<()> {
        self.mic_encoder.set_target_bitrate_bps(bits_per_second)
    }

    /// Dynamically updates outbound Opus desktop bitrate in bits/second without resetting state.
    pub fn set_desktop_bitrate_bps(&mut self, bits_per_second: u32) -> AudioResult<()> {
        let cap = self
            .desktop_capture
            .as_mut()
            .ok_or_else(|| AudioError::Unsupported("desktop capture is not active".into()))?;
        cap.set_target_bitrate_bps(bits_per_second)
    }

    /// Sets local playback gain (`0.0..=2.0`) and mute state for a remote participant stream.
    pub fn set_remote_source_gain(
        &mut self,
        key: SourceKey,
        gain: f32,
        locally_muted: bool,
    ) -> AudioResult<()> {
        if !gain.is_finite() || !(0.0..=MAX_SOURCE_VOLUME).contains(&gain) {
            return Err(AudioError::InvalidConfig(
                "invalid remote source gain".into(),
            ));
        }
        let state = RemoteGainState {
            gain,
            locally_muted,
        };
        if !locally_muted && (gain - 1.0).abs() <= f32::EPSILON {
            self.remote_gains.remove(&key);
        } else {
            self.remote_gains.insert(key, state);
        }
        let effective = self.effective_remote_gain(state);
        if self.receive.track_epoch(key).is_some() {
            self.receive.set_gain(key, effective)?;
        }
        Ok(())
    }

    /// Removes a remote source immediately from playback while preserving any configured
    /// per-source gain/mute override so a participant who leaves and rejoins retains their mix
    /// policy.
    pub fn remove_remote_source(&mut self, key: SourceKey) {
        self.remote_kinds.remove(&key);
        self.receive.remove_source(key);
        self.active_remote_sources.retain(|&k| k != key);
        self.active_voice_sources.retain(|&k| k != key);
        self.remote_voice_levels.retain(|&(k, _)| k != key);
        self.active_desktop_sources.retain(|&k| k != key);
    }

    /// Enqueues a decoded UI sound cue into the `StreamKind::Other` mix bus.
    pub fn play_cue(&mut self, cue: &SoundCuePcm, gain: f32) -> AudioResult<()> {
        self.cue_mixer.enqueue(cue, gain)
    }

    /// Processes one native microphone capture block through input gain, Sonora APM, post-APM
    /// VAD/PTT/mute smooth gate, and demand-driven Opus encoding, delivering encoded voice packets
    /// via `on_packet`.
    pub fn process_mic_capture<F>(
        &mut self,
        native_pcm: &[f32],
        mut on_packet: F,
    ) -> Result<(), EngineError>
    where
        F: FnMut(OutboundPacket),
    {
        if native_pcm.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        self.mic_scratch.clear();
        self.mic_scratch.extend_from_slice(native_pcm);

        let channels = self.mic_input_format.channels();
        let sample_rate = self.mic_input_format.sample_rate_hz();
        self.mic_input_gain
            .apply_interleaved(
                &mut self.mic_scratch,
                channels,
                sample_rate,
                self.settings.input_gain,
                MixConfig {
                    fade_ms: GAIN_FADE_MS,
                },
            )
            .map_err(|e| AudioError::Processing(e.to_string()))?;

        // Always feed live mic PCM through the resample + Sonora APM frontend so AEC3, HPF, and
        // NS stay converged even while muted or gated off.
        self.mic_frontend
            .push_native_into(&self.mic_scratch, &mut self.mic_post_scratch)?;

        if !self.mic_post_scratch.is_empty() {
            let energy_active =
                self.mic_vad
                    .observe(&self.mic_post_scratch, 1, CODEC_SAMPLE_RATE_HZ)?;
            let env_db = self.mic_vad.envelope_dbfs();
            self.mic_vad_dbfs = env_db.is_finite().then_some(env_db as f32);

            let vad_active = match self.settings.input_mode {
                InputMode::VoiceActivity {
                    hangover_ms,
                    speech_probability_threshold,
                    ..
                } => {
                    if speech_probability_threshold > 0.0 {
                        self.mic_speech_gate.observe(
                            &self.mic_post_scratch,
                            energy_active,
                            speech_probability_threshold,
                            hangover_ms,
                        )?
                    } else {
                        self.mic_speech_gate.reset_gate();
                        energy_active
                    }
                }
                InputMode::PushToTalk { .. } | InputMode::AlwaysOn => {
                    self.mic_speech_gate.reset_gate();
                    false
                }
            };

            let gate_open = !self.settings.mic_muted
                && !self.server_voice_muted
                && match self.settings.input_mode {
                    InputMode::VoiceActivity { .. } => vad_active,
                    InputMode::PushToTalk { active } => active,
                    InputMode::AlwaysOn => true,
                };
            self.local_speaking = gate_open;

            let target_gate = if gate_open { 1.0 } else { 0.0 };
            let was_audible = self.mic_gate_gain.current_gain() > 0.0;
            self.mic_gate_gain
                .apply_interleaved(
                    &mut self.mic_post_scratch,
                    1,
                    CODEC_SAMPLE_RATE_HZ,
                    target_gate,
                    MixConfig {
                        fade_ms: GATE_FADE_MS,
                    },
                )
                .map_err(|e| AudioError::Processing(e.to_string()))?;
            let still_audible = self.mic_gate_gain.current_gain() > 0.0;

            if gate_open || was_audible || still_audible {
                self.mic_tx_active = true;
                self.mic_packet_fifo
                    .extend(self.mic_post_scratch.iter().copied());
                self.drain_mic_packets(&mut on_packet)?;
            }

            // Flush Opus algorithmic lookahead and any partial packet remainder once the smooth
            // gate ramp reaches zero so the remote tail decays cleanly, then pause Opus encoding.
            if self.mic_tx_active && !gate_open && !still_audible {
                let lookahead = self.mic_encoder.lookahead().map_or(0, |f| f.get() as usize);
                if lookahead > 0 {
                    self.mic_packet_fifo
                        .extend(std::iter::repeat_n(0.0, lookahead));
                }
                let rem = self.mic_packet_fifo.len() % self.mic_packet_samples;
                if rem != 0 {
                    self.mic_packet_fifo
                        .extend(std::iter::repeat_n(0.0, self.mic_packet_samples - rem));
                }
                self.drain_mic_packets(&mut on_packet)?;
                self.mic_tx_active = false;
            }
        }

        self.last_capture_cpu_us = started.elapsed().as_micros() as u64;
        Ok(())
    }

    fn drain_mic_packets<F>(&mut self, on_packet: &mut F) -> Result<(), EngineError>
    where
        F: FnMut(OutboundPacket),
    {
        let ptime = self.settings.opus_ptime;
        let max_payload = self.settings.max_payload_bytes;
        while self.mic_packet_fifo.len() >= self.mic_packet_samples {
            for slot in &mut self.mic_packet_pcm {
                *slot = self.mic_packet_fifo.pop_front().expect("complete packet");
            }
            let enc_started = Instant::now();
            let len = self.mic_encoder.encode_into(
                &self.mic_packet_pcm,
                &mut self.mic_packet_buffer[..max_payload],
            )?;
            self.mic_encoding_ns = self
                .mic_encoding_ns
                .saturating_add(enc_started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
            if len == 0 || len > max_payload {
                return Err(EngineError::Audio(AudioError::Processing(
                    "invalid encoded voice packet length".into(),
                )));
            }
            let sample_position = self.mic_encoded_frames;
            self.mic_encoded_frames += self.mic_packet_samples as u64;
            self.mic_packets += 1;
            let seq = self.mic_seq;
            self.mic_seq = self.mic_seq.wrapping_add(1);
            on_packet(OutboundPacket {
                kind: StreamKind::Voice,
                sequence: seq,
                duration: ptime,
                sample_position,
                payload: self.mic_packet_buffer[..len].to_vec(),
            });
        }
        Ok(())
    }

    /// Processes one native desktop loopback capture block through desktop gain and stereo Opus
    /// encoding, delivering encoded desktop audio packets via `on_packet`.
    pub fn process_desktop_capture<F>(
        &mut self,
        native_pcm: &[f32],
        mut on_packet: F,
    ) -> Result<(), EngineError>
    where
        F: FnMut(OutboundPacket),
    {
        if native_pcm.is_empty() {
            return Ok(());
        }
        let (Some(input_fmt), Some(cap)) =
            (self.desktop_input_format, self.desktop_capture.as_mut())
        else {
            return Ok(());
        };
        self.desktop_scratch.clear();
        self.desktop_scratch.extend_from_slice(native_pcm);
        let was_audible = self.desktop_input_gain.current_gain() > 0.0;
        let target_gain = if self.server_desktop_muted {
            0.0
        } else {
            self.settings.desktop_capture_gain
        };
        self.desktop_input_gain
            .apply_interleaved(
                &mut self.desktop_scratch,
                input_fmt.channels(),
                input_fmt.sample_rate_hz(),
                target_gain,
                MixConfig {
                    fade_ms: GAIN_FADE_MS,
                },
            )
            .map_err(|e| AudioError::Processing(e.to_string()))?;
        let still_audible = self.desktop_input_gain.current_gain() > 0.0;
        if self.server_desktop_muted && !was_audible && !still_audible {
            return Ok(());
        }

        let ptime = self.settings.opus_ptime;
        let seq = &mut self.desktop_seq;
        cap.push_native_with(&self.desktop_scratch, |pkt| {
            let s = *seq;
            *seq = seq.wrapping_add(1);
            on_packet(OutboundPacket {
                kind: StreamKind::Desktop,
                sequence: s,
                duration: ptime,
                sample_position: pkt.sample_position,
                payload: pkt.payload.to_vec(),
            });
            Ok(())
        })?;
        Ok(())
    }

    /// Feeds actual-presented native playback reference samples into AEC (`SonoraProcessor`).
    pub fn feed_playback_reference(
        &mut self,
        native_ref_pcm: &[f32],
        playback_queue_ms: u32,
    ) -> Result<(), EngineError> {
        if !self.settings.dsp.aec_enabled || native_ref_pcm.is_empty() {
            return Ok(());
        }
        let mapped_fmt =
            AudioFormat::new(self.playback_format.sample_rate_hz(), ChannelLayout::Stereo)?;
        map_channels_into(
            self.playback_format,
            mapped_fmt,
            native_ref_pcm,
            &mut self.ref_mapped_scratch,
        )?;
        self.ref_resampled_scratch.clear();
        self.ref_resampler
            .push_into(&self.ref_mapped_scratch, &mut self.ref_resampled_scratch)?;
        self.ref_fifo
            .extend(self.ref_resampled_scratch.iter().copied());
        let delay_ms = playback_queue_ms
            .saturating_add(self.settings.aec_delay_offset_ms)
            .min(500);
        while self.ref_fifo.len() >= self.ref_quantum_scratch.len() {
            for slot in &mut self.ref_quantum_scratch {
                let sample = self.ref_fifo.pop_front().expect("complete ref quantum");
                // Sinc resampling can ring slightly above unity on hot valid [-1, 1] playback
                // peaks; clamp in-place before Sonora AEC so the render reference path never
                // allocates or rejects valid 44.1 kHz playback transients.
                *slot = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
            self.mic_frontend
                .analyze_render(&self.ref_quantum_scratch, delay_ms)?;
        }
        Ok(())
    }

    /// Admits one inbound network Opus packet, lazily registering a decoder for new sources/epochs.
    pub fn push_remote_packet(
        &mut self,
        packet: &InboundPacket,
    ) -> Result<PacketOutcome, EngineError> {
        if packet.source == cue_source_key() {
            return Err(EngineError::InvalidConfig(
                "packet source key collides with reserved UI cue key".into(),
            ));
        }
        let needs_register = match self.receive.track_epoch(packet.source) {
            None => true,
            Some(current) => packet.epoch.0 > current.0,
        };
        if needs_register {
            let layout = match packet.kind {
                StreamKind::Voice => ChannelLayout::Mono,
                StreamKind::Desktop | StreamKind::Other => ChannelLayout::Stereo,
            };
            let format = AudioFormat::new(CODEC_SAMPLE_RATE_HZ, layout)?;
            let decoder = OpusDecoder::new(format, packet.duration)?;
            self.receive.register(
                SourceRegistration {
                    key: packet.source,
                    epoch: packet.epoch,
                    format,
                    kind: packet.kind,
                },
                Box::new(decoder),
            )?;
            self.remote_kinds.insert(packet.source, packet.kind);
            let gain_state = self
                .remote_gains
                .get(&packet.source)
                .copied()
                .unwrap_or_default();
            let effective = self.effective_remote_gain(gain_state);
            self.receive.set_gain(packet.source, effective)?;
        }
        Ok(self.receive.push_packet_bytes(
            packet.source,
            packet.epoch,
            packet.sequence,
            packet.duration,
            packet.arrival_ns,
            &packet.payload,
        )?)
    }

    /// Renders one bounded playback block into `output`, mixing active remote streams and UI cues.
    pub fn render_block(&mut self, output: &mut [f32], now_ns: u64) -> Result<(), EngineError> {
        let started = Instant::now();
        if self.cue_mixer.has_active_cues() {
            if !self.cue_source_registered {
                register_cue_source(&mut self.receive, self.playback_format)?;
                self.cue_source_registered = true;
            }
            if self.cue_scratch.len() != output.len() {
                self.cue_scratch.resize(output.len(), 0.0);
            }
            if self
                .cue_mixer
                .render_into(&mut self.cue_scratch, self.settings.output_gain)
            {
                let _ = self
                    .receive
                    .push_local_pcm(cue_source_key(), CUE_EPOCH, &self.cue_scratch);
                // Keep the local cue bus alive for 2 trailing blocks (~20 ms) after the final cue
                // sample so the source/master limiter lookahead drains cleanly without truncation.
                self.cue_tail_blocks = 2;
            }
        } else if self.cue_source_registered {
            if self.cue_tail_blocks > 0 {
                if self.cue_scratch.len() != output.len() {
                    self.cue_scratch.resize(output.len(), 0.0);
                }
                self.cue_scratch.fill(0.0);
                let _ = self
                    .receive
                    .push_local_pcm(cue_source_key(), CUE_EPOCH, &self.cue_scratch);
                self.cue_tail_blocks -= 1;
            } else {
                self.receive.remove_local_pcm_source(cue_source_key());
                self.cue_source_registered = false;
            }
        }
        self.receive
            .render_into_with_metrics(output, now_ns, &mut self.render_metrics)?;

        let cue_key = cue_source_key();
        self.active_remote_sources.clear();
        self.active_voice_sources.clear();
        self.remote_voice_levels.clear();
        self.active_desktop_sources.clear();
        for src in &self.render_metrics.sources {
            if src.key == cue_key {
                continue;
            }
            let kind = self.remote_kinds.get(&src.key).copied();
            if src.active {
                self.active_remote_sources.push(src.key);
                match kind {
                    Some(StreamKind::Desktop) => self.active_desktop_sources.push(src.key),
                    _ => self.active_voice_sources.push(src.key),
                }
            }
            if !matches!(kind, Some(StreamKind::Desktop))
                && let Some(db) = src.envelope_dbfs
                && db.is_finite()
                && db > -90.0
            {
                self.remote_voice_levels.push((src.key, db as f32));
            }
        }
        self.last_render_cpu_us = started.elapsed().as_micros() as u64;
        Ok(())
    }

    /// Captures a latest-only telemetry snapshot suitable for UI speaking rings and diagnostics.
    pub fn telemetry(&self) -> EngineTelemetry {
        let frontend = self.mic_frontend.statistics();
        let capture_stats = CaptureGraphStats {
            input_frames: frontend.input_frames,
            encoded_frames: self.mic_encoded_frames,
            packets: self.mic_packets,
            resampler_eof_padding_frames: frontend.resampler_eof_padding_frames,
            processing_eof_padding_frames: frontend.processing_eof_padding_frames,
            packet_eof_padding_frames: 0,
            processing_execution_ns: frontend.processing_execution_ns,
            encoding_execution_ns: self.mic_encoding_ns,
            resampler_delay_frames: frontend.resampler_delay_frames,
            processing_delay_frames: frontend.processing_delay_frames,
            encoder_lookahead_frames: self.mic_encoder.lookahead().map(|f| f.get()),
        };
        EngineTelemetry {
            lifecycle: EngineLifecycleState::default(),
            local_speaking: self.local_speaking,
            local_input_dbfs: self.mic_vad_dbfs,
            local_speech_probability: self.mic_speech_gate.last_probability(),
            server_voice_muted: self.server_voice_muted,
            server_desktop_muted: self.server_desktop_muted,
            active_remote_sources: self.active_remote_sources.clone(),
            active_voice_sources: self.active_voice_sources.clone(),
            remote_voice_levels: self.remote_voice_levels.clone(),
            active_desktop_sources: self.active_desktop_sources.clone(),
            capture_cpu_us: self.last_capture_cpu_us,
            render_cpu_us: self.last_render_cpu_us,
            receive_stats: self.receive.statistics(),
            capture_stats,
            aec_stats: self.mic_frontend.processor_statistics().unwrap_or_default(),
            capture_port: None,
            playback_port: None,
            desktop_port: None,
            desktop_capture_active: self.desktop_capture.is_some(),
            last_error: None,
        }
    }

    fn effective_remote_gain(&self, state: RemoteGainState) -> f32 {
        if self.settings.speaker_deafened || state.locally_muted {
            0.0
        } else {
            (state.gain * self.settings.output_gain).clamp(0.0, MAX_SOURCE_VOLUME)
        }
    }

    fn sync_all_remote_gains(&mut self) {
        let keys: Vec<SourceKey> = self.remote_kinds.keys().copied().collect();
        for key in keys {
            if self.receive.track_epoch(key).is_some() {
                let state = self.remote_gains.get(&key).copied().unwrap_or_default();
                let effective = self.effective_remote_gain(state);
                let _ = self.receive.set_gain(key, effective);
            }
        }
    }
}

fn build_vad_detector(mode: InputMode) -> Result<ActivityDetector, EngineError> {
    let config = match mode {
        InputMode::VoiceActivity {
            enter_dbfs,
            exit_dbfs,
            hangover_ms,
            ..
        } => ActivityConfig {
            enter_dbfs,
            exit_dbfs,
            hangover_ms,
            ..ActivityConfig::default()
        },
        InputMode::PushToTalk { .. } | InputMode::AlwaysOn => ActivityConfig::default(),
    };
    Ok(ActivityDetector::new(config)?)
}

fn vad_params_changed(prev: InputMode, next: InputMode) -> bool {
    match (prev, next) {
        (
            InputMode::VoiceActivity {
                enter_dbfs: a_in,
                exit_dbfs: a_out,
                hangover_ms: a_hang,
                ..
            },
            InputMode::VoiceActivity {
                enter_dbfs: b_in,
                exit_dbfs: b_out,
                hangover_ms: b_hang,
                ..
            },
        ) => a_in != b_in || a_out != b_out || a_hang != b_hang,
        (_, InputMode::VoiceActivity { .. }) => true,
        _ => false,
    }
}

// Disabled: neural noise suppression backends are inactive.
//
// struct ChainedVoiceProcessor {
//     sonora: SonoraProcessor,
//     denoiser: Box<dyn VoiceProcessor>,
// }
//
// impl VoiceProcessor for ChainedVoiceProcessor {
//     fn capture_format(&self) -> AudioFormat {
//         self.sonora.capture_format()
//     }
//
//     fn render_format(&self) -> AudioFormat {
//         self.sonora.render_format()
//     }
//
//     fn process_capture(&mut self, pcm: &mut [f32]) -> AudioResult<()> {
//         self.sonora.process_capture(pcm)?;
//         for sample in pcm.iter_mut() {
//             *sample = if sample.is_finite() {
//                 sample.clamp(-1.0, 1.0)
//             } else {
//                 0.0
//             };
//         }
//         self.denoiser.process_capture(pcm)
//     }
//
//     fn analyze_render(&mut self, pcm: &[f32]) -> AudioResult<()> {
//         self.sonora.analyze_render(pcm)
//     }
//
//     fn set_delay_ms(&mut self, delay_ms: u32) -> AudioResult<()> {
//         self.sonora.set_delay_ms(delay_ms)
//     }
//
//     fn statistics(&self) -> VoiceProcessingStats {
//         self.sonora.statistics()
//     }
//
//     fn algorithmic_delay(&self) -> Option<SampleFrames> {
//         match (
//             self.sonora.algorithmic_delay(),
//             self.denoiser.algorithmic_delay(),
//         ) {
//             (Some(a), Some(b)) => Some(SampleFrames::new(a.get().saturating_add(b.get()))),
//             _ => None,
//         }
//     }
// }

fn build_mic_frontend(
    input_format: AudioFormat,
    aec_reference_format: AudioFormat,
    settings: &EngineAudioSettings,
) -> Result<CapturePcmGraph, EngineError> {
    let codec_format = AudioFormat::new(CODEC_SAMPLE_RATE_HZ, ChannelLayout::Mono)?;
    let processor: Option<Box<dyn VoiceProcessor>> = if settings.dsp.is_bypass() {
        None
    } else {
        let sonora = if settings.dsp.sonora_is_bypass() {
            None
        } else {
            Some(SonoraProcessor::new(
                codec_format,
                aec_reference_format,
                settings.dsp.aec_enabled,
                settings.dsp.to_sonora_options(),
            )?)
        };
        // Neural noise suppression backends are temporarily disabled and unreferenced.
        // let denoiser: Option<Box<dyn VoiceProcessor>> = match settings.dsp.ai_noise_suppression {
        //     AiNoiseSuppressionMode::Off => None,
        //     AiNoiseSuppressionMode::Rnnoise => Some(Box::new(RnnoiseProcessor::new(
        //         codec_format,
        //         aec_reference_format,
        //     )?)),
        //     AiNoiseSuppressionMode::DeepFilterNet => Some(Box::new(DeepFilterProcessor::new(
        //         codec_format,
        //         aec_reference_format,
        //     )?)),
        // };
        // match (sonora, denoiser) {
        //     (Some(sonora), Some(denoiser)) => {
        //         Some(Box::new(ChainedVoiceProcessor { sonora, denoiser }))
        //     }
        //     (Some(sonora), None) => Some(Box::new(sonora)),
        //     (None, Some(denoiser)) => Some(denoiser),
        //     (None, None) => None,
        // }
        sonora.map(|processor| Box::new(processor) as Box<dyn VoiceProcessor>)
    };
    Ok(CapturePcmGraph::new(
        CapturePcmConfig {
            input_format,
            output_format: codec_format,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 100,
        },
        processor,
    )?)
}

fn build_mic_encoder(settings: &EngineAudioSettings) -> Result<(OpusEncoder, usize), EngineError> {
    let codec_format = AudioFormat::new(CODEC_SAMPLE_RATE_HZ, ChannelLayout::Mono)?;
    let encoder = OpusEncoder::new(
        codec_format,
        settings.opus_ptime,
        OpusProfile::Voice,
        settings.opus,
        settings.max_payload_bytes,
    )?;
    let packet_samples = settings
        .opus_ptime
        .frames(codec_format)?
        .interleaved_samples(codec_format)?;
    Ok((encoder, packet_samples))
}

fn build_desktop_capture(
    input_format: AudioFormat,
    settings: &EngineAudioSettings,
) -> Result<CaptureGraph, EngineError> {
    let codec_format = AudioFormat::new(CODEC_SAMPLE_RATE_HZ, ChannelLayout::Stereo)?;
    let encoder = OpusEncoder::new(
        codec_format,
        settings.opus_ptime,
        OpusProfile::Desktop,
        settings.opus,
        settings.max_payload_bytes,
    )?;
    Ok(CaptureGraph::new(
        CaptureGraphConfig {
            input_format,
            kind: StreamKind::Desktop,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 100,
            max_payload_bytes: settings.max_payload_bytes,
        },
        Box::new(encoder),
        None,
    )?)
}

fn build_receive_graph(
    playback_format: AudioFormat,
    settings: &EngineAudioSettings,
) -> Result<ReceiveGraph, EngineError> {
    Ok(ReceiveGraph::new(ReceiveGraphConfig {
        render: RenderGraphConfig {
            format: playback_format,
            ..RenderGraphConfig::default()
        },
        jitter: JitterBufferConfig {
            target_ms: settings.jitter_target_ms,
            in_band_fec: settings.opus.in_band_fec,
        },
        max_payload_bytes: settings.max_payload_bytes,
        ..ReceiveGraphConfig::default()
    })?)
}

fn register_cue_source(receive: &mut ReceiveGraph, format: AudioFormat) -> AudioResult<()> {
    receive.register_local_pcm_source(SourceRegistration {
        key: cue_source_key(),
        epoch: CUE_EPOCH,
        format,
        kind: StreamKind::Other,
    })
}
