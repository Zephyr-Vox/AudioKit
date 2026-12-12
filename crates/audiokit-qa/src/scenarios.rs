//! Automated audio quality, fault-injection, concurrency, soak, and scaling benchmark scenarios.
//!
//! Each scenario drives the real `audiokit`, `audiokit-codec-opus`, `audiokit-processing-sonora`,
//! and `audiokit-platform` production code paths while measuring objective signal quality,
//! end-to-end latency, CPU percentiles, hot-path heap allocations, and memory footprint.

use crate::alloc_tracker::{
    AllocStats, is_tracking_allocator_active, measure_retained_bytes, measure_thread_allocs,
};
use crate::baseline::{QaReport, ScenarioReport, SloCheck};
use crate::error::{QaError, QaResult};
use crate::metrics::{ResourceProfile, TimingSummary};
use crate::oracle::{
    ClickDetectorConfig, analyze_aliasing_rejection, analyze_signal, analyze_tone_thd_n,
    extract_channel, measure_aec_metrics, measure_envelope_latency, measure_waveform_latency,
};
use crate::signals::{
    EchoPathConfig, Rng, build_echo_scenario, inter_sample_peak_burst, latency_probe_signal,
    multi_tone, sine_wave, synthetic_speech_burst,
};
use crate::tap::{LocalizationThresholds, StageRecorder};
use audiokit::backend::VoiceProcessor;
use audiokit::graph::capture::{CaptureGraph, CaptureGraphConfig};
use audiokit::graph::capture_pcm::{CapturePcmConfig, CapturePcmGraph};
use audiokit::graph::receive::{
    EncodedPacket, JitterBufferConfig, ReceiveGraph, ReceiveGraphConfig,
};
use audiokit::graph::render::{RenderGraph, RenderGraphConfig, RenderMetrics, SourceRegistration};
use audiokit::resample::{ResamplerConfig, ResamplerQuality};
use audiokit::stream_resample::ContinuousResampler;
use audiokit::{
    AudioFormat, ChannelLayout, PacketDuration, SourceId, SourceKey, StreamEpoch, StreamId,
    StreamKind,
};
use audiokit_codec_opus::{OpusConfig, OpusDecoder, OpusEncoder, OpusProfile};
use audiokit_processing_sonora::{AudioProcessingOptions, NoiseSuppressionMode, SonoraProcessor};
use serde_json::json;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

/// Execution depth preset for the automated QA suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuiteProfile {
    /// Fast developer/CI check (~2–4 seconds in release).
    Quick,
    /// Full quality + stress + concurrency + soak + core scaling matrix.
    Full,
    /// Full suite plus exhaustive 1/8/16/32/64 source scaling benchmarks for Voice & Desktop.
    Bench,
}

/// Options controlling scenario execution, stage-tap recording, and SLO enforcement.
#[derive(Debug, Clone)]
pub struct SuiteOptions {
    /// Preset determining which scenarios and soak durations run.
    pub profile: SuiteProfile,
    /// Record intermediate stage taps and run automated root-cause localization.
    pub enable_stage_taps: bool,
    /// Optional directory to dump per-stage WAV files when stage taps are enabled.
    pub dump_stages_dir: Option<PathBuf>,
    /// Enforce post-refactor performance SLO targets (zero hot-path allocations, strict CPU ceilings).
    pub strict_slo: bool,
}

impl Default for SuiteOptions {
    fn default() -> Self {
        Self {
            profile: SuiteProfile::Full,
            enable_stage_taps: false,
            dump_stages_dir: None,
            strict_slo: false,
        }
    }
}

/// Returns the list of all registered scenario names accepted by [`run_named_scenario`].
pub fn list_scenario_names() -> &'static [&'static str] {
    &[
        "voice_clean_roundtrip",
        "desktop_clean_roundtrip",
        "callback_jitter_and_rates",
        "clock_drift_continuity",
        "burst_network_impairment",
        "chaos_room_dynamic_mix",
        "aec_closed_loop",
        "multithreaded_spsc_concurrency",
        "soak_stability",
        "mix_scaling_voice_1",
        "mix_scaling_voice_8",
        "mix_scaling_voice_16",
        "mix_scaling_voice_32",
        "mix_scaling_voice_64",
        "mix_scaling_desktop_1",
        "mix_scaling_desktop_8",
        "mix_scaling_desktop_16",
        "mix_scaling_desktop_32",
        "mix_scaling_desktop_64",
    ]
}

/// Executes the configured suite profile and produces a complete [`QaReport`].
pub fn run_suite(options: &SuiteOptions) -> QaResult<QaReport> {
    let names: Vec<&str> = match options.profile {
        SuiteProfile::Quick => vec![
            "voice_clean_roundtrip",
            "desktop_clean_roundtrip",
            "callback_jitter_and_rates",
            "clock_drift_continuity",
            "burst_network_impairment",
            "chaos_room_dynamic_mix",
            "aec_closed_loop",
            "multithreaded_spsc_concurrency",
            "soak_stability",
            "mix_scaling_voice_8",
            "mix_scaling_voice_32",
        ],
        SuiteProfile::Full => vec![
            "voice_clean_roundtrip",
            "desktop_clean_roundtrip",
            "callback_jitter_and_rates",
            "clock_drift_continuity",
            "burst_network_impairment",
            "chaos_room_dynamic_mix",
            "aec_closed_loop",
            "multithreaded_spsc_concurrency",
            "soak_stability",
            "mix_scaling_voice_1",
            "mix_scaling_voice_8",
            "mix_scaling_voice_32",
            "mix_scaling_desktop_8",
            "mix_scaling_desktop_32",
        ],
        SuiteProfile::Bench => list_scenario_names().to_vec(),
    };

    let mut reports = Vec::with_capacity(names.len());
    for name in names {
        reports.push(run_named_scenario(name, options)?);
    }
    Ok(QaReport::from_scenarios(
        reports,
        is_tracking_allocator_active(),
    ))
}

/// Runs a single scenario by name, optionally recording stage taps and dumping stage WAVs.
pub fn run_named_scenario(name: &str, options: &SuiteOptions) -> QaResult<ScenarioReport> {
    match name {
        "voice_clean_roundtrip" => scenario_voice_clean_roundtrip(options),
        "desktop_clean_roundtrip" => scenario_desktop_clean_roundtrip(options),
        "callback_jitter_and_rates" => scenario_callback_jitter_and_rates(options),
        "clock_drift_continuity" => scenario_clock_drift_continuity(options),
        "burst_network_impairment" => scenario_burst_network_impairment(options),
        "chaos_room_dynamic_mix" => scenario_chaos_room_dynamic_mix(options),
        "aec_closed_loop" => scenario_aec_closed_loop(options),
        "multithreaded_spsc_concurrency" => scenario_multithreaded_spsc_concurrency(options),
        "soak_stability" => scenario_soak_stability(options),
        other => {
            if let Some(rest) = other.strip_prefix("mix_scaling_voice_")
                && let Ok(count) = rest.parse::<usize>()
            {
                return scenario_mix_scaling(StreamKind::Voice, count, options);
            }
            if let Some(rest) = other.strip_prefix("mix_scaling_desktop_")
                && let Ok(count) = rest.parse::<usize>()
            {
                return scenario_mix_scaling(StreamKind::Desktop, count, options);
            }
            Err(QaError::InvalidInput(format!("unknown scenario: {other}")))
        }
    }
}

fn source_key(src: u64, stream: u16) -> SourceKey {
    SourceKey {
        source: SourceId::new(src).expect("nonzero source id"),
        stream: StreamId::new(stream).expect("nonzero stream id"),
    }
}

