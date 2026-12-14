//! Permanent deterministic regression tests for core DSP, clock, resampling, and audio graphs.
#![cfg(feature = "resampling")]

use audiokit::backend::{AudioDecoder, DecodeRequest};
use audiokit::channel::map_channels;
use audiokit::clock::SampleRateEstimator;
use audiokit::graph::{GraphState, receive::*, render::*};
use audiokit::limiter::{LimiterConfig, MasterLimiter};
use audiokit::mix::{MixConfig, SourceGainSmoother};
use audiokit::resample::{PcmResampler, QueueDriftController, ResamplerConfig, ResamplerQuality};
use audiokit::resample_format::ResampleBlockFormat;
use audiokit::stream_resample::ContinuousResampler;
use audiokit::{
    AudioError, AudioFormat, AudioResult, ChannelLayout, ClockDomain, ClockTimestamp,
    PacketDuration, SampleFrames, SourceId, SourceKey, StreamEpoch, StreamId, StreamKind,
    TimestampQuality,
};

fn fmt(rate: u32, layout: ChannelLayout) -> AudioFormat {
    AudioFormat::new(rate, layout).unwrap()
}

fn voice_reg(id: u64) -> SourceRegistration {
    SourceRegistration {
        key: SourceKey {
            source: SourceId::new(id).unwrap(),
            stream: StreamId::new(1).unwrap(),
        },
        epoch: StreamEpoch(1),
        format: fmt(48_000, ChannelLayout::Mono),
        kind: StreamKind::Voice,
    }
}

struct MockDecoder {
    format: AudioFormat,
    duration: PacketDuration,
}

impl AudioDecoder for MockDecoder {
    fn format(&self) -> AudioFormat {
        self.format
    }
    fn packet_duration(&self) -> PacketDuration {
        self.duration
    }
    fn reset(&mut self) -> AudioResult<()> {
        Ok(())
    }
    fn decode_into(
        &mut self,
        request: DecodeRequest<'_>,
        out: &mut [f32],
    ) -> AudioResult<SampleFrames> {
        let value = match request {
            DecodeRequest::Packet(p) => {
                if p == b"BAD!" {
                    return Err(AudioError::Processing("corrupt packet".into()));
                }
                f32::from_le_bytes(p.try_into().unwrap())
            }
            DecodeRequest::Fec(p) => {
                if p == b"BAD!" {
                    return Err(AudioError::Processing("corrupt fec packet".into()));
                }
                f32::from_le_bytes(p.try_into().unwrap())
            }
            DecodeRequest::Loss => 0.0,
        };
        out.fill(value);
        Ok(SampleFrames::new(
            out.len() as u64 / u64::from(self.format.channels()),
        ))
    }
}

fn mock_pkt(reg: SourceRegistration, seq: u16, arrival_ns: u64, value: f32) -> EncodedPacket {
    EncodedPacket {
        source: reg.key,
        epoch: reg.epoch,
        sequence: seq,
        duration: PacketDuration::Ms20,
        arrival_ns,
        payload: value.to_le_bytes().to_vec(),
    }
}

// ============================================================================
// 1. Limiter bugs (diagnostics.rs:366, limiter.rs:194-200, 290-362)
// ============================================================================

/// Bug: `TruePeakEstimator::observe_sample` initializes `peak = sample.abs()` (undelayed),
/// then `MasterLimiter` attributes it 64 frames early (`write_frame - 64`), causing phantom
/// gain reduction 64 frames before the impulse reaches the output.
#[test]
fn limiter_true_peak_does_not_attenuate_64_frames_before_attack_window() {
    let mut limiter = MasterLimiter::new(48_000, 1, LimiterConfig::default()).unwrap();
    // lookahead = 144 frames (3 ms), attack = 48 frames (1 ms).
    // Impulse at ingress frame 100 exits the limiter at output frame 244, so its
    // attack ramp must only begin around frame 196 (244 - 48).
    let mut input = vec![0.5_f32; 400];
    input[100] = 2.0;
    let (output, _) = limiter.process_interleaved(&input).unwrap();
    // Output frames 144..=190 correspond to clean 0.5 bed frames 0..=46 (well before
    // frame 100's attack window at output frame 196). None may be attenuated.
    let min_early = output[144..=190]
        .iter()
        .copied()
        .fold(f32::INFINITY, f32::min);
    assert!(
        min_early >= 0.499,
        "phantom gain dip 64 frames before attack window: min output in [144..=190] = {min_early} (expected ~0.5)"
    );
}

