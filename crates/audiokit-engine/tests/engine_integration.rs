//! Headless full-duplex integration tests for `audiokit-engine` and `VirtualAudioHost`.

use audiokit::{
    AudioFormat, ChannelLayout, PacketDuration, SourceId, SourceKey, StreamEpoch, StreamId,
    StreamKind,
};
use audiokit_engine::cue::cue_from_vec;
use audiokit_engine::{
    AudioEngine, AudioHost, EngineAudioSettings, EngineCommand, InboundPacket, InputMode,
    NativeAudioHost, VirtualAudioHost, VoiceDspSettings, VoiceSessionCore,
};
use audiokit_platform::ports::CaptureFlags;
use audiokit_processing_sonora::NoiseSuppressionMode;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn mono_48k() -> AudioFormat {
    AudioFormat::new(48_000, ChannelLayout::Mono).unwrap()
}

fn stereo_48k() -> AudioFormat {
    AudioFormat::new(48_000, ChannelLayout::Stereo).unwrap()
}

fn remote_key(user_id: u64, stream_id: u16) -> SourceKey {
    SourceKey {
        source: SourceId::new(user_id).unwrap(),
        stream: StreamId::new(stream_id).unwrap(),
    }
}

fn sine(sample_rate: u32, channels: usize, frames: usize, freq_hz: f64, amp: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let s = (std::f64::consts::TAU * freq_hz * i as f64 / f64::from(sample_rate)).sin() as f32
            * amp;
        for _ in 0..channels {
            out.push(s);
        }
    }
    out
}

#[test]
fn voice_session_ptt_mute_gating_suppresses_idle_packets_and_tracks_speaking_telemetry() {
    let settings = EngineAudioSettings {
        input_mode: InputMode::PushToTalk { active: true },
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
        },
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings).unwrap();
    let voice_block = sine(48_000, 1, 480, 440.0, 0.35);

    // 1. PTT active: should emit outbound packets and mark local_speaking = true.
    let mut active_packets = Vec::new();
    for _ in 0..20 {
        session
            .process_mic_capture(&voice_block, |pkt| active_packets.push(pkt))
            .unwrap();
    }
    assert!(
        active_packets.len() >= 8,
        "expected outbound packets while PTT active, got {}",
        active_packets.len()
    );
    assert!(session.telemetry().local_speaking);
    assert!(session.telemetry().local_input_dbfs.unwrap_or(-120.0) > -20.0);

    // 2. Live congestion bitrate update without resetting Opus state (64..=128 kbps).
    session.set_voice_bitrate_bps(64_000).unwrap();
    assert!(session.set_voice_bitrate_bps(16_000).is_err());

    // 3. Release PTT: smooth fade-out emits at most 1-2 tail packets, then suppresses completely.
    session.set_ptt_active(false);
    let mut release_packets = 0_usize;
    for block in 0..30 {
        session
            .process_mic_capture(&voice_block, |_| {
                if block >= 4 {
                    release_packets += 1;
                }
            })
            .unwrap();
    }
    assert!(!session.telemetry().local_speaking);
    assert_eq!(
        release_packets, 0,
        "muted/released PTT must suppress idle packets after fade-out"
    );

    // 4. Loop those active packets back into ReceiveGraph and verify remote speaking telemetry.
    let peer = remote_key(42, 1);
    let mut now_ns = 0_u64;
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut saw_remote_active = false;
    let mut max_out = 0.0_f32;
    for pkt in active_packets {
        session
            .push_remote_packet(&InboundPacket {
                source: peer,
                epoch: StreamEpoch(1),
                kind: StreamKind::Voice,
                sequence: pkt.sequence,
                duration: pkt.duration,
                arrival_ns: now_ns,
                payload: pkt.payload,
            })
            .unwrap();
        for _ in 0..2 {
            session.render_block(&mut render_buf, now_ns).unwrap();
            max_out = render_buf.iter().fold(max_out, |acc, &s| acc.max(s.abs()));
            if session.telemetry().active_remote_sources.contains(&peer) {
                saw_remote_active = true;
            }
            now_ns += 10_000_000;
        }
    }
    assert!(
        saw_remote_active,
        "remote peer should be detected as active"
    );
    assert!(max_out > 0.05 && max_out <= 0.90);
}

