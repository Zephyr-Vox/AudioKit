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
            ..VoiceDspSettings::default()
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
            ..VoiceDspSettings::default()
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
fn desktop_capture_preserves_quiet_audio_without_amplitude_gating() {
    let mut session =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), EngineAudioSettings::default()).unwrap();
    session.start_desktop_capture(stereo_48k()).unwrap();

    // Feed continuous quiet desktop audio (~ -65 dBFS, 5.6e-4 amplitude); the platform-neutral
    // engine must encode it cleanly rather than muting it behind a platform-specific noise gate.
    let quiet_tone = sine(48_000, 2, 480, 440.0, 5.6e-4);
    let mut packets = Vec::new();
    for _ in 0..12 {
        session
            .process_desktop_capture(&quiet_tone, |p| packets.push(p))
            .unwrap();
    }
    assert!(packets.len() >= 5);
    let mut decoder =
        audiokit_codec_opus::OpusDecoder::new(stereo_48k(), PacketDuration::Ms20).unwrap();
    let mut decoded = vec![0.0_f32; 960 * 2];
    let mut max_amp = 0.0_f32;
    for pkt in &packets[2..] {
        use audiokit::backend::{AudioDecoder, DecodeRequest};
        decoder
            .decode_into(DecodeRequest::Packet(&pkt.payload), &mut decoded)
            .unwrap();
        max_amp = decoded.iter().fold(max_amp, |acc, &s| acc.max(s.abs()));
    }
    assert!(
        max_amp > 2.0e-4,
        "quiet -65 dBFS desktop audio was muted by desktop capture: max_amp={max_amp}"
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
            speech_probability_threshold: 0.0,
        },
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: true,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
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
            ..VoiceDspSettings::default()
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
            ..VoiceDspSettings::default()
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
            ..VoiceDspSettings::default()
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
            speech_probability_threshold: 0.55,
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

/// Regression (migrated from legacy testkit): valid in-range `[-1.0, 1.0]` 44.1 kHz microphone
/// PCM resampled to 48 kHz produces Gibbs ringing slightly above `1.0`; `CapturePcmGraph` must
/// clamp finite resampler overshoot before Sonora APM rather than fatally aborting capture.
#[test]
fn capture_pcm_graph_with_sonora_survives_44100_to_48000_overshoot() {
    use audiokit::graph::GraphState;
    use audiokit::graph::capture_pcm::{CapturePcmConfig, CapturePcmGraph};
    use audiokit::resample::ResamplerConfig;
    use audiokit_processing_sonora::{AudioProcessingOptions, SonoraProcessor};

    let input_fmt = AudioFormat::new(44_100, ChannelLayout::Mono).unwrap();
    let output_fmt = AudioFormat::new(48_000, ChannelLayout::Mono).unwrap();
    let processor = SonoraProcessor::new(
        output_fmt,
        output_fmt,
        false,
        AudioProcessingOptions::default(),
    )
    .unwrap();
    let mut graph = CapturePcmGraph::new(
        CapturePcmConfig {
            input_format: input_fmt,
            output_format: output_fmt,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 200,
        },
        Some(Box::new(processor)),
    )
    .unwrap();

    let mut pcm = vec![0.0_f32; 4_410];
    for sample in &mut pcm[1_000..1_200] {
        *sample = 1.0;
    }
    for sample in &mut pcm[1_200..1_400] {
        *sample = -1.0;
    }
    assert!(graph.push_native(&pcm).is_ok());
    assert_eq!(graph.state(), GraphState::Running);
}

struct RecordingSink {
    outbound: std::sync::Mutex<Vec<audiokit_engine::OutboundPacket>>,
    events: std::sync::Mutex<Vec<audiokit_engine::EngineEvent>>,
    last_telemetry: std::sync::Mutex<Option<audiokit_engine::EngineTelemetry>>,
}

impl RecordingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            outbound: std::sync::Mutex::new(Vec::new()),
            events: std::sync::Mutex::new(Vec::new()),
            last_telemetry: std::sync::Mutex::new(None),
        })
    }
}

