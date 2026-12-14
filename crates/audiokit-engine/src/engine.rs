//! Thread-safe runtime handle owning the dedicated duplex audio worker thread.

use crate::config::{
    EngineAudioSettings, EngineCommand, EngineError, EngineTelemetry, InboundPacket, OutboundPacket,
};
use crate::session::VoiceSessionCore;
use audiokit::{AudioFormat, ChannelLayout, ClockDomain};
use audiokit_platform::host::{
    AudioHost, CaptureHandle, DesktopCaptureCapabilities, DesktopCaptureTarget, DeviceDescriptor,
    NativeAudioHost, PlaybackHandle,
};
use audiokit_platform::ports::FrameReader;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PREFERRED_RATE_HZ: u32 = 48_000;
const CAPTURE_QUEUE_MS: u16 = 80;
const PLAYBACK_QUEUE_MS: u16 = 80;
const PLAYBACK_PREBUFFER_MS: u16 = 20;
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(2);
const COMMAND_CHANNEL_CAP: usize = 128;
const INBOUND_CHANNEL_CAP: usize = 512;
const OUTBOUND_CHANNEL_CAP: usize = 256;

/// Thread-safe handle to a live duplex audio engine suitable for embedding in `ClientRuntime`.
///
/// All control methods (`send_command`, `push_inbound_packet`, `telemetry`) are nonblocking so UI
/// event handlers and async runtime tasks never wait on device I/O or DSP work.
pub struct AudioEngine {
    host: Arc<dyn AudioHost>,
    origin: Instant,
    cmd_tx: mpsc::SyncSender<EngineCommand>,
    inbound_tx: mpsc::SyncSender<InboundPacket>,
    outbound_rx: Option<mpsc::Receiver<OutboundPacket>>,
    telemetry: Arc<RwLock<EngineTelemetry>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Starts a live audio engine backed by [`NativeAudioHost`].
    pub fn start_native(settings: EngineAudioSettings) -> Result<Self, EngineError> {
        Self::start_with_host(Arc::new(NativeAudioHost), settings)
    }