#[test]
fn deafen_mutes_remote_audio_while_ui_sound_cues_continue_playing_without_clipping() {
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
        },
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings.clone()).unwrap();
    let peer = remote_key(7, 1);
    let tone = sine(48_000, 1, 480, 500.0, 0.4);

    // Warm up receive stream with 300 ms of remote voice.
    let mut render_buf = vec![0.0_f32; 480 * 2];
    let mut now_ns = 0_u64;
    for _ in 0..30 {
        let mut produced = Vec::new();
        session
            .process_mic_capture(&tone, |p| produced.push(p))
            .unwrap();
        for pkt in produced {
            session
                .push_remote_packet(&InboundPacket {
                    source: peer,
                    epoch: StreamEpoch(1),
                    kind: StreamKind::Voice,
                    sequence: pkt.sequence,
                    duration: pkt.duration,
                    arrival_ns: now_ns,
                    payload: pkt.payload,
                })
                .unwrap();
        }
        session.render_block(&mut render_buf, now_ns).unwrap();
        now_ns += 10_000_000;
    }

    // Deafen speaker: remote audio must smoothly fade to exact silence within 80 ms.
    let mut deaf_settings = settings;
    deaf_settings.speaker_deafened = true;
    session.update_settings(deaf_settings).unwrap();
    for _ in 0..12 {
        let mut produced = Vec::new();
        session
            .process_mic_capture(&tone, |p| produced.push(p))
            .unwrap();
        for pkt in produced {
            session
                .push_remote_packet(&InboundPacket {
                    source: peer,
                    epoch: StreamEpoch(1),
                    kind: StreamKind::Voice,
                    sequence: pkt.sequence,
                    duration: pkt.duration,
                    arrival_ns: now_ns,
                    payload: pkt.payload,
                })
                .unwrap();
        }
        session.render_block(&mut render_buf, now_ns).unwrap();
        now_ns += 10_000_000;
    }
    let deaf_peak = render_buf.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    assert!(
        deaf_peak < 1e-4,
        "remote audio leaked while speaker_deafened=true: peak={deaf_peak}"
    );

    // Trigger a 44.1 kHz stereo UI sound cue while deafened (just like DesktopNative's WAV assets).
    let cue = cue_from_vec(44_100, 2, sine(44_100, 2, 4_410, 880.0, 0.5));
    session.play_cue(&cue, 1.0).unwrap();
    let mut cue_peak = 0.0_f32;
    for _ in 0..15 {
        session.render_block(&mut render_buf, now_ns).unwrap();
        cue_peak = render_buf.iter().fold(cue_peak, |acc, &s| acc.max(s.abs()));
        now_ns += 10_000_000;
    }
    assert!(
        cue_peak > 0.15 && cue_peak <= 0.90,
        "UI sound cue should remain audible & limiter-protected while deafened (peak={cue_peak})"
    );
}

#[test]
fn desktop_capture_encodes_44k_stereo_and_roundtrips_cleanly() {
    let mut session =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), EngineAudioSettings::default()).unwrap();
    let fmt_44k = AudioFormat::new(44_100, ChannelLayout::Stereo).unwrap();
    session.start_desktop_capture(fmt_44k).unwrap();
    assert!(session.is_desktop_capture_active());

    let block = sine(44_100, 2, 441, 660.0, 0.35);
    let mut packets = Vec::new();
    for _ in 0..25 {
        session
            .process_desktop_capture(&block, |p| packets.push(p))
            .unwrap();
    }
    packets.extend(session.stop_desktop_capture().unwrap());
    assert!(!session.is_desktop_capture_active());
    assert!(packets.len() >= 10);
    assert!(packets.iter().all(|p| p.kind == StreamKind::Desktop));
    assert!(packets.iter().all(|p| p.duration == PacketDuration::Ms20));
}