fn elapsed_ns(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn maybe_finalize_taps(
    recorder: &StageRecorder,
    scenario_name: &str,
    thresholds: LocalizationThresholds,
    options: &SuiteOptions,
) -> QaResult<Option<crate::tap::StageLocalizationReport>> {
    if !recorder.is_enabled() {
        return Ok(None);
    }
    let mut loc = recorder.localize_faults(thresholds);
    if let Some(root) = &options.dump_stages_dir {
        let dir = root.join(scenario_name);
        loc.dumped_files = recorder.dump_wavs(&dir)?;
    }
    Ok(Some(loc))
}

/// Scenario 1: Clean 48 kHz mono Voice roundtrip (Sonora APM + Opus VoIP 96 kbps + Receive/Render).
fn scenario_voice_clean_roundtrip(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let ptime = PacketDuration::Ms20;
    let total_frames = 48_000 * 3; // 3.0 s
    let mut speech = synthetic_speech_burst(48_000, 1, total_frames - 1_440, 0.50, 0x1001);
    // Append 30 ms natural trailing silence so Sonora (~7.7 ms) + Opus lookahead (~6.5 ms)
    // finish inside silence rather than chopping mid-syllable.
    speech.extend(std::iter::repeat_n(0.0_f32, 1_440));
    let probe = latency_probe_signal(48_000, 1, 48_000, true);

    let mut recorder = StageRecorder::new(options.enable_stage_taps);
    recorder.declare_stage("native_input", mono_48k);
    recorder.declare_stage("capture_apm_pre_codec", mono_48k);
    recorder.declare_stage("opus_decoded", mono_48k);
    recorder.declare_stage("render_output", stereo_48k);
    recorder.record("native_input", mono_48k, &speech);

    // Build production Voice CaptureGraph with Sonora APM enabled (default Moderate NS + HPF + AGC2).
    let opus_cfg = OpusConfig::default();
    let encoder = OpusEncoder::new(mono_48k, ptime, OpusProfile::Voice, opus_cfg, 1200)?;
    let apm = SonoraProcessor::new(
        mono_48k,
        stereo_48k,
        false,
        AudioProcessingOptions::default(),
    )?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format: mono_48k,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1200,
        },
        Box::new(encoder),
        Some(Box::new(apm)),
    )?;

    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let key = source_key(1, 1);
    let epoch = StreamEpoch(1);
    let decoder = OpusDecoder::new(mono_48k, ptime)?;
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: mono_48k,
            kind: StreamKind::Voice,
        },
        Box::new(decoder),
    )?;
    // Independent shadow decoder purely for stage-tap observation when taps are active.
    let mut tap_decoder = if options.enable_stage_taps {
        Some(OpusDecoder::new(mono_48k, ptime)?)
    } else {
        None
    };

    let block_frames = 480_usize; // 10 ms native callbacks
    let mut render_buf = vec![0.0_f32; block_frames * 2];
    let mut render_metrics = RenderMetrics::default();
    let mut output_pcm = Vec::with_capacity(total_frames * 2 + 48_000);
    let mut seq = 0_u16;
    let mut now_ns = 0_u64;
    let mut cap_times_ns = Vec::new();
    let mut ren_times_ns = Vec::new();
    let mut hot_allocs = AllocStats::default();
    let mut render_hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;
    let warmup_blocks = 20_usize;
    let mut tap_decode_buf = vec![0.0_f32; 960];

    for (idx, chunk) in speech.chunks(block_frames).enumerate() {
        let measure = idx >= warmup_blocks;
        let t0 = Instant::now();
        let (cap_res, c_alloc) = if measure {
            measure_thread_allocs(|| {
                capture.push_native_with(chunk, |pkt| {
                    recorder.record("capture_apm_pre_codec", mono_48k, pkt.pcm);
                    if let Some(dec) = tap_decoder.as_mut() {
                        use audiokit::backend::{AudioDecoder, DecodeRequest};
                        let _ = dec
                            .decode_into(DecodeRequest::Packet(pkt.payload), &mut tap_decode_buf);
                        recorder.record("opus_decoded", mono_48k, &tap_decode_buf);
                    }
                    let _ =
                        receive.push_packet_bytes(key, epoch, seq, ptime, now_ns, pkt.payload)?;
                    seq = seq.wrapping_add(1);
                    Ok(())
                })
            })
        } else {
            let res = capture.push_native_with(chunk, |pkt| {
                recorder.record("capture_apm_pre_codec", mono_48k, pkt.pcm);
                if let Some(dec) = tap_decoder.as_mut() {
                    use audiokit::backend::{AudioDecoder, DecodeRequest};
                    let _ =
                        dec.decode_into(DecodeRequest::Packet(pkt.payload), &mut tap_decode_buf);
                    recorder.record("opus_decoded", mono_48k, &tap_decode_buf);
                }
                let _ = receive.push_packet_bytes(key, epoch, seq, ptime, now_ns, pkt.payload)?;
                seq = seq.wrapping_add(1);
                Ok(())
            });
            (res, AllocStats::default())
        };
        cap_res?;
        if measure {
            cap_times_ns.push(elapsed_ns(t0));
            hot_allocs.add_assign(c_alloc);
        }

        let t1 = Instant::now();
        let (res, r_alloc) = if measure {
            measure_thread_allocs(|| {
                receive.render_into_with_metrics(&mut render_buf, now_ns, &mut render_metrics)
            })
        } else {
            (
                receive.render_into_with_metrics(&mut render_buf, now_ns, &mut render_metrics),
                AllocStats::default(),
            )
        };
        res?;
        if measure {
            ren_times_ns.push(elapsed_ns(t1));
            hot_allocs.add_assign(r_alloc);
            render_hot_allocs.add_assign(r_alloc);
            hot_calls += 1;
        }
        output_pcm.extend_from_slice(&render_buf);
        recorder.record("render_output", stereo_48k, &render_buf);
        now_ns += 10_000_000;
    }

    // Flush capture & drain receiver cleanly.
    for pkt in capture.finish()? {
        receive.push_packet(EncodedPacket {
            source: key,
            epoch,
            sequence: seq,
            duration: ptime,
            arrival_ns: now_ns,
            payload: pkt.payload,
        })?;
        seq = seq.wrapping_add(1);
    }
    receive.begin_drain();
    loop {
        let frames = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if frames == 0 {
            break;
        }
        output_pcm.extend_from_slice(&render_buf[..frames * 2]);
        recorder.record("render_output", stereo_48k, &render_buf[..frames * 2]);
        now_ns += 10_000_000;
    }

    // Separate probe pass for exact measured E2E latency through the identical Voice graph.
    let measured_latency = measure_voice_roundtrip_latency(&probe, true)?;
    // Separate bypass-APM 1 kHz sine pass for objective Opus VoIP THD+N.
    let tone_spectral = measure_roundtrip_tone_thd(mono_48k, StreamKind::Voice, 1_000.0)?;

    // Speech with Opus VoIP uses a calibrated click detector (VoIP codec transients are sharper than pure sine).
    let click_cfg = ClickDetectorConfig {
        ratio_threshold_db: 26.0,
        min_d3_abs: 0.06,
        min_raw_jump: 0.04,
        ..ClickDetectorConfig::default()
    };
    let mut signal = analyze_signal(&output_pcm, 48_000, 2, click_cfg, false);
    signal.measured_latency = measured_latency;
    signal.tone_spectral = tone_spectral;

    let recv_stats = receive.statistics();
    let cpu_capture = TimingSummary::from_nanos(&cap_times_ns, Some(10_000.0));
    let cpu_render = TimingSummary::from_nanos(&ren_times_ns, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);

    let mut checks = vec![
        SloCheck {
            id: "finite_output".into(),
            passed: signal.peaks.non_finite_samples == 0,
            actual: format!("{} non-finite", signal.peaks.non_finite_samples),
            target: "0".into(),
        },
        SloCheck {
            id: "no_clicks_or_tears".into(),
            passed: signal.click_count == 0,
            actual: format!("{} clicks", signal.click_count),
            target: "0".into(),
        },
        SloCheck {
            id: "true_peak_ceiling".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
        SloCheck {
            id: "no_flat_clipping".into(),
            passed: signal.peaks.consecutive_clipped_runs == 0,
            actual: format!("{} runs", signal.peaks.consecutive_clipped_runs),
            target: "0".into(),
        },
        SloCheck {
            id: "lossless_decode".into(),
            passed: recv_stats.decode_errors == 0 && recv_stats.concealed_packets == 0,
            actual: format!(
                "errors={} plc={}",
                recv_stats.decode_errors, recv_stats.concealed_packets
            ),
            target: "errors=0 plc=0".into(),
        },
    ];
    if let Some(lat) = &signal.measured_latency {
        checks.push(SloCheck {
            id: "latency_measured".into(),
            passed: lat.confidence >= 0.55
                && lat.lag_ms < if options.strict_slo { 75.0 } else { 150.0 },
            actual: format!("{:.2} ms (conf={:.2})", lat.lag_ms, lat.confidence),
            target: if options.strict_slo {
                "< 75.0 ms"
            } else {
                "< 150.0 ms"
            }
            .into(),
        });
    }
    // Verify CaptureGraph::finish() flushes Opus lookahead without truncating a 10 ms fade-out
    // (zero extra trailing silence padding — previously produced a 50-62 dB truncation click).
    let finish_tail_clicks = measure_finish_tail_clicks(mono_48k, StreamKind::Voice)?;
    checks.push(SloCheck {
        id: "capture_finish_tail_clean".into(),
        passed: finish_tail_clicks == 0,
        actual: format!("{finish_tail_clicks} clicks"),
        target: "0 clicks".into(),
    });
    if options.strict_slo {
        let render_allocs_per_call = if hot_calls == 0 {
            0.0
        } else {
            render_hot_allocs.total_ops() as f64 / hot_calls as f64
        };
        checks.push(SloCheck {
            id: "zero_render_hot_path_allocs".into(),
            passed: render_allocs_per_call == 0.0,
            actual: format!(
                "render={render_allocs_per_call:.2} total(incl. sonora)={:.2} allocs/call",
                resources.hot_path_allocs_per_call
            ),
            target: "render=0.00 allocs/call".into(),
        });
    }

    let localization = maybe_finalize_taps(
        &recorder,
        "voice_clean_roundtrip",
        LocalizationThresholds {
            click_config: click_cfg,
            check_dropouts: false,
            max_true_peak_dbtp: -0.80,
            ..LocalizationThresholds::default()
        },
        options,
    )?;

    let mut report = ScenarioReport {
        name: "voice_clean_roundtrip".into(),
        category: "quality".into(),
        passed: false,
        summary: "48kHz mono Voice -> Sonora APM (HPF/NS/AGC2) -> Opus 96kbps 20ms -> Receive/Render 48kHz stereo".into(),
        signal: Some(signal),
        cpu_capture,
        cpu_render,
        resources,
        extra: json!({
            "capture_stats": capture.statistics(),
            "receive_stats": recv_stats,
        }),
        checks,
        localization,
    };
    report.recompute_passed();
    Ok(report)
}

fn measure_voice_roundtrip_latency(
    probe_mono: &[f32],
    enable_apm: bool,
) -> QaResult<Option<crate::oracle::LatencyMeasurement>> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let ptime = PacketDuration::Ms20;
    let encoder = OpusEncoder::new(
        mono_48k,
        ptime,
        OpusProfile::Voice,
        OpusConfig::default(),
        1200,
    )?;
    let apm = if enable_apm {
        Some(Box::new(SonoraProcessor::new(
            mono_48k,
            stereo_48k,
            false,
            AudioProcessingOptions::default(),
        )?) as Box<dyn VoiceProcessor>)
    } else {
        None
    };
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format: mono_48k,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1200,
        },
        Box::new(encoder),
        apm,
    )?;
    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let key = source_key(1, 1);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: mono_48k,
            kind: StreamKind::Voice,
        },
        Box::new(OpusDecoder::new(mono_48k, ptime)?),
    )?;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut out_stereo = Vec::new();
    let mut seq = 0_u16;
    let mut now_ns = 0_u64;
    for chunk in probe_mono.chunks(480) {
        for pkt in capture.push_native(chunk)? {
            receive.push_packet(EncodedPacket {
                source: key,
                epoch,
                sequence: seq,
                duration: ptime,
                arrival_ns: now_ns,
                payload: pkt.payload,
            })?;
            seq = seq.wrapping_add(1);
        }
        let _ = receive.render_into(&mut render_buf, now_ns)?;
        out_stereo.extend_from_slice(&render_buf);
        now_ns += 10_000_000;
    }
    for pkt in capture.finish()? {
        receive.push_packet(EncodedPacket {
            source: key,
            epoch,
            sequence: seq,
            duration: ptime,
            arrival_ns: now_ns,
            payload: pkt.payload,
        })?;
        seq = seq.wrapping_add(1);
    }
    receive.begin_drain();
    loop {
        let n = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if n == 0 {
            break;
        }
        out_stereo.extend_from_slice(&render_buf[..n * 2]);
        now_ns += 10_000_000;
    }
    let out_mono = extract_channel(&out_stereo, 2, 0);
    Ok(measure_envelope_latency(
        probe_mono, &out_mono, 48_000, 220.0,
    ))
}

fn measure_finish_tail_clicks(input_format: AudioFormat, kind: StreamKind) -> QaResult<usize> {
    let codec_format = AudioFormat::new(
        48_000,
        if kind == StreamKind::Voice {
            ChannelLayout::Mono
        } else {
            ChannelLayout::Stereo
        },
    )?;
    let ptime = PacketDuration::Ms20;
    let profile = if kind == StreamKind::Voice {
        OpusProfile::Voice
    } else {
        OpusProfile::Desktop
    };
    let encoder = OpusEncoder::new(codec_format, ptime, profile, OpusConfig::default(), 1400)?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format,
            kind,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1400,
        },
        Box::new(encoder),
        None,
    )?;
    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let key = source_key(99, 1);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: codec_format,
            kind,
        },
        Box::new(OpusDecoder::new(codec_format, ptime)?),
    )?;
    let in_ch = usize::from(input_format.channels());
    let total_frames = input_format.sample_rate_hz() as usize / 2; // 500 ms tone, 10 ms fade-out, ZERO extra trailing silence
    let mut tone = sine_wave(
        input_format.sample_rate_hz(),
        in_ch,
        total_frames,
        440.0,
        0.5,
        0.0,
    );
    crate::signals::apply_edge_fade(
        &mut tone,
        in_ch,
        input_format.sample_rate_hz() as usize / 100,
    );
    let block_frames = input_format.sample_rate_hz() as usize / 100;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut out_stereo = Vec::new();
    let mut seq = 0_u16;
    let mut now_ns = 0_u64;
    for chunk in tone.chunks(block_frames * in_ch) {
        for pkt in capture.push_native(chunk)? {
            receive.push_packet(EncodedPacket {
                source: key,
                epoch,
                sequence: seq,
                duration: ptime,
                arrival_ns: now_ns,
                payload: pkt.payload,
            })?;
            seq = seq.wrapping_add(1);
        }
        let _ = receive.render_into(&mut render_buf, now_ns)?;
        out_stereo.extend_from_slice(&render_buf);
        now_ns += 10_000_000;
    }
    for pkt in capture.finish()? {
        receive.push_packet(EncodedPacket {
            source: key,
            epoch,
            sequence: seq,
            duration: ptime,
            arrival_ns: now_ns,
            payload: pkt.payload,
        })?;
        seq = seq.wrapping_add(1);
    }
    receive.begin_drain();
    loop {
        let n = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if n == 0 {
            break;
        }
        out_stereo.extend_from_slice(&render_buf[..n * 2]);
        now_ns += 10_000_000;
    }
    let signal = analyze_signal(
        &out_stereo,
        48_000,
        2,
        ClickDetectorConfig::default(),
        false,
    );
    Ok(signal.click_count)
}