/// Bug: `MasterLimiter` never clears `true_peak_delay[write_frame]` when recycling a ring
/// slot, so whenever `lookahead_frames - attack_frames < 64` an already-emitted peak echoes
/// back as a second phantom gain dip on clean audio.
#[test]
fn limiter_ring_wrap_does_not_echo_stale_true_peak_reduction() {
    let config = LimiterConfig {
        lookahead_ms: 2.0, // 96 frames at 48 kHz
        attack_ms: 1.0,    // 48 frames -> lookahead - attack = 48 < 64
        release_ms: 30.0,
        ..LimiterConfig::default()
    };
    let mut limiter = MasterLimiter::new(48_000, 1, config).unwrap();
    let exit = 100 + limiter.lookahead_frames();
    let mut input = vec![0.5_f32; exit + 180];
    input[100] = 2.0; // Exits at frame `exit`; everything after `exit` is clean 0.5 bed.
    let (output, _) = limiter.process_interleaved(&input).unwrap();
    // After the impulse exits (`exit`), gain on clean 0.5 bed must recover monotonically
    // without diving downward again on the next ring lap.
    let mut prev = output[exit + 4];
    for (idx, &sample) in output[exit + 5..=exit + 140].iter().enumerate() {
        let frame = exit + 5 + idx;
        assert!(
            sample >= prev - 1e-5,
            "echoing phantom gain dip at output frame {frame} (exit={exit}): {sample} < prev {prev}"
        );
        prev = sample;
    }
}

/// Bug: `lookahead_frames` clamps to `.max(64)` instead of `.max(64 + attack_frames)`, so at
/// 16 kHz default (or short 48 kHz lookahead) inter-sample peaks land at distance 0 and get
/// an instantaneous 1-sample hard gain step instead of an attack ramp.
#[test]
fn limiter_inter_sample_peak_gets_attack_ramp_at_16khz_default() {
    let mut limiter = MasterLimiter::new(16_000, 1, LimiterConfig::default()).unwrap();
    // 1.10 * sin(2*pi*0.25*t + pi/4) has sample values ±0.7778 (< detector ceiling ~0.87)
    // and reconstructed inter-sample peaks ~1.10 (> ceiling).
    let mut input = vec![0.5_f32; 300];
    for (i, sample) in input[120..].iter_mut().enumerate() {
        let phase = std::f32::consts::FRAC_PI_2 * (i as f32) + std::f32::consts::FRAC_PI_4;
        *sample = 1.10 * phase.sin();
    }
    let (output, _) = limiter.process_interleaved(&input).unwrap();
    let delay = limiter.lookahead_frames();
    // Effective gain on each sample where input is nonzero: output[t] / input[t - delay].
    let mut prev_gain = 1.0_f32;
    let mut max_single_step_drop = 0.0_f32;
    for t in (delay + 1)..output.len() {
        let src = input[t - delay];
        if src.abs() > 0.1 {
            let gain = (output[t] / src).clamp(0.0, 1.0);
            if gain < prev_gain {
                max_single_step_drop = max_single_step_drop.max(prev_gain - gain);
            }
            prev_gain = gain;
        }
    }
    // With attack_frames = 16 at 16 kHz (1 ms), a ~0.21 total reduction must ramp smoothly
    // (~0.013/frame), never dropping > 0.05 in a single sample.
    assert!(
        max_single_step_drop < 0.05,
        "inter-sample peak triggered instantaneous gain step drop of {max_single_step_drop} in 1 sample (delay={delay})"
    );
}

/// Bug: `f32` exponential release stalls permanently below `1.0` (`0.999856949 < 0.999_999`
/// at default 48 kHz / 100 ms), permanently inflating `attenuated_samples` and
/// `max_gain_reduction_millidb` on infinite silence.
#[test]
fn limiter_release_reaches_unity_on_sustained_silence() {
    let mut limiter = MasterLimiter::new(48_000, 1, LimiterConfig::default()).unwrap();
    let mut hot = vec![0.0_f32; 960];
    hot[100] = 2.0;
    limiter.process_interleaved(&hot).unwrap();

    // Feed 5 seconds (50 * release_ms) of pure silence.
    let silence = vec![0.0_f32; 960];
    let mut last_metrics = Default::default();
    for _ in 0..250 {
        let (_, metrics) = limiter.process_interleaved(&silence).unwrap();
        last_metrics = metrics;
    }
    assert_eq!(
        last_metrics.attenuated_samples, 0,
        "f32 release stalled below unity: still attenuating {} samples after 5s of silence (max_gr={} mdb)",
        last_metrics.attenuated_samples, last_metrics.max_gain_reduction_millidb
    );
    assert_eq!(last_metrics.max_gain_reduction_millidb, 0);
}

// ============================================================================
// 2. SourceGainSmoother bugs (mix.rs:80-116)
// ============================================================================

/// Bug: `SourceGainSmoother::apply_interleaved` accepts `Inf`/`NaN` input samples, silently
/// turning `Inf * 0.0` into `NaN` in-place.
#[test]
fn source_gain_smoother_rejects_non_finite_input_samples() {
    let config = MixConfig::default();
    let mut smoother_inf = SourceGainSmoother::default();
    let mut bad = [f32::INFINITY, 0.0];
    let res = smoother_inf.apply_interleaved(&mut bad, 1, 48_000, 0.0, config);
    assert!(
        res.is_err(),
        "apply_interleaved accepted +Inf sample and produced {:?}",
        bad
    );
}