#[test]
fn live_audio_engine_runs_full_duplex_loop_over_virtual_host() {
    let host = Arc::new(VirtualAudioHost::new());
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        ..EngineAudioSettings::default()
    };
    let mut engine = AudioEngine::start_with_host(host.clone(), settings).unwrap();
    assert_eq!(engine.list_devices().unwrap().len(), 2);
    assert!(engine.desktop_capabilities().process_loopback);

    let mut mic_in = host.take_mic_ingress().expect("virtual mic opened");
    let mut spk_out = host.take_playback_egress().expect("virtual speaker opened");
    let outbound_rx = engine
        .take_outbound_receiver()
        .expect("outbound receiver available once");

    let peer = remote_key(101, 1);
    let cue = cue_from_vec(48_000, 2, sine(48_000, 2, 2_400, 1_000.0, 0.3));
    assert!(engine.send_command(EngineCommand::PlayCue { cue, gain: 0.8 }));

    let tone = sine(48_000, 1, 480, 440.0, 0.35);
    let mut received_outbound = 0_usize;
    let mut rendered_nonzero_frames = 0_usize;
    let deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < deadline && (received_outbound < 4 || rendered_nonzero_frames < 100) {
        // Simulate 10 ms microphone callback.
        mic_in.begin_callback();
        for &s in &tone {
            mic_in.push(&[s], None, CaptureFlags::default());
        }
        // Forward any produced outbound packets back as inbound remote packets.
        while let Ok(pkt) = outbound_rx.try_recv() {
            received_outbound += 1;
            let _ = engine.push_inbound_packet(InboundPacket {
                source: peer,
                epoch: StreamEpoch(1),
                kind: pkt.kind,
                sequence: pkt.sequence,
                duration: pkt.duration,
                arrival_ns: 0,
                payload: pkt.payload,
            });
        }
        // Simulate 10 ms playback callback + AEC reference publication.
        spk_out.begin_callback();
        for _ in 0..480 {
            let frame = spk_out.next_frame(None);
            if frame.samples[0].abs() > 0.01 || frame.samples[1].abs() > 0.01 {
                rendered_nonzero_frames += 1;
            }
            spk_out.publish_reference(frame);
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        received_outbound >= 4,
        "expected >= 4 outbound voice packets from live engine, got {received_outbound}"
    );
    assert!(
        rendered_nonzero_frames >= 100,
        "expected audible rendered playback frames from live engine, got {rendered_nonzero_frames}"
    );
    let telem = engine.telemetry();
    assert!(
        telem.last_error.is_none(),
        "unexpected engine error: {:?}",
        telem.last_error
    );
    engine.stop();
}

#[test]
fn native_audio_host_reports_platform_desktop_capabilities_cleanly() {
    let host = NativeAudioHost;
    let caps = host.desktop_capabilities();
    assert!(!caps.platform_note.is_empty());
    #[cfg(not(windows))]
    {
        assert!(!caps.process_loopback);
        let err = host
            .open_desktop_capture(
                audiokit_engine::DesktopCaptureTarget::ProcessTree {
                    process_id: 1234,
                    include_tree: true,
                },
                stereo_48k(),
                80,
                audiokit::ClockDomain::new(2).unwrap(),
            )
            .err()
            .expect("non-Windows process loopback should return UnsupportedPlatform");
        assert!(matches!(
            err,
            audiokit_engine::AudioHostError::UnsupportedPlatform(_)
        ));
    }
}