fn measure_roundtrip_tone_thd(
    input_format: AudioFormat,
    kind: StreamKind,
    freq_hz: f64,
) -> QaResult<Option<crate::oracle::ToneSpectralReport>> {
    let codec_format = AudioFormat::new(
        48_000,
        if kind == StreamKind::Voice {
            ChannelLayout::Mono
        } else {
            ChannelLayout::Stereo
        },
    )?;
    let ptime = PacketDuration::Ms20;
    let profile = if kind == StreamKind::Voice {
        OpusProfile::Voice
    } else {
        OpusProfile::Desktop
    };
    let encoder = OpusEncoder::new(codec_format, ptime, profile, OpusConfig::default(), 1400)?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format,
            kind,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1400,
        },
        Box::new(encoder),
        None,
    )?;
    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let key = source_key(1, 1);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: codec_format,
            kind,
        },
        Box::new(OpusDecoder::new(codec_format, ptime)?),
    )?;
    let total_in_frames = input_format.sample_rate_hz() as usize; // 1.0 s
    let in_ch = usize::from(input_format.channels());
    let tone = sine_wave(
        input_format.sample_rate_hz(),
        in_ch,
        total_in_frames,
        freq_hz,
        0.45,
        0.0,
    );
    let in_block_frames = (input_format.sample_rate_hz() as usize) / 100;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut out_stereo = Vec::new();
    let mut seq = 0_u16;
    let mut now_ns = 0_u64;
    for chunk in tone.chunks(in_block_frames * in_ch) {
        for pkt in capture.push_native(chunk)? {
            receive.push_packet(EncodedPacket {
                source: key,
                epoch,
                sequence: seq,
                duration: ptime,
                arrival_ns: now_ns,
                payload: pkt.payload,
            })?;
            seq = seq.wrapping_add(1);
        }
        let _ = receive.render_into(&mut render_buf, now_ns)?;
        out_stereo.extend_from_slice(&render_buf);
        now_ns += 10_000_000;
    }
    receive.begin_drain();
    loop {
        let n = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if n == 0 {
            break;
        }
        out_stereo.extend_from_slice(&render_buf[..n * 2]);
        now_ns += 10_000_000;
    }
    let ch0 = extract_channel(&out_stereo, 2, 0);
    // Skip first 200ms startup/jitter settle and last 100ms tail.
    let start = (48_000 * 200 / 1000).min(ch0.len());
    let end = ch0.len().saturating_sub(48_000 * 100 / 1000);
    if end <= start + 2048 {
        return Ok(None);
    }
    Ok(analyze_tone_thd_n(&ch0[start..end], 48_000, freq_hz))
}

/// Scenario 2: Clean 44.1 kHz stereo Desktop Audio roundtrip + Resampling Anti-Aliasing Oracle.
fn scenario_desktop_clean_roundtrip(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let stereo_44k = AudioFormat::new(44_100, ChannelLayout::Stereo)?;
    let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let ptime = PacketDuration::Ms20;
    let total_frames_44k = 44_100 * 3; // 3.0 s
    let music = multi_tone(
        44_100,
        2,
        total_frames_44k,
        &[
            (220.0, 0.22),
            (660.0, 0.18),
            (1_760.0, 0.14),
            (4_400.0, 0.08),
        ],
    );

    let mut recorder = StageRecorder::new(options.enable_stage_taps);
    recorder.declare_stage("native_input_44k1", stereo_44k);
    recorder.declare_stage("capture_resampled_48k", stereo_48k);
    recorder.declare_stage("render_output_48k", stereo_48k);
    recorder.record("native_input_44k1", stereo_44k, &music);

    let encoder = OpusEncoder::new(
        stereo_48k,
        ptime,
        OpusProfile::Desktop,
        OpusConfig::default(),
        1400,
    )?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format: stereo_44k,
            kind: StreamKind::Desktop,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1400,
        },
        Box::new(encoder),
        None,
    )?;

    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let key = source_key(2, 2);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: stereo_48k,
            kind: StreamKind::Desktop,
        },
        Box::new(OpusDecoder::new(stereo_48k, ptime)?),
    )?;

    let in_block_frames = 441_usize; // 10 ms @ 44.1 kHz
    let out_block_frames = 480_usize; // 10 ms @ 48 kHz
    let mut render_buf = vec![0.0_f32; out_block_frames * 2];
    let mut render_metrics = RenderMetrics::default();
    let mut output_pcm = Vec::with_capacity(48_000 * 4 * 2);
    let mut seq = 0_u16;
    let mut now_ns = 0_u64;
    let mut cap_times_ns = Vec::new();
    let mut ren_times_ns = Vec::new();
    let mut hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;

    for (idx, chunk) in music.chunks(in_block_frames * 2).enumerate() {
        let measure = idx >= 20;
        let t0 = Instant::now();
        let (cap_res, c_alloc) = if measure {
            measure_thread_allocs(|| {
                capture.push_native_with(chunk, |pkt| {
                    recorder.record("capture_resampled_48k", stereo_48k, pkt.pcm);
                    let _ =
                        receive.push_packet_bytes(key, epoch, seq, ptime, now_ns, pkt.payload)?;
                    seq = seq.wrapping_add(1);
                    Ok(())
                })
            })
        } else {
            let res = capture.push_native_with(chunk, |pkt| {
                recorder.record("capture_resampled_48k", stereo_48k, pkt.pcm);
                let _ = receive.push_packet_bytes(key, epoch, seq, ptime, now_ns, pkt.payload)?;
                seq = seq.wrapping_add(1);
                Ok(())
            });
            (res, AllocStats::default())
        };
        cap_res?;
        if measure {
            cap_times_ns.push(elapsed_ns(t0));
            hot_allocs.add_assign(c_alloc);
        }
        let t1 = Instant::now();
        let (res, r_alloc) = if measure {
            measure_thread_allocs(|| {
                receive.render_into_with_metrics(&mut render_buf, now_ns, &mut render_metrics)
            })
        } else {
            (
                receive.render_into_with_metrics(&mut render_buf, now_ns, &mut render_metrics),
                AllocStats::default(),
            )
        };
        res?;
        if measure {
            ren_times_ns.push(elapsed_ns(t1));
            hot_allocs.add_assign(r_alloc);
            hot_calls += 1;
        }
        output_pcm.extend_from_slice(&render_buf);
        recorder.record("render_output_48k", stereo_48k, &render_buf);
        now_ns += 10_000_000;
    }
    for pkt in capture.finish()? {
        receive.push_packet(EncodedPacket {
            source: key,
            epoch,
            sequence: seq,
            duration: ptime,
            arrival_ns: now_ns,
            payload: pkt.payload,
        })?;
        seq = seq.wrapping_add(1);
    }
    receive.begin_drain();
    loop {
        let frames = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if frames == 0 {
            break;
        }
        output_pcm.extend_from_slice(&render_buf[..frames * 2]);
        recorder.record("render_output_48k", stereo_48k, &render_buf[..frames * 2]);
        now_ns += 10_000_000;
    }

    // Measure 48 kHz -> 16 kHz resampling anti-aliasing rejection on a 19 kHz out-of-band tone.
    let aliasing_balanced_db = measure_resampler_aliasing(ResamplerQuality::Balanced)?;
    let aliasing_hq_db = measure_resampler_aliasing(ResamplerQuality::HighQuality)?;
    let tone_spectral = measure_roundtrip_tone_thd(stereo_44k, StreamKind::Desktop, 1_000.0)?;
    let measured_latency = measure_desktop_roundtrip_latency()?;

    let click_cfg = ClickDetectorConfig::default();
    let mut signal = analyze_signal(&output_pcm, 48_000, 2, click_cfg, true);
    signal.tone_spectral = tone_spectral;
    signal.aliasing_rejection_db = aliasing_balanced_db;
    signal.measured_latency = measured_latency;

    let recv_stats = receive.statistics();
    let cpu_capture = TimingSummary::from_nanos(&cap_times_ns, Some(10_000.0));
    let cpu_render = TimingSummary::from_nanos(&ren_times_ns, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);

    let mut checks = vec![
        SloCheck {
            id: "finite_output".into(),
            passed: signal.peaks.non_finite_samples == 0,
            actual: format!("{} non-finite", signal.peaks.non_finite_samples),
            target: "0".into(),
        },
        SloCheck {
            id: "no_clicks_or_tears".into(),
            passed: signal.click_count == 0,
            actual: format!("{} clicks", signal.click_count),
            target: "0".into(),
        },
        SloCheck {
            id: "no_dropouts".into(),
            passed: signal.dropout_count == 0,
            actual: format!("{} dropouts", signal.dropout_count),
            target: "0".into(),
        },
        SloCheck {
            id: "true_peak_ceiling".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
        SloCheck {
            id: "resampler_aliasing_rejection".into(),
            passed: aliasing_balanced_db.is_some_and(|db| db >= 60.0),
            actual: format!(
                "balanced={:.1} dB hq={:.1} dB",
                aliasing_balanced_db.unwrap_or(0.0),
                aliasing_hq_db.unwrap_or(0.0)
            ),
            target: ">= 60.0 dB".into(),
        },
    ];
    if let Some(spec) = &signal.tone_spectral {
        checks.push(SloCheck {
            id: "desktop_thd_n".into(),
            passed: spec.thd_n_db <= -35.0,
            actual: format!("{:.2} dB (SINAD {:.2} dB)", spec.thd_n_db, spec.sinad_db),
            target: "<= -35.0 dB".into(),
        });
    }
    let finish_tail_clicks = measure_finish_tail_clicks(stereo_44k, StreamKind::Desktop)?;
    checks.push(SloCheck {
        id: "capture_finish_tail_clean".into(),
        passed: finish_tail_clicks == 0,
        actual: format!("{finish_tail_clicks} clicks"),
        target: "0 clicks".into(),
    });
    if options.strict_slo {
        checks.push(SloCheck {
            id: "zero_hot_path_allocs".into(),
            passed: resources.hot_path_allocs_per_call == 0.0,
            actual: format!("{:.2} allocs/call", resources.hot_path_allocs_per_call),
            target: "0.00 allocs/call".into(),
        });
    }

    let localization = maybe_finalize_taps(
        &recorder,
        "desktop_clean_roundtrip",
        LocalizationThresholds {
            click_config: click_cfg,
            check_dropouts: true,
            max_true_peak_dbtp: -0.80,
            ..LocalizationThresholds::default()
        },
        options,
    )?;

    let mut report = ScenarioReport {
        name: "desktop_clean_roundtrip".into(),
        category: "quality".into(),
        passed: false,
        summary: "44.1kHz stereo Desktop -> resample 48k -> Opus 196kbps 20ms -> Receive/Render + aliasing check".into(),
        signal: Some(signal),
        cpu_capture,
        cpu_render,
        resources,
        extra: json!({
            "aliasing_balanced_db": aliasing_balanced_db,
            "aliasing_hq_db": aliasing_hq_db,
            "receive_stats": recv_stats,
        }),
        checks,
        localization,
    };
    report.recompute_passed();
    Ok(report)
}

fn measure_resampler_aliasing(quality: ResamplerQuality) -> QaResult<Option<f64>> {
    let in_fmt = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let out_fmt = AudioFormat::new(16_000, ChannelLayout::Mono)?;
    let mut resampler = ContinuousResampler::new(
        in_fmt,
        out_fmt,
        10,
        ResamplerConfig {
            quality,
            max_delay_ms: 15,
            ..ResamplerConfig::default()
        },
    )?;
    // 19 kHz tone @ 48 kHz is strictly above 16 kHz Nyquist (8 kHz) and must be strongly rejected.
    let tone = sine_wave(48_000, 1, 48_000, 19_000.0, 0.8, 0.0);
    let mut out = Vec::new();
    for chunk in tone.chunks(480) {
        out.extend(resampler.push(chunk)?);
    }
    out.extend(resampler.finish()?);
    Ok(analyze_aliasing_rejection(&out, 16_000, 0.8))
}