/// Bug: repeated `f32` addition overshoots `[0.0, 4.0]` (negative gain on 384 kHz fade-out).
#[test]
fn source_gain_smoother_never_overshoots_bounds_at_384khz() {
    let config = MixConfig::default(); // fade_ms = 50 -> 19,200 frames at 384 kHz
    let mut smoother = SourceGainSmoother::default();
    let mut warmup = vec![1.0_f32; 20_000];
    smoother
        .apply_interleaved(&mut warmup, 1, 384_000, 1.0, config)
        .unwrap();
    let mut block = vec![1.0_f32; 20_000];
    smoother
        .apply_interleaved(&mut block, 1, 384_000, 0.0, config)
        .unwrap();
    let min_val = block.iter().copied().fold(f32::INFINITY, f32::min);
    assert!(
        min_val >= 0.0,
        "gain ramp overshot below 0.0 (phase inversion): min sample = {min_val}"
    );
}

// ============================================================================
// 3. Resampler & ContinuousResampler bugs (stream_resample.rs:121-137, resample.rs:283, 357-403)
// ============================================================================

/// Bug: `ContinuousResampler` fabricates `eof_padding_frames` when input and output sample
/// rates are identical (`filter.resampler` is `None`).
#[test]
fn continuous_resampler_same_rate_reports_zero_eof_padding() {
    let f = fmt(48_000, ChannelLayout::Mono);
    let mut r = ContinuousResampler::new(f, f, 20, ResamplerConfig::default()).unwrap();
    let _ = r.push(&vec![0.25_f32; 1001]).unwrap();
    let _ = r.finish().unwrap();
    assert_eq!(
        r.accounting().eof_padding_frames,
        0,
        "same-rate bypass fabricated {} eof_padding_frames",
        r.accounting().eof_padding_frames
    );
}

/// Bug: `PcmResampler::process_i16` pads short `HighQuality` (`Async::new_sinc`) output
/// blocks with hard trailing zeros mid-stream (`output.resize(..., 0)`), creating clicks
/// and sample-count drift.
#[test]
fn pcm_resampler_high_quality_i16_does_not_pad_short_blocks_with_zeros() {
    let input_fmt = ResampleBlockFormat::new(44_100, 1, 10).unwrap();
    let output_fmt = ResampleBlockFormat::new(48_000, 1, 10).unwrap();
    let mut r_i16 = PcmResampler::new_with_config(
        input_fmt,
        output_fmt,
        ResamplerConfig {
            quality: ResamplerQuality::HighQuality,
            ..Default::default()
        },
    )
    .unwrap();
    let dc = vec![10_000_i16; input_fmt.interleaved_samples()];
    // Block 0 produces < 480 frames due to async filter startup; subsequent steady-state
    // blocks can also produce 479 frames. Any zero-padding creates a hard step to 0.
    let mut saw_nonzero = false;
    for i in 0..40 {
        let out = r_i16.process_i16(&dc).unwrap();
        let last_nonzero = out.iter().rposition(|&s| s.abs() > 100);
        if let Some(pos) = last_nonzero {
            saw_nonzero = true;
            assert_eq!(
                pos,
                out.len() - 1,
                "HighQuality process_i16 appended {} trailing zeros after active DC on block {i}",
                out.len() - 1 - pos
            );
        }
    }
    assert!(saw_nonzero);
}

/// Bug: `HighQuality` resampler overrides rubato's automatic cutoff with `f_cutoff: Some(0.99)`,
/// causing severe near-Nyquist aliasing on downsampling (e.g., 48 kHz -> 16 kHz has ~-21 dB
/// stopband at 8.2 kHz instead of > 80 dB).
#[test]
fn high_quality_resampler_attenuates_near_nyquist_aliasing_on_downsample() {
    let src = fmt(48_000, ChannelLayout::Mono);
    let dst = fmt(16_000, ChannelLayout::Mono);
    let mut r = ContinuousResampler::new(
        src,
        dst,
        10,
        ResamplerConfig {
            quality: ResamplerQuality::HighQuality,
            ..Default::default()
        },
    )
    .unwrap();
    // Feed 1 second of 8,200 Hz pure sine in 10 ms chunks (above 16 kHz Nyquist = 8,000 Hz).
    let input: Vec<f32> = (0..48_000)
        .map(|i| (std::f32::consts::TAU * 8_200.0 * i as f32 / 48_000.0).sin())
        .collect();
    let mut out = Vec::new();
    for chunk in input.chunks(480) {
        out.extend(r.push(chunk).unwrap());
    }
    out.extend(r.finish().unwrap());
    // Inspect steady-state middle (ignore filter startup/EOF transients).
    let steady = &out[2_000..14_000];
    let rms = (steady.iter().map(|s| s * s).sum::<f32>() / steady.len() as f32).sqrt();
    let db = 20.0 * rms.max(1e-12).log10();
    assert!(
        db < -60.0,
        "HighQuality 48->16 kHz resampler leaked heavy 8.2 kHz alias: steady RMS = {db:.1} dBFS (expected < -60 dBFS)"
    );
}

