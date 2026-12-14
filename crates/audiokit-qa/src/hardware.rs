//! Manual real-hardware self-check probes (Windows-first, with cross-platform capability boundaries).
//!
//! Automated CI tests never open physical audio devices. These probes are explicitly invoked
//! via `audiokit-qa hw ...` on target hardware (e.g., Windows WASAPI) to verify real soundcard
//! callback stability, xruns, underruns, actual-consumed reference delivery, acoustic/endpoint
//! loopback latency, and Windows per-process loopback capture.

use crate::baseline::SloCheck;
use crate::error::{QaError, QaResult};
#[cfg(feature = "native-cpal")]
use crate::oracle::{
    ClickDetectorConfig, analyze_signal, extract_channel, measure_envelope_latency,
    measure_waveform_latency,
};
use crate::oracle::{LatencyMeasurement, SignalQualityReport};
#[cfg(feature = "native-cpal")]
use crate::signals::{latency_probe_signal, multi_tone, write_wav_f32};
use audiokit::AudioFormat;
#[cfg(feature = "native-cpal")]
use audiokit::ChannelLayout;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Cross-platform capability probe contract for future macOS/Linux platform adapters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    /// Target OS (`std::env::consts::OS`).
    pub os: String,
    /// Target CPU architecture (`std::env::consts::ARCH`).
    pub arch: String,
    /// Whether CPAL native device enumeration/capture/playback is compiled in.
    pub native_cpal: bool,
    /// Whether output-endpoint loopback via CPAL is supported on this OS (Windows WASAPI).
    pub endpoint_loopback: bool,
    /// Whether per-process / process-tree loopback capture is compiled & supported on this OS.
    pub process_loopback: bool,
}

/// Reports the audio hardware probe capabilities compiled for the current platform.
pub fn platform_capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        native_cpal: cfg!(feature = "native-cpal"),
        endpoint_loopback: cfg!(all(windows, feature = "native-cpal")),
        process_loopback: cfg!(all(
            windows,
            any(
                feature = "native-cpal",
                feature = "windows-process-loopback"
            )
        )),
    }
}

/// Serializable device entry returned by [`list_hardware_devices`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareDeviceEntry {
    /// Stable platform device ID accepted by `--input` / `--output`.
    pub id: String,
    /// Human-readable device display name.
    pub name: String,
    /// Supports capture.
    pub input: bool,
    /// Supports playback.
    pub output: bool,
    /// Currently selected OS default input device.
    pub default_input: bool,
    /// Currently selected OS default output device.
    pub default_output: bool,
}

/// Output of `audiokit-qa hw devices`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareDevicesReport {
    /// Compiled platform capabilities.
    pub capabilities: PlatformCapabilities,
    /// Enumerated OS audio endpoints.
    pub devices: Vec<HardwareDeviceEntry>,
}

/// Enumerates physical OS audio input/output endpoints using `audiokit-platform`.
pub fn list_hardware_devices() -> QaResult<HardwareDevicesReport> {
    #[cfg(feature = "native-cpal")]
    {
        let capabilities = platform_capabilities();
        let raw = audiokit_platform::cpal::list_devices()?;
        let devices = raw
            .into_iter()
            .map(|d| HardwareDeviceEntry {
                id: d.id,
                name: d.name,
                input: d.input,
                output: d.output,
                default_input: d.default_input,
                default_output: d.default_output,
            })
            .collect();
        Ok(HardwareDevicesReport {
            capabilities,
            devices,
        })
    }
    #[cfg(not(feature = "native-cpal"))]
    {
        Err(QaError::Unsupported(
            "audiokit-qa was built without the `native-cpal` feature".into(),
        ))
    }
}