impl audiokit_engine::EngineEventSink for RecordingSink {
    fn on_outbound_packet(&self, packet: audiokit_engine::OutboundPacket) {
        self.outbound.lock().unwrap().push(packet);
    }
    fn on_telemetry(&self, telemetry: audiokit_engine::EngineTelemetry) {
        *self.last_telemetry.lock().unwrap() = Some(telemetry);
    }
    fn on_event(&self, event: audiokit_engine::EngineEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[test]
fn standby_lifecycle_push_sink_lazy_cue_server_mute_and_stream_kind_telemetry() {
    use audiokit_engine::{EngineEvent, EngineLifecycleState};

    let host = Arc::new(VirtualAudioHost::new());
    let sink = RecordingSink::new();
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut engine =
        AudioEngine::start_standby_with_host(host.clone(), settings, Some(sink.clone())).unwrap();

    // Standby boot opens neither microphone nor speaker.
    std::thread::sleep(Duration::from_millis(20));
    assert!(host.take_mic_ingress().is_none());
    assert!(host.take_playback_egress().is_none());
    assert_eq!(engine.telemetry().lifecycle, EngineLifecycleState::Standby);

    // PlayCue lazily opens playback in Standby without opening the microphone.
    let cue = cue_from_vec(48_000, 2, sine(48_000, 2, 1_440, 880.0, 0.4));
    assert!(engine.send_command(EngineCommand::PlayCue { cue, gain: 0.9 }));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut spk_out = loop {
        if let Some(egress) = host.take_playback_egress() {
            break egress;
        }
        assert!(
            Instant::now() < deadline,
            "lazy playback did not open for PlayCue"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(host.take_mic_ingress().is_none());

    let mut cue_nonzero = 0_usize;
    for _ in 0..10 {
        spk_out.begin_callback();
        for _ in 0..480 {
            let f = spk_out.next_frame(None);
            if f.samples[0].abs() > 0.02 {
                cue_nonzero += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cue_nonzero >= 100,
        "lazy standby cue did not produce audible PCM"
    );

    // AttachSession transitions to Active { listen_only: false } and opens microphone.
    assert!(engine.send_command(EngineCommand::AttachSession));
    let mut mic_in = loop {
        if let Some(ingress) = host.take_mic_ingress() {
            break ingress;
        }
        assert!(
            Instant::now() < deadline,
            "AttachSession did not open microphone"
        );
        std::thread::sleep(Duration::from_millis(5));
    };

    let tone = sine(48_000, 1, 480, 440.0, 0.35);
    let voice_peer = remote_key(55, 1);
    let desktop_peer = remote_key(55, 2);
    let mut desktop_enc =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), EngineAudioSettings::default()).unwrap();
    desktop_enc.start_desktop_capture(stereo_48k()).unwrap();
    let desk_tone = sine(48_000, 2, 480, 660.0, 0.35);
    let mut desk_pkts = Vec::new();
    for _ in 0..10 {
        desktop_enc
            .process_desktop_capture(&desk_tone, |p| desk_pkts.push(p))
            .unwrap();
    }
    for pkt in desk_pkts {
        assert!(engine.push_inbound_packet(InboundPacket {
            source: desktop_peer,
            epoch: StreamEpoch(1),
            kind: StreamKind::Desktop,
            sequence: pkt.sequence,
            duration: pkt.duration,
            arrival_ns: 0,
            payload: pkt.payload,
        }));
    }

    let mut forwarded = 0_usize;
    let mut saw_split_active = false;
    let loop_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < loop_deadline && !saw_split_active {
        mic_in.begin_callback();
        for &s in &tone {
            mic_in.push(&[s], None, CaptureFlags::default());
        }
        let pushed: Vec<_> = {
            let guard = sink.outbound.lock().unwrap();
            let drain = guard[forwarded..].to_vec();
            forwarded = guard.len();
            drain
        };
        for pkt in pushed {
            assert!(engine.push_inbound_packet(InboundPacket {
                source: voice_peer,
                epoch: StreamEpoch(1),
                kind: StreamKind::Voice,
                sequence: pkt.sequence,
                duration: pkt.duration,
                arrival_ns: 0,
                payload: pkt.payload,
            }));
        }
        spk_out.begin_callback();
        for _ in 0..480 {
            let _ = spk_out.next_frame(None);
        }
        let telem = engine.telemetry();
        if telem.active_voice_sources.contains(&voice_peer)
            && telem.active_desktop_sources.contains(&desktop_peer)
        {
            saw_split_active = true;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(
        forwarded >= 4,
        "push sink did not receive outbound voice packets"
    );
    assert!(
        saw_split_active,
        "telemetry did not split active_voice_sources vs active_desktop_sources"
    );

    // Server moderation mute blocks further outbound voice transmission cleanly.
    assert!(engine.send_command(EngineCommand::SetServerMute {
        voice_muted: true,
        desktop_muted: true,
    }));
    std::thread::sleep(Duration::from_millis(20));
    let count_before_mute = sink.outbound.lock().unwrap().len();
    for _ in 0..10 {
        mic_in.begin_callback();
        for &s in &tone {
            mic_in.push(&[s], None, CaptureFlags::default());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let after_ramp = sink.outbound.lock().unwrap().len();
    assert!(after_ramp <= count_before_mute + 3);
    let frozen_count = sink.outbound.lock().unwrap().len();
    for _ in 0..8 {
        mic_in.begin_callback();
        for &s in &tone {
            mic_in.push(&[s], None, CaptureFlags::default());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        sink.outbound.lock().unwrap().len(),
        frozen_count,
        "server voice mute did not suppress idle packets after fade-out"
    );
    assert!(engine.telemetry().server_voice_muted);

    // DetachSession returns cleanly to Standby.
    assert!(engine.send_command(EngineCommand::DetachSession));
    let detach_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < detach_deadline
        && engine.telemetry().lifecycle != EngineLifecycleState::Standby
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(engine.telemetry().lifecycle, EngineLifecycleState::Standby);
    assert!(
        sink.events
            .lock()
            .unwrap()
            .contains(&EngineEvent::LifecycleChanged(
                EngineLifecycleState::Active { listen_only: false }
            ))
    );
    engine.stop();
}

struct NoMicVirtualHost(VirtualAudioHost);

impl AudioHost for NoMicVirtualHost {
    fn list_devices(
        &self,
    ) -> Result<Vec<audiokit_engine::DeviceDescriptor>, audiokit_engine::AudioHostError> {
        self.0.list_devices()
    }
    fn desktop_capabilities(&self) -> audiokit_engine::DesktopCaptureCapabilities {
        self.0.desktop_capabilities()
    }
    fn open_microphone(
        &self,
        _device_id: Option<&str>,
        _preferred: AudioFormat,
        _queue_ms: u16,
        _domain: audiokit::ClockDomain,
    ) -> Result<audiokit_platform::host::CaptureHandle, audiokit_engine::AudioHostError> {
        Err(audiokit_engine::AudioHostError::PermissionDenied(
            "microphone permission denied".into(),
        ))
    }
    fn open_playback(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        prebuffer_ms: u16,
    ) -> Result<audiokit_platform::host::PlaybackHandle, audiokit_engine::AudioHostError> {
        self.0
            .open_playback(device_id, preferred, queue_ms, prebuffer_ms)
    }
    fn open_desktop_capture(
        &self,
        target: audiokit_engine::DesktopCaptureTarget,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: audiokit::ClockDomain,
    ) -> Result<audiokit_platform::host::CaptureHandle, audiokit_engine::AudioHostError> {
        self.0
            .open_desktop_capture(target, preferred, queue_ms, domain)
    }
}

#[test]
fn attach_session_degrades_gracefully_to_listen_only_when_mic_unavailable() {
    use audiokit_engine::{EngineEvent, EngineLifecycleState};

    let host = Arc::new(NoMicVirtualHost(VirtualAudioHost::new()));
    let sink = RecordingSink::new();
    let mut engine = AudioEngine::start_standby_with_host(
        host.clone(),
        EngineAudioSettings::default(),
        Some(sink.clone()),
    )
    .unwrap();

    assert!(engine.send_command(EngineCommand::AttachSession));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && engine.telemetry().lifecycle != (EngineLifecycleState::Active { listen_only: true })
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        engine.telemetry().lifecycle,
        EngineLifecycleState::Active { listen_only: true }
    );
    assert!(
        sink.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, EngineEvent::CaptureDegraded { .. })),
        "expected CaptureDegraded event when mic open failed"
    );

    // Remote voice still plays cleanly in listen-only mode.
    let mut spk_out = host.0.take_playback_egress().expect("playback opened");
    let mut enc = VoiceSessionCore::new(
        mono_48k(),
        stereo_48k(),
        EngineAudioSettings {
            input_mode: InputMode::AlwaysOn,
            ..EngineAudioSettings::default()
        },
    )
    .unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.4);
    let peer = remote_key(88, 1);
    for _ in 0..12 {
        enc.process_mic_capture(&tone, |p| {
            let _ = engine.push_inbound_packet(InboundPacket {
                source: peer,
                epoch: StreamEpoch(1),
                kind: StreamKind::Voice,
                sequence: p.sequence,
                duration: p.duration,
                arrival_ns: 0,
                payload: p.payload,
            });
        })
        .unwrap();
    }
    let mut audible = 0_usize;
    for _ in 0..20 {
        spk_out.begin_callback();
        for _ in 0..480 {
            let f = spk_out.next_frame(None);
            if f.samples[0].abs() > 0.02 {
                audible += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(
        audible >= 100,
        "listen-only mode failed to play remote audio: audible={audible}"
    );
    engine.stop();
}

struct FailingDesktopHost(VirtualAudioHost);

impl AudioHost for FailingDesktopHost {
    fn list_devices(
        &self,
    ) -> Result<Vec<audiokit_engine::DeviceDescriptor>, audiokit_engine::AudioHostError> {
        self.0.list_devices()
    }
    fn desktop_capabilities(&self) -> audiokit_engine::DesktopCaptureCapabilities {
        self.0.desktop_capabilities()
    }
    fn open_microphone(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: audiokit::ClockDomain,
    ) -> Result<audiokit_platform::host::CaptureHandle, audiokit_engine::AudioHostError> {
        self.0
            .open_microphone(device_id, preferred, queue_ms, domain)
    }
    fn open_playback(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        prebuffer_ms: u16,
    ) -> Result<audiokit_platform::host::PlaybackHandle, audiokit_engine::AudioHostError> {
        self.0
            .open_playback(device_id, preferred, queue_ms, prebuffer_ms)
    }
    fn open_desktop_capture(
        &self,
        _target: audiokit_engine::DesktopCaptureTarget,
        _preferred: AudioFormat,
        _queue_ms: u16,
        _domain: audiokit::ClockDomain,
    ) -> Result<audiokit_platform::host::CaptureHandle, audiokit_engine::AudioHostError> {
        Err(audiokit_engine::AudioHostError::UnsupportedPlatform(
            "process loopback denied".into(),
        ))
    }
}

#[test]
fn start_desktop_capture_failure_emits_desktop_capture_ended_with_reason() {
    use audiokit_engine::{DesktopCaptureTarget, EngineEvent, EngineLifecycleState};

    let host = Arc::new(FailingDesktopHost(VirtualAudioHost::new()));
    let sink = RecordingSink::new();
    let mut engine = AudioEngine::start_standby_with_host(
        host,
        EngineAudioSettings::default(),
        Some(sink.clone()),
    )
    .unwrap();

    assert!(engine.send_command(EngineCommand::AttachSession));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && engine.telemetry().lifecycle != (EngineLifecycleState::Active { listen_only: false })
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(engine.send_command(EngineCommand::StartDesktopCapture(
        DesktopCaptureTarget::ProcessTree {
            process_id: 4242,
            include_tree: true,
        },
    )));
    let err_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < err_deadline
        && !sink
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, EngineEvent::DesktopCaptureEnded { reason: Some(_) }))
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        sink.events.lock().unwrap().iter().any(|e| matches!(
            e,
            EngineEvent::DesktopCaptureEnded { reason: Some(msg) } if msg.contains("process loopback denied")
        )),
        "expected DesktopCaptureEnded with failure reason"
    );
    assert!(!engine.telemetry().desktop_capture_active);
    engine.stop();
}

#[test]
fn update_settings_and_ptt_release_immediately_clear_local_speaking_without_capture_frames() {
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings.clone()).unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.25);
    session.process_mic_capture(&tone, |_| {}).unwrap();
    assert!(session.telemetry().local_speaking);

    // 1. Switching from AlwaysOn to inactive PushToTalk must clear `local_speaking` immediately
    //    even if no further microphone blocks arrive.
    let mut ptt_idle = settings.clone();
    ptt_idle.input_mode = InputMode::PushToTalk { active: false };
    session.update_settings(ptt_idle.clone()).unwrap();
    assert!(
        !session.telemetry().local_speaking,
        "switching to inactive PushToTalk left local_speaking stuck true"
    );

    // 2. Activating PTT -> speaking -> releasing PTT must clear `local_speaking` immediately.
    session.set_ptt_active(true);
    session.process_mic_capture(&tone, |_| {}).unwrap();
    assert!(session.telemetry().local_speaking);
    session.set_ptt_active(false);
    assert!(
        !session.telemetry().local_speaking,
        "releasing PushToTalk left local_speaking stuck true"
    );

    // 3. Muting via update_settings while speaking must also clear `local_speaking` immediately.
    session.set_ptt_active(true);
    session.process_mic_capture(&tone, |_| {}).unwrap();
    assert!(session.telemetry().local_speaking);
    let mut muted = ptt_idle;
    muted.input_mode = InputMode::PushToTalk { active: true };
    muted.mic_muted = true;
    session.update_settings(muted).unwrap();
    assert!(
        !session.telemetry().local_speaking,
        "muting mic via update_settings left local_speaking stuck true"
    );
}

#[test]
fn mic_device_lost_immediately_clears_local_speaking_and_emits_telemetry() {
    use audiokit_engine::{EngineDeviceDirection, EngineEvent, EngineLifecycleState};
    use audiokit_platform::ports::CaptureFlags;

    let host = Arc::new(VirtualAudioHost::new());
    let sink = RecordingSink::new();
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut engine =
        AudioEngine::start_standby_with_host(Arc::clone(&host) as _, settings, Some(sink.clone()))
            .unwrap();
    assert!(engine.send_command(EngineCommand::AttachSession));

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && engine.telemetry().lifecycle != (EngineLifecycleState::Active { listen_only: false })
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut mic_in = host.take_mic_ingress().expect("virtual mic opened");
    let tone = sine(48_000, 1, 480, 440.0, 0.25);
    let speak_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < speak_deadline && !engine.telemetry().local_speaking {
        mic_in.begin_callback();
        for &s in &tone {
            mic_in.push(&[s], None, CaptureFlags::default());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        engine.telemetry().local_speaking,
        "expected local_speaking true before simulated device loss"
    );

    // Simulate terminal microphone callback failure (DeviceLost).
    mic_in.telemetry().fail(2);
    let clear_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < clear_deadline
        && (engine.telemetry().local_speaking
            || !sink.events.lock().unwrap().iter().any(|e| {
                matches!(
                    e,
                    EngineEvent::DeviceLost {
                        direction: EngineDeviceDirection::Input,
                        ..
                    }
                )
            }))
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !engine.telemetry().local_speaking,
        "DeviceLost left local_speaking stuck true"
    );
    assert!(
        engine.telemetry().local_input_dbfs.is_none(),
        "DeviceLost left stale local_input_dbfs"
    );
    engine.stop();
}

#[test]
fn hybrid_rnn_vad_rejects_stationary_room_noise_and_detects_voiced_speech() {
    use std::f32::consts::TAU;

    let settings = EngineAudioSettings {
        input_mode: InputMode::VoiceActivity {
            enter_dbfs: -45.0,
            exit_dbfs: -50.0,
            hangover_ms: 120.0,
            speech_probability_threshold:
                audiokit_engine::config::DEFAULT_SPEECH_PROBABILITY_THRESHOLD,
        },
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Moderate,
            high_pass_filter: true,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings).unwrap();

    // 1. Stationary ambient room/fan noise at ~-35 dBFS (well above the -45 dBFS energy floor)
    //    must NOT open the hybrid RNN-VAD gate or emit voice packets once NS settles.
    let mut lcg: u64 = 0x5EED_CAFE_BABE_1234;
    let mut lp_state = 0.0_f32;
    let noise: Vec<f32> = (0..480 * 60)
        .map(|_| {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
            let white = ((lcg >> 32) as f32 / u32::MAX as f32) * 2.0 - 1.0;
            // 1-pole low-pass (~1.5 kHz) modeling real PC fan / HVAC / room floor noise.
            lp_state += 0.18 * (white - lp_state);
            lp_state * 0.07
        })
        .collect();
    let mut steady_noise_packets = 0_usize;
    for (idx, block) in noise.as_chunks::<480>().0.iter().enumerate() {
        session
            .process_mic_capture(block, |_| {
                if idx >= 15 {
                    steady_noise_packets += 1;
                }
            })
            .unwrap();
    }
    assert!(
        !session.telemetry().local_speaking && steady_noise_packets == 0,
        "hybrid RNN-VAD opened on stationary room/fan noise: speaking={}, pkts={}, prob={:?}, dbfs={:?}",
        session.telemetry().local_speaking,
        steady_noise_packets,
        session.telemetry().local_speech_probability,
        session.telemetry().local_input_dbfs
    );
    assert!(
        session.telemetry().local_input_dbfs.is_some(),
        "local_input_dbfs meter should still report ambient floor while gate stays closed"
    );

    // 2. Voiced harmonic formant signal above energy floor MUST open gate and emit packets,
    //    then cleanly close back to false after trailing silence exceeds hangover_ms.
    let sr = 48_000.0_f32;
    let f0 = 155.0_f32;
    let speech: Vec<f32> = (0..480 * 35)
        .map(|n| {
            let t = n as f32 / sr;
            let env = 0.55 + 0.45 * (TAU * 3.5 * t).sin().max(0.0);
            let mut sum = 0.0_f32;
            for h in 1..=14 {
                let freq = f0 * h as f32;
                let f1 = (-((freq - 700.0) / 140.0).powi(2)).exp();
                let f2 = 0.7 * (-((freq - 1250.0) / 220.0).powi(2)).exp();
                let w = (0.15 + f1 + f2) / (h as f32).sqrt();
                sum += w * (TAU * freq * t).sin();
            }
            (sum * 0.14 * env).clamp(-0.9, 0.9)
        })
        .collect();
    let mut speech_packets = 0_usize;
    let mut saw_speaking = false;
    for block in speech.as_chunks::<480>().0 {
        session
            .process_mic_capture(block, |_| speech_packets += 1)
            .unwrap();
        if session.telemetry().local_speaking {
            saw_speaking = true;
        }
    }
    assert!(
        saw_speaking && speech_packets >= 5,
        "hybrid RNN-VAD failed to trigger on voiced speech: speaking={saw_speaking}, pkts={speech_packets}"
    );

    // Feed 250 ms of silence (> 120 ms hangover) and confirm speaking closes cleanly.
    let silence = vec![0.0_f32; 480];
    for _ in 0..25 {
        session.process_mic_capture(&silence, |_| {}).unwrap();
    }
    assert!(
        !session.telemetry().local_speaking,
        "hybrid RNN-VAD failed to close after speech ended"
    );
}

#[test]
fn remove_remote_source_preserves_local_mute_and_gain_across_rejoin() {
    let tx_settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut sender = VoiceSessionCore::new(mono_48k(), stereo_48k(), tx_settings).unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.35);
    let mut encoded = Vec::new();
    for _ in 0..30 {
        sender
            .process_mic_capture(&tone, |pkt| encoded.push(pkt))
            .unwrap();
    }
    assert!(
        encoded.len() >= 10,
        "expected >= 10 encoded voice packets, got {}",
        encoded.len()
    );

    let mut receiver =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), EngineAudioSettings::default()).unwrap();
    let muted_peer = remote_key(101, 1);
    let quiet_peer = remote_key(102, 1);
    let default_peer = remote_key(103, 1);