/// Bug: `QueueDriftController` hardcodes a `100 ms` recovery gate that breaks valid
/// `QueueClockConfig` targets `> 100 ms` (e.g., 150 ms) and swallows errors without resetting.
#[test]
fn queue_drift_controller_respects_target_over_100ms() {
    let format = ResampleBlockFormat::new(48_000, 2, 20).unwrap();
    // 150 ms target in stereo 48 kHz = 14,400 interleaved samples (valid under QueueClockConfig).
    let mut controller = QueueDriftController::new(format, 14_400, 500).unwrap();
    // Empty queue (0 ms) with target 150 ms needs positive speedup, not Recovering -> 0 ppm.
    let (ppm, _) = controller.correction_ppm(0);
    assert!(
        ppm > 0,
        "empty queue with target_ms=150 returned ppm={ppm}, expected positive speedup"
    );
}

// ============================================================================
// 4. SampleRateEstimator bugs (clock.rs:127-159)
// ============================================================================

/// Bug: `SampleRateEstimator` only checks single-step delta against 100 ms, so multi-packet
/// bursts bypass reset and inject multi-thousand-ppm bogus drift.
#[test]
fn sample_rate_estimator_resets_on_multi_packet_burst() {
    let mut est = SampleRateEstimator::new(48_000, 10_000).unwrap();
    let mut pos = 0_u64;
    let mut now = 0_u64;
    // Steady nominal 20 ms packets for 9.90 s.
    for _ in 0..495 {
        est.observe(pos, now);
        pos += 960;
        now += 20_000_000;
    }
    // Deliver a 2-packet (40 ms) burst at the same host timestamp (each step 20 ms <= 100 ms),
    // which yields +4,000 ppm (passes the <= 5,000 ppm sanity gate!).
    for _ in 0..2 {
        est.observe(pos, now);
        pos += 960;
    }
    // Cross the 10 s window boundary at nominal pace.
    for _ in 0..5 {
        now += 20_000_000;
        pos += 960;
        est.observe(pos, now);
    }
    if let Some(reading) = est.estimate() {
        assert!(
            reading.drift_ppm.abs() < 500.0,
            "multi-packet burst bypassed disturbance gate and injected bogus drift: {} ppm",
            reading.drift_ppm
        );
    }
}

/// Bug: `SampleRateEstimator` permanently freezes after `u64` position wraparound because
/// `position <= last_position` returns early forever.
#[test]
fn sample_rate_estimator_survives_u64_position_wrap() {
    let mut wrap_est = SampleRateEstimator::new(48_000, 10_000).unwrap();
    let mut wpos = u64::MAX - 48_000;
    let mut wnow = 0_u64;
    for _ in 0..600 {
        wrap_est.observe(wpos, wnow);
        wpos = wpos.wrapping_add(960);
        wnow += 20_000_000;
    }
    assert!(
        wrap_est.estimate().is_some(),
        "SampleRateEstimator permanently froze after u64 position wraparound"
    );
}

// ============================================================================
// 5. Channel mapping & ClockTimestamp validation bugs (channel.rs:17-28, block.rs:102-128)
// ============================================================================

/// Bug: `map_channels` collapses Stereo -> Discrete(2) and Stereo -> Discrete(6) into mono
/// average across all channels (canceling opposite-phase stereo to 0 and blasting LFE).
#[test]
fn channel_map_preserves_stereo_separation_for_discrete_outputs() {
    let stereo = fmt(48_000, ChannelLayout::Stereo);
    let discrete2 = fmt(48_000, ChannelLayout::Discrete(2));
    let discrete6 = fmt(48_000, ChannelLayout::Discrete(6));
    let pcm = [1.0_f32, -1.0_f32]; // Pure opposite-phase stereo (L=1, R=-1)

    let out2 = map_channels(stereo, discrete2, &pcm).unwrap();
    assert_eq!(
        out2,
        vec![1.0, -1.0],
        "Stereo -> Discrete(2) collapsed stereo into mono: {out2:?}"
    );

    let out6 = map_channels(stereo, discrete6, &pcm).unwrap();
    assert_eq!(
        &out6[..2],
        &[1.0, -1.0],
        "Stereo -> Discrete(6) collapsed L/R channels: {out6:?}"
    );
    assert_eq!(
        &out6[2..],
        &[0.0, 0.0, 0.0, 0.0],
        "Stereo -> Discrete(6) leaked signal into surround/LFE channels: {out6:?}"
    );
}

/// Bug: `ClockTimestamp::validate` allows `(Estimated, None)`.
#[test]
fn clock_timestamp_validate_rejects_estimated_without_value() {
    let bad_est = ClockTimestamp {
        domain: ClockDomain::new(1).unwrap(),
        sample_position: 0,
        monotonic_ns: None,
        quality: TimestampQuality::Estimated,
        uncertainty_ns: None,
    };
    assert!(
        bad_est.validate().is_err(),
        "Estimated timestamp with monotonic_ns=None should fail validate()"
    );
}