/// Configuration for `audiokit-qa hw loopback`.
#[derive(Debug, Clone)]
pub struct HardwareLoopbackConfig {
    /// Optional explicit capture device ID (`None` = OS default input, or output when `endpoint_loopback`).
    pub input_device_id: Option<String>,
    /// Optional explicit playback device ID (`None` = OS default output).
    pub output_device_id: Option<String>,
    /// Capture directly from the Windows WASAPI output endpoint instead of a microphone.
    pub endpoint_loopback: bool,
    /// Probe capture/playback duration in seconds (`2..=30`).
    pub duration_secs: u64,
    /// Optional directory to save `probe_out.wav`, `captured_in.wav`, `reference_actual.wav`, and JSON.
    pub out_dir: Option<PathBuf>,
}

impl Default for HardwareLoopbackConfig {
    fn default() -> Self {
        Self {
            input_device_id: None,
            output_device_id: None,
            endpoint_loopback: false,
            duration_secs: 4,
            out_dir: None,
        }
    }
}

/// Result of a real-hardware duplex/endpoint loopback self-check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareLoopbackReport {
    /// Whether all hardware health checks passed.
    pub passed: bool,
    /// Mode used (`"windows_endpoint_loopback"` or `"duplex_mic_speaker"`).
    pub mode: String,
    /// Negotiated native playback format.
    pub playback_format: AudioFormat,
    /// Negotiated native capture format.
    pub capture_format: AudioFormat,
    /// Capture port callback telemetry snapshot.
    pub capture_port: serde_json::Value,
    /// Playback port callback telemetry snapshot.
    pub playback_port: serde_json::Value,
    /// Actual-consumed playback reference frames received from the playback callback.
    pub reference_frames_received: u64,
    /// Measured acoustic/endpoint loopback latency between playback probe and capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loopback_latency: Option<LatencyMeasurement>,
    /// Signal quality report on the captured hardware audio.
    pub captured_signal: SignalQualityReport,
    /// Explicit hardware health checks.
    pub checks: Vec<SloCheck>,
}