#[test]
fn desktop_capture_smoothly_fades_in_after_initial_virtual_loopback_silence() {
    let mut session =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), EngineAudioSettings::default()).unwrap();
    session.start_desktop_capture(stereo_48k()).unwrap();

    // Simulate 40 ms of Windows 11 VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK ±1 LSB startup silence,
    // followed by an abrupt mid-waveform step to +0.5 amplitude.
    let quiet = vec![1.0_f32 / 32_768.0; 480 * 2];
    for _ in 0..4 {
        session.process_desktop_capture(&quiet, |_| {}).unwrap();
    }
    let step_block = vec![0.5_f32; 480 * 2];
    let mut packets = Vec::new();
    for _ in 0..6 {
        session
            .process_desktop_capture(&step_block, |p| packets.push(p))
            .unwrap();
    }
    assert!(packets.len() >= 2);
    // Decode the first packet containing the onset and verify the step was ramped smoothly
    // rather than jumping straight from 0.0 to 0.5 in one sample.
    let mut decoder =
        audiokit_codec_opus::OpusDecoder::new(stereo_48k(), PacketDuration::Ms20).unwrap();
    let mut decoded = vec![0.0_f32; 960 * 2];
    let mut pcm = Vec::new();
    for pkt in &packets {
        use audiokit::backend::{AudioDecoder, DecodeRequest};
        decoder
            .decode_into(DecodeRequest::Packet(&pkt.payload), &mut decoded)
            .unwrap();
        pcm.extend_from_slice(&decoded);
    }
    let mut max_step = 0.0_f32;
    for pair in pcm.as_chunks::<2>().0.windows(2) {
        max_step = max_step.max((pair[1][0] - pair[0][0]).abs());
    }
    assert!(
        max_step < 0.08,
        "desktop loopback attach step was not faded in smoothly: max_step={max_step}"
    );
}

/// Bug 5: `AudioEngine` worker renders in a tight loop until the entire 80 ms (4096-frame)
/// playback ring is completely stuffed, adding ~65 ms extra playback latency and desynchronizing
/// AEC delay (`PLAYBACK_PREBUFFER_MS = 20 ms` vs actual ~85 ms ring depth).
#[test]
fn live_engine_paces_playback_ring_without_stuffing_full_capacity() {
    let host = Arc::new(VirtualAudioHost::new());
    let mut engine = AudioEngine::start_with_host(host.clone(), EngineAudioSettings::default())
        .expect("start virtual engine");
    let _mic_in = host.take_mic_ingress().expect("virtual mic opened");
    let _spk_out = host.take_playback_egress().expect("virtual speaker opened");

    // Let the worker prefill and publish at least one telemetry snapshot without draining playback.
    std::thread::sleep(Duration::from_millis(80));
    let playback_snap = engine
        .telemetry()
        .playback_port
        .expect("playback telemetry published");
    engine.stop();

    // Target watermark is prebuffer (20 ms = 960 frames) + 10 ms render block = 1440 frames (30 ms).
    // Stuffing the full 85.3 ms ring (4096 frames) adds ~65 ms unnecessary latency.
    assert!(
        playback_snap.queue_high_water_frames >= 960,
        "worker did not prefill playback prebuffer: queue_high_water_frames={}",
        playback_snap.queue_high_water_frames
    );
    assert!(
        playback_snap.queue_high_water_frames <= 1_920,
        "worker stuffed playback ring beyond paced watermark: queue_high_water_frames={} (expected <= 1920 frames / 40 ms)",
        playback_snap.queue_high_water_frames
    );
}