/// Bug: `ClockTimestamp` derives `Deserialize` directly, bypassing `validate()` and permitting
/// invalid `(Measured, None)` timestamps from JSON.
#[test]
fn clock_timestamp_deserialize_rejects_invalid_measured_none() {
    let json = r#"{"domain":1,"sample_position":0,"monotonic_ns":null,"quality":"measured","uncertainty_ns":null}"#;
    let parsed: Result<ClockTimestamp, _> = serde_json::from_str(json);
    assert!(
        parsed.is_err(),
        "Deserializing invalid (Measured, None) ClockTimestamp should fail, got {:?}",
        parsed
    );
}

// ============================================================================
// 6. ReceiveGraph & RenderGraph bugs (receive.rs, render.rs)
// ============================================================================

/// Bug: Once playback starts, a latency step increase (> target_ms) or PTT/DTX pause where
/// `channel_seq` increments per sent packet causes permanent 100% `Late` drops for the entire
/// `source_expiry_ms` (2000 ms), followed by silently deleting the active source.
#[test]
fn receive_graph_recovers_after_latency_step_without_late_livelock() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig::default()).unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();

    let mut out = [0.0_f32; 1920]; // 20 ms stereo render
    let mut now = 0_u64;
    // Steady start: 10 packets (0..10), 200 ms.
    for seq in 0_u16..10 {
        graph.push_packet(mock_pkt(reg, seq, now, 0.25)).unwrap();
        graph.render_into(&mut out, now).unwrap();
        now += 20_000_000;
    }
    let decoded_before = graph.statistics().decoded_packets;
    assert!(decoded_before > 0);

    // Simulate a 140 ms latency step / PTT pause (7 render ticks with no packets).
    for _ in 0..7 {
        graph.render_into(&mut out, now).unwrap();
        now += 20_000_000;
    }

    // Resume steady packets seq 10..60 (1 full second of valid audio).
    let mut accepted_after = 0_u64;
    for seq in 10_u16..60 {
        let outcome = graph.push_packet(mock_pkt(reg, seq, now, 0.25)).unwrap();
        if outcome != PacketOutcome::Late {
            accepted_after += 1;
        }
        graph.render_into(&mut out, now).unwrap();
        now += 20_000_000;
    }
    assert!(
        accepted_after >= 40,
        "ReceiveGraph stuck in Late livelock after 140 ms pause/step: accepted_after={accepted_after}/50, stats={:?}",
        graph.statistics()
    );
}

/// Bug: `ReceiveGraphConfig::validate()` permits `max_sequence_distance <= target_ms / ptime`,
/// causing an infinite `Resynchronized` loop where zero packets are ever decoded.
#[test]
fn receive_graph_rejects_or_plays_with_short_max_sequence_distance_vs_target_ms() {
    let cfg = ReceiveGraphConfig {
        jitter: JitterBufferConfig {
            target_ms: 200,
            in_band_fec: true,
        },
        max_sequence_distance: 5, // 5 * 20 ms = 100 ms < target_ms (200 ms)
        ..Default::default()
    };
    let Ok(mut graph) = ReceiveGraph::new(cfg) else {
        return; // Properly rejected at config validation.
    };
    let reg = voice_reg(1);
    if graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .is_err()
    {
        return; // Properly rejected at stream registration.
    }
    let mut out = [0.0_f32; 1920];
    let mut now = 0_u64;
    for seq in 0_u16..30 {
        graph.push_packet(mock_pkt(reg, seq, now, 0.2)).unwrap();
        graph.render_into(&mut out, now).unwrap();
        now += 20_000_000;
    }
    assert!(
        graph.statistics().decoded_packets > 0,
        "infinite Resynchronized deadlock: 30 clean packets produced 0 decoded packets, stats={:?}",
        graph.statistics()
    );
}