    receiver
        .set_remote_source_gain(muted_peer, 1.0, true)
        .unwrap();
    receiver
        .set_remote_source_gain(quiet_peer, 0.25, false)
        .unwrap();

    let feed_and_measure_peak =
        |rx: &mut VoiceSessionCore, key: SourceKey, epoch: u64, start_ns: u64| -> f32 {
            let mut render = vec![0.0_f32; 960]; // 10 ms stereo @ 48 kHz
            let mut peak = 0.0_f32;
            for (idx, pkt) in encoded.iter().take(10).enumerate() {
                let arrival = start_ns + (idx as u64) * 20_000_000;
                rx.push_remote_packet(&InboundPacket {
                    source: key,
                    epoch: StreamEpoch(epoch),
                    sequence: pkt.sequence,
                    duration: pkt.duration,
                    kind: StreamKind::Voice,
                    arrival_ns: arrival,
                    payload: pkt.payload.clone(),
                })
                .unwrap();
                for sub in 0..2 {
                    rx.render_block(&mut render, arrival + sub * 10_000_000)
                        .unwrap();
                    for &s in &render {
                        peak = peak.max(s.abs());
                    }
                }
            }
            peak
        };

    // 1. Muted peer joins -> leaves (`remove_remote_source`) -> rejoins: must remain completely silent.
    let muted_first_peak = feed_and_measure_peak(&mut receiver, muted_peer, 1, 0);
    assert!(
        muted_first_peak < 1e-4,
        "muted peer leaked audio on initial join: peak={muted_first_peak}"
    );
    receiver.remove_remote_source(muted_peer);
    let muted_rejoin_peak = feed_and_measure_peak(&mut receiver, muted_peer, 2, 300_000_000);
    assert!(
        muted_rejoin_peak < 1e-4,
        "muted peer unmuted after remove_remote_source + rejoin: peak={muted_rejoin_peak}"
    );
    receiver.remove_remote_source(muted_peer);