/// Bug 6a: `VoiceSessionCore` runs mic VAD BEFORE Sonora APM (so DC/low-frequency rumble and
/// speaker echo falsely trigger `local_speaking`), and when muted still feeds silence into Opus
/// encoding before discarding the encoded packets.
#[test]
fn mic_vad_runs_after_sonora_hpf_and_mute_skips_opus_encoding() {
    // Part 1: 15 Hz rumble at 0.25 amplitude (-15 dBFS raw) is stripped by Sonora HPF;
    // post-APM VAD at -35 dBFS must NOT trigger `local_speaking` or emit voice packets.
    let vad_settings = EngineAudioSettings {
        input_mode: InputMode::VoiceActivity {
            enter_dbfs: -35.0,
            exit_dbfs: -40.0,
            hangover_ms: 100.0,
        },
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: true,
            agc_enabled: false,
            adaptive_gain: false,
        },
        ..EngineAudioSettings::default()
    };
    let mut vad_session = VoiceSessionCore::new(mono_48k(), stereo_48k(), vad_settings).unwrap();
    let mut emitted_on_rumble = 0_usize;
    // Generate continuous 15 Hz low-frequency rumble across 400 ms (40 x 10 ms blocks).
    let full_rumble = sine(48_000, 1, 480 * 40, 15.0, 0.25);
    for (idx, block) in full_rumble.as_chunks::<480>().0.iter().enumerate() {
        vad_session
            .process_mic_capture(block, |_| {
                // Allow first 40 ms for HPF IIR transient settling.
                if idx >= 4 {
                    emitted_on_rumble += 1;
                }
            })
            .unwrap();
    }
    assert!(
        !vad_session.telemetry().local_speaking,
        "post-HPF VAD falsely triggered local_speaking on 15 Hz rumble (level={:?} dBFS)",
        vad_session.telemetry().local_input_dbfs
    );
    assert_eq!(
        emitted_on_rumble, 0,
        "post-HPF VAD emitted {emitted_on_rumble} packets on 15 Hz rumble"
    );

    // Part 2: When muted with AEC enabled, Sonora APM must still process live mic frames so AEC
    // stays converged, while Opus must NOT waste CPU encoding packets that are discarded.
    let muted_settings = EngineAudioSettings {
        mic_muted: true,
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: true,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: true,
            agc_enabled: false,
            adaptive_gain: false,
        },
        ..EngineAudioSettings::default()
    };
    let mut muted_session =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), muted_settings).unwrap();
    let ref_block = sine(48_000, 2, 480, 440.0, 0.3);
    let mic_block = sine(48_000, 1, 480, 440.0, 0.2);
    let mut muted_packets = 0_usize;
    for _ in 0..30 {
        muted_session
            .feed_playback_reference(&ref_block, 20)
            .unwrap();
        muted_session
            .process_mic_capture(&mic_block, |_| muted_packets += 1)
            .unwrap();
    }
    assert_eq!(muted_packets, 0);
    let stats = muted_session.telemetry().capture_stats;
    assert_eq!(
        stats.packets, 0,
        "muted mic wasted CPU encoding {} Opus packets that were discarded",
        stats.packets
    );
    assert!(
        stats.processing_execution_ns.unwrap_or(0) > 0,
        "muted mic starved Sonora APM instead of keeping AEC converged"
    );
}

/// Bug 6b: Closing the mic gate (`set_ptt_active(false)`) stops packet emission after 8 ms before
/// the smooth fade-out clears the 20 ms packetizer and 6.5 ms Opus lookahead, abruptly cutting off
/// the tail waveform for remote listeners.
#[test]
fn mic_gate_close_flushes_fade_out_tail_cleanly() {
    let settings = EngineAudioSettings {
        input_mode: InputMode::PushToTalk { active: true },
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
        },
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings).unwrap();
    let tone = sine(48_000, 1, 480 * 40, 440.0, 0.45);
    let mut packets = Vec::new();
    for (idx, block) in tone.as_chunks::<480>().0.iter().enumerate() {
        if idx == 15 {
            session.set_ptt_active(false);
        }
        session
            .process_mic_capture(block, |p| packets.push(p))
            .unwrap();
    }
    assert!(packets.len() >= 7);

    // Decode all emitted packets and verify the tail faded smoothly down near zero instead of
    // terminating mid-waveform at full tone amplitude (~0.32 RMS).
    let mut decoder =
        audiokit_codec_opus::OpusDecoder::new(mono_48k(), PacketDuration::Ms20).unwrap();
    let mut decoded = vec![0.0_f32; 960];
    let mut pcm = Vec::new();
    for pkt in &packets {
        use audiokit::backend::{AudioDecoder, DecodeRequest};
        decoder
            .decode_into(DecodeRequest::Packet(&pkt.payload), &mut decoded)
            .unwrap();
        pcm.extend_from_slice(&decoded);
    }
    let tail = &pcm[pcm.len().saturating_sub(240)..]; // final 5 ms
    let tail_rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
    assert!(
        tail_rms < 0.05,
        "PTT gate close truncated fade-out mid-waveform: final 5 ms RMS = {tail_rms:.4}"
    );
}