/// Bug: During `freeze_clock_until_ns` (500 ms after any missing packet), `ReceiveGraph`
/// sets `correction = 0.0` and slews `applied_clock_ppm` toward 0 instead of holding it,
/// disabling clock drift correction under >= 4% packet loss.
#[test]
fn receive_graph_freeze_window_holds_clock_correction_under_loss() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        clock_window_ms: 2_000,
        clock_slew_ppm_per_second: 500.0,
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();

    let mut out = [0.0_f32; 1920];
    let mut seq = 0_u16;
    let mut now = 0_u64;
    // Source clock runs -300 ppm slow (packets arrive every 20.006 ms -> device needs -300 or +300 ppm).
    // Drive 4 seconds (200 ticks) lossless so clock correction converges cleanly.
    let mut next_pkt_ns = 0_u64;
    let mut converged_ppm = 0_i32;
    for _ in 0..250 {
        while next_pkt_ns <= now {
            graph
                .push_packet(mock_pkt(reg, seq, next_pkt_ns, 0.2))
                .unwrap();
            seq = seq.wrapping_add(1);
            next_pkt_ns += 20_006_000; // +300 ppm slower arrival interval
        }
        let m = graph.render_into(&mut out, now).unwrap();
        converged_ppm = m.sources[0].clock_correction_ppm;
        now += 20_000_000;
    }
    assert!(
        converged_ppm.abs() >= 150,
        "test setup failed to converge clock correction: {converged_ppm} ppm"
    );

    // Introduce 5% packet loss (drop 1 every 20 packets = every 400 ms < 500 ms freeze window)
    // for 2 seconds. Correction MUST hold near converged_ppm, not decay to 0.
    let mut after_loss_ppm = converged_ppm;
    for _ in 0..100 {
        while next_pkt_ns <= now {
            if !seq.is_multiple_of(20) {
                graph
                    .push_packet(mock_pkt(reg, seq, next_pkt_ns, 0.2))
                    .unwrap();
            }
            seq = seq.wrapping_add(1);
            next_pkt_ns += 20_006_000;
        }
        let m = graph.render_into(&mut out, now).unwrap();
        after_loss_ppm = m.sources[0].clock_correction_ppm;
        now += 20_000_000;
    }
    assert!(
        after_loss_ppm.abs() >= converged_ppm.abs() / 2,
        "freeze_clock_until_ns slewed correction to 0 under 5% loss: converged={converged_ppm} ppm -> after_loss={after_loss_ppm} ppm"
    );
}

/// Bug: Playback startup prebuffering bursts (e.g., 3 back-to-back 20 ms `render_into` calls
/// at t=0) poison `ReceiveGraph.device_rate`, causing `+500 ppm` bogus clock correction at t=10s.
#[test]
fn receive_graph_device_rate_not_poisoned_by_startup_prebuffer_burst() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        clock_window_ms: 10_000,
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();

    let mut out = [0.0_f32; 1920];
    // 3 back-to-back 20 ms render demands at t=0..2 ms (simulating 40 ms playback prebuffer fill).
    graph.push_packet(mock_pkt(reg, 0, 0, 0.2)).unwrap();
    graph.render_into(&mut out, 0).unwrap();
    graph.render_into(&mut out, 1_000_000).unwrap();
    graph.render_into(&mut out, 2_000_000).unwrap();

    // Now run BOTH source and device at exact nominal 0 ppm (every 20 ms) for 11 seconds.
    let mut max_abs_ppm = 0_i32;
    for step in 1_u64..=550 {
        let now = step * 20_000_000;
        graph
            .push_packet(mock_pkt(reg, step as u16, now, 0.2))
            .unwrap();
        let m = graph.render_into(&mut out, now).unwrap();
        if step >= 500 {
            max_abs_ppm = max_abs_ppm.max(m.sources[0].clock_correction_ppm.abs());
        }
    }
    assert!(
        max_abs_ppm <= 25,
        "startup prebuffer burst poisoned device_rate: observed bogus {max_abs_ppm} ppm correction on exact 0 ppm clocks"
    );
}

/// Bug: A decode error on packet 1 calls `render.reset_source()`, destroying valid already-decoded
/// PCM from packet 0 sitting in `render`'s source FIFO during the same render demand.
#[test]
fn receive_graph_decode_error_preserves_already_decoded_good_audio() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        jitter: JitterBufferConfig {
            target_ms: 20,
            in_band_fec: false,
        },
        render: RenderGraphConfig {
            max_render_ms: 40,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();

    // Push valid packet 0 (constant 0.4) and corrupt packet 1 ("BAD!").
    graph.push_packet(mock_pkt(reg, 0, 0, 0.4)).unwrap();
    graph
        .push_packet(EncodedPacket {
            source: reg.key,
            epoch: reg.epoch,
            sequence: 1,
            duration: PacketDuration::Ms20,
            arrival_ns: 20_000_000,
            payload: b"BAD!".to_vec(),
        })
        .unwrap();

    // Demand 40 ms (3840 stereo samples = 1920 frames): decodes packet 0 (valid 0.4),
    // then decodes packet 1 (fails!). Packet 0's audio in the first 20 ms MUST NOT be wiped.
    let mut out = [0.0_f32; 3840];
    let _ = graph.render_into(&mut out, 40_000_000).unwrap();
    let first_20ms_max = out[..1920]
        .iter()
        .copied()
        .fold(0.0_f32, |a, b| a.max(b.abs()));
    assert!(
        first_20ms_max > 0.05,
        "decode error on packet 1 wiped packet 0's already-decoded PCM (first 20 ms max = {first_20ms_max})"
    );
}