    // 2. Peer with custom 25% gain leaves and rejoins: must remain attenuated relative to 100% peer.
    let quiet_first_peak = feed_and_measure_peak(&mut receiver, quiet_peer, 1, 600_000_000);
    receiver.remove_remote_source(quiet_peer);
    let quiet_rejoin_peak = feed_and_measure_peak(&mut receiver, quiet_peer, 2, 900_000_000);
    receiver.remove_remote_source(quiet_peer);

    let default_peak = feed_and_measure_peak(&mut receiver, default_peer, 1, 1_200_000_000);
    assert!(
        quiet_first_peak > 0.01 && quiet_rejoin_peak > 0.01,
        "expected audible 25% peer audio, got first={quiet_first_peak}, rejoin={quiet_rejoin_peak}"
    );
    assert!(
        quiet_rejoin_peak < default_peak * 0.5,
        "custom 25% gain was reset after remove_remote_source + rejoin: quiet={quiet_rejoin_peak}, default={default_peak}"
    );

    // 3. Default-gain peer (not stored in `remote_gains` override map) still obeys global deafen.
    let deafened = EngineAudioSettings {
        speaker_deafened: true,
        ..EngineAudioSettings::default()
    };
    receiver.update_settings(deafened).unwrap();
    // Drain smooth-gain ramp (~50 ms) then verify silence.
    let mut render = vec![0.0_f32; 960];
    let mut tail_peak = 0.0_f32;
    for (idx, pkt) in encoded.iter().take(10).enumerate() {
        let arrival = 1_500_000_000 + (idx as u64) * 20_000_000;
        receiver
            .push_remote_packet(&InboundPacket {
                source: default_peer,
                epoch: StreamEpoch(1),
                sequence: pkt.sequence.wrapping_add(10),
                duration: pkt.duration,
                kind: StreamKind::Voice,
                arrival_ns: arrival,
                payload: pkt.payload.clone(),
            })
            .unwrap();
        for sub in 0..2 {
            receiver
                .render_block(&mut render, arrival + sub * 10_000_000)
                .unwrap();
            if idx >= 5 {
                for &s in &render {
                    tail_peak = tail_peak.max(s.abs());
                }
            }
        }
    }
    assert!(
        tail_peak < 1e-4,
        "default-gain peer failed to mute under speaker_deafened: peak={tail_peak}"
    );
}