fn measure_desktop_roundtrip_latency() -> QaResult<Option<crate::oracle::LatencyMeasurement>> {
    let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let ptime = PacketDuration::Ms20;
    let probe = latency_probe_signal(48_000, 2, 48_000, false);
    let encoder = OpusEncoder::new(
        stereo_48k,
        ptime,
        OpusProfile::Desktop,
        OpusConfig::default(),
        1400,
    )?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format: stereo_48k,
            kind: StreamKind::Desktop,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1400,
        },
        Box::new(encoder),
        None,
    )?;
    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let key = source_key(2, 2);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: stereo_48k,
            kind: StreamKind::Desktop,
        },
        Box::new(OpusDecoder::new(stereo_48k, ptime)?),
    )?;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut out = Vec::new();
    let mut seq = 0_u16;
    let mut now_ns = 0_u64;
    for chunk in probe.chunks(480 * 2) {
        for pkt in capture.push_native(chunk)? {
            receive.push_packet(EncodedPacket {
                source: key,
                epoch,
                sequence: seq,
                duration: ptime,
                arrival_ns: now_ns,
                payload: pkt.payload,
            })?;
            seq = seq.wrapping_add(1);
        }
        let _ = receive.render_into(&mut render_buf, now_ns)?;
        out.extend_from_slice(&render_buf);
        now_ns += 10_000_000;
    }
    for pkt in capture.finish()? {
        receive.push_packet(EncodedPacket {
            source: key,
            epoch,
            sequence: seq,
            duration: ptime,
            arrival_ns: now_ns,
            payload: pkt.payload,
        })?;
        seq = seq.wrapping_add(1);
    }
    receive.begin_drain();
    loop {
        let n = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&render_buf[..n * 2]);
        now_ns += 10_000_000;
    }
    let ref_ch0 = extract_channel(&probe, 2, 0);
    let out_ch0 = extract_channel(&out, 2, 0);
    let wf = measure_waveform_latency(&ref_ch0, &out_ch0, 48_000, 48_000 * 220 / 1000);
    if wf.as_ref().is_some_and(|m| m.confidence >= 0.70) {
        Ok(wf)
    } else {
        Ok(measure_envelope_latency(&ref_ch0, &out_ch0, 48_000, 220.0))
    }
}