/// Bug: `RenderGraph` accepts sub-1kHz sample rates with `max_render_ms = 1`, yielding
/// `budget = rate * 1 / 1000 == 0` so `drain_into` returns `Ok(0)` while stuck in `Draining`.
#[test]
fn render_graph_sub_1khz_with_1ms_max_render_does_not_hang_in_draining() {
    let f = fmt(500, ChannelLayout::Mono);
    let cfg = RenderGraphConfig {
        format: f,
        max_render_ms: 1,
        ..Default::default()
    };
    let Ok(mut graph) = RenderGraph::new(cfg) else {
        return; // Properly rejected at config validation.
    };
    // Register a source and push audio so drain_remaining > 0.
    let reg = SourceRegistration {
        key: SourceKey {
            source: SourceId::new(1).unwrap(),
            stream: StreamId::new(1).unwrap(),
        },
        epoch: StreamEpoch(1),
        format: f,
        kind: StreamKind::Voice,
    };
    if graph.register(reg).is_err() {
        return;
    }
    let _ = graph.push_pcm(reg.key, reg.epoch, &[0.25; 10]);
    let mut out = [0.0_f32; 10];
    let frames = graph.drain_into(&mut out).unwrap();
    assert!(
        frames > 0 || graph.state() == GraphState::Stopped,
        "RenderGraph stuck forever in {:?} with drain_into returning 0 (budget=0)",
        graph.state()
    );
}

/// Bug: Passing an empty slice `&mut []` to `ReceiveGraph::drain_into` once encoded queues are
/// empty returns `Ok(0)` and sets `state = Stopped`, discarding all remaining PCM/limiter tails.
#[test]
fn receive_graph_drain_empty_slice_does_not_discard_remaining_tail() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        jitter: JitterBufferConfig {
            target_ms: 20,
            in_band_fec: false,
        },
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();
    graph.push_packet(mock_pkt(reg, 0, 0, 0.3)).unwrap();
    graph
        .push_packet(mock_pkt(reg, 1, 20_000_000, 0.3))
        .unwrap();
    let mut out = [0.0_f32; 1920];
    graph.render_into(&mut out, 20_000_000).unwrap();
    // Consume the last encoded packet into render; render still holds limiter lookahead tail.
    graph.render_into(&mut out, 40_000_000).unwrap();

    // Empty drain call must be a no-op, NOT transition the graph to Stopped.
    let n0 = graph.drain_into(&mut [], 60_000_000).unwrap();
    assert_eq!(n0, 0);
    assert_ne!(
        graph.state(),
        GraphState::Stopped,
        "drain_into(&mut []) prematurely transitioned ReceiveGraph to Stopped, losing buffered tail"
    );
    let n1 = graph.drain_into(&mut out, 80_000_000).unwrap();
    assert!(
        n1 > 0,
        "remaining render/limiter tail was discarded after empty drain_into call"
    );
}

/// Bug: `ReceiveGraph` never expires sources that received no packets or had `recover_clock()`
/// called (because `last_arrival_ns` becomes `None`).
#[test]
fn receive_graph_expires_idle_source_after_recover_clock() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        source_expiry_ms: 500,
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();
    graph.push_packet(mock_pkt(reg, 0, 0, 0.2)).unwrap();
    graph.recover_clock().unwrap();

    let mut out = [0.0_f32; 1920];
    for step in 1_u64..=60 {
        graph.render_into(&mut out, step * 20_000_000).unwrap();
    }
    assert_eq!(
        graph.statistics().expired_sources,
        1,
        "source remained leaked forever after recover_clock() cleared last_arrival_ns"
    );
}

/// Regression: `ReceiveGraph::register` must reject epoch rollbacks (<= current epoch).
#[test]
fn receive_graph_register_rejects_epoch_rollback() {
    let mut reg = voice_reg(1);
    reg.epoch = StreamEpoch(5);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig::default()).unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();
    let older = SourceRegistration {
        epoch: StreamEpoch(3),
        ..reg
    };
    assert!(
        graph
            .register(
                older,
                Box::new(MockDecoder {
                    format: older.format,
                    duration: PacketDuration::Ms20,
                }),
            )
            .is_err(),
        "register accepted a rolled-back source epoch"
    );
}

/// Regression: When `seq` is missing and `seq+1` is corrupt, FEC failure on `seq+1` must drop
/// the corrupt neighbor payload so the next slot does not fail and reset a second time.
#[test]
fn receive_graph_corrupt_fec_neighbor_does_not_double_reset() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        jitter: JitterBufferConfig {
            target_ms: 20,
            in_band_fec: true,
        },
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();
    // Packet 0 starts stream cleanly; packet 1 is missing; packet 2 is corrupt ("BAD!").
    graph.push_packet(mock_pkt(reg, 0, 0, 0.25)).unwrap();
    graph
        .push_packet(EncodedPacket {
            source: reg.key,
            epoch: reg.epoch,
            sequence: 2,
            duration: PacketDuration::Ms20,
            arrival_ns: 40_000_000,
            payload: b"BAD!".to_vec(),
        })
        .unwrap();
    let mut out = [0.0_f32; 1920];
    graph.render_into(&mut out, 20_000_000).unwrap(); // decodes seq 0
    graph.render_into(&mut out, 40_000_000).unwrap(); // seq 1 missing -> FEC tries seq 2 -> error & drops seq 2
    graph.render_into(&mut out, 60_000_000).unwrap(); // seq 2 now missing -> PLC, NOT a second decode_error
    assert_eq!(
        graph.statistics().decode_errors,
        1,
        "corrupt FEC neighbor triggered duplicate decode error"
    );
}