#[test]
fn playback_reference_44100_sinc_overshoot_clamps_for_sonora_aec() {
    let playback_44k = AudioFormat::new(44_100, ChannelLayout::Stereo).unwrap();
    let settings = EngineAudioSettings {
        dsp: VoiceDspSettings {
            aec_enabled: true,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), playback_44k, settings).unwrap();

    // Full-scale step transition at 44.1 kHz stereo rings above +/-1.0 when sinc-resampled to
    // 48 kHz mono for Sonora AEC; verify feed_playback_reference accepts it cleanly without error.
    let mut ref_pcm = vec![0.0_f32; 4_410 * 2];
    for frame in 1_000..1_200 {
        ref_pcm[frame * 2] = 1.0;
        ref_pcm[frame * 2 + 1] = 1.0;
    }
    for frame in 1_200..1_400 {
        ref_pcm[frame * 2] = -1.0;
        ref_pcm[frame * 2 + 1] = -1.0;
    }
    for chunk in ref_pcm.chunks(441 * 2) {
        session
            .feed_playback_reference(chunk, 20)
            .expect("44.1 kHz sinc overshoot reference should clamp cleanly for Sonora AEC");
    }
    let mic = sine(48_000, 1, 480, 300.0, 0.2);
    session
        .process_mic_capture(&mic, |_| {})
        .expect("mic capture after 44.1 kHz AEC reference");
}