/// Scenario 3: Irregular OS callback frame lengths and multi-rate conversion matrix.
fn scenario_callback_jitter_and_rates(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let cases: &[(u32, u32, usize, StreamKind)] = &[
        (44_100, 48_000, 2, StreamKind::Desktop),
        (48_000, 44_100, 2, StreamKind::Desktop),
        (96_000, 48_000, 2, StreamKind::Desktop),
        (16_000, 48_000, 1, StreamKind::Voice),
    ];
    let weird_capture_chunks: &[usize] = &[128, 256, 441, 480, 512, 1024, 147, 333];
    let weird_render_demands: &[usize] = &[160, 240, 480, 320, 640, 192];

    let mut total_clicks = 0_usize;
    let mut total_dropouts = 0_usize;
    let mut worst_true_peak = -140.0_f64;
    let mut case_details = Vec::new();
    let mut last_signal = None;
    let mut hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;

    for &(in_rate, out_rate, ch, kind) in cases {
        let layout = if ch == 1 {
            ChannelLayout::Mono
        } else {
            ChannelLayout::Stereo
        };
        let in_fmt = AudioFormat::new(in_rate, layout)?;
        let out_fmt = AudioFormat::new(out_rate, layout)?;
        let render_fmt = AudioFormat::new(out_rate, ChannelLayout::Stereo)?;

        let frames = in_rate as usize; // 1.0 s
        let input = multi_tone(in_rate, ch, frames, &[(330.0, 0.30), (990.0, 0.22)]);

        let mut cap = CapturePcmGraph::new(
            CapturePcmConfig {
                input_format: in_fmt,
                output_format: out_fmt,
                kind,
                resampler: ResamplerConfig::default(),
                max_ingress_ms: 100,
            },
            None,
        )?;
        let mut render = RenderGraph::new(RenderGraphConfig {
            format: render_fmt,
            max_render_ms: 30,
            ..RenderGraphConfig::default()
        })?;
        let key = source_key(10, 1);
        let epoch = StreamEpoch(1);
        render.register(SourceRegistration {
            key,
            epoch,
            format: out_fmt,
            kind,
        })?;

        let mut cursor = 0_usize;
        let mut step = 0_usize;
        let mut out_pcm = Vec::new();
        let mut converted_buf = Vec::with_capacity(4800 * ch);
        let mut render_buf_scratch = vec![0.0_f32; 640 * 2];
        let mut render_metrics = RenderMetrics::default();
        while cursor < frames {
            let chunk_frames =
                weird_capture_chunks[step % weird_capture_chunks.len()].min(frames - cursor);
            let slice = &input[cursor * ch..(cursor + chunk_frames) * ch];
            let measure = step >= 16;
            let (conv_res, a1) = if measure {
                measure_thread_allocs(|| cap.push_native_into(slice, &mut converted_buf))
            } else {
                (
                    cap.push_native_into(slice, &mut converted_buf),
                    AllocStats::default(),
                )
            };
            conv_res?;
            hot_allocs.add_assign(a1);
            if !converted_buf.is_empty() {
                let (push_res, a2) = if measure {
                    measure_thread_allocs(|| render.push_pcm(key, epoch, &converted_buf))
                } else {
                    (
                        render.push_pcm(key, epoch, &converted_buf),
                        AllocStats::default(),
                    )
                };
                push_res?;
                hot_allocs.add_assign(a2);
            }
            while render.queued_frames(key).unwrap_or(0) >= 640 {
                let demand = weird_render_demands[step % weird_render_demands.len()];
                let buf = &mut render_buf_scratch[..demand * 2];
                let (res, a3) = if measure {
                    measure_thread_allocs(|| {
                        render.render_into_with_metrics(buf, &mut render_metrics)
                    })
                } else {
                    (
                        render.render_into_with_metrics(buf, &mut render_metrics),
                        AllocStats::default(),
                    )
                };
                res?;
                if measure {
                    hot_allocs.add_assign(a3);
                    hot_calls += 1;
                }
                out_pcm.extend_from_slice(buf);
                step += 1;
            }
            cursor += chunk_frames;
            step += 1;
        }
        let tail = cap.finish()?;
        if !tail.is_empty() {
            render.push_pcm(key, epoch, &tail)?;
        }
        render.begin_drain()?;
        let mut drain_buf = vec![0.0_f32; 480 * 2];
        loop {
            let n = render.drain_into(&mut drain_buf)? as usize;
            if n == 0 {
                break;
            }
            out_pcm.extend_from_slice(&drain_buf[..n * 2]);
        }

        let sig = analyze_signal(&out_pcm, out_rate, 2, ClickDetectorConfig::default(), true);
        total_clicks += sig.click_count;
        total_dropouts += sig.dropout_count;
        worst_true_peak = worst_true_peak.max(sig.peaks.true_peak_dbtp);
        case_details.push(json!({
            "in_rate": in_rate,
            "out_rate": out_rate,
            "channels": ch,
            "clicks": sig.click_count,
            "dropouts": sig.dropout_count,
            "true_peak_dbtp": sig.peaks.true_peak_dbtp,
        }));
        last_signal = Some(sig);
    }

    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);
    let checks = vec![
        SloCheck {
            id: "zero_clicks_across_weird_callbacks".into(),
            passed: total_clicks == 0,
            actual: format!("{total_clicks} clicks"),
            target: "0".into(),
        },
        SloCheck {
            id: "zero_dropouts_across_rates".into(),
            passed: total_dropouts == 0,
            actual: format!("{total_dropouts} dropouts"),
            target: "0".into(),
        },
        SloCheck {
            id: "true_peak_ceiling".into(),
            passed: worst_true_peak <= -0.80,
            actual: format!("{worst_true_peak:.2} dBTP"),
            target: "<= -0.80 dBTP".into(),
        },
    ];
    let _ = options;

    let mut report = ScenarioReport {
        name: "callback_jitter_and_rates".into(),
        category: "quality".into(),
        passed: false,
        summary:
            "Irregular OS callback chunks (128..1024) x sample rate matrix (44.1k/48k/96k/16k)"
                .into(),
        signal: last_signal,
        cpu_capture: None,
        cpu_render: None,
        resources,
        extra: json!({ "cases": case_details }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 4: Independent capture (+250 ppm) and render (-250 ppm) clocks over 8 s.
fn scenario_clock_drift_continuity(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let ptime = PacketDuration::Ms20;
    let duration_s = if options.profile == SuiteProfile::Quick {
        5
    } else {
        8
    };
    let total_frames = 48_000 * duration_s;
    let mut tone = multi_tone(
        48_000,
        1,
        total_frames - 1_440,
        &[(440.0, 0.30), (1_100.0, 0.22)],
    );
    tone.extend(std::iter::repeat_n(0.0_f32, 1_440));

    let encoder = OpusEncoder::new(
        mono_48k,
        ptime,
        OpusProfile::Voice,
        OpusConfig::default(),
        1200,
    )?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format: mono_48k,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1200,
        },
        Box::new(encoder),
        None,
    )?;

    // Use a 2 s inference window so active Rubato Slip clock correction engages early
    // and runs for multiple seconds within this test duration.
    let mut receive = ReceiveGraph::new(ReceiveGraphConfig {
        clock_window_ms: 2_000,
        clock_slew_ppm_per_second: 250.0,
        ..ReceiveGraphConfig::default()
    })?;
    let key = source_key(4, 1);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: mono_48k,
            kind: StreamKind::Voice,
        },
        Box::new(OpusDecoder::new(mono_48k, ptime)?),
    )?;

    // Capture runs +250 ppm fast; render runs -250 ppm slow (net 500 ppm skew).
    let cap_period_ns = (10_000_000_f64 / (1.0 + 250e-6)).round() as u64;
    let ren_period_ns = (10_000_000_f64 / (1.0 - 250e-6)).round() as u64;

    let mut cap_idx = 0_usize;
    let total_cap_blocks = total_frames / 480;
    let mut next_cap_ns = 0_u64;
    let mut next_ren_ns = 0_u64;
    let mut seq = 0_u16;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut render_metrics = RenderMetrics::default();
    let mut output_pcm = Vec::with_capacity(total_frames * 2 + 48_000);
    let mut missing_frames_total = 0_u64;
    let mut max_queue_frames = 0_u64;
    let mut ren_times_ns = Vec::new();
    let mut hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;

    while cap_idx < total_cap_blocks {
        if next_cap_ns <= next_ren_ns {
            let slice = &tone[cap_idx * 480..(cap_idx + 1) * 480];
            capture.push_native_with(slice, |pkt| {
                let _ =
                    receive.push_packet_bytes(key, epoch, seq, ptime, next_cap_ns, pkt.payload)?;
                seq = seq.wrapping_add(1);
                Ok(())
            })?;
            cap_idx += 1;
            next_cap_ns += cap_period_ns;
        } else {
            let t0 = Instant::now();
            let (res, alloc) = measure_thread_allocs(|| {
                receive.render_into_with_metrics(&mut render_buf, next_ren_ns, &mut render_metrics)
            });
            res?;
            if cap_idx >= 30 {
                ren_times_ns.push(elapsed_ns(t0));
                hot_allocs.add_assign(alloc);
                hot_calls += 1;
            }
            for s in &render_metrics.sources {
                missing_frames_total += s.missing_frames;
                max_queue_frames = max_queue_frames.max(s.queue_frames);
            }
            output_pcm.extend_from_slice(&render_buf);
            next_ren_ns += ren_period_ns;
        }
    }

    let final_clocks = receive.clock_metrics();
    let applied_ppm = final_clocks
        .first()
        .map(|c| c.applied_correction_ppm)
        .unwrap_or(0);

    receive.begin_drain();
    loop {
        let n = receive.drain_into(&mut render_buf, next_ren_ns)? as usize;
        if n == 0 {
            break;
        }
        output_pcm.extend_from_slice(&render_buf[..n * 2]);
        next_ren_ns += ren_period_ns;
    }

    let click_cfg = ClickDetectorConfig {
        ratio_threshold_db: 24.0,
        min_d3_abs: 0.045,
        min_raw_jump: 0.03,
        ..ClickDetectorConfig::default()
    };
    let signal = analyze_signal(&output_pcm, 48_000, 2, click_cfg, true);
    let cpu_render = TimingSummary::from_nanos(&ren_times_ns, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);

    let checks = vec![
        SloCheck {
            id: "clock_correction_direction".into(),
            passed: applied_ppm < -100,
            actual: format!("{applied_ppm} ppm"),
            target: "< -100 ppm (tracking -500 ppm skew)".into(),
        },
        SloCheck {
            id: "no_missing_frames_under_drift".into(),
            passed: missing_frames_total == 0,
            actual: format!("{missing_frames_total} missing frames"),
            target: "0".into(),
        },
        SloCheck {
            id: "no_dropouts_under_drift".into(),
            passed: signal.dropout_count == 0,
            actual: format!("{} dropouts", signal.dropout_count),
            target: "0".into(),
        },
        SloCheck {
            id: "slip_continuity_no_clicks".into(),
            passed: signal.click_count == 0,
            actual: format!("{} clicks", signal.click_count),
            target: "0".into(),
        },
        SloCheck {
            id: "true_peak_ceiling".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
    ];

    let mut report = ScenarioReport {
        name: "clock_drift_continuity".into(),
        category: "stress".into(),
        passed: false,
        summary: format!(
            "{duration_s}s continuous audio with +250/-250 ppm independent capture/render clock skew"
        ),
        signal: Some(signal),
        cpu_capture: None,
        cpu_render,
        resources,
        extra: json!({
            "applied_correction_ppm": applied_ppm,
            "clock_metrics": final_clocks,
            "missing_frames_total": missing_frames_total,
            "max_queue_frames": max_queue_frames,
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 5: Realistic Gilbert-Elliott burst packet loss + jitter + reorder + u16 sequence wrap.
fn scenario_burst_network_impairment(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let ptime = PacketDuration::Ms20;
    let total_frames = 48_000 * 6; // 6.0 s (300 packets)
    let speech = synthetic_speech_burst(48_000, 1, total_frames, 0.55, 0x5555);

    let encoder = OpusEncoder::new(
        mono_48k,
        ptime,
        OpusProfile::Voice,
        OpusConfig {
            in_band_fec: true,
            expected_packet_loss_percent: 15,
            ..OpusConfig::default()
        },
        1200,
    )?;
    let mut capture = CaptureGraph::new(
        CaptureGraphConfig {
            input_format: mono_48k,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 40,
            max_payload_bytes: 1200,
        },
        Box::new(encoder),
        None,
    )?;

    let mut receive = ReceiveGraph::new(ReceiveGraphConfig {
        jitter: JitterBufferConfig {
            target_ms: 60,
            in_band_fec: true,
        },
        ..ReceiveGraphConfig::default()
    })?;
    let key = source_key(5, 1);
    let epoch = StreamEpoch(1);
    receive.register(
        SourceRegistration {
            key,
            epoch,
            format: mono_48k,
            kind: StreamKind::Voice,
        },
        Box::new(OpusDecoder::new(mono_48k, ptime)?),
    )?;

    // Start near u16::MAX so the stream exercises wrapping across 65535 -> 0 mid-call!
    let mut seq: u16 = 65_500;
    let mut rng = Rng::new(0xBEEF_CAFE_2026);
    // 2-state Markov Gilbert-Elliott burst loss state.
    let mut in_bad_state = false;
    let mut in_flight: Vec<(u64, u16, Vec<u8>)> = Vec::new();
    let mut injected_drops = 0_u64;
    let mut injected_dups = 0_u64;
    let mut injected_reorders = 0_u64;

    let mut now_ns = 0_u64;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut render_metrics = RenderMetrics::default();
    let mut output_pcm = Vec::with_capacity(total_frames * 2 + 48_000);
    let mut ren_times_ns = Vec::new();
    let mut hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;

    for (idx, chunk) in speech.chunks(480).enumerate() {
        for pkt in capture.push_native(chunk)? {
            // Gilbert-Elliott transitions: P(G->B)=0.03, P(B->G)=0.45 (~6% bad-state occupancy).
            in_bad_state = if in_bad_state {
                rng.next_f64() > 0.45
            } else {
                rng.next_f64() < 0.03
            };
            let drop_prob = if in_bad_state { 0.70 } else { 0.01 };
            let dropped = rng.next_f64() < drop_prob;
            if dropped {
                injected_drops += 1;
            } else {
                // Random jitter 0..25ms, plus 4% chance of 35ms reorder delay.
                let mut delay_ms = (rng.next_f64() * 25.0) as u64;
                if rng.next_f64() < 0.04 {
                    delay_ms += 35;
                    injected_reorders += 1;
                }
                let due_ns = now_ns + delay_ms * 1_000_000;
                if rng.next_f64() < 0.02 {
                    in_flight.push((due_ns + 5_000_000, seq, pkt.payload.clone()));
                    injected_dups += 1;
                }
                in_flight.push((due_ns, seq, pkt.payload));
            }
            seq = seq.wrapping_add(1);
        }

        // Deliver all packets due by `now_ns` (preserving arrival ordering per tick).
        in_flight.sort_by_key(|(due, _, _)| *due);
        let ready_count = in_flight.partition_point(|(due, _, _)| *due <= now_ns);
        for (_, pkt_seq, payload) in in_flight.drain(..ready_count) {
            let _ = receive.push_packet_bytes(key, epoch, pkt_seq, ptime, now_ns, &payload)?;
        }

        let t0 = Instant::now();
        let (res, alloc) = measure_thread_allocs(|| {
            receive.render_into_with_metrics(&mut render_buf, now_ns, &mut render_metrics)
        });
        res?;
        if idx >= 20 {
            ren_times_ns.push(elapsed_ns(t0));
            hot_allocs.add_assign(alloc);
            hot_calls += 1;
        }
        output_pcm.extend_from_slice(&render_buf);
        now_ns += 10_000_000;
    }

    // Deliver any remaining in-flight packets and drain cleanly.
    while !in_flight.is_empty() {
        in_flight.sort_by_key(|(due, _, _)| *due);
        let ready_count = in_flight.partition_point(|(due, _, _)| *due <= now_ns);
        for (_, pkt_seq, payload) in in_flight.drain(..ready_count) {
            let _ = receive.push_packet(EncodedPacket {
                source: key,
                epoch,
                sequence: pkt_seq,
                duration: ptime,
                arrival_ns: now_ns,
                payload,
            })?;
        }
        let _ = receive.render_into(&mut render_buf, now_ns)?;
        output_pcm.extend_from_slice(&render_buf);
        now_ns += 10_000_000;
    }
    receive.begin_drain();
    loop {
        let n = receive.drain_into(&mut render_buf, now_ns)? as usize;
        if n == 0 {
            break;
        }
        output_pcm.extend_from_slice(&render_buf[..n * 2]);
        now_ns += 10_000_000;
    }

    let recv_stats = receive.statistics();
    let click_cfg = ClickDetectorConfig {
        ratio_threshold_db: 26.0,
        min_d3_abs: 0.06,
        min_raw_jump: 0.04,
        ..ClickDetectorConfig::default()
    };
    let signal = analyze_signal(&output_pcm, 48_000, 2, click_cfg, false);
    let cpu_render = TimingSummary::from_nanos(&ren_times_ns, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);
    let _ = options;

    let checks = vec![
        SloCheck {
            id: "finite_output".into(),
            passed: signal.peaks.non_finite_samples == 0,
            actual: format!("{} non-finite", signal.peaks.non_finite_samples),
            target: "0".into(),
        },
        SloCheck {
            id: "zero_decoder_errors".into(),
            passed: recv_stats.decode_errors == 0,
            actual: format!("{} decode_errors", recv_stats.decode_errors),
            target: "0".into(),
        },
        SloCheck {
            id: "sequence_wrap_no_spurious_resync".into(),
            passed: recv_stats.resynchronizations == 0 && recv_stats.decoded_packets > 200,
            actual: format!(
                "resyncs={} decoded={}",
                recv_stats.resynchronizations, recv_stats.decoded_packets
            ),
            target: "resyncs=0 decoded>200".into(),
        },
        SloCheck {
            id: "true_peak_ceiling_under_plc".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
        SloCheck {
            id: "no_flat_clipping".into(),
            passed: signal.peaks.consecutive_clipped_runs == 0,
            actual: format!("{} runs", signal.peaks.consecutive_clipped_runs),
            target: "0".into(),
        },
    ];

    let mut report = ScenarioReport {
        name: "burst_network_impairment".into(),
        category: "stress".into(),
        passed: false,
        summary:
            "Gilbert-Elliott burst loss + 0..25ms jitter + reorder + duplicates + u16 sequence wrap"
                .into(),
        signal: Some(signal),
        cpu_capture: None,
        cpu_render,
        resources,
        extra: json!({
            "injected_drops": injected_drops,
            "injected_dups": injected_dups,
            "injected_reorders": injected_reorders,
            "receive_stats": recv_stats,
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 6: Chaos room with 16 heterogeneous sources (Voice + Desktop + silent + overloaded),
/// live join/leave churn, and continuous per-user gain/mute sweeps.
fn scenario_chaos_room_dynamic_mix(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let duration_s = 3_usize;
    let total_frames = 48_000 * duration_s;
    let blocks = total_frames / 480;

    let mut render = RenderGraph::new(RenderGraphConfig {
        max_sources: 32,
        ..RenderGraphConfig::default()
    })?;

    // Prepare 16 heterogeneous sources:
    // - 0..9: active mono voices (including 2 overdriven inter-sample-peak bursts)
    // - 9..12: exact silent mono voices (must never dilute voice normalization)
    // - 12..16: stereo desktop audio streams (including dynamic join/leave at block 100..220)
    let mut voice_pcms: Vec<Vec<f32>> = Vec::new();
    for i in 0..12_u64 {
        let pcm = if i >= 9 {
            vec![0.0_f32; total_frames]
        } else if i == 7 || i == 8 {
            inter_sample_peak_burst(48_000, 1, total_frames, 1.55)
        } else {
            synthetic_speech_burst(48_000, 1, total_frames, 0.70, 0x7000 + i)
        };
        voice_pcms.push(pcm);
    }
    let mut desktop_pcms: Vec<Vec<f32>> = Vec::new();
    for i in 0..4_u64 {
        let pcm = if i == 3 {
            inter_sample_peak_burst(48_000, 2, total_frames, 1.45)
        } else {
            multi_tone(
                48_000,
                2,
                total_frames,
                &[
                    (260.0 + i as f64 * 90.0, 0.35),
                    (1_100.0 + i as f64 * 150.0, 0.25),
                ],
            )
        };
        desktop_pcms.push(pcm);
    }

    let epoch = StreamEpoch(1);
    for i in 0..12_u64 {
        render.register(SourceRegistration {
            key: source_key(100 + i, 1),
            epoch,
            format: mono_48k,
            kind: StreamKind::Voice,
        })?;
    }
    // Register first 2 desktop streams initially; streams 2 and 3 join/leave mid-flight.
    for i in 0..2_u64 {
        render.register(SourceRegistration {
            key: source_key(200 + i, 2),
            epoch,
            format: stereo_48k,
            kind: StreamKind::Desktop,
        })?;
    }

    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut render_metrics = RenderMetrics::default();
    let mut output_pcm = Vec::with_capacity(total_frames * 2 + 48_000);
    let mut ren_times_ns = Vec::new();
    let mut hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;
    let mut max_active_voice = 0_usize;
    let mut max_active_desktop = 0_usize;
    let mut master_clamps = 0_u64;
    let gain_steps: &[f32] = &[0.0, 0.5, 1.0, 1.8, 2.0, 1.2, 0.25, 0.0, 1.0];

    for b in 0..blocks {
        // Dynamic join at block 60, leave at block 180, rejoin with newer epoch at block 220.
        if b == 60 {
            for i in 2..4_u64 {
                render.register(SourceRegistration {
                    key: source_key(200 + i, 2),
                    epoch,
                    format: stereo_48k,
                    kind: StreamKind::Desktop,
                })?;
            }
        } else if b == 180 {
            for i in 2..4_u64 {
                render.remove_source(source_key(200 + i, 2));
            }
        } else if b == 220 {
            for i in 2..4_u64 {
                render.register(SourceRegistration {
                    key: source_key(200 + i, 2),
                    epoch: StreamEpoch(2),
                    format: stereo_48k,
                    kind: StreamKind::Desktop,
                })?;
            }
        }

        // Sweep per-user volume rapidly every 40ms (4 blocks) to verify click-free gain smoothing.
        if b % 4 == 0 {
            let g = gain_steps[(b / 4) % gain_steps.len()];
            render.set_gain(source_key(100, 1), g)?;
            render.set_gain(source_key(101, 1), if (b / 4) % 2 == 0 { 0.0 } else { 1.5 })?;
            render.set_gain(source_key(200, 2), g)?;
        }

        let start = b * 480;
        for (i, pcm) in voice_pcms.iter().enumerate() {
            render.push_pcm(
                source_key(100 + i as u64, 1),
                epoch,
                &pcm[start..start + 480],
            )?;
        }
        for (i, pcm) in desktop_pcms.iter().enumerate() {
            let active_now = i < 2 || (60..180).contains(&b) || b >= 220;
            if active_now {
                let ep = if i >= 2 && b >= 220 {
                    StreamEpoch(2)
                } else {
                    epoch
                };
                render.push_pcm(
                    source_key(200 + i as u64, 2),
                    ep,
                    &pcm[start * 2..(start + 480) * 2],
                )?;
            }
        }

        let t0 = Instant::now();
        let (res, alloc) = measure_thread_allocs(|| {
            render.render_into_with_metrics(&mut render_buf, &mut render_metrics)
        });
        res?;
        if b >= 16 && b != 60 && b != 220 {
            ren_times_ns.push(elapsed_ns(t0));
            hot_allocs.add_assign(alloc);
            hot_calls += 1;
        }
        max_active_voice = max_active_voice.max(render_metrics.active_voice);
        max_active_desktop = max_active_desktop.max(render_metrics.active_desktop);
        master_clamps += render_metrics.master_limiter.safety_clamped_samples;
        output_pcm.extend_from_slice(&render_buf);
    }

    render.begin_drain()?;
    loop {
        let n = render.drain_into(&mut render_buf)? as usize;
        if n == 0 {
            break;
        }
        output_pcm.extend_from_slice(&render_buf[..n * 2]);
    }

    // Calibrated for intense multi-source transient mix; catches hard step pops/tears.
    let click_cfg = ClickDetectorConfig {
        ratio_threshold_db: 28.0,
        min_d3_abs: 0.08,
        min_raw_jump: 0.06,
        ..ClickDetectorConfig::default()
    };
    let signal = analyze_signal(&output_pcm, 48_000, 2, click_cfg, false);
    let cpu_render = TimingSummary::from_nanos(&ren_times_ns, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);
    let _ = options;

    let checks = vec![
        SloCheck {
            id: "finite_output".into(),
            passed: signal.peaks.non_finite_samples == 0,
            actual: format!("{} non-finite", signal.peaks.non_finite_samples),
            target: "0".into(),
        },
        SloCheck {
            id: "silent_sources_excluded".into(),
            passed: max_active_voice <= 9,
            actual: format!("max_active_voice={max_active_voice} (9 audible + 3 silent)"),
            target: "<= 9".into(),
        },
        SloCheck {
            id: "true_peak_protected_under_overload".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
        SloCheck {
            id: "no_flat_clipping".into(),
            passed: signal.peaks.consecutive_clipped_runs == 0,
            actual: format!("{} runs", signal.peaks.consecutive_clipped_runs),
            target: "0".into(),
        },
        SloCheck {
            id: "smooth_gain_and_churn_no_clicks".into(),
            passed: signal.click_count == 0,
            actual: format!("{} clicks", signal.click_count),
            target: "0".into(),
        },
    ];

    let mut report = ScenarioReport {
        name: "chaos_room_dynamic_mix".into(),
        category: "stress".into(),
        passed: false,
        summary: "16 mixed Voice+Desktop sources with live join/leave, rapid gain/mute sweeps, and inter-sample overdrive".into(),
        signal: Some(signal),
        cpu_capture: None,
        cpu_render,
        resources,
        extra: json!({
            "max_active_voice": max_active_voice,
            "max_active_desktop": max_active_desktop,
            "master_safety_clamps": master_clamps,
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 7: Closed-loop Sonora AEC3 echo cancellation with synthetic room impulse response.
fn scenario_aec_closed_loop(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let cfg = EchoPathConfig::default();
    let echo_scene = build_echo_scenario(cfg);

    let mut apm = SonoraProcessor::new(
        mono_48k,
        mono_48k,
        true,
        AudioProcessingOptions {
            high_pass_filter: true,
            noise_suppression: NoiseSuppressionMode::Moderate,
            gain_controller2: false, // Isolate pure AEC3 ERLE without AGC2 inflating quiet residual noise.
            adaptive_gain: false,
        },
    )?;

    let mut output = echo_scene.mic_capture.clone();
    let quantum = 480_usize; // 10 ms @ 48 kHz
    let mut times_ns = Vec::new();
    let mut hot_allocs = AllocStats::default();
    let mut hot_calls = 0_u64;

    for (idx, (far_chunk, cap_chunk)) in echo_scene
        .far_end_reference
        .chunks_exact(quantum)
        .zip(output.chunks_exact_mut(quantum))
        .enumerate()
    {
        let measure = idx >= 20;
        let t0 = Instant::now();
        let (res, alloc) = if measure {
            measure_thread_allocs(|| -> audiokit::AudioResult<()> {
                apm.analyze_render(far_chunk)?;
                apm.set_delay_ms(cfg.acoustic_delay_ms)?;
                apm.process_capture(cap_chunk)?;
                Ok(())
            })
        } else {
            apm.analyze_render(far_chunk)?;
            apm.set_delay_ms(cfg.acoustic_delay_ms)?;
            apm.process_capture(cap_chunk)?;
            (Ok(()), AllocStats::default())
        };
        res?;
        if measure {
            times_ns.push(elapsed_ns(t0));
            hot_allocs.add_assign(alloc);
            hot_calls += 1;
        }
    }

    let aec_metrics = measure_aec_metrics(&echo_scene, &output);
    let apm_stats = apm.statistics();
    let mut signal = analyze_signal(
        &output,
        48_000,
        1,
        ClickDetectorConfig {
            ratio_threshold_db: 26.0,
            min_d3_abs: 0.06,
            min_raw_jump: 0.04,
            ..ClickDetectorConfig::default()
        },
        false,
    );
    signal.aec = aec_metrics.clone();

    let cpu_capture = TimingSummary::from_nanos(&times_ns, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(hot_calls, hot_allocs);
    let _ = options;

    let erle = aec_metrics.as_ref().map_or(0.0, |m| m.erle_db);
    let near_diff = aec_metrics
        .as_ref()
        .map_or(-100.0, |m| m.near_end_only_level_diff_db);
    let checks = vec![
        SloCheck {
            id: "finite_output".into(),
            passed: signal.peaks.non_finite_samples == 0,
            actual: format!("{} non-finite", signal.peaks.non_finite_samples),
            target: "0".into(),
        },
        SloCheck {
            id: "aec_steady_erle".into(),
            passed: erle >= 12.0,
            actual: format!("{erle:.2} dB ERLE"),
            target: ">= 12.0 dB".into(),
        },
        SloCheck {
            id: "near_end_speech_preserved".into(),
            passed: (-6.0..=6.0).contains(&near_diff),
            actual: format!("{near_diff:+.2} dB vs dry near-end"),
            target: "within ±6.0 dB".into(),
        },
    ];

    let mut report = ScenarioReport {
        name: "aec_closed_loop".into(),
        category: "aec".into(),
        passed: false,
        summary: "5.5s closed-loop Sonora AEC3 with 40ms acoustic delay, 8-tap RIR, double-talk & near-end phases".into(),
        signal: Some(signal),
        cpu_capture,
        cpu_render: None,
        resources,
        extra: json!({
            "sonora_stats": {
                "echo_return_loss_db": apm_stats.echo_return_loss_db,
                "echo_return_loss_enhancement_db": apm_stats.echo_return_loss_enhancement_db,
                "delay_ms": apm_stats.delay_ms,
                "residual_echo_likelihood": apm_stats.residual_echo_likelihood,
            }
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 8: Real multi-threaded SPSC producer/worker/consumer concurrency stress test.
fn scenario_multithreaded_spsc_concurrency(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let ptime = PacketDuration::Ms20;
    let total_frames = 48_000; // 1.0 s real wall-clock audio across 3 OS threads
    let mut input = multi_tone(
        48_000,
        2,
        total_frames - 1_440,
        &[(330.0, 0.28), (880.0, 0.22)],
    );
    input.extend(std::iter::repeat_n(0.0_f32, 1_440 * 2));

    let (mut cap_ingress, mut cap_reader) =
        audiokit_platform::ports::capture_pair(stereo_48k, 9600)?;
    let (mut play_writer, mut play_egress, mut ref_reader) =
        audiokit_platform::ports::playback_pair(stereo_48k, 9600, 1440)?; // 30 ms playback prebuffer
    let cap_telemetry = cap_ingress.telemetry();
    let play_telemetry = play_writer.telemetry();
    let produced_total_frames = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let stop = Arc::new(AtomicBool::new(false));
    let capture_done = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::new(AtomicBool::new(false));
    let captured_out: Arc<Mutex<Vec<f32>>> =
        Arc::new(Mutex::new(Vec::with_capacity(total_frames * 2 + 9600)));

    // Thread 1: Simulated OS capture callback with uneven chunk sizes and zero-allocation guard.
    let cap_done_clone = Arc::clone(&capture_done);
    let cap_input = input.clone();
    let cap_thread = thread::Builder::new()
        .name("qa-sim-capture-cb".into())
        .spawn(move || -> u64 {
            let chunk_pattern = [256_usize, 480, 512, 320, 480];
            let mut offset = 0_usize;
            let mut step = 0_usize;
            let mut total_cb_ops = 0_u64;
            let origin = Instant::now();
            while offset < total_frames {
                let n = chunk_pattern[step % chunk_pattern.len()].min(total_frames - offset);
                let slice = &cap_input[offset * 2..(offset + n) * 2];
                let now_ns = origin.elapsed().as_nanos() as u64;
                let (_, alloc) = measure_thread_allocs(|| {
                    #[cfg(feature = "native-cpal")]
                    audiokit_platform::cpal::capture_callback_at(
                        slice,
                        &mut cap_ingress,
                        Some(now_ns),
                        Some(now_ns),
                    );
                    #[cfg(not(feature = "native-cpal"))]
                    {
                        cap_ingress.begin_callback_at(Some(now_ns));
                        for frame in slice.as_chunks::<2>().0 {
                            cap_ingress.push(
                                frame,
                                Some(now_ns),
                                audiokit_platform::ports::CaptureFlags::default(),
                            );
                        }
                    }
                });
                total_cb_ops += alloc.total_ops();
                offset += n;
                step += 1;
                // Pace close to real time (compressed 2x so 1s audio takes ~500ms wall time).
                let target_ms = (offset as u64 * 500) / 48_000;
                while (origin.elapsed().as_millis() as u64) < target_ms {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            cap_done_clone.store(true, Ordering::Release);
            total_cb_ops
        })
        .map_err(|e| QaError::Execution(format!("spawn capture thread: {e}")))?;

    // Thread 2: Audio worker owning CaptureGraph + Opus + ReceiveGraph + FrameWriter.
    let worker_cap_done = Arc::clone(&capture_done);
    let worker_done_clone = Arc::clone(&worker_done);
    let worker_stop = Arc::clone(&stop);
    let worker_produced = Arc::clone(&produced_total_frames);
    let worker_thread = thread::Builder::new()
        .name("qa-audio-worker".into())
        .spawn(move || -> QaResult<(Vec<u64>, AllocStats, u64)> {
            let encoder = OpusEncoder::new(
                stereo_48k,
                ptime,
                OpusProfile::Desktop,
                OpusConfig::default(),
                1400,
            )?;
            let mut capture = CaptureGraph::new(
                CaptureGraphConfig {
                    input_format: stereo_48k,
                    kind: StreamKind::Desktop,
                    resampler: ResamplerConfig::default(),
                    max_ingress_ms: 80,
                    max_payload_bytes: 1400,
                },
                Box::new(encoder),
                None,
            )?;
            let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
            let key = source_key(8, 2);
            let epoch = StreamEpoch(1);
            receive.register(
                SourceRegistration {
                    key,
                    epoch,
                    format: stereo_48k,
                    kind: StreamKind::Desktop,
                },
                Box::new(OpusDecoder::new(stereo_48k, ptime)?),
            )?;

            let mut native_buf = Vec::with_capacity(960 * 2);
            let mut render_buf = vec![0.0_f32; 480 * 2];
            let mut render_metrics = RenderMetrics::default();
            let mut pending_out: VecDeque<f32> = VecDeque::new();
            let mut seq = 0_u16;
            let mut now_ns = 0_u64;
            let mut worker_times = Vec::new();
            let mut worker_allocs = AllocStats::default();
            let mut worker_calls = 0_u64;

            while !worker_stop.load(Ordering::Acquire) {
                native_buf.clear();
                while native_buf.len() < 960 * 2 {
                    let Some(frame) = cap_reader.pop() else {
                        break;
                    };
                    native_buf.extend_from_slice(&frame.samples[..2]);
                }

                if !native_buf.is_empty() {
                    capture.push_native_with(&native_buf, |pkt| {
                        let _ = receive.push_packet_bytes(
                            key,
                            epoch,
                            seq,
                            ptime,
                            now_ns,
                            pkt.payload,
                        )?;
                        seq = seq.wrapping_add(1);
                        Ok(())
                    })?;
                    // Keep playback queue comfortably fed without overflowing.
                    while play_writer.queued_frames() < 3840 && pending_out.is_empty() {
                        let t0 = Instant::now();
                        let (res, alloc) = measure_thread_allocs(|| {
                            receive.render_into_with_metrics(
                                &mut render_buf,
                                now_ns,
                                &mut render_metrics,
                            )
                        });
                        res?;
                        if worker_calls >= 10 {
                            worker_times.push(elapsed_ns(t0));
                            worker_allocs.add_assign(alloc);
                        }
                        worker_calls += 1;
                        now_ns += 10_000_000;
                        let accepted = play_writer.write(&render_buf)?.get() as usize;
                        worker_produced.fetch_add(accepted as u64, Ordering::Relaxed);
                        if accepted < 480 {
                            pending_out.extend(render_buf[accepted * 2..].iter().copied());
                        }
                    }
                } else if worker_cap_done.load(Ordering::Acquire) {
                    break;
                } else {
                    thread::sleep(Duration::from_millis(1));
                }

                // Retry any backpressured playback tail.
                if !pending_out.is_empty() {
                    let slice: Vec<f32> = pending_out.iter().copied().collect();
                    let accepted = play_writer.write(&slice)?.get() as usize;
                    worker_produced.fetch_add(accepted as u64, Ordering::Relaxed);
                    pending_out.drain(..accepted * 2);
                }
            }

            // Finish capture and drain receiver into playback port.
            for pkt in capture.finish()? {
                receive.push_packet(EncodedPacket {
                    source: key,
                    epoch,
                    sequence: seq,
                    duration: ptime,
                    arrival_ns: now_ns,
                    payload: pkt.payload,
                })?;
                seq = seq.wrapping_add(1);
            }
            receive.begin_drain();
            loop {
                let n = receive.drain_into(&mut render_buf, now_ns)? as usize;
                if n == 0 {
                    break;
                }
                let mut offset = 0_usize;
                while offset < n {
                    let accepted =
                        play_writer.write(&render_buf[offset * 2..n * 2])?.get() as usize;
                    worker_produced.fetch_add(accepted as u64, Ordering::Relaxed);
                    offset += accepted;
                    if offset < n {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                now_ns += 10_000_000;
            }
            worker_done_clone.store(true, Ordering::Release);
            Ok((worker_times, worker_allocs, worker_calls))
        })
        .map_err(|e| QaError::Execution(format!("spawn worker thread: {e}")))?;

    // Thread 3: Simulated OS playback callback (i16 hardware quantization + reference loopback + 0-alloc check).
    let play_worker_done = Arc::clone(&worker_done);
    let play_out_clone = Arc::clone(&captured_out);
    let play_produced = Arc::clone(&produced_total_frames);
    let play_thread = thread::Builder::new()
        .name("qa-sim-playback-cb".into())
        .spawn(move || -> (u64, u64) {
            let mut hw_i16 = vec![0_i16; 256 * 2];
            let mut local_pcm = Vec::with_capacity(total_frames * 2 + 12_000);
            let mut total_cb_ops = 0_u64;
            let mut ref_frames = 0_u64;
            let origin = Instant::now();
            let mut tick = 0_u64;
            let mut consumed_audio_frames = 0_u64;
            loop {
                let now_ns = origin.elapsed().as_nanos() as u64;
                let (_, alloc) = measure_thread_allocs(|| {
                    #[cfg(feature = "native-cpal")]
                    audiokit_platform::cpal::playback_callback(
                        &mut hw_i16,
                        &mut play_egress,
                        Some(now_ns),
                    );
                    #[cfg(not(feature = "native-cpal"))]
                    {
                        play_egress.begin_callback();
                        for chunk in hw_i16.as_chunks_mut::<2>().0 {
                            let mut f = play_egress.next_frame(Some(now_ns));
                            for (i, dst) in chunk.iter_mut().enumerate() {
                                let clamped = f.samples[i].clamp(-1.0, 1.0);
                                *dst = (clamped * 32767.0).round() as i16;
                                f.samples[i] = f32::from(*dst) / 32768.0;
                            }
                            play_egress.publish_reference(f);
                        }
                    }
                });
                total_cb_ops += alloc.total_ops();
                for &s in &hw_i16 {
                    local_pcm.push(f32::from(s) / 32_768.0);
                }
                while let Some(frame) = ref_reader.pop() {
                    ref_frames += 1;
                    if !frame.flags.silent {
                        consumed_audio_frames += 1;
                    }
                }
                tick += 1;
                if play_worker_done.load(Ordering::Acquire)
                    && consumed_audio_frames >= play_produced.load(Ordering::Acquire)
                {
                    break;
                }
                // Guard against infinite wait if producer ended silently.
                if play_worker_done.load(Ordering::Acquire) && tick > 400 {
                    break;
                }
                // Match 2x real-time pacing (~2.6 ms per 256-frame callback).
                let target_ms = (tick * 256 * 500) / 48_000;
                while (origin.elapsed().as_millis() as u64) < target_ms {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            if let Ok(mut guard) = play_out_clone.lock() {
                *guard = local_pcm;
            }
            (total_cb_ops, ref_frames)
        })
        .map_err(|e| QaError::Execution(format!("spawn playback thread: {e}")))?;

    let cap_cb_ops = cap_thread
        .join()
        .map_err(|_| QaError::Execution("capture thread panicked".into()))?;
    let (worker_times, worker_allocs, worker_calls) = worker_thread
        .join()
        .map_err(|_| QaError::Execution("worker thread panicked".into()))??;
    let (play_cb_ops, ref_frames) = play_thread
        .join()
        .map_err(|_| QaError::Execution("playback thread panicked".into()))?;

    let cap_snap = cap_telemetry.snapshot();
    let play_snap = play_telemetry.snapshot();
    let out_pcm = captured_out.lock().map(|g| g.clone()).unwrap_or_default();

    let signal = analyze_signal(&out_pcm, 48_000, 2, ClickDetectorConfig::default(), false);
    let cpu_render = TimingSummary::from_nanos(&worker_times, Some(10_000.0));
    let resources = ResourceProfile::from_hot_path(worker_calls.saturating_sub(10), worker_allocs);
    let _ = options;

    let checks = vec![
        SloCheck {
            id: "capture_callback_zero_alloc".into(),
            passed: cap_cb_ops == 0,
            actual: format!("{cap_cb_ops} allocator ops"),
            target: "0".into(),
        },
        SloCheck {
            id: "playback_callback_zero_alloc".into(),
            passed: play_cb_ops == 0,
            actual: format!("{play_cb_ops} allocator ops"),
            target: "0".into(),
        },
        SloCheck {
            id: "capture_spsc_no_drops".into(),
            passed: cap_snap.dropped_frames == 0 && cap_snap.error_code == 0,
            actual: format!(
                "dropped={} error={}",
                cap_snap.dropped_frames, cap_snap.error_code
            ),
            target: "dropped=0 error=0".into(),
        },
        SloCheck {
            id: "playback_reference_delivered".into(),
            passed: ref_frames > 0 && play_snap.error_code == 0,
            actual: format!(
                "ref_frames={ref_frames} underrun={} startup={}",
                play_snap.underrun_frames, play_snap.startup_frames
            ),
            target: "ref_frames>0 error=0".into(),
        },
        SloCheck {
            id: "true_peak_ceiling".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
    ];

    let mut report = ScenarioReport {
        name: "multithreaded_spsc_concurrency".into(),
        category: "concurrency".into(),
        passed: false,
        summary: "3-thread lock-free SPSC pipeline (uneven capture CB -> worker Opus/Render -> i16 playback CB + AEC ref)".into(),
        signal: Some(signal),
        cpu_capture: None,
        cpu_render,
        resources,
        extra: json!({
            "capture_port": cap_snap,
            "playback_port": play_snap,
            "reference_frames_received": ref_frames,
            "capture_callback_alloc_ops": cap_cb_ops,
            "playback_callback_alloc_ops": play_cb_ops,
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 9: Long-duration virtual soak verifying zero queue drift and zero heap leak.
fn scenario_soak_stability(options: &SuiteOptions) -> QaResult<ScenarioReport> {
    let mono_48k = AudioFormat::new(48_000, ChannelLayout::Mono)?;
    let ptime = PacketDuration::Ms20;
    // Quick: 30s simulated (3,000 ticks); Full/Bench: 180s simulated (18,000 ticks).
    let simulated_seconds = match options.profile {
        SuiteProfile::Quick => 30_usize,
        SuiteProfile::Full => 120_usize,
        SuiteProfile::Bench => 300_usize,
    };
    let total_ticks = simulated_seconds * 100; // 10 ms per tick

    // Pre-generate 1 second looping speech burst + 50 real Opus packets so soak stresses
    // ReceiveGraph/RenderGraph + churn without spending minutes re-encoding identical PCM.
    let speech_1s = synthetic_speech_burst(48_000, 1, 48_000, 0.45, 0x9090);
    let mut encoder = OpusEncoder::new(
        mono_48k,
        ptime,
        OpusProfile::Voice,
        OpusConfig::default(),
        1200,
    )?;
    let mut loop_packets: Vec<Vec<u8>> = Vec::with_capacity(50);
    let mut enc_buf = vec![0_u8; 1200];
    for frame in speech_1s.as_chunks::<960>().0 {
        use audiokit::backend::AudioEncoder;
        let len = encoder.encode_into(frame, &mut enc_buf)?;
        loop_packets.push(enc_buf[..len].to_vec());
    }

    let mut receive = ReceiveGraph::new(ReceiveGraphConfig::default())?;
    let active_sources = 4_u64;
    let mut epochs = vec![1_u64; active_sources as usize];
    let mut seqs = vec![0_u16; active_sources as usize];
    for i in 0..active_sources {
        receive.register(
            SourceRegistration {
                key: source_key(300 + i, 1),
                epoch: StreamEpoch(1),
                format: mono_48k,
                kind: StreamKind::Voice,
            },
            Box::new(OpusDecoder::new(mono_48k, ptime)?),
        )?;
    }

    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut now_ns = 0_u64;
    let mut max_queue_frames = 0_u64;
    let mut non_finite = 0_u64;
    let mut live_after_warmup: Option<isize> = None;

    for tick in 0..total_ticks {
        // Periodic source churn every 10s (remove & re-register source 3 with a newer epoch).
        if tick > 0 && tick % 1000 == 0 {
            let churn_idx = (active_sources - 1) as usize;
            let key = source_key(300 + churn_idx as u64, 1);
            receive.remove_source(key);
            epochs[churn_idx] += 1;
            seqs[churn_idx] = 0;
            receive.register(
                SourceRegistration {
                    key,
                    epoch: StreamEpoch(epochs[churn_idx]),
                    format: mono_48k,
                    kind: StreamKind::Voice,
                },
                Box::new(OpusDecoder::new(mono_48k, ptime)?),
            )?;
        }

        // Feed one 20ms packet every 2 ticks (10ms tick period).
        if tick % 2 == 0 {
            let pkt_idx = (tick / 2) % loop_packets.len();
            for i in 0..active_sources as usize {
                let key = source_key(300 + i as u64, 1);
                let _ = receive.push_packet(EncodedPacket {
                    source: key,
                    epoch: StreamEpoch(epochs[i]),
                    sequence: seqs[i],
                    duration: ptime,
                    arrival_ns: now_ns,
                    payload: loop_packets[(pkt_idx + i * 7) % loop_packets.len()].clone(),
                })?;
                seqs[i] = seqs[i].wrapping_add(1);
            }
        }

        let metrics = receive.render_into(&mut render_buf, now_ns)?;
        for s in &metrics.sources {
            max_queue_frames = max_queue_frames.max(s.queue_frames);
        }
        if render_buf.iter().any(|v| !v.is_finite()) {
            non_finite += 1;
        }
        if tick == 200 {
            live_after_warmup = Some(crate::alloc_tracker::global_live_bytes());
        }
        now_ns += 10_000_000;
    }

    let live_end = crate::alloc_tracker::global_live_bytes();
    let leak_kb = live_after_warmup.map_or(0.0, |start| (live_end - start) as f64 / 1024.0);
    let recv_stats = receive.statistics();

    let resources = ResourceProfile {
        retained_leak_kb: Some(leak_kb),
        ..Default::default()
    };

    let checks = vec![
        SloCheck {
            id: "soak_zero_non_finite".into(),
            passed: non_finite == 0,
            actual: format!("{non_finite} bad blocks"),
            target: "0".into(),
        },
        SloCheck {
            id: "soak_zero_decode_errors".into(),
            passed: recv_stats.decode_errors == 0,
            actual: format!("{} errors", recv_stats.decode_errors),
            target: "0".into(),
        },
        SloCheck {
            id: "soak_bounded_queues".into(),
            passed: max_queue_frames <= 4800,
            actual: format!("{max_queue_frames} max queued frames"),
            target: "<= 4800 frames (100 ms)".into(),
        },
        SloCheck {
            id: "soak_no_heap_leak".into(),
            passed: leak_kb <= 64.0,
            actual: format!("{leak_kb:+.2} KiB net growth over {simulated_seconds}s"),
            target: "<= 64.0 KiB".into(),
        },
    ];

    let mut report = ScenarioReport {
        name: "soak_stability".into(),
        category: "stress".into(),
        passed: false,
        summary: format!(
            "{simulated_seconds}s virtual soak (4 sources + periodic epoch churn) checking queue & heap stability"
        ),
        signal: None,
        cpu_capture: None,
        cpu_render: None,
        resources,
        extra: json!({
            "simulated_seconds": simulated_seconds,
            "total_ticks": total_ticks,
            "max_queue_frames": max_queue_frames,
            "retained_leak_kb": leak_kb,
            "receive_stats": recv_stats,
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}

/// Scenario 10: Multi-source CPU, hot-path allocation, and memory-per-source scaling benchmark.
fn scenario_mix_scaling(
    kind: StreamKind,
    source_count: usize,
    options: &SuiteOptions,
) -> QaResult<ScenarioReport> {
    if source_count == 0 || source_count > 128 {
        return Err(QaError::InvalidInput(
            "mix_scaling source_count must be 1..=128".into(),
        ));
    }
    let kind_label = if kind == StreamKind::Voice {
        "voice"
    } else {
        "desktop"
    };
    let name = format!("mix_scaling_{kind_label}_{source_count}");
    let src_layout = if kind == StreamKind::Voice {
        ChannelLayout::Mono
    } else {
        ChannelLayout::Stereo
    };
    let src_fmt = AudioFormat::new(48_000, src_layout)?;
    let out_fmt = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
    let src_ch = usize::from(src_fmt.channels());
    let epoch = StreamEpoch(1);

    // Measure exact heap memory of base RenderGraph and incremental memory per registered source.
    let (render, base_bytes, _) = measure_retained_bytes(|| {
        RenderGraph::new(RenderGraphConfig {
            format: out_fmt,
            max_sources: source_count.max(32),
            ..RenderGraphConfig::default()
        })
    });
    let mut render = render?;

    let (reg_res, sources_bytes, _) = measure_retained_bytes(|| -> audiokit::AudioResult<()> {
        for i in 0..source_count {
            render.register(SourceRegistration {
                key: source_key(
                    1000 + i as u64,
                    if kind == StreamKind::Voice { 1 } else { 2 },
                ),
                epoch,
                format: src_fmt,
                kind,
            })?;
        }
        Ok(())
    });
    reg_res?;

    let warmup_blocks = 16_usize;
    let measured_blocks = match options.profile {
        SuiteProfile::Quick => 80_usize,
        SuiteProfile::Full => 150_usize,
        SuiteProfile::Bench => 250_usize,
    };
    let profile_blocks = 20_usize;
    let total_blocks = warmup_blocks + measured_blocks + profile_blocks;

    // Pre-generate continuous-phase sine waveforms across all blocks so every block boundary
    // is smooth (zero artificial phase jumps).
    let mut source_waves: Vec<Vec<f32>> = Vec::with_capacity(source_count);
    for i in 0..source_count {
        let freq = 220.0 + (i as f64) * 37.0;
        source_waves.push(sine_wave(
            48_000,
            src_ch,
            total_blocks * 480,
            freq,
            0.35,
            i as f64 * 0.25,
        ));
    }

    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut render_metrics = RenderMetrics::default();
    let mut output_tail = Vec::with_capacity(measured_blocks * 480 * 2);
    let mut times_ns = Vec::with_capacity(measured_blocks);
    let mut hot_allocs = AllocStats::default();
    let block_samples = 480 * src_ch;

    for b in 0..(warmup_blocks + measured_blocks) {
        let measure = b >= warmup_blocks;
        let offset = b * block_samples;
        let t0 = Instant::now();
        let (res, alloc) = if measure {
            measure_thread_allocs(|| -> audiokit::AudioResult<()> {
                for (i, wave) in source_waves.iter().enumerate() {
                    render.push_pcm(
                        source_key(
                            1000 + i as u64,
                            if kind == StreamKind::Voice { 1 } else { 2 },
                        ),
                        epoch,
                        &wave[offset..offset + block_samples],
                    )?;
                }
                render.render_into_with_metrics(&mut render_buf, &mut render_metrics)?;
                Ok(())
            })
        } else {
            for (i, wave) in source_waves.iter().enumerate() {
                render.push_pcm(
                    source_key(
                        1000 + i as u64,
                        if kind == StreamKind::Voice { 1 } else { 2 },
                    ),
                    epoch,
                    &wave[offset..offset + block_samples],
                )?;
            }
            render.render_into_with_metrics(&mut render_buf, &mut render_metrics)?;
            (Ok(()), AllocStats::default())
        };
        res?;
        if measure {
            times_ns.push(elapsed_ns(t0));
            hot_allocs.add_assign(alloc);
            output_tail.extend_from_slice(&render_buf);
        }
    }

    // Companion short profiled pass (20 blocks) to expose substage CPU hotspot percentages
    // without perturbing the unprofiled benchmark timings above.
    render.set_execution_profiling(true);
    let mut stage_source_ns = 0_u64;
    let mut stage_limiter_ns = 0_u64;
    let mut stage_activity_ns = 0_u64;
    let mut stage_gain_ns = 0_u64;
    let mut stage_queue_ns = 0_u64;
    let mut stage_chmap_ns = 0_u64;
    let mut stage_mix_ns = 0_u64;
    let mut stage_master_ns = 0_u64;
    let mut stage_analysis_ns = 0_u64;
    for p_idx in 0..profile_blocks {
        let offset = (warmup_blocks + measured_blocks + p_idx) * block_samples;
        for (i, wave) in source_waves.iter().enumerate() {
            render.push_pcm(
                source_key(
                    1000 + i as u64,
                    if kind == StreamKind::Voice { 1 } else { 2 },
                ),
                epoch,
                &wave[offset..offset + block_samples],
            )?;
        }
        let metrics = render.render_into(&mut render_buf)?;
        if let Some(p) = metrics.execution_profile {
            stage_source_ns += p.source_processing_ns;
            stage_limiter_ns += p.source_stages.limiter_ns;
            stage_activity_ns += p.source_stages.activity_ns;
            stage_gain_ns += p.source_stages.gain_ns;
            stage_queue_ns += p.source_stages.queue_read_ns;
            stage_chmap_ns += p.source_stages.channel_map_ns;
            stage_mix_ns += p.mix_ns;
            stage_master_ns += p.master_limiter_ns;
            stage_analysis_ns += p.signal_analysis_ns;
        }
    }

    // Fade the arbitrary mid-stream capture cut boundaries so the 16x sinc true-peak oracle
    // measures the rendered audio itself rather than Gibbs ringing at the slice edges.
    crate::signals::apply_edge_fade(&mut output_tail, 2, 96);
    let signal = analyze_signal(
        &output_tail,
        48_000,
        2,
        ClickDetectorConfig::default(),
        false,
    );
    let cpu_render = TimingSummary::from_nanos(&times_ns, Some(10_000.0));
    let mut resources = ResourceProfile::from_hot_path(measured_blocks as u64, hot_allocs);
    resources.base_memory_kb = Some(base_bytes.max(0) as f64 / 1024.0);
    resources.memory_per_source_kb =
        Some((sources_bytes.max(0) as f64 / source_count as f64) / 1024.0);

    let mut checks = vec![
        SloCheck {
            id: "finite_output".into(),
            passed: signal.peaks.non_finite_samples == 0,
            actual: format!("{} non-finite", signal.peaks.non_finite_samples),
            target: "0".into(),
        },
        SloCheck {
            id: "no_clicks_or_tears".into(),
            passed: signal.click_count == 0,
            actual: format!("{} clicks", signal.click_count),
            target: "0".into(),
        },
        SloCheck {
            id: "true_peak_ceiling".into(),
            passed: signal.peaks.true_peak_dbtp <= -0.80,
            actual: format!("{:.2} dBTP", signal.peaks.true_peak_dbtp),
            target: "<= -0.80 dBTP".into(),
        },
    ];
    if options.strict_slo {
        checks.push(SloCheck {
            id: "zero_hot_path_allocs".into(),
            passed: resources.hot_path_allocs_per_call == 0.0,
            actual: format!("{:.2} allocs/call", resources.hot_path_allocs_per_call),
            target: "0.00 allocs/call".into(),
        });
        if source_count <= 32
            && !cfg!(debug_assertions)
            && let Some(cpu) = &cpu_render
        {
            let target_p99_us = if kind == StreamKind::Voice {
                1_500.0
            } else {
                2_500.0
            };
            checks.push(SloCheck {
                id: "cpu_p99_target".into(),
                passed: cpu.p99_us <= target_p99_us,
                actual: format!("{:.1} us", cpu.p99_us),
                target: format!("<= {target_p99_us:.1} us"),
            });
        }
    }

    let mut report = ScenarioReport {
        name,
        category: "benchmark".into(),
        passed: false,
        summary: format!(
            "{source_count}-source 48kHz {kind_label} RenderGraph scaling benchmark (CPU, allocs, memory, substage profile)"
        ),
        signal: Some(signal),
        cpu_capture: None,
        cpu_render,
        resources,
        extra: json!({
            "source_count": source_count,
            "stream_kind": kind_label,
            "substage_mean_us": {
                "source_total": stage_source_ns as f64 / 20_000.0,
                "source_limiter": stage_limiter_ns as f64 / 20_000.0,
                "source_activity": stage_activity_ns as f64 / 20_000.0,
                "source_gain": stage_gain_ns as f64 / 20_000.0,
                "source_queue_read": stage_queue_ns as f64 / 20_000.0,
                "source_channel_map": stage_chmap_ns as f64 / 20_000.0,
                "bus_mix": stage_mix_ns as f64 / 20_000.0,
                "master_limiter": stage_master_ns as f64 / 20_000.0,
                "signal_analysis": stage_analysis_ns as f64 / 20_000.0,
            }
        }),
        checks,
        localization: None,
    };
    report.recompute_passed();
    Ok(report)
}