/// Regression: Calling `render_into` after `begin_drain` must decrement `drain_remaining` so
/// subsequent `drain_into` calls do not over-drain extra silence.
#[test]
fn render_graph_render_into_during_drain_decrements_remaining() {
    let reg = voice_reg(1);
    let mut graph = RenderGraph::new(RenderGraphConfig::default()).unwrap();
    graph.register(reg).unwrap();
    graph.push_pcm(reg.key, reg.epoch, &[0.2; 960]).unwrap();
    graph.begin_drain().unwrap();

    let mut total_direct = 0_u64;
    let mut out = [0.0_f32; 1920];
    while graph.state() == GraphState::Draining {
        let m = graph.render_into(&mut out).unwrap();
        total_direct += m.frames;
        assert!(
            total_direct < 48_000,
            "render_into during Draining did not converge to Stopped"
        );
    }
    assert_eq!(graph.state(), GraphState::Stopped);
    assert_eq!(graph.drain_into(&mut out).unwrap(), 0);
}

/// Bug: `SampleRateEstimator::observe` accumulates `burst_deficit_ns` without decay or window
/// rollover reset, causing any healthy fast clock (+400..+500 ppm) to cross the 30 ms burst
/// threshold after ~60-75 s and repeatedly wipe its drift estimate back to `None`.
#[test]
fn sample_rate_estimator_healthy_fast_clock_never_falsely_resets() {
    let mut est = SampleRateEstimator::new(48_000, 10_000).unwrap();
    let mut pos = 0_u64;
    let mut now = 0_u64;
    // Healthy +450 ppm fast clock: 960 nominal samples (20 ms media) arrive every ~19.991 ms host.
    let host_step_ns = (20_000_000.0_f64 / 1.000_45).round() as u64;
    for step in 0..6_000_u64 {
        est.observe(pos, now);
        if step >= 600 {
            let reading = est.estimate().unwrap_or_else(|| {
                panic!("healthy +450 ppm clock falsely reset estimate to None at step {step}")
            });
            assert!(
                (reading.drift_ppm - 450.0).abs() < 25.0,
                "healthy +450 ppm clock drifted out of range at step {step}: {} ppm",
                reading.drift_ppm
            );
        }
        pos += 960;
        now += host_step_ns;
    }
}

/// Bug: `ReceiveGraph` late/backward resynchronization branch (`distance >= 0x8000`) resets the
/// decoder and jitter queue but omits `self.render.reset_source(track.registration)`, leaking
/// stale queued PCM from before the resync into subsequent render blocks.
#[test]
fn receive_graph_late_resync_resets_render_source_state() {
    let reg = voice_reg(1);
    let mut graph = ReceiveGraph::new(ReceiveGraphConfig {
        jitter: JitterBufferConfig {
            target_ms: 20,
            in_band_fec: false,
        },
        ..Default::default()
    })
    .unwrap();
    graph
        .register(
            reg,
            Box::new(MockDecoder {
                format: reg.format,
                duration: PacketDuration::Ms20,
            }),
        )
        .unwrap();

    // Decode seq 0 (20 ms of loud 0.8 PCM), then render only 10 ms so 10 ms of stale loud PCM
    // remains in RenderGraph's source FIFO while track.packets is now empty.
    graph.push_packet(mock_pkt(reg, 0, 0, 0.8)).unwrap();
    let mut half_block = [0.0_f32; 960]; // 10 ms stereo at 48 kHz
    graph.render_into(&mut half_block, 20_000_000).unwrap();
    assert!(
        half_block.iter().any(|&s| s.abs() > 0.1),
        "expected initial loud packet to render"
    );

    // Peer sequence restarts behind `next` (distance >= 0x8000) with advancing silent packets.
    assert_eq!(
        graph
            .push_packet(mock_pkt(reg, 65_500, 30_000_000, 0.0))
            .unwrap(),
        PacketOutcome::Late
    );
    assert_eq!(
        graph
            .push_packet(mock_pkt(reg, 65_501, 50_000_000, 0.0))
            .unwrap(),
        PacketOutcome::Late
    );
    assert_eq!(
        graph
            .push_packet(mock_pkt(reg, 65_502, 70_000_000, 0.0))
            .unwrap(),
        PacketOutcome::Resynchronized
    );

    // Render right after resync: beyond the shared 2 ms (96-frame = 192-sample) master-limiter
    // lookahead tail from the previous render call, stale 0.8 PCM from the source FIFO must be gone.
    let mut post_resync = [0.0_f32; 960];
    let metrics = graph.render_into(&mut post_resync, 90_000_000).unwrap();
    let leaked_peak = post_resync[256..]
        .iter()
        .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    assert!(
        leaked_peak < 1e-4,
        "late resync leaked stale pre-resync PCM from RenderGraph FIFO: peak={leaked_peak}"
    );
    assert!(
        !metrics.sources.iter().any(|s| s.key == reg.key && s.active),
        "late resync left stale active flag in RenderGraph source state"
    );
}