#[test]
fn mic_and_playback_auto_recover_after_mid_call_device_lost() {
    use audiokit_engine::{EngineDeviceDirection, EngineEvent, EngineLifecycleState};

    let host = Arc::new(VirtualAudioHost::new());
    let sink = RecordingSink::new();
    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut engine =
        AudioEngine::start_standby_with_host(Arc::clone(&host) as _, settings, Some(sink.clone()))
            .unwrap();
    assert!(engine.send_command(EngineCommand::AttachSession));

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && engine.telemetry().lifecycle != (EngineLifecycleState::Active { listen_only: false })
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let mic_in_1 = host.take_mic_ingress().expect("initial virtual mic");
    let spk_out_1 = host
        .take_playback_egress()
        .expect("initial virtual playback");

    // 1. Simulate mid-call microphone loss and verify bounded automatic reopen.
    mic_in_1.telemetry().fail(2);
    let reopen_mic_deadline = Instant::now() + Duration::from_secs(2);
    let mut mic_in_2 = None;
    while Instant::now() < reopen_mic_deadline {
        if let Some(next) = host.take_mic_ingress() {
            mic_in_2 = Some(next);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut mic_in_2 = mic_in_2.expect("engine should automatically reopen mic after DeviceLost");
    assert!(sink.events.lock().unwrap().iter().any(|e| matches!(
        e,
        EngineEvent::DeviceLost {
            direction: EngineDeviceDirection::Input,
            ..
        }
    )));

    // Feeding audio into the reopened mic must resume outbound packet transmission.
    let before_pkts = sink.outbound.lock().unwrap().len();
    let tone = sine(48_000, 1, 480, 440.0, 0.25);
    let resume_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < resume_deadline && sink.outbound.lock().unwrap().len() <= before_pkts {
        mic_in_2.begin_callback();
        for &s in &tone {
            mic_in_2.push(&[s], None, CaptureFlags::default());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        sink.outbound.lock().unwrap().len() > before_pkts,
        "reopened microphone failed to resume outbound voice packets"
    );

    // 2. Simulate mid-call playback loss and verify bounded automatic reopen.
    spk_out_1.telemetry().fail(3);
    let reopen_out_deadline = Instant::now() + Duration::from_secs(2);
    let mut spk_out_2 = None;
    while Instant::now() < reopen_out_deadline {
        if let Some(next) = host.take_playback_egress() {
            spk_out_2 = Some(next);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut spk_out_2 =
        spk_out_2.expect("engine should automatically reopen playback after DeviceLost");
    assert!(sink.events.lock().unwrap().iter().any(|e| matches!(
        e,
        EngineEvent::DeviceLost {
            direction: EngineDeviceDirection::Output,
            ..
        }
    )));

    // Confirm the reopened playback stream receives rendered blocks cleanly.
    let cue = cue_from_vec(48_000, 2, sine(48_000, 2, 2_400, 660.0, 0.35));
    assert!(engine.send_command(EngineCommand::PlayCue { cue, gain: 1.0 }));
    let mut peak = 0.0_f32;
    let cue_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cue_deadline && peak < 0.05 {
        spk_out_2.begin_callback();
        for _ in 0..480 {
            let f = spk_out_2.next_frame(None);
            peak = peak.max(f.samples[0].abs()).max(f.samples[1].abs());
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(
        peak > 0.05,
        "reopened playback stream did not render cue audio, peak={peak}"
    );
    engine.stop();
}

struct ToggleableMicHost {
    inner: VirtualAudioHost,
    mic_available: std::sync::atomic::AtomicBool,
}

impl AudioHost for ToggleableMicHost {
    fn list_devices(&self) -> Result<Vec<audiokit_engine::DeviceDescriptor>, audiokit_engine::AudioHostError> {
        self.inner.list_devices()
    }
    fn desktop_capabilities(&self) -> audiokit_engine::DesktopCaptureCapabilities {
        self.inner.desktop_capabilities()
    }
    fn open_microphone(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: audiokit::ClockDomain,
    ) -> Result<audiokit_platform::host::CaptureHandle, audiokit_engine::AudioHostError> {
        if !self
            .mic_available
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(audiokit_engine::AudioHostError::Unavailable(
                "microphone unplugged".into(),
            ));
        }
        self.inner
            .open_microphone(device_id, preferred, queue_ms, domain)
    }
    fn open_playback(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        prebuffer_ms: u16,
    ) -> Result<audiokit_platform::host::PlaybackHandle, audiokit_engine::AudioHostError> {
        self.inner
            .open_playback(device_id, preferred, queue_ms, prebuffer_ms)
    }
    fn open_desktop_capture(
        &self,
        target: audiokit_engine::DesktopCaptureTarget,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: audiokit::ClockDomain,
    ) -> Result<audiokit_platform::host::CaptureHandle, audiokit_engine::AudioHostError> {
        self.inner
            .open_desktop_capture(target, preferred, queue_ms, domain)
    }
}

#[test]
fn reopen_device_command_recovers_listen_only_and_standby_cue_recovers_failed_playback() {
    use audiokit_engine::{EngineDeviceDirection, EngineLifecycleState};

    let host = Arc::new(ToggleableMicHost {
        inner: VirtualAudioHost::new(),
        mic_available: std::sync::atomic::AtomicBool::new(false),
    });
    let sink = RecordingSink::new();
    let mut engine = AudioEngine::start_standby_with_host(
        Arc::clone(&host) as _,
        EngineAudioSettings::default(),
        Some(sink.clone()),
    )
    .unwrap();

    // 1. Standby cue opens playback -> playback fails -> next cue reopens playback cleanly.
    let cue = cue_from_vec(48_000, 2, sine(48_000, 2, 1_440, 520.0, 0.3));
    assert!(engine.send_command(EngineCommand::PlayCue {
        cue: Arc::clone(&cue),
        gain: 1.0,
    }));
    let open_deadline = Instant::now() + Duration::from_secs(2);
    let mut spk_1 = None;
    while Instant::now() < open_deadline {
        if let Some(p) = host.inner.take_playback_egress() {
            spk_1 = Some(p);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let spk_1 = spk_1.expect("standby cue should lazily open playback");
    spk_1.telemetry().fail(4);
    std::thread::sleep(Duration::from_millis(30));

    assert!(engine.send_command(EngineCommand::PlayCue { cue, gain: 1.0 }));
    let reopen_deadline = Instant::now() + Duration::from_secs(2);
    let mut spk_2 = None;
    while Instant::now() < reopen_deadline {
        if let Some(p) = host.inner.take_playback_egress() {
            spk_2 = Some(p);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        spk_2.is_some(),
        "Standby PlayCue should reopen a fresh playback port after prior playback failure"
    );

    // 2. AttachSession degrades to listen-only when mic is unplugged; ReopenDevice(Input) recovers.
    assert!(engine.send_command(EngineCommand::AttachSession));
    let listen_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < listen_deadline
        && engine.telemetry().lifecycle != (EngineLifecycleState::Active { listen_only: true })
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        engine.telemetry().lifecycle,
        EngineLifecycleState::Active { listen_only: true }
    );

    host.mic_available
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(engine.send_command(EngineCommand::ReopenDevice(EngineDeviceDirection::Input)));
    let recover_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < recover_deadline
        && engine.telemetry().lifecycle != (EngineLifecycleState::Active { listen_only: false })
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        engine.telemetry().lifecycle,
        EngineLifecycleState::Active { listen_only: false }
    );
    assert!(host.inner.take_mic_ingress().is_some());
    engine.stop();
}

// Neural noise suppression backends are temporarily disabled and unreferenced.
// #[test]
// fn ai_noise_suppression_modes_enforce_mutual_exclusion_and_hot_switch() {
//     use audiokit_engine::AiNoiseSuppressionMode;
//
//     // 1. Engine-level mutual exclusion guard: enabling AI NS forces Sonora NS Off even if a raw
//     //    caller sets both simultaneously.
//     let conflicted = VoiceDspSettings {
//         aec_enabled: true,
//         noise_suppression: NoiseSuppressionMode::VeryHigh,
//         ai_noise_suppression: AiNoiseSuppressionMode::Rnnoise,
//         high_pass_filter: true,
//         agc_enabled: false,
//         adaptive_gain: false,
//     };
//     assert_eq!(
//         conflicted.effective_sonora_noise_suppression(),
//         NoiseSuppressionMode::Off
//     );
//     assert_eq!(
//         conflicted.to_sonora_options().noise_suppression,
//         NoiseSuppressionMode::Off
//     );
//     assert!(!conflicted.sonora_is_bypass());
//     assert!(!conflicted.is_bypass());
//
//     // Standalone AI denoiser (all Sonora stages off) bypasses Sonora while keeping DSP active.
//     let rnnoise_only = VoiceDspSettings {
//         aec_enabled: false,
//         noise_suppression: NoiseSuppressionMode::High,
//         ai_noise_suppression: AiNoiseSuppressionMode::Rnnoise,
//         high_pass_filter: false,
//         agc_enabled: false,
//         adaptive_gain: false,
//     };
//     assert!(rnnoise_only.sonora_is_bypass());
//     assert!(!rnnoise_only.is_bypass());
//
//     // 2. Live VoiceSessionCore processing across standalone RNNoise -> chained RNNoise + AEC ->
//     //    chained DeepFilterNet3 + AEC -> Off hot-switch.
//     let mut settings = EngineAudioSettings {
//         input_mode: InputMode::AlwaysOn,
//         dsp: rnnoise_only,
//         ..EngineAudioSettings::default()
//     };
//     let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings.clone()).unwrap();
//     let tone = sine(48_000, 1, 480, 440.0, 0.30);
//     let mut pkts = Vec::new();
//     for _ in 0..8 {
//         session
//             .process_mic_capture(&tone, |p| pkts.push(p))
//             .unwrap();
//     }
//     assert!(
//         pkts.len() >= 3,
//         "standalone RNNoise capture should emit encoded Opus packets"
//     );
//
//     // Switch to chained Sonora (AEC+HPF+AGC) + RNNoise and verify AEC render path works.
//     settings.dsp = VoiceDspSettings {
//         aec_enabled: true,
//         noise_suppression: NoiseSuppressionMode::High,
//         ai_noise_suppression: AiNoiseSuppressionMode::Rnnoise,
//         high_pass_filter: true,
//         agc_enabled: true,
//         adaptive_gain: true,
//     };
//     let outcome = session.update_settings(settings.clone()).unwrap();
//     assert!(outcome.rebuilt_mic_capture);
//     let ref_block = sine(48_000, 2, 480, 300.0, 0.20);
//     session.feed_playback_reference(&ref_block, 20).unwrap();
//     let before = pkts.len();
//     for _ in 0..6 {
//         session
//             .process_mic_capture(&tone, |p| pkts.push(p))
//             .unwrap();
//     }
//     assert!(pkts.len() > before);
//
//     // Hot-switch to DeepFilterNet3 chained with Sonora AEC.
//     settings.dsp.ai_noise_suppression = AiNoiseSuppressionMode::DeepFilterNet;
//     let outcome = session.update_settings(settings.clone()).unwrap();
//     assert!(outcome.rebuilt_mic_capture);
//     session.feed_playback_reference(&ref_block, 20).unwrap();
//     let before = pkts.len();
//     for _ in 0..6 {
//         session
//             .process_mic_capture(&tone, |p| pkts.push(p))
//             .unwrap();
//     }
//     assert!(pkts.len() > before);
//
//     // Hot-switch back to Off (traditional Sonora NS resumes cleanly).
//     settings.dsp.ai_noise_suppression = AiNoiseSuppressionMode::Off;
//     settings.dsp.noise_suppression = NoiseSuppressionMode::Moderate;
//     let outcome = session.update_settings(settings).unwrap();
//     assert!(outcome.rebuilt_mic_capture);
//     let before = pkts.len();
//     for _ in 0..6 {
//         session
//             .process_mic_capture(&tone, |p| pkts.push(p))
//             .unwrap();
//     }
//     assert!(pkts.len() > before);
// }

#[test]
fn ai_noise_suppression_field_is_ignored_while_neural_backends_are_disabled() {
    use audiokit_engine::AiNoiseSuppressionMode;

    let dsp = VoiceDspSettings {
        aec_enabled: true,
        noise_suppression: NoiseSuppressionMode::High,
        ai_noise_suppression: AiNoiseSuppressionMode::DeepFilterNet,
        high_pass_filter: true,
        agc_enabled: false,
        adaptive_gain: false,
    };
    assert_eq!(
        dsp.effective_sonora_noise_suppression(),
        NoiseSuppressionMode::High
    );
    assert_eq!(
        dsp.to_sonora_options().noise_suppression,
        NoiseSuppressionMode::High
    );
    assert!(!dsp.is_bypass());

    let settings = EngineAudioSettings {
        input_mode: InputMode::AlwaysOn,
        dsp,
        ..EngineAudioSettings::default()
    };
    let mut session = VoiceSessionCore::new(mono_48k(), stereo_48k(), settings).unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.30);
    let mut pkts = Vec::new();
    for _ in 0..8 {
        session
            .process_mic_capture(&tone, |p| pkts.push(p))
            .unwrap();
    }
    assert!(pkts.len() >= 3);
}

#[test]
fn remote_voice_levels_track_post_gain_loudness_and_omit_muted_or_desktop_sources() {
    let tx_settings = EngineAudioSettings {
        input_mode: InputMode::PushToTalk { active: true },
        dsp: VoiceDspSettings {
            aec_enabled: false,
            noise_suppression: NoiseSuppressionMode::Off,
            high_pass_filter: false,
            agc_enabled: false,
            adaptive_gain: false,
            ..VoiceDspSettings::default()
        },
        ..EngineAudioSettings::default()
    };
    let mut sender = VoiceSessionCore::new(mono_48k(), stereo_48k(), tx_settings).unwrap();
    let tone = sine(48_000, 1, 480, 440.0, 0.30);
    let mut encoded = Vec::new();
    for _ in 0..24 {
        sender
            .process_mic_capture(&tone, |pkt| encoded.push(pkt))
            .unwrap();
    }
    assert!(encoded.len() >= 8);

    let mut receiver =
        VoiceSessionCore::new(mono_48k(), stereo_48k(), EngineAudioSettings::default()).unwrap();
    let quiet_peer = remote_key(201, 1);
    let loud_peer = remote_key(202, 1);
    let muted_peer = remote_key(203, 1);
    let desktop_peer = remote_key(204, 2);

    receiver
        .set_remote_source_gain(quiet_peer, 0.35, false)
        .unwrap();
    receiver
        .set_remote_source_gain(loud_peer, 1.8, false)
        .unwrap();
    receiver
        .set_remote_source_gain(muted_peer, 1.0, true)
        .unwrap();

    let mut render = vec![0.0_f32; 960];
    for (idx, pkt) in encoded.iter().take(8).enumerate() {
        let arrival = (idx as u64) * 20_000_000;
        for (key, kind) in [
            (quiet_peer, StreamKind::Voice),
            (loud_peer, StreamKind::Voice),
            (muted_peer, StreamKind::Voice),
            (desktop_peer, StreamKind::Desktop),
        ] {
            receiver
                .push_remote_packet(&InboundPacket {
                    source: key,
                    epoch: StreamEpoch(1),
                    sequence: pkt.sequence,
                    duration: pkt.duration,
                    kind,
                    arrival_ns: arrival,
                    payload: pkt.payload.clone(),
                })
                .unwrap();
        }
        for sub in 0..2 {
            receiver
                .render_block(&mut render, arrival + sub * 10_000_000)
                .unwrap();
        }
    }

    let telemetry = receiver.telemetry();
    let level_for = |key: SourceKey| -> Option<f32> {
        telemetry
            .remote_voice_levels
            .iter()
            .find(|&&(k, _)| k == key)
            .map(|&(_, db)| db)
    };
    let quiet_db = level_for(quiet_peer).expect("quiet peer level");
    let loud_db = level_for(loud_peer).expect("loud peer level");
    assert!(
        loud_db > quiet_db + 8.0,
        "expected loud peer post-gain dBFS ({loud_db}) to exceed quiet peer ({quiet_db}) by >8 dB"
    );
    assert!(
        level_for(muted_peer).is_none(),
        "locally muted peer must be omitted from remote_voice_levels"
    );
    assert!(
        level_for(desktop_peer).is_none(),
        "desktop stream must not appear in remote_voice_levels"
    );

    receiver.remove_remote_source(loud_peer);
    assert!(
        receiver
            .telemetry()
            .remote_voice_levels
            .iter()
            .all(|&(k, _)| k != loud_peer),
        "removing source should drop its cached level immediately"
    );
}

#[test]
fn default_device_stream_invalidation_hot_reopens_silently_and_deduplicates_reopen_command() {
    use audiokit::ClockDomain;
    use audiokit_engine::{
        DesktopCaptureTarget, EngineDeviceDirection, EngineEvent, EngineEventSink,
    };
    use audiokit_platform::host::{AudioHost, CaptureHandle, PlaybackHandle};
    use audiokit_platform::ports::PORT_ERROR_STREAM_INVALIDATED;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct SwitchableDefaultHost {
        inner: VirtualAudioHost,
        default_input: Mutex<String>,
        default_output: Mutex<String>,
        mic_opens: AtomicUsize,
        playback_opens: AtomicUsize,
    }

    impl AudioHost for SwitchableDefaultHost {
        fn list_devices(
            &self,
        ) -> Result<Vec<audiokit_engine::DeviceDescriptor>, audiokit_engine::AudioHostError>
        {
            self.inner.list_devices()
        }

        fn default_device_id(&self, output: bool) -> Option<String> {
            let guard = if output {
                self.default_output.lock().unwrap()
            } else {
                self.default_input.lock().unwrap()
            };
            Some(guard.clone())
        }

        fn desktop_capabilities(&self) -> audiokit_engine::DesktopCaptureCapabilities {
            self.inner.desktop_capabilities()
        }

        fn open_microphone(
            &self,
            device_id: Option<&str>,
            preferred: AudioFormat,
            queue_ms: u16,
            domain: ClockDomain,
        ) -> Result<CaptureHandle, audiokit_engine::AudioHostError> {
            self.mic_opens.fetch_add(1, Ordering::SeqCst);
            let mut handle = self
                .inner
                .open_microphone(device_id, preferred, queue_ms, domain)?;
            handle.resolved_device_id = device_id
                .map(str::to_owned)
                .or_else(|| self.default_device_id(false));
            Ok(handle)
        }

        fn open_playback(
            &self,
            device_id: Option<&str>,
            preferred: AudioFormat,
            queue_ms: u16,
            prebuffer_ms: u16,
        ) -> Result<PlaybackHandle, audiokit_engine::AudioHostError> {
            self.playback_opens.fetch_add(1, Ordering::SeqCst);
            let mut handle =
                self.inner
                    .open_playback(device_id, preferred, queue_ms, prebuffer_ms)?;
            handle.resolved_device_id = device_id
                .map(str::to_owned)
                .or_else(|| self.default_device_id(true));
            Ok(handle)
        }

        fn open_desktop_capture(
            &self,
            target: DesktopCaptureTarget,
            preferred: AudioFormat,
            queue_ms: u16,
            domain: ClockDomain,
        ) -> Result<CaptureHandle, audiokit_engine::AudioHostError> {
            self.inner
                .open_desktop_capture(target, preferred, queue_ms, domain)
        }
    }

    struct CaptureEvents {
        events: Mutex<Vec<EngineEvent>>,
    }
    impl EngineEventSink for CaptureEvents {
        fn on_event(&self, event: EngineEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    let host = Arc::new(SwitchableDefaultHost {
        inner: VirtualAudioHost::new(),
        default_input: Mutex::new("wasapi:mic-a".into()),
        default_output: Mutex::new("wasapi:spk-a".into()),
        mic_opens: AtomicUsize::new(0),
        playback_opens: AtomicUsize::new(0),
    });
    let sink = Arc::new(CaptureEvents {
        events: Mutex::new(Vec::new()),
    });

    let engine = AudioEngine::start_with_host_and_sink(
        host.clone(),
        EngineAudioSettings::default(),
        Some(sink.clone()),
    )
    .expect("start active engine");
    assert_eq!(host.mic_opens.load(Ordering::SeqCst), 1);
    assert_eq!(host.playback_opens.load(Ordering::SeqCst), 1);

    let mic_ingress_a = host.inner.take_mic_ingress().expect("initial mic ingress");
    let play_egress_a = host
        .inner
        .take_playback_egress()
        .expect("initial playback egress");

    // Simulate Windows default output + input switching to B and CPAL invalidating both streams.
    *host.default_input.lock().unwrap() = "wasapi:mic-b".into();
    *host.default_output.lock().unwrap() = "wasapi:spk-b".into();
    mic_ingress_a
        .telemetry()
        .fail(PORT_ERROR_STREAM_INVALIDATED);
    play_egress_a
        .telemetry()
        .fail(PORT_ERROR_STREAM_INVALIDATED);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if host.mic_opens.load(Ordering::SeqCst) >= 2
            && host.playback_opens.load(Ordering::SeqCst) >= 2
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(host.mic_opens.load(Ordering::SeqCst), 2);
    assert_eq!(host.playback_opens.load(Ordering::SeqCst), 2);

    // No scary DeviceLost warning should be emitted for clean default-device switches.
    let device_lost_count = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, EngineEvent::DeviceLost { .. }))
        .count();
    assert_eq!(
        device_lost_count, 0,
        "stream invalidation on default device should hot-reopen silently without DeviceLost"
    );

    // A follow-up ReopenDevice command while already on `mic-b` / `spk-b` must be a no-op.
    assert!(engine.send_command(EngineCommand::ReopenDevice(EngineDeviceDirection::Input)));
    assert!(engine.send_command(EngineCommand::ReopenDevice(EngineDeviceDirection::Output)));
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(host.mic_opens.load(Ordering::SeqCst), 2);
    assert_eq!(host.playback_opens.load(Ordering::SeqCst), 2);

    // When the OS default changes again (e.g., detected by Windows watcher) to `spk-c`,
    // ReopenDevice must switch to `spk-c`.
    *host.default_output.lock().unwrap() = "wasapi:spk-c".into();
    assert!(engine.send_command(EngineCommand::ReopenDevice(EngineDeviceDirection::Output)));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if host.playback_opens.load(Ordering::SeqCst) >= 3 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(host.playback_opens.load(Ordering::SeqCst), 3);

    drop(engine);
}