/// Runs a live hardware playback + capture loopback self-check on physical OS audio endpoints.
pub fn run_hardware_loopback(config: &HardwareLoopbackConfig) -> QaResult<HardwareLoopbackReport> {
    if !(2..=30).contains(&config.duration_secs) {
        return Err(QaError::InvalidInput(
            "duration_secs must be in 2..=30".into(),
        ));
    }
    #[cfg(not(feature = "native-cpal"))]
    {
        let _ = config;
        Err(QaError::Unsupported(
            "audiokit-qa was built without the `native-cpal` feature".into(),
        ))
    }
    #[cfg(feature = "native-cpal")]
    {
        use audiokit::ClockDomain;
        use audiokit::backend::{CapturePort, PlaybackPort};
        use audiokit_platform::cpal::{CpalCapture, CpalPlayback, DeviceDirection};
        use std::time::{Duration, Instant};

        let (cap_dir, cap_id, mode) = if config.endpoint_loopback {
            (
                DeviceDirection::Output,
                config.output_device_id.as_deref(),
                "windows_endpoint_loopback".to_owned(),
            )
        } else {
            (
                DeviceDirection::Input,
                config.input_device_id.as_deref(),
                "duplex_mic_speaker".to_owned(),
            )
        };
        let preferred_play = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
        let preferred_cap = AudioFormat::new(
            preferred_play.sample_rate_hz(),
            if config.endpoint_loopback {
                ChannelLayout::Stereo
            } else {
                ChannelLayout::Mono
            },
        )?;
        // Open capture FIRST (USB microphones on Windows can take ~500 ms to activate) so playback
        // startup silence cannot overflow the playback reference ring before the pull loop starts.
        let mut capture =
            CpalCapture::open(cap_id, cap_dir, preferred_cap, 250, ClockDomain::new(1)?)?;
        let cap_fmt = capture.native_format();

        let mut playback =
            CpalPlayback::open(config.output_device_id.as_deref(), preferred_play, 250, 30)?;
        let play_fmt = playback.format();
        let mut ref_reader = playback.take_reference();

        let play_sr = play_fmt.sample_rate_hz();
        let play_ch = usize::from(play_fmt.channels());
        let cap_ch = usize::from(cap_fmt.channels());
        let active_play_frames = play_sr as usize * config.duration_secs as usize;
        // Append 200 ms of explicit trailing silence (160 ms played + 40 ms safety cushion) so
        // acoustic/endpoint propagation finishes cleanly and we stop playback while the ring still
        // holds silence headroom, preventing a partial-callback underrun on the final WASAPI tick.
        let tail_silence_frames = (play_sr as usize * 200) / 1000;
        let stop_cushion_frames = (play_sr as usize / 25).max(1);
        let total_play_frames = active_play_frames + tail_silence_frames;

        // First 1.2s is a latency chirp probe; remaining active duration is a smooth multi-tone.
        let probe_frames = (play_sr as usize * 12 / 10).min(active_play_frames);
        let mut stimulus = latency_probe_signal(play_sr, play_ch, probe_frames, false);
        if active_play_frames > probe_frames {
            let tail = multi_tone(
                play_sr,
                play_ch,
                active_play_frames - probe_frames,
                &[(440.0, 0.20), (1_320.0, 0.14)],
            );
            stimulus.extend_from_slice(&tail);
        }
        stimulus.extend(std::iter::repeat_n(0.0_f32, tail_silence_frames * play_ch));

        // Drain any pre-loop startup silence frames queued while the second device opened.
        while capture.read_device_frame().is_some() {}
        if let Some(ref mut reader) = ref_reader {
            while reader.pop().is_some() {}
        }

        let mut captured_pcm = Vec::with_capacity(
            cap_fmt.sample_rate_hz() as usize * (config.duration_secs as usize + 1) * cap_ch,
        );
        let mut ref_pcm = Vec::with_capacity(total_play_frames * play_ch);
        let mut ref_frames_received = 0_u64;
        let mut write_cursor_frames = 0_usize;
        let deadline =
            Instant::now() + Duration::from_secs(config.duration_secs) + Duration::from_millis(800);

        while Instant::now() < deadline {
            // Keep playback ring topped up with 20 ms chunks without blocking.
            while write_cursor_frames < total_play_frames
                && playback.queued_frames() < (play_sr as usize / 20)
            {
                let remaining = total_play_frames - write_cursor_frames;
                let chunk_frames = remaining.min((play_sr as usize / 50).max(1));
                let slice = &stimulus
                    [write_cursor_frames * play_ch..(write_cursor_frames + chunk_frames) * play_ch];
                let accepted = playback.write(slice)?.get() as usize;
                write_cursor_frames += accepted;
                if accepted == 0 {
                    break;
                }
            }
            // Drain captured native frames.
            while let Some(frame) = capture.read_device_frame() {
                captured_pcm.extend_from_slice(&frame.samples[..cap_ch]);
            }
            // Drain actual-consumed playback reference frames.
            if let Some(ref mut reader) = ref_reader {
                while let Some(frame) = reader.pop() {
                    ref_pcm.extend_from_slice(&frame.samples[..play_ch]);
                    ref_frames_received += 1;
                }
            }
            if write_cursor_frames >= total_play_frames
                && playback.queued_frames() <= stop_cushion_frames
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        // Stop playback first while the trailing silence cushion is still queued so the final
        // OS callback cannot starve past zero, then stop capture and snapshot telemetry.
        playback.stop()?;
        capture.stop()?;
        let cap_snap = capture.telemetry().snapshot();
        let play_snap = playback.telemetry().snapshot();

        let captured_signal = analyze_signal(
            &captured_pcm,
            cap_fmt.sample_rate_hz(),
            cap_ch,
            ClickDetectorConfig::default(),
            false,
        );

        let loopback_latency = if play_fmt.sample_rate_hz() == cap_fmt.sample_rate_hz() {
            let ref_ch0 = extract_channel(&stimulus, play_ch, 0);
            let cap_ch0 = extract_channel(&captured_pcm, cap_ch, 0);
            let max_lag = (play_sr as usize * 400) / 1000;
            let wf = measure_waveform_latency(&ref_ch0, &cap_ch0, play_sr, max_lag);
            if wf.as_ref().is_some_and(|m| m.confidence >= 0.60) {
                wf
            } else {
                measure_envelope_latency(&ref_ch0, &cap_ch0, play_sr, 400.0)
            }
        } else {
            None
        };

        let checks = vec![
            SloCheck {
                id: "capture_no_errors_or_drops".into(),
                passed: cap_snap.error_code == 0 && cap_snap.dropped_frames == 0,
                actual: format!(
                    "err={} drops={} xruns={}",
                    cap_snap.error_code, cap_snap.dropped_frames, cap_snap.xruns
                ),
                target: "err=0 drops=0".into(),
            },
            SloCheck {
                id: "playback_no_errors_or_underruns".into(),
                passed: play_snap.error_code == 0 && play_snap.underrun_frames == 0,
                actual: format!(
                    "err={} underruns={} xruns={}",
                    play_snap.error_code, play_snap.underrun_frames, play_snap.xruns
                ),
                target: "err=0 underruns=0".into(),
            },
            SloCheck {
                id: "actual_reference_received".into(),
                passed: ref_frames_received > 0,
                actual: format!("{ref_frames_received} frames"),
                target: "> 0 frames".into(),
            },
            SloCheck {
                id: "captured_nonempty_finite".into(),
                passed: captured_signal.frames > 0 && captured_signal.peaks.non_finite_samples == 0,
                actual: format!(
                    "frames={} non_finite={} peak={:.1}dBFS",
                    captured_signal.frames,
                    captured_signal.peaks.non_finite_samples,
                    captured_signal.peaks.sample_peak_dbfs
                ),
                target: "frames>0 non_finite=0".into(),
            },
        ];
        let passed = checks.iter().all(|c| c.passed);

        let report = HardwareLoopbackReport {
            passed,
            mode,
            playback_format: play_fmt,
            capture_format: cap_fmt,
            capture_port: serde_json::to_value(cap_snap)?,
            playback_port: serde_json::to_value(play_snap)?,
            reference_frames_received: ref_frames_received,
            loopback_latency,
            captured_signal,
            checks,
        };

        if let Some(dir) = &config.out_dir {
            std::fs::create_dir_all(dir)?;
            write_wav_f32(&dir.join("probe_out.wav"), play_fmt, &stimulus)?;
            write_wav_f32(&dir.join("captured_in.wav"), cap_fmt, &captured_pcm)?;
            if !ref_pcm.is_empty() {
                write_wav_f32(&dir.join("reference_actual.wav"), play_fmt, &ref_pcm)?;
            }
            std::fs::write(
                dir.join("hardware_loopback.json"),
                serde_json::to_vec_pretty(&report)?,
            )?;
        }

        Ok(report)
    }
}

/// Configuration for `audiokit-qa hw process-loopback` (Windows WASAPI process tree capture).
#[derive(Debug, Clone)]
pub struct ProcessLoopbackConfig {
    /// Target non-self Windows process ID to capture audio from.
    pub process_id: u32,
    /// `true` captures target PID and its child process tree; `false` captures all OTHER processes.
    pub include_tree: bool,
    /// Capture duration in seconds (`2..=30`).
    pub duration_secs: u64,
    /// Optional directory to export `process_raw.wav`, `process_roundtrip.wav`, and JSON report.
    pub out_dir: Option<PathBuf>,
}

/// Result of a live Windows WASAPI process-tree loopback probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessLoopbackReport {
    /// Whether all capture and signal integrity checks passed.
    pub passed: bool,
    /// Target process ID.
    pub process_id: u32,
    /// Whether child process tree inclusion was active.
    pub include_tree: bool,
    /// Native captured format.
    pub format: AudioFormat,
    /// Port telemetry snapshot (`callbacks`, `device_frames`, `dropped_frames`, `error_code`).
    pub port: serde_json::Value,
    /// Count of frames flagged `silent` by WASAPI.
    pub silent_frames: u64,
    /// Count of frames flagged `discontinuity` by WASAPI.
    pub discontinuity_frames: u64,
    /// Count of frames flagged `timestamp_error` by WASAPI.
    pub timestamp_error_frames: u64,
    /// Signal quality metrics on raw WASAPI captured PCM.
    pub raw_signal: SignalQualityReport,
    /// Signal quality metrics after routing captured PCM through Desktop Opus + ReceiveGraph.
    pub roundtrip_signal: SignalQualityReport,
    /// Explicit health checks.
    pub checks: Vec<SloCheck>,
}