/// Bug 7: `AudioEngine` uses a private `origin` in its worker thread; external-epoch `arrival_ns`
/// (for example a caller's monotonic clock ahead of the engine start time) stalls `ReceiveGraph`
/// startup indefinitely instead of normalizing to the engine's clock epoch.
#[test]
fn live_engine_handles_external_epoch_inbound_arrival_timestamps() {
    let host = Arc::new(VirtualAudioHost::new());
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
        },
        ..EngineAudioSettings::default()
    };
    let mut engine = AudioEngine::start_with_host(host.clone(), settings.clone()).unwrap();
    let _mic_in = host.take_mic_ingress().expect("virtual mic opened");
    let mut spk_out = host.take_playback_egress().expect("virtual speaker opened");

    // Pre-encode 8 valid 20 ms voice packets using a headless session.
    let mut encoder_session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings).unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.4);
    let mut encoded = Vec::new();
    for _ in 0..16 {
        encoder_session
            .process_mic_capture(&tone, |p| encoded.push(p))
            .unwrap();
    }
    assert!(encoded.len() >= 8);

    // Push a single 20 ms voice packet (below the 40 ms jitter startup count, so playback relies
    // on `now_ns - first_arrival_ns >= 40 ms`) with an external-clock epoch timestamp 60 s ahead.
    let peer = remote_key(77, 1);
    let first_pkt = encoded.into_iter().nth(2).expect("encoded voice packet");
    assert!(engine.push_inbound_packet(InboundPacket {
        source: peer,
        epoch: StreamEpoch(1),
        kind: first_pkt.kind,
        sequence: first_pkt.sequence,
        duration: first_pkt.duration,
        arrival_ns: 60_000_000_000,
        payload: first_pkt.payload,
    }));

    // Pump 180 ms of playback callbacks: a properly epoch-normalized packet must start playing
    // after the 40 ms jitter startup wait, not stall for 60 seconds.
    let mut rendered_nonzero = 0_usize;
    for _ in 0..18 {
        spk_out.begin_callback();
        for _ in 0..480 {
            let frame = spk_out.next_frame(None);
            if frame.samples[0].abs() > 0.02 || frame.samples[1].abs() > 0.02 {
                rendered_nonzero += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    engine.stop();
    assert!(
        rendered_nonzero >= 100,
        "external-epoch arrival_ns stalled ReceiveGraph playback: rendered_nonzero={rendered_nonzero}"
    );
}

/// Bug 8: `VoiceSessionCore::update_settings` mutates `self.settings` before fallible graph
/// rebuilds, ignores `ReceiveGraph` updates (`jitter_target_ms`/`in_band_fec`/`max_payload_bytes`),
/// and `set_playback_format` wipes all remote decoders even when the format is unchanged while
/// failing to reset Sonora AEC3 on output device switches.
#[test]
fn update_settings_is_atomic_applies_receive_policy_and_output_switch_preserves_tracks() {
    let initial = EngineAudioSettings {
        input_mode: InputMode::VoiceActivity {
            enter_dbfs: -45.0,
            exit_dbfs: -50.0,
            hangover_ms: 200.0,
        },
        jitter_target_ms: 40,
        max_payload_bytes: 1200,
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), initial.clone()).unwrap();

    // 1. Failing rebuild (64 B payload passes validate() but fails OpusEncoder::new) must NOT
    //    partially mutate `session.settings()`.
    let mut bad = initial.clone();
    bad.max_payload_bytes = 64;
    bad.mic_muted = true;
    bad.input_mode = InputMode::AlwaysOn;
    assert!(
        session.update_settings(bad).is_err(),
        "64-byte payload must fail Opus voice encoder rebuild"
    );
    assert_eq!(
        session.settings().max_payload_bytes,
        1200,
        "failed update_settings corrupted settings.max_payload_bytes"
    );
    assert!(
        !session.settings().mic_muted,
        "failed update_settings corrupted settings.mic_muted"
    );
    assert_eq!(
        session.settings().input_mode,
        initial.input_mode,
        "failed update_settings corrupted settings.input_mode"
    );

    // 2. Changing ReceiveGraph policy (`jitter_target_ms` / `max_payload_bytes`) must take effect
    //    on the live ReceiveGraph rather than being silently ignored.
    let mut updated = initial.clone();
    updated.jitter_target_ms = 120;
    updated.opus.in_band_fec = false;
    updated.max_payload_bytes = 250;
    session.update_settings(updated).unwrap();

    // Verify `max_payload_bytes = 250` is actually enforced by ReceiveGraph now:
    let peer = remote_key(9, 1);
    let oversized_err = session.push_remote_packet(&InboundPacket {
        source: peer,
        epoch: StreamEpoch(1),
        kind: StreamKind::Voice,
        sequence: 0,
        duration: PacketDuration::Ms20,
        arrival_ns: 0,
        payload: vec![0_u8; 300],
    });
    assert!(
        oversized_err.is_err(),
        "ReceiveGraph ignored updated max_payload_bytes=250 and accepted a 300-byte packet"
    );

    // 3. Output device switch with identical AudioFormat (e.g. speakers -> headphones at 48k stereo)
    //    must preserve existing remote tracks/decoders instead of wiping the ReceiveGraph.
    let mut enc = VoiceSessionCore::new(
        mono_48k(),
        stereo_48k(),
        EngineAudioSettings {
            input_mode: InputMode::AlwaysOn,
            ..EngineAudioSettings::default()
        },
    )
    .unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.35);
    let mut pkts = Vec::new();
    for _ in 0..8 {
        enc.process_mic_capture(&tone, |p| pkts.push(p)).unwrap();
    }
    session
        .push_remote_packet(&InboundPacket {
            source: peer,
            epoch: StreamEpoch(1),
            kind: StreamKind::Voice,
            sequence: pkts[0].sequence,
            duration: pkts[0].duration,
            arrival_ns: 0,
            payload: pkts[0].payload.clone(),
        })
        .unwrap();
    let accepted_before = session.telemetry().receive_stats.accepted;
    assert_eq!(accepted_before, 1);

    // Warm up AEC frontend with 100 ms of mic capture before switching output devices.
    for _ in 0..10 {
        session.process_mic_capture(&tone, |_| {}).unwrap();
    }
    assert_eq!(session.telemetry().capture_stats.input_frames, 4_800);

    // Simulate switching from speakers to headphones with the same 48 kHz stereo format.
    session.set_playback_format(stereo_48k()).unwrap();
    assert_eq!(
        session.telemetry().receive_stats.accepted,
        accepted_before,
        "set_playback_format wiped ReceiveGraph even though playback format was unchanged"
    );
    assert_eq!(
        session.telemetry().capture_stats.input_frames,
        0,
        "set_playback_format did not reset Sonora AEC3 frontend for the changed acoustic path"
    );
}
