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