    /// Starts a live audio engine backed by an explicit [`AudioHost`] (native or virtual).
    pub fn start_with_host(
        host: Arc<dyn AudioHost>,
        settings: EngineAudioSettings,
    ) -> Result<Self, EngineError> {
        settings.validate()?;
        let preferred_mic = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Mono)?;
        let preferred_out = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo)?;
        let mic_domain = ClockDomain::new(1).expect("nonzero mic clock domain");

        let mic_handle = host.open_microphone(
            settings.input_device_id.as_deref(),
            preferred_mic,
            CAPTURE_QUEUE_MS,
            mic_domain,
        )?;
        let playback_handle = host.open_playback(
            settings.output_device_id.as_deref(),
            preferred_out,
            PLAYBACK_QUEUE_MS,
            PLAYBACK_PREBUFFER_MS,
        )?;

        let session = VoiceSessionCore::new(
            mic_handle.port.format(),
            playback_handle.port.format(),
            settings,
        )?;

        let (cmd_tx, cmd_rx) = mpsc::sync_channel(COMMAND_CHANNEL_CAP);
        let (inbound_tx, inbound_rx) = mpsc::sync_channel(INBOUND_CHANNEL_CAP);
        let (outbound_tx, outbound_rx) = mpsc::sync_channel(OUTBOUND_CHANNEL_CAP);
        let telemetry = Arc::new(RwLock::new(session.telemetry()));
        let stop = Arc::new(AtomicBool::new(false));
        let origin = Instant::now();

        let worker_host = Arc::clone(&host);
        let worker_telemetry = Arc::clone(&telemetry);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("audiokit-engine-worker".into())
            .spawn(move || {
                run_worker(
                    worker_host,
                    origin,
                    session,
                    mic_handle,
                    playback_handle,
                    cmd_rx,
                    inbound_rx,
                    outbound_tx,
                    worker_telemetry,
                    worker_stop,
                );
            })
            .map_err(|e| EngineError::Worker(format!("spawn worker thread: {e}")))?;

        Ok(Self {
            host,
            origin,
            cmd_tx,
            inbound_tx,
            outbound_rx: Some(outbound_rx),
            telemetry,
            stop,
            worker: Some(worker),
        })
    }

    /// Enumerates audio input and output devices from the underlying host.
    pub fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, EngineError> {
        Ok(self.host.list_devices()?)
    }

    /// Reports desktop audio loopback capture support on the active host/OS.
    pub fn desktop_capabilities(&self) -> DesktopCaptureCapabilities {
        self.host.desktop_capabilities()
    }

    /// Dispatches a fire-and-forget local audio command to the worker thread.
    ///
    /// Returns `false` if the bounded command queue is full or the worker has stopped.
    pub fn send_command(&self, command: EngineCommand) -> bool {
        self.cmd_tx.try_send(command).is_ok()
    }

    /// Returns elapsed nanoseconds in this engine's monotonic clock epoch.
    ///
    /// Pass timestamps from this clock in [`InboundPacket::arrival_ns`], or pass `0` to have
    /// [`Self::push_inbound_packet`] stamp arrival time automatically at network ingress.
    pub fn now_ns(&self) -> u64 {
        elapsed_ns(self.origin)
    }

    /// Submits an inbound remote Opus packet without blocking the network task.
    ///
    /// Stamps arrival time in the engine's monotonic clock epoch at ingress when `arrival_ns == 0`
    /// or when a caller-supplied timestamp lies ahead of the engine's clock epoch.
    ///
    /// Returns `false` if the bounded ingress queue is full or the worker has stopped.
    pub fn push_inbound_packet(&self, mut packet: InboundPacket) -> bool {
        let now = self.now_ns();
        if packet.arrival_ns == 0 || packet.arrival_ns > now {
            packet.arrival_ns = now;
        }
        self.inbound_tx.try_send(packet).is_ok()
    }

    /// Takes the outbound encoded packet receiver once (typically moved into the UDP sender task).
    pub fn take_outbound_receiver(&mut self) -> Option<mpsc::Receiver<OutboundPacket>> {
        self.outbound_rx.take()
    }

    /// Reads the latest published telemetry and speaking-activity snapshot.
    pub fn telemetry(&self) -> EngineTelemetry {
        self.telemetry
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Requests clean worker shutdown and joins the audio worker thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    host: Arc<dyn AudioHost>,
    origin: Instant,
    mut session: VoiceSessionCore,
    mut mic: CaptureHandle,
    mut playback: PlaybackHandle,
    cmd_rx: mpsc::Receiver<EngineCommand>,
    inbound_rx: mpsc::Receiver<InboundPacket>,
    outbound_tx: mpsc::SyncSender<OutboundPacket>,
    telemetry_out: Arc<RwLock<EngineTelemetry>>,
    stop: Arc<AtomicBool>,
) {
    let mic_domain = ClockDomain::new(1).expect("nonzero mic clock domain");
    let desktop_domain = ClockDomain::new(2).expect("nonzero desktop clock domain");
    let mut desktop: Option<CaptureHandle> = None;
    let mut last_error: Option<String> = None;
    let mut playback_healthy = true;

    let mut mic_read_buf = vec![0.0_f32; block_samples(mic.port.format(), 20)];
    let mut desktop_read_buf = Vec::<f32>::new();
    let mut render_buf = vec![0.0_f32; block_samples(playback.port.format(), 10)];
    let mut pending_render = Vec::<f32>::new();
    let mut pending_offset = 0_usize;
    let mut ref_read_buf = vec![0.0_f32; block_samples(playback.port.format(), 20)];

    // Flush any startup silence queued in the reference ring before entering the live loop.
    if let Some(ref_reader) = playback.reference.as_mut() {
        while ref_reader.pop().is_some() {}
    }

    let mut last_telemetry_publish = Instant::now();

    while !stop.load(Ordering::Acquire) {
        let mut did_work = false;

        // 1. Drain control commands.
        while let Ok(cmd) = cmd_rx.try_recv() {
            did_work = true;
            match cmd {
                EngineCommand::UpdateSettings(next) => match session.update_settings(next) {
                    Ok(outcome) => {
                        let mut cmd_err: Option<String> = None;
                        if outcome.reopen_input_device {
                            let preferred =
                                AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Mono)
                                    .expect("valid format");
                            match host.open_microphone(
                                session.settings().input_device_id.as_deref(),
                                preferred,
                                CAPTURE_QUEUE_MS,
                                mic_domain,
                            ) {
                                Ok(mut new_mic) => {
                                    match session.set_mic_input_format(new_mic.port.format()) {
                                        Ok(()) => {
                                            let _ = mic.port.stop();
                                            mic = new_mic;
                                            mic_read_buf
                                                .resize(block_samples(mic.port.format(), 20), 0.0);
                                        }
                                        Err(err) => {
                                            let _ = new_mic.port.stop();
                                            cmd_err = Some(err.to_string());
                                        }
                                    }
                                }
                                Err(err) => cmd_err = Some(err.to_string()),
                            }
                        }
                        if outcome.reopen_output_device {
                            let preferred =
                                AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo)
                                    .expect("valid format");
                            match host.open_playback(
                                session.settings().output_device_id.as_deref(),
                                preferred,
                                PLAYBACK_QUEUE_MS,
                                PLAYBACK_PREBUFFER_MS,
                            ) {
                                Ok(mut new_out) => {
                                    match session.set_playback_format(new_out.port.format()) {
                                        Ok(()) => {
                                            let _ = playback.port.stop();
                                            playback = new_out;
                                            playback_healthy = true;
                                            render_buf.resize(
                                                block_samples(playback.port.format(), 10),
                                                0.0,
                                            );
                                            ref_read_buf.resize(
                                                block_samples(playback.port.format(), 20),
                                                0.0,
                                            );
                                            pending_render.clear();
                                            pending_offset = 0;
                                            if let Some(ref_reader) = playback.reference.as_mut() {
                                                while ref_reader.pop().is_some() {}
                                            }
                                        }
                                        Err(err) => {
                                            let _ = new_out.port.stop();
                                            cmd_err = Some(err.to_string());
                                        }
                                    }
                                }
                                Err(err) => cmd_err = Some(err.to_string()),
                            }
                        }
                        last_error = cmd_err;
                    }
                    Err(err) => last_error = Some(err.to_string()),
                },
                EngineCommand::SetPttActive(active) => session.set_ptt_active(active),
                EngineCommand::SetRemoteSourceGain {
                    key,
                    gain,
                    locally_muted,
                } => {
                    if let Err(err) = session.set_remote_source_gain(key, gain, locally_muted) {
                        last_error = Some(err.to_string());
                    }
                }
                EngineCommand::RemoveRemoteSource(key) => session.remove_remote_source(key),
                EngineCommand::StartDesktopCapture(target) => {
                    let preferred = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo)
                        .expect("valid format");
                    match open_desktop_stream(&host, target, preferred, desktop_domain) {
                        Ok(mut handle) => {
                            let fmt = handle.port.format();
                            if let Err(err) = session.start_desktop_capture(fmt) {
                                let _ = handle.port.stop();
                                last_error = Some(err.to_string());
                            } else {
                                if let Some(mut old) = desktop.take() {
                                    let _ = old.port.stop();
                                }
                                desktop_read_buf.resize(block_samples(fmt, 20), 0.0);
                                desktop = Some(handle);
                                last_error = None;
                            }
                        }
                        Err(err) => last_error = Some(err.to_string()),
                    }
                }
                EngineCommand::StopDesktopCapture => {
                    if let Some(mut old) = desktop.take() {
                        let _ = old.port.stop();
                    }
                    match session.stop_desktop_capture() {
                        Ok(tail) => {
                            for pkt in tail {
                                let _ = outbound_tx.try_send(pkt);
                            }
                        }
                        Err(err) => last_error = Some(err.to_string()),
                    }
                }
                EngineCommand::PlayCue { cue, gain } => {
                    if let Err(err) = session.play_cue(&cue, gain) {
                        last_error = Some(err.to_string());
                    }
                }
                EngineCommand::SetVoiceBitrateBps(bps) => {
                    if let Err(err) = session.set_voice_bitrate_bps(bps) {
                        last_error = Some(err.to_string());
                    }
                }
                EngineCommand::SetDesktopBitrateBps(bps) => {
                    if let Err(err) = session.set_desktop_bitrate_bps(bps) {
                        last_error = Some(err.to_string());
                    }
                }
            }
        }

        // 2. Drain inbound remote network packets.
        while let Ok(mut pkt) = inbound_rx.try_recv() {
            did_work = true;
            let now = elapsed_ns(origin);
            if pkt.arrival_ns == 0 || pkt.arrival_ns > now {
                pkt.arrival_ns = now;
            }
            if let Err(err) = session.push_remote_packet(&pkt) {
                last_error = Some(err.to_string());
            }
        }

        // 3. Feed actual-presented playback reference frames into AEC before processing capture.
        if let Some(ref_reader) = playback.reference.as_mut() {
            let ref_samples = drain_reference_frames(ref_reader, &mut ref_read_buf);
            if ref_samples > 0 {
                did_work = true;
                let queued_frames = playback.port.queued_frames().get();
                let play_sr = u64::from(playback.port.format().sample_rate_hz()).max(1);
                let queue_ms = ((queued_frames * 1_000) / play_sr).min(500) as u32;
                if let Err(err) =
                    session.feed_playback_reference(&ref_read_buf[..ref_samples], queue_ms)
                {
                    last_error = Some(err.to_string());
                }
            }
        }

        // 4. Read available microphone frames and emit encoded voice packets.
        match mic.port.read_into(&mut mic_read_buf) {
            Ok(Some(read)) => {
                did_work = true;
                let samples =
                    read.frames.get() as usize * usize::from(mic.port.format().channels());
                if let Err(err) = session.process_mic_capture(&mic_read_buf[..samples], |pkt| {
                    let _ = outbound_tx.try_send(pkt);
                }) {
                    last_error = Some(err.to_string());
                }
            }
            Ok(None) => {}
            Err(err) => last_error = Some(err.to_string()),
        }

        // 5. Read available desktop loopback frames and emit encoded desktop packets.
        if let Some(desk) = desktop.as_mut() {
            match desk.port.read_into(&mut desktop_read_buf) {
                Ok(Some(read)) => {
                    did_work = true;
                    let samples =
                        read.frames.get() as usize * usize::from(desk.port.format().channels());
                    if let Err(err) =
                        session.process_desktop_capture(&desktop_read_buf[..samples], |pkt| {
                            let _ = outbound_tx.try_send(pkt);
                        })
                    {
                        last_error = Some(err.to_string());
                    }
                }
                Ok(None) => {}
                Err(err) => last_error = Some(err.to_string()),
            }
        }

        // 6. Pace playback rendering around the prebuffer watermark (20..30 ms) rather than
        //    stuffing the entire 80 ms ring, minimizing latency and keeping AEC delay accurate.
        if playback_healthy {
            let out_fmt = playback.port.format();
            let out_channels = usize::from(out_fmt.channels());
            let low_water_frames =
                u64::from(out_fmt.sample_rate_hz()) * u64::from(PLAYBACK_PREBUFFER_MS) / 1_000;
            if pending_offset < pending_render.len() {
                match playback.port.write(&pending_render[pending_offset..]) {
                    Ok(written) => {
                        let written_samples = written.get() as usize * out_channels;
                        if written_samples > 0 {
                            did_work = true;
                            pending_offset += written_samples;
                            if pending_offset >= pending_render.len() {
                                pending_render.clear();
                                pending_offset = 0;
                            }
                        }
                    }
                    Err(err) => {
                        playback_healthy = false;
                        last_error = Some(err.to_string());
                    }
                }
            }
            if playback_healthy
                && pending_offset >= pending_render.len()
                && playback.port.queued_frames().get() <= low_water_frames
            {
                let now_ns = elapsed_ns(origin);
                match session.render_block(&mut render_buf, now_ns) {
                    Ok(()) => match playback.port.write(&render_buf) {
                        Ok(written) => {
                            let written_samples = written.get() as usize * out_channels;
                            if written_samples > 0 {
                                did_work = true;
                            }
                            if written_samples < render_buf.len() {
                                pending_render.clear();
                                pending_render.extend_from_slice(&render_buf[written_samples..]);
                                pending_offset = 0;
                            }
                        }
                        Err(err) => {
                            playback_healthy = false;
                            last_error = Some(err.to_string());
                        }
                    },
                    Err(err) => last_error = Some(err.to_string()),
                }
            }
        }

        // 7. Periodically publish latest-only telemetry snapshot (~30 Hz).
        if last_telemetry_publish.elapsed() >= Duration::from_millis(30) {
            last_telemetry_publish = Instant::now();
            let mut snap = session.telemetry();
            snap.capture_port = Some(mic.telemetry.snapshot());
            snap.playback_port = Some(playback.telemetry.snapshot());
            snap.desktop_port = desktop.as_ref().map(|d| d.telemetry.snapshot());
            snap.last_error = last_error.clone();
            if let Ok(mut guard) = telemetry_out.write() {
                *guard = snap;
            }
        }

        if !did_work {
            thread::sleep(WORKER_POLL_INTERVAL);
        }
    }

    let _ = mic.port.stop();
    let _ = playback.port.stop();
    if let Some(mut desk) = desktop {
        let _ = desk.port.stop();
    }
}

fn elapsed_ns(origin: Instant) -> u64 {
    origin.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn open_desktop_stream(
    host: &Arc<dyn AudioHost>,
    target: DesktopCaptureTarget,
    preferred: AudioFormat,
    domain: ClockDomain,
) -> Result<CaptureHandle, EngineError> {
    Ok(host.open_desktop_capture(target, preferred, CAPTURE_QUEUE_MS, domain)?)
}

fn block_samples(format: AudioFormat, ms: u64) -> usize {
    let frames = ((u64::from(format.sample_rate_hz()) * ms) / 1000).max(1) as usize;
    frames * usize::from(format.channels())
}

fn drain_reference_frames(reader: &mut FrameReader, out: &mut [f32]) -> usize {
    let channels = usize::from(reader.format().channels());
    let max_frames = out.len() / channels;
    let mut written = 0_usize;
    while written < max_frames {
        let Some(frame) = reader.pop() else {
            break;
        };
        let start = written * channels;
        out[start..start + channels].copy_from_slice(&frame.samples[..channels]);
        written += 1;
    }
    written * channels
}