/// Captures live audio from a Windows process tree via `WasapiProcessCapture`, pushes it
/// through the production Desktop `CaptureGraph` + `ReceiveGraph`, and evaluates signal quality.
pub fn run_process_loopback_probe(
    config: &ProcessLoopbackConfig,
) -> QaResult<ProcessLoopbackReport> {
    if !(2..=30).contains(&config.duration_secs) {
        return Err(QaError::InvalidInput(
            "duration_secs must be in 2..=30".into(),
        ));
    }

    #[cfg(not(all(
        windows,
        any(feature = "native-cpal", feature = "windows-process-loopback")
    )))]
    {
        let _ = config;
        Err(QaError::Unsupported(
            "WASAPI process loopback is only supported on Windows 10 build 20348+ with feature `windows-process-loopback` (macOS/Linux platform adapters will hook into this interface later)".into(),
        ))
    }

    #[cfg(all(
        windows,
        any(feature = "native-cpal", feature = "windows-process-loopback")
    ))]
    {
        use audiokit::graph::capture::{CaptureGraph, CaptureGraphConfig};
        use audiokit::graph::receive::{EncodedPacket, ReceiveGraph, ReceiveGraphConfig};
        use audiokit::graph::render::SourceRegistration;
        use audiokit::resample::ResamplerConfig;
        use audiokit::{PacketDuration, SourceId, SourceKey, StreamEpoch, StreamId, StreamKind};
        use audiokit_codec_opus::{OpusConfig, OpusDecoder, OpusEncoder, OpusProfile};
        use audiokit_platform::wasapi_process::WasapiProcessCapture;
        use std::time::{Duration, Instant};

        let stereo_48k = AudioFormat::new(48_000, ChannelLayout::Stereo)?;
        let ptime = PacketDuration::Ms20;
        let mut proc_cap =
            WasapiProcessCapture::open(config.process_id, config.include_tree, stereo_48k, 120)?;

        let encoder = OpusEncoder::new(
            stereo_48k,
            ptime,
            OpusProfile::Desktop,
            OpusConfig::default(),
            1400,
        )?;
        let mut capture_graph = CaptureGraph::new(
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
        let key = SourceKey {
            source: SourceId::new(1)?,
            stream: StreamId::new(2)?,
        };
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

        let mut raw_pcm = Vec::with_capacity(48_000 * config.duration_secs as usize * 2);
        let mut roundtrip_pcm = Vec::with_capacity(48_000 * config.duration_secs as usize * 2);
        let mut block = Vec::with_capacity(480 * 2);
        let mut render_buf = vec![0.0_f32; 480 * 2];
        let mut silent_frames = 0_u64;
        let mut discontinuity_frames = 0_u64;
        let mut timestamp_error_frames = 0_u64;
        let mut seq = 0_u16;
        let mut now_ns = 0_u64;
        let mut captured_frames = 0_u64;
        let mut rendered_frames = 0_u64;
        let deadline = Instant::now() + Duration::from_secs(config.duration_secs);

        while Instant::now() < deadline {
            block.clear();
            while block.len() < 480 * 2 {
                let Some(frame) = proc_cap.read_device_frame() else {
                    break;
                };
                if frame.flags.silent {
                    silent_frames += 1;
                }
                if frame.flags.discontinuity {
                    discontinuity_frames += 1;
                }
                if frame.flags.timestamp_error {
                    timestamp_error_frames += 1;
                }
                block.extend_from_slice(&frame.samples[..2]);
                raw_pcm.extend_from_slice(&frame.samples[..2]);
            }
            if !block.is_empty() {
                captured_frames += (block.len() / 2) as u64;
                for pkt in capture_graph.push_native(&block)? {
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
                while captured_frames.saturating_sub(rendered_frames) >= 480 {
                    let _ = receive.render_into(&mut render_buf, now_ns)?;
                    roundtrip_pcm.extend_from_slice(&render_buf);
                    rendered_frames += 480;
                    now_ns += 10_000_000;
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        let failure = proc_cap.take_failure();
        let port_snap = proc_cap.telemetry().snapshot();
        proc_cap.stop()?;

        // Apply a short 5 ms fade-out tail from the final captured sample so stopping mid-waveform
        // at the probe deadline does not synthesize a hard cutoff step before `capture_graph.finish()`.
        if raw_pcm.len() >= 2 {
            let fade_frames = 240_usize;
            let mut fade_tail = vec![0.0_f32; fade_frames * 2];
            let last_l = raw_pcm[raw_pcm.len() - 2];
            let last_r = raw_pcm[raw_pcm.len() - 1];
            for (i, frame) in fade_tail.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let t = (i + 1) as f32 / fade_frames as f32;
                let w = 0.5 * (1.0 + (std::f32::consts::PI * t).cos());
                frame[0] = last_l * w;
                frame[1] = last_r * w;
            }
            for pkt in capture_graph.push_native(&fade_tail)? {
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
        }

        for pkt in capture_graph.finish()? {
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
            roundtrip_pcm.extend_from_slice(&render_buf[..n * 2]);
            now_ns += 10_000_000;
        }

        let raw_signal = analyze_signal(&raw_pcm, 48_000, 2, ClickDetectorConfig::default(), false);
        let roundtrip_signal = analyze_signal(
            &roundtrip_pcm,
            48_000,
            2,
            ClickDetectorConfig::default(),
            false,
        );

        let checks = vec![
            SloCheck {
                id: "wasapi_no_worker_failure".into(),
                passed: failure.is_none() && port_snap.error_code == 0,
                actual: failure
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| format!("error_code={}", port_snap.error_code)),
                target: "no error".into(),
            },
            SloCheck {
                id: "wasapi_no_dropped_frames".into(),
                passed: port_snap.dropped_frames == 0,
                actual: format!("dropped={}", port_snap.dropped_frames),
                target: "0".into(),
            },
            SloCheck {
                id: "roundtrip_true_peak_ceiling".into(),
                passed: roundtrip_signal.peaks.true_peak_dbtp <= -0.80,
                actual: format!("{:.2} dBTP", roundtrip_signal.peaks.true_peak_dbtp),
                target: "<= -0.80 dBTP".into(),
            },
            SloCheck {
                id: "captured_frames_nonempty".into(),
                passed: raw_signal.frames > 0 && roundtrip_signal.peaks.non_finite_samples == 0,
                actual: format!(
                    "raw_frames={} silent_frames={}",
                    raw_signal.frames, silent_frames
                ),
                target: "raw_frames>0".into(),
            },
        ];
        let passed = checks.iter().all(|c| c.passed);

        let report = ProcessLoopbackReport {
            passed,
            process_id: config.process_id,
            include_tree: config.include_tree,
            format: stereo_48k,
            port: serde_json::to_value(port_snap)?,
            silent_frames,
            discontinuity_frames,
            timestamp_error_frames,
            raw_signal,
            roundtrip_signal,
            checks,
        };

        if let Some(dir) = &config.out_dir {
            std::fs::create_dir_all(dir)?;
            write_wav_f32(&dir.join("process_raw.wav"), stereo_48k, &raw_pcm)?;
            write_wav_f32(
                &dir.join("process_roundtrip.wav"),
                stereo_48k,
                &roundtrip_pcm,
            )?;
            std::fs::write(
                dir.join("process_loopback.json"),
                serde_json::to_vec_pretty(&report)?,
            )?;
        }

        Ok(report)
    }
}
