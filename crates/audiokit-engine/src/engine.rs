//! Thread-safe runtime handle owning the dedicated duplex audio worker thread.

use crate::config::{
    EngineAudioSettings, EngineCommand, EngineDeviceDirection, EngineError, EngineEvent,
    EngineEventSink, EngineLifecycleState, EngineTelemetry, InboundPacket, OutboundPacket,
};
use crate::session::VoiceSessionCore;
use audiokit::{AudioFormat, ChannelLayout, ClockDomain};
use audiokit_platform::host::{
    AudioHost, CaptureHandle, DesktopCaptureCapabilities, DesktopCaptureTarget, DeviceDescriptor,
    NativeAudioHost, PlaybackHandle,
};
use audiokit_platform::ports::{FrameReader, PORT_ERROR_STREAM_INVALIDATED};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PREFERRED_RATE_HZ: u32 = 48_000;
const CAPTURE_QUEUE_MS: u16 = 80;
const PLAYBACK_QUEUE_MS: u16 = 80;
const PLAYBACK_PREBUFFER_MS: u16 = 20;
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(2);
const STANDBY_PLAYBACK_IDLE_GRACE: Duration = Duration::from_millis(500);
const DEVICE_REOPEN_BACKOFFS: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1_000),
    Duration::from_millis(2_000),
    Duration::from_millis(4_000),
];
const COMMAND_CHANNEL_CAP: usize = 128;
const INBOUND_CHANNEL_CAP: usize = 512;
const OUTBOUND_CHANNEL_CAP: usize = 256;

/// Thread-safe handle to a live duplex audio engine suitable for embedding in `ClientRuntime`.
///
/// Supports both:
/// - **Standby-first desktop lifecycle** ([`Self::start_native_standby`] /
///   [`Self::start_standby_with_host`]): boots with zero open microphones and zero idle CPU,
///   lazily opens playback for UI sound cues, opens capture on [`EngineCommand::AttachSession`]
///   (with automatic listen-only degradation if no microphone is available), and releases capture
///   on [`EngineCommand::DetachSession`].
/// - **Push-mode callbacks** via [`EngineEventSink`] for zero-polling delivery of outbound Opus
///   packets, ~30 Hz speaking telemetry, and structured hardware/lifecycle [`EngineEvent`]s.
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
    wakeup: Arc<(Mutex<u64>, Condvar)>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Starts a live audio engine immediately attached in active duplex mode backed by
    /// [`NativeAudioHost`].
    pub fn start_native(settings: EngineAudioSettings) -> Result<Self, EngineError> {
        Self::start_with_host(Arc::new(NativeAudioHost), settings)
    }

    /// Starts a standby audio engine backed by [`NativeAudioHost`] and an optional push-mode
    /// [`EngineEventSink`].
    ///
    /// No microphone or speaker stream is opened until [`EngineCommand::AttachSession`] or
    /// [`EngineCommand::PlayCue`] is dispatched.
    pub fn start_native_standby(
        settings: EngineAudioSettings,
        sink: Option<Arc<dyn EngineEventSink>>,
    ) -> Result<Self, EngineError> {
        Self::start_standby_with_host(Arc::new(NativeAudioHost), settings, sink)
    }

    /// Starts a standby audio engine backed by an explicit [`AudioHost`] (native or virtual)
    /// and an optional push-mode [`EngineEventSink`].
    pub fn start_standby_with_host(
        host: Arc<dyn AudioHost>,
        settings: EngineAudioSettings,
        sink: Option<Arc<dyn EngineEventSink>>,
    ) -> Result<Self, EngineError> {
        settings.validate()?;
        let preferred_mic = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Mono)?;
        let preferred_out = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo)?;
        let session = VoiceSessionCore::new(preferred_mic, preferred_out, settings)?;
        Self::spawn_worker(
            host,
            session,
            EngineLifecycleState::Standby,
            None,
            None,
            sink,
        )
    }

    /// Starts a live audio engine immediately attached in active mode backed by an explicit
    /// [`AudioHost`] (native or virtual), using pull-mode outbound packet delivery via
    /// [`Self::take_outbound_receiver`].
    pub fn start_with_host(
        host: Arc<dyn AudioHost>,
        settings: EngineAudioSettings,
    ) -> Result<Self, EngineError> {
        Self::start_with_host_and_sink(host, settings, None)
    }

    /// Starts a live audio engine immediately attached in active mode with an optional push-mode
    /// [`EngineEventSink`]. If microphone capture cannot be opened, degrades cleanly to
    /// [`EngineLifecycleState::Active { listen_only: true }`] and notifies `sink`.
    pub fn start_with_host_and_sink(
        host: Arc<dyn AudioHost>,
        settings: EngineAudioSettings,
        sink: Option<Arc<dyn EngineEventSink>>,
    ) -> Result<Self, EngineError> {
        settings.validate()?;
        let preferred_mic = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Mono)?;
        let preferred_out = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo)?;
        let mic_domain = ClockDomain::new(1).expect("nonzero mic clock domain");

        let playback_handle = host.open_playback(
            settings.output_device_id.as_deref(),
            preferred_out,
            PLAYBACK_QUEUE_MS,
            PLAYBACK_PREBUFFER_MS,
        )?;
        let (mic_handle, mic_format, lifecycle, degraded_reason) = match host.open_microphone(
            settings.input_device_id.as_deref(),
            preferred_mic,
            CAPTURE_QUEUE_MS,
            mic_domain,
        ) {
            Ok(mic) => {
                let fmt = mic.port.format();
                (
                    Some(mic),
                    fmt,
                    EngineLifecycleState::Active { listen_only: false },
                    None,
                )
            }
            Err(err) => (
                None,
                preferred_mic,
                EngineLifecycleState::Active { listen_only: true },
                Some(err.to_string()),
            ),
        };

        let session = VoiceSessionCore::new(mic_format, playback_handle.port.format(), settings)?;
        if let (Some(sink_ref), Some(reason)) = (sink.as_ref(), degraded_reason) {
            sink_ref.on_event(EngineEvent::CaptureDegraded { reason });
        }
        Self::spawn_worker(
            host,
            session,
            lifecycle,
            mic_handle,
            Some(playback_handle),
            sink,
        )
    }

    fn spawn_worker(
        host: Arc<dyn AudioHost>,
        session: VoiceSessionCore,
        initial_lifecycle: EngineLifecycleState,
        mic: Option<CaptureHandle>,
        playback: Option<PlaybackHandle>,
        sink: Option<Arc<dyn EngineEventSink>>,
    ) -> Result<Self, EngineError> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(COMMAND_CHANNEL_CAP);
        let (inbound_tx, inbound_rx) = mpsc::sync_channel(INBOUND_CHANNEL_CAP);
        let (outbound_tx, outbound_rx) = mpsc::sync_channel(OUTBOUND_CHANNEL_CAP);
        let mut initial_telemetry = session.telemetry();
        initial_telemetry.lifecycle = initial_lifecycle;
        let telemetry = Arc::new(RwLock::new(initial_telemetry));
        let wakeup = Arc::new((Mutex::new(0_u64), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let origin = Instant::now();

        let worker_host = Arc::clone(&host);
        let worker_telemetry = Arc::clone(&telemetry);
        let worker_wakeup = Arc::clone(&wakeup);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("audiokit-engine-worker".into())
            .spawn(move || {
                run_worker(WorkerContext {
                    host: worker_host,
                    origin,
                    session,
                    lifecycle: initial_lifecycle,
                    mic,
                    playback,
                    cmd_rx,
                    inbound_rx,
                    outbound_tx,
                    sink,
                    telemetry_out: worker_telemetry,
                    wakeup: worker_wakeup,
                    stop: worker_stop,
                });
            })
            .map_err(|e| EngineError::Worker(format!("spawn worker thread: {e}")))?;

        Ok(Self {
            host,
            origin,
            cmd_tx,
            inbound_tx,
            outbound_rx: Some(outbound_rx),
            telemetry,
            wakeup,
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

    /// Dispatches a fire-and-forget local audio command to the worker thread and wakes it
    /// immediately if parked.
    ///
    /// Returns `false` if the bounded command queue is full or the worker has stopped.
    pub fn send_command(&self, command: EngineCommand) -> bool {
        let sent = self.cmd_tx.try_send(command).is_ok();
        if sent {
            notify_worker(&self.wakeup);
        }
        sent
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
        let sent = self.inbound_tx.try_send(packet).is_ok();
        if sent {
            notify_worker(&self.wakeup);
        }
        sent
    }

    /// Takes the outbound encoded packet receiver once (for pull-mode consumers when no
    /// [`EngineEventSink`] was injected).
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
        notify_worker(&self.wakeup);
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

struct WorkerContext {
    host: Arc<dyn AudioHost>,
    origin: Instant,
    session: VoiceSessionCore,
    lifecycle: EngineLifecycleState,
    mic: Option<CaptureHandle>,
    playback: Option<PlaybackHandle>,
    cmd_rx: mpsc::Receiver<EngineCommand>,
    inbound_rx: mpsc::Receiver<InboundPacket>,
    outbound_tx: mpsc::SyncSender<OutboundPacket>,
    sink: Option<Arc<dyn EngineEventSink>>,
    telemetry_out: Arc<RwLock<EngineTelemetry>>,
    wakeup: Arc<(Mutex<u64>, Condvar)>,
    stop: Arc<AtomicBool>,
}

fn run_worker(mut ctx: WorkerContext) {
    let mic_domain = ClockDomain::new(1).expect("nonzero mic clock domain");
    let desktop_domain = ClockDomain::new(2).expect("nonzero desktop clock domain");
    let mut desktop: Option<CaptureHandle> = None;
    let mut desktop_target: Option<DesktopCaptureTarget> = None;
    let mut last_error: Option<String> = None;
    let mut mic_healthy = ctx.mic.is_some();
    let mut playback_healthy = ctx.playback.is_some();
    let mut mic_reopen: Option<DeviceReopenState> = None;
    let mut playback_reopen: Option<DeviceReopenState> = None;
    let mut standby_idle_since: Option<Instant> = None;

    let mut mic_read_buf = ctx
        .mic
        .as_ref()
        .map(|m| vec![0.0_f32; block_samples(m.port.format(), 20)])
        .unwrap_or_default();
    let mut desktop_read_buf = Vec::<f32>::new();
    let mut render_buf = ctx
        .playback
        .as_ref()
        .map(|p| vec![0.0_f32; block_samples(p.port.format(), 10)])
        .unwrap_or_default();
    let mut pending_render = Vec::<f32>::new();
    let mut pending_offset = 0_usize;
    let mut ref_read_buf = ctx
        .playback
        .as_ref()
        .map(|p| vec![0.0_f32; block_samples(p.port.format(), 20)])
        .unwrap_or_default();

    // Flush any startup silence queued in the reference ring before entering the live loop.
    if let Some(ref_reader) = ctx
        .playback
        .as_mut()
        .and_then(|play| play.reference.as_mut())
    {
        while ref_reader.pop().is_some() {}
    }

    emit_event(&ctx.sink, EngineEvent::LifecycleChanged(ctx.lifecycle));
    publish_telemetry(
        &ctx.session,
        ctx.lifecycle,
        ctx.mic.as_ref(),
        ctx.playback.as_ref(),
        desktop.as_ref(),
        &last_error,
        &ctx.telemetry_out,
        &ctx.sink,
    );
    let mut last_telemetry_publish = Instant::now();

    while !ctx.stop.load(Ordering::Acquire) {
        let wake_seq = ctx.wakeup.0.lock().map(|g| *g).unwrap_or(0);
        let mut did_work = false;
        let mut force_telemetry = false;

        // 1. Drain control commands.
        while let Ok(cmd) = ctx.cmd_rx.try_recv() {
            did_work = true;
            match cmd {
                EngineCommand::AttachSession => {
                    standby_idle_since = None;
                    mic_reopen = None;
                    playback_reopen = None;
                    let mut playback_ok = ctx.playback.is_some() && playback_healthy;
                    if !playback_ok {
                        match open_and_bind_playback(
                            &ctx.host,
                            &mut ctx.session,
                            &mut render_buf,
                            &mut ref_read_buf,
                            &mut pending_render,
                            &mut pending_offset,
                        ) {
                            Ok(new_out) => {
                                if let Some(mut old) = ctx.playback.replace(new_out) {
                                    let _ = old.port.stop();
                                }
                                playback_healthy = true;
                                playback_ok = true;
                            }
                            Err(err) => {
                                last_error = Some(err.clone());
                                emit_event(&ctx.sink, EngineEvent::Error(err));
                            }
                        }
                    }
                    if playback_ok {
                        let listen_only = if ctx.mic.is_some() && mic_healthy {
                            false
                        } else {
                            match open_and_bind_mic(
                                &ctx.host,
                                &mut ctx.session,
                                mic_domain,
                                &mut mic_read_buf,
                            ) {
                                Ok(new_mic) => {
                                    if let Some(mut old) = ctx.mic.replace(new_mic) {
                                        let _ = old.port.stop();
                                    }
                                    mic_healthy = true;
                                    false
                                }
                                Err(reason) => {
                                    last_error = Some(reason.clone());
                                    emit_event(&ctx.sink, EngineEvent::CaptureDegraded { reason });
                                    true
                                }
                            }
                        };
                        let next_state = EngineLifecycleState::Active { listen_only };
                        if !listen_only {
                            last_error = None;
                        }
                        if ctx.lifecycle != next_state {
                            ctx.lifecycle = next_state;
                            emit_event(&ctx.sink, EngineEvent::LifecycleChanged(next_state));
                        }
                        force_telemetry = true;
                    }
                }
                EngineCommand::DetachSession => {
                    mic_reopen = None;
                    playback_reopen = None;
                    if let Some(mut old_mic) = ctx.mic.take() {
                        let _ = old_mic.port.stop();
                    }
                    mic_healthy = false;
                    if let Some(mut old_desk) = desktop.take() {
                        let _ = old_desk.port.stop();
                        desktop_target = None;
                        if let Ok(tail) = ctx.session.stop_desktop_capture() {
                            for pkt in tail {
                                emit_outbound(pkt, &ctx.sink, &ctx.outbound_tx);
                            }
                        }
                        emit_event(&ctx.sink, EngineEvent::DesktopCaptureEnded { reason: None });
                    }
                    ctx.session.clear_remote_sources();
                    if ctx.lifecycle != EngineLifecycleState::Standby {
                        ctx.lifecycle = EngineLifecycleState::Standby;
                        emit_event(
                            &ctx.sink,
                            EngineEvent::LifecycleChanged(EngineLifecycleState::Standby),
                        );
                    }
                    if ctx.playback.is_some() && !ctx.session.has_active_cue_audio() {
                        standby_idle_since = Some(Instant::now());
                    }
                    force_telemetry = true;
                }
                EngineCommand::UpdateSettings(next) => match ctx.session.update_settings(next) {
                    Ok(outcome) => {
                        let mut cmd_err: Option<String> = None;
                        if outcome.reopen_input_device {
                            mic_reopen = None;
                            if matches!(ctx.lifecycle, EngineLifecycleState::Active { .. }) {
                                match open_and_bind_mic(
                                    &ctx.host,
                                    &mut ctx.session,
                                    mic_domain,
                                    &mut mic_read_buf,
                                ) {
                                    Ok(new_mic) => {
                                        if let Some(mut old) = ctx.mic.replace(new_mic) {
                                            let _ = old.port.stop();
                                        }
                                        mic_healthy = true;
                                        if ctx.lifecycle
                                            != (EngineLifecycleState::Active { listen_only: false })
                                        {
                                            ctx.lifecycle =
                                                EngineLifecycleState::Active { listen_only: false };
                                            emit_event(
                                                &ctx.sink,
                                                EngineEvent::LifecycleChanged(ctx.lifecycle),
                                            );
                                        }
                                    }
                                    Err(err) => cmd_err = Some(err),
                                }
                            }
                        }
                        if outcome.reopen_output_device {
                            playback_reopen = None;
                            if ctx.playback.is_some()
                                || matches!(ctx.lifecycle, EngineLifecycleState::Active { .. })
                            {
                                match open_and_bind_playback(
                                    &ctx.host,
                                    &mut ctx.session,
                                    &mut render_buf,
                                    &mut ref_read_buf,
                                    &mut pending_render,
                                    &mut pending_offset,
                                ) {
                                    Ok(new_out) => {
                                        if let Some(mut old) = ctx.playback.replace(new_out) {
                                            let _ = old.port.stop();
                                        }
                                        playback_healthy = true;
                                    }
                                    Err(err) => cmd_err = Some(err),
                                }
                            }
                        }
                        if let Some(ref err) = cmd_err {
                            emit_event(&ctx.sink, EngineEvent::Error(err.clone()));
                        }
                        last_error = cmd_err;
                        force_telemetry = true;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        last_error = Some(msg.clone());
                        emit_event(&ctx.sink, EngineEvent::Error(msg));
                        force_telemetry = true;
                    }
                },
                EngineCommand::SetPttActive(active) => {
                    ctx.session.set_ptt_active(active);
                    force_telemetry = true;
                }
                EngineCommand::SetServerMute {
                    voice_muted,
                    desktop_muted,
                } => {
                    ctx.session.set_server_mute(voice_muted, desktop_muted);
                    force_telemetry = true;
                }
                EngineCommand::SetRemoteSourceGain {
                    key,
                    gain,
                    locally_muted,
                } => {
                    if let Err(err) = ctx.session.set_remote_source_gain(key, gain, locally_muted) {
                        let msg = err.to_string();
                        last_error = Some(msg.clone());
                        emit_event(&ctx.sink, EngineEvent::Error(msg));
                    }
                }
                EngineCommand::RemoveRemoteSource(key) => ctx.session.remove_remote_source(key),
                EngineCommand::StartDesktopCapture(target) => {
                    match open_and_bind_desktop(
                        &ctx.host,
                        &mut ctx.session,
                        target.clone(),
                        desktop_domain,
                        &mut desktop_read_buf,
                    ) {
                        Ok(handle) => {
                            if let Some(mut old) = desktop.take() {
                                let _ = old.port.stop();
                            }
                            desktop = Some(handle);
                            desktop_target = Some(target);
                            last_error = None;
                            force_telemetry = true;
                        }
                        Err(msg) => {
                            if let Some(mut old) = desktop.take() {
                                let _ = old.port.stop();
                            }
                            desktop_target = None;
                            let _ = ctx.session.stop_desktop_capture();
                            last_error = Some(msg.clone());
                            emit_event(
                                &ctx.sink,
                                EngineEvent::DesktopCaptureEnded { reason: Some(msg) },
                            );
                            force_telemetry = true;
                        }
                    }
                }
                EngineCommand::StopDesktopCapture => {
                    let was_active = desktop.is_some() || ctx.session.is_desktop_capture_active();
                    if let Some(mut old) = desktop.take() {
                        let _ = old.port.stop();
                    }
                    desktop_target = None;
                    match ctx.session.stop_desktop_capture() {
                        Ok(tail) => {
                            for pkt in tail {
                                emit_outbound(pkt, &ctx.sink, &ctx.outbound_tx);
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            last_error = Some(msg.clone());
                            emit_event(&ctx.sink, EngineEvent::Error(msg));
                        }
                    }
                    if was_active {
                        emit_event(&ctx.sink, EngineEvent::DesktopCaptureEnded { reason: None });
                        force_telemetry = true;
                    }
                }
                EngineCommand::PlayCue { cue, gain } => {
                    standby_idle_since = None;
                    if ctx.playback.is_none() || !playback_healthy {
                        playback_reopen = None;
                        match open_and_bind_playback(
                            &ctx.host,
                            &mut ctx.session,
                            &mut render_buf,
                            &mut ref_read_buf,
                            &mut pending_render,
                            &mut pending_offset,
                        ) {
                            Ok(new_out) => {
                                if let Some(mut old) = ctx.playback.replace(new_out) {
                                    let _ = old.port.stop();
                                }
                                playback_healthy = true;
                            }
                            Err(err) => {
                                last_error = Some(err.clone());
                                emit_event(&ctx.sink, EngineEvent::Error(err));
                                continue;
                            }
                        }
                    }
                    if let Err(err) = ctx.session.play_cue(&cue, gain) {
                        let msg = err.to_string();
                        last_error = Some(msg.clone());
                        emit_event(&ctx.sink, EngineEvent::Error(msg));
                    }
                }
                EngineCommand::SetVoiceBitrateBps(bps) => {
                    if let Err(err) = ctx.session.set_voice_bitrate_bps(bps) {
                        let msg = err.to_string();
                        last_error = Some(msg.clone());
                        emit_event(&ctx.sink, EngineEvent::Error(msg));
                    }
                }
                EngineCommand::SetDesktopBitrateBps(bps) => {
                    if let Err(err) = ctx.session.set_desktop_bitrate_bps(bps) {
                        let msg = err.to_string();
                        last_error = Some(msg.clone());
                        emit_event(&ctx.sink, EngineEvent::Error(msg));
                    }
                }
                EngineCommand::ReopenDevice(direction) => match direction {
                    EngineDeviceDirection::Input => {
                        mic_reopen = None;
                        if matches!(ctx.lifecycle, EngineLifecycleState::Active { .. }) {
                            if mic_healthy
                                && ctx.session.settings().input_device_id.is_none()
                                && is_default_device_unchanged(
                                    &ctx.host,
                                    ctx.mic
                                        .as_ref()
                                        .and_then(|m| m.resolved_device_id.as_deref()),
                                    false,
                                )
                            {
                                continue;
                            }
                            match open_and_bind_mic(
                                &ctx.host,
                                &mut ctx.session,
                                mic_domain,
                                &mut mic_read_buf,
                            ) {
                                Ok(new_mic) => {
                                    if let Some(mut old) = ctx.mic.replace(new_mic) {
                                        let _ = old.port.stop();
                                    }
                                    mic_healthy = true;
                                    if playback_healthy {
                                        last_error = None;
                                    }
                                    let next_state =
                                        EngineLifecycleState::Active { listen_only: false };
                                    if ctx.lifecycle != next_state {
                                        ctx.lifecycle = next_state;
                                        emit_event(
                                            &ctx.sink,
                                            EngineEvent::LifecycleChanged(next_state),
                                        );
                                    }
                                }
                                Err(reason) => {
                                    if let Some(mut old) = ctx.mic.take() {
                                        let _ = old.port.stop();
                                    }
                                    mic_healthy = false;
                                    ctx.session.clear_capture_activity();
                                    last_error = Some(reason.clone());
                                    emit_event(&ctx.sink, EngineEvent::CaptureDegraded { reason });
                                    let next_state =
                                        EngineLifecycleState::Active { listen_only: true };
                                    if ctx.lifecycle != next_state {
                                        ctx.lifecycle = next_state;
                                        emit_event(
                                            &ctx.sink,
                                            EngineEvent::LifecycleChanged(next_state),
                                        );
                                    }
                                }
                            }
                            force_telemetry = true;
                        }
                    }
                    EngineDeviceDirection::Output => {
                        playback_reopen = None;
                        if matches!(ctx.lifecycle, EngineLifecycleState::Standby)
                            && !ctx.session.has_active_cue_audio()
                        {
                            if let Some(mut old) = ctx.playback.take() {
                                let _ = old.port.stop();
                                playback_healthy = false;
                                pending_render.clear();
                                pending_offset = 0;
                                standby_idle_since = None;
                                force_telemetry = true;
                            }
                        } else if ctx.playback.is_some()
                            || matches!(ctx.lifecycle, EngineLifecycleState::Active { .. })
                        {
                            if playback_healthy
                                && ctx.session.settings().output_device_id.is_none()
                                && is_default_device_unchanged(
                                    &ctx.host,
                                    ctx.playback
                                        .as_ref()
                                        .and_then(|p| p.resolved_device_id.as_deref()),
                                    true,
                                )
                            {
                                continue;
                            }
                            match open_and_bind_playback(
                                &ctx.host,
                                &mut ctx.session,
                                &mut render_buf,
                                &mut ref_read_buf,
                                &mut pending_render,
                                &mut pending_offset,
                            ) {
                                Ok(new_out) => {
                                    if let Some(mut old) = ctx.playback.replace(new_out) {
                                        let _ = old.port.stop();
                                    }
                                    playback_healthy = true;
                                    if mic_healthy
                                        || matches!(
                                            ctx.lifecycle,
                                            EngineLifecycleState::Active { listen_only: true }
                                        )
                                    {
                                        last_error = None;
                                    }
                                }
                                Err(err) => {
                                    if (!playback_healthy || ctx.playback.is_none())
                                        && matches!(
                                            ctx.lifecycle,
                                            EngineLifecycleState::Active { .. }
                                        )
                                    {
                                        playback_reopen = Some(DeviceReopenState::schedule_first());
                                    }
                                    last_error = Some(err.clone());
                                    emit_event(&ctx.sink, EngineEvent::Error(err));
                                }
                            }
                            force_telemetry = true;
                        }
                    }
                    EngineDeviceDirection::DesktopLoopback => {
                        if matches!(
                            desktop_target,
                            Some(DesktopCaptureTarget::SystemLoopback {
                                output_device_id: None
                            })
                        ) && desktop.is_some()
                            && !is_default_device_unchanged(
                                &ctx.host,
                                desktop
                                    .as_ref()
                                    .and_then(|d| d.resolved_device_id.as_deref()),
                                true,
                            )
                            && let Ok(new_handle) = open_and_bind_desktop(
                                &ctx.host,
                                &mut ctx.session,
                                DesktopCaptureTarget::SystemLoopback {
                                    output_device_id: None,
                                },
                                desktop_domain,
                                &mut desktop_read_buf,
                            )
                        {
                            if let Some(mut old) = desktop.replace(new_handle) {
                                let _ = old.port.stop();
                            }
                            force_telemetry = true;
                        }
                    }
                },
            }
        }

        // 1.5. Bounded automatic hardware recovery after mid-call `DeviceLost`.
        if matches!(ctx.lifecycle, EngineLifecycleState::Active { .. }) {
            let now = Instant::now();
            if let Some(mut retry) = playback_reopen
                && now >= retry.next_at
            {
                did_work = true;
                match open_and_bind_playback(
                    &ctx.host,
                    &mut ctx.session,
                    &mut render_buf,
                    &mut ref_read_buf,
                    &mut pending_render,
                    &mut pending_offset,
                ) {
                    Ok(new_out) => {
                        if let Some(mut old) = ctx.playback.replace(new_out) {
                            let _ = old.port.stop();
                        }
                        playback_healthy = true;
                        playback_reopen = None;
                        if mic_healthy
                            || matches!(
                                ctx.lifecycle,
                                EngineLifecycleState::Active { listen_only: true }
                            )
                        {
                            last_error = None;
                        }
                        force_telemetry = true;
                    }
                    Err(err) => {
                        last_error = Some(err.clone());
                        if retry.advance() {
                            playback_reopen = Some(retry);
                        } else {
                            playback_reopen = None;
                            emit_event(&ctx.sink, EngineEvent::Error(err));
                            force_telemetry = true;
                        }
                    }
                }
            }
            if let Some(mut retry) = mic_reopen
                && now >= retry.next_at
            {
                did_work = true;
                match open_and_bind_mic(&ctx.host, &mut ctx.session, mic_domain, &mut mic_read_buf)
                {
                    Ok(new_mic) => {
                        if let Some(mut old) = ctx.mic.replace(new_mic) {
                            let _ = old.port.stop();
                        }
                        mic_healthy = true;
                        mic_reopen = None;
                        if playback_healthy {
                            last_error = None;
                        }
                        let next_state = EngineLifecycleState::Active { listen_only: false };
                        if ctx.lifecycle != next_state {
                            ctx.lifecycle = next_state;
                            emit_event(&ctx.sink, EngineEvent::LifecycleChanged(next_state));
                        }
                        force_telemetry = true;
                    }
                    Err(reason) => {
                        last_error = Some(reason.clone());
                        if retry.advance() {
                            mic_reopen = Some(retry);
                        } else {
                            mic_reopen = None;
                            emit_event(&ctx.sink, EngineEvent::CaptureDegraded { reason });
                            let next_state = EngineLifecycleState::Active { listen_only: true };
                            if ctx.lifecycle != next_state {
                                ctx.lifecycle = next_state;
                                emit_event(&ctx.sink, EngineEvent::LifecycleChanged(next_state));
                            }
                            force_telemetry = true;
                        }
                    }
                }
            }
        }

        // 2. Drain inbound remote network packets (ignored while detached in Standby).
        while let Ok(mut pkt) = ctx.inbound_rx.try_recv() {
            if matches!(ctx.lifecycle, EngineLifecycleState::Standby) {
                continue;
            }
            did_work = true;
            let now = elapsed_ns(ctx.origin);
            if pkt.arrival_ns == 0 || pkt.arrival_ns > now {
                pkt.arrival_ns = now;
            }
            if let Err(err) = ctx.session.push_remote_packet(&pkt) {
                let msg = err.to_string();
                last_error = Some(msg.clone());
                emit_event(&ctx.sink, EngineEvent::Error(msg));
            }
        }

        // 3. Feed actual-presented playback reference frames into AEC before processing capture.
        if let Some(play) = ctx.playback.as_mut() {
            let queued_frames = play.port.queued_frames().get();
            let play_sr = u64::from(play.port.format().sample_rate_hz()).max(1);
            if let Some(ref_reader) = play.reference.as_mut() {
                let ref_samples = drain_reference_frames(ref_reader, &mut ref_read_buf);
                if ref_samples > 0 && ctx.mic.is_some() {
                    did_work = true;
                    let queue_ms = ((queued_frames * 1_000) / play_sr).min(500) as u32;
                    if let Err(err) = ctx
                        .session
                        .feed_playback_reference(&ref_read_buf[..ref_samples], queue_ms)
                    {
                        last_error = Some(err.to_string());
                    }
                }
            }
        }

        // 4. Read available microphone frames and emit encoded voice packets.
        let mut mic_lost_reason: Option<String> = None;
        let mut mic_stream_invalidated = false;
        if mic_healthy && let Some(mic) = ctx.mic.as_mut() {
            let port_snap = mic.telemetry.snapshot();
            if port_snap.error_code == PORT_ERROR_STREAM_INVALIDATED {
                mic_stream_invalidated = true;
            } else {
                match mic.port.read_into(&mut mic_read_buf) {
                    Ok(Some(read)) => {
                        did_work = true;
                        let samples =
                            read.frames.get() as usize * usize::from(mic.port.format().channels());
                        if let Err(err) =
                            ctx.session
                                .process_mic_capture(&mic_read_buf[..samples], |pkt| {
                                    emit_outbound(pkt, &ctx.sink, &ctx.outbound_tx);
                                })
                        {
                            ctx.session.clear_capture_activity();
                            let msg = err.to_string();
                            if last_error.as_deref() != Some(msg.as_str()) {
                                emit_event(&ctx.sink, EngineEvent::Error(msg.clone()));
                            }
                            last_error = Some(msg);
                            force_telemetry = true;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if mic.telemetry.snapshot().error_code == PORT_ERROR_STREAM_INVALIDATED {
                            mic_stream_invalidated = true;
                        } else {
                            mic_lost_reason = Some(err.to_string());
                        }
                    }
                }
            }
        }
        if mic_stream_invalidated {
            if ctx.session.settings().input_device_id.is_none()
                && matches!(ctx.lifecycle, EngineLifecycleState::Active { .. })
            {
                if let Some(mut dead) = ctx.mic.take() {
                    let _ = dead.port.stop();
                }
                match open_and_bind_mic(&ctx.host, &mut ctx.session, mic_domain, &mut mic_read_buf)
                {
                    Ok(new_mic) => {
                        ctx.mic = Some(new_mic);
                        mic_healthy = true;
                        mic_reopen = None;
                        did_work = true;
                        if playback_healthy {
                            last_error = None;
                        }
                        force_telemetry = true;
                    }
                    Err(err) => {
                        mic_lost_reason = Some(err);
                    }
                }
            } else {
                mic_lost_reason = Some("microphone stream invalidated".into());
            }
        }
        if let Some(reason) = mic_lost_reason {
            if let Some(mut dead) = ctx.mic.take() {
                let _ = dead.port.stop();
            }
            mic_healthy = false;
            ctx.session.clear_capture_activity();
            if matches!(ctx.lifecycle, EngineLifecycleState::Active { .. }) {
                mic_reopen = Some(DeviceReopenState::schedule_first());
            }
            last_error = Some(reason.clone());
            emit_event(
                &ctx.sink,
                EngineEvent::DeviceLost {
                    direction: EngineDeviceDirection::Input,
                    reason,
                },
            );
            force_telemetry = true;
        }

        // 5. Read available desktop loopback frames and emit encoded desktop packets.
        let mut desktop_failed_reason: Option<String> = None;
        let mut desktop_stream_invalidated = false;
        if let Some(desk) = desktop.as_mut() {
            if desk.telemetry.snapshot().error_code == PORT_ERROR_STREAM_INVALIDATED {
                desktop_stream_invalidated = true;
            } else {
                match desk.port.read_into(&mut desktop_read_buf) {
                    Ok(Some(read)) => {
                        did_work = true;
                        let samples =
                            read.frames.get() as usize * usize::from(desk.port.format().channels());
                        if let Err(err) = ctx.session.process_desktop_capture(
                            &desktop_read_buf[..samples],
                            |pkt| {
                                emit_outbound(pkt, &ctx.sink, &ctx.outbound_tx);
                            },
                        ) {
                            last_error = Some(err.to_string());
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if desk.telemetry.snapshot().error_code == PORT_ERROR_STREAM_INVALIDATED {
                            desktop_stream_invalidated = true;
                        } else {
                            desktop_failed_reason = Some(err.to_string());
                        }
                    }
                }
            }
        }
        if desktop_stream_invalidated {
            if matches!(
                desktop_target,
                Some(DesktopCaptureTarget::SystemLoopback {
                    output_device_id: None
                })
            ) {
                if let Some(mut old) = desktop.take() {
                    let _ = old.port.stop();
                }
                match open_and_bind_desktop(
                    &ctx.host,
                    &mut ctx.session,
                    DesktopCaptureTarget::SystemLoopback {
                        output_device_id: None,
                    },
                    desktop_domain,
                    &mut desktop_read_buf,
                ) {
                    Ok(new_handle) => {
                        desktop = Some(new_handle);
                        did_work = true;
                        force_telemetry = true;
                    }
                    Err(err) => {
                        desktop_failed_reason = Some(err);
                    }
                }
            } else {
                desktop_failed_reason = Some("desktop audio capture stream invalidated".into());
            }
        }
        if let Some(reason) = desktop_failed_reason {
            if let Some(mut old) = desktop.take() {
                let _ = old.port.stop();
            }
            desktop_target = None;
            if let Ok(tail) = ctx.session.stop_desktop_capture() {
                for pkt in tail {
                    emit_outbound(pkt, &ctx.sink, &ctx.outbound_tx);
                }
            }
            last_error = Some(reason.clone());
            emit_event(
                &ctx.sink,
                EngineEvent::DesktopCaptureEnded {
                    reason: Some(reason),
                },
            );
            force_telemetry = true;
        }

        // 6. Pace playback rendering around the prebuffer watermark (20..30 ms) rather than
        //    stuffing the entire 80 ms ring, minimizing latency and keeping AEC delay accurate.
        let mut playback_lost_reason: Option<String> = None;
        let mut playback_stream_invalidated = false;
        if playback_healthy && let Some(play) = ctx.playback.as_mut() {
            let port_snap = play.telemetry.snapshot();
            if port_snap.error_code == PORT_ERROR_STREAM_INVALIDATED {
                playback_stream_invalidated = true;
            } else if port_snap.error_code != 0 || port_snap.stopped {
                // Detect callback-side stream failure even when the playback ring is full and
                // stalled (meaning `queued_frames > low_water_frames` would otherwise skip writes).
                playback_lost_reason = Some(format!(
                    "audio playback stream lost (error_code={}, stopped={})",
                    port_snap.error_code, port_snap.stopped
                ));
            }
            let out_fmt = play.port.format();
            let out_channels = usize::from(out_fmt.channels());
            let low_water_frames =
                u64::from(out_fmt.sample_rate_hz()) * u64::from(PLAYBACK_PREBUFFER_MS) / 1_000;
            if !playback_stream_invalidated
                && playback_lost_reason.is_none()
                && pending_offset < pending_render.len()
            {
                match play.port.write(&pending_render[pending_offset..]) {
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
                        if play.telemetry.snapshot().error_code == PORT_ERROR_STREAM_INVALIDATED {
                            playback_stream_invalidated = true;
                        } else {
                            playback_lost_reason = Some(err.to_string());
                        }
                    }
                }
            }
            let should_render_more = match ctx.lifecycle {
                EngineLifecycleState::Active { .. } => true,
                EngineLifecycleState::Standby => ctx.session.has_active_cue_audio(),
            };
            if !playback_stream_invalidated
                && playback_lost_reason.is_none()
                && playback_healthy
                && should_render_more
                && pending_offset >= pending_render.len()
                && play.port.queued_frames().get() <= low_water_frames
            {
                let now_ns = elapsed_ns(ctx.origin);
                match ctx.session.render_block(&mut render_buf, now_ns) {
                    Ok(()) => match play.port.write(&render_buf) {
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
                            if play.telemetry.snapshot().error_code == PORT_ERROR_STREAM_INVALIDATED
                            {
                                playback_stream_invalidated = true;
                            } else {
                                playback_lost_reason = Some(err.to_string());
                            }
                        }
                    },
                    Err(err) => last_error = Some(err.to_string()),
                }
            }
        }
        if playback_stream_invalidated {
            if ctx.session.settings().output_device_id.is_none() {
                if let Some(mut dead) = ctx.playback.take() {
                    let _ = dead.port.stop();
                }
                pending_render.clear();
                pending_offset = 0;
                if matches!(ctx.lifecycle, EngineLifecycleState::Standby)
                    && !ctx.session.has_active_cue_audio()
                {
                    playback_healthy = false;
                    standby_idle_since = None;
                    force_telemetry = true;
                } else {
                    match open_and_bind_playback(
                        &ctx.host,
                        &mut ctx.session,
                        &mut render_buf,
                        &mut ref_read_buf,
                        &mut pending_render,
                        &mut pending_offset,
                    ) {
                        Ok(new_out) => {
                            ctx.playback = Some(new_out);
                            playback_healthy = true;
                            playback_reopen = None;
                            did_work = true;
                            if mic_healthy
                                || matches!(
                                    ctx.lifecycle,
                                    EngineLifecycleState::Active { listen_only: true }
                                )
                            {
                                last_error = None;
                            }
                            force_telemetry = true;
                        }
                        Err(err) => {
                            playback_lost_reason = Some(err);
                        }
                    }
                }
            } else {
                playback_lost_reason = Some("audio playback stream invalidated".into());
            }
        }
        if let Some(reason) = playback_lost_reason {
            if let Some(mut dead) = ctx.playback.take() {
                let _ = dead.port.stop();
            }
            playback_healthy = false;
            pending_render.clear();
            pending_offset = 0;
            if matches!(ctx.lifecycle, EngineLifecycleState::Active { .. }) {
                playback_reopen = Some(DeviceReopenState::schedule_first());
            }
            last_error = Some(reason.clone());
            emit_event(
                &ctx.sink,
                EngineEvent::DeviceLost {
                    direction: EngineDeviceDirection::Output,
                    reason,
                },
            );
            force_telemetry = true;
        }

        // Release lazy Standby playback stream cleanly once UI sound cues finish and idle grace elapses.
        if matches!(ctx.lifecycle, EngineLifecycleState::Standby)
            && let Some(play) = ctx.playback.as_ref()
        {
            let playback_idle = !ctx.session.has_active_cue_audio()
                && pending_offset >= pending_render.len()
                && (!playback_healthy || play.port.queued_frames().get() == 0);
            if playback_idle {
                let since = *standby_idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= STANDBY_PLAYBACK_IDLE_GRACE {
                    if let Some(mut old) = ctx.playback.take() {
                        let _ = old.port.stop();
                    }
                    playback_healthy = false;
                    standby_idle_since = None;
                    force_telemetry = true;
                }
            } else {
                standby_idle_since = None;
            }
        }

        // 7. Publish latest-only telemetry snapshot (~30 Hz while running or on state changes).
        if force_telemetry || last_telemetry_publish.elapsed() >= Duration::from_millis(30) {
            last_telemetry_publish = Instant::now();
            publish_telemetry(
                &ctx.session,
                ctx.lifecycle,
                ctx.mic.as_ref(),
                ctx.playback.as_ref(),
                desktop.as_ref(),
                &last_error,
                &ctx.telemetry_out,
                &ctx.sink,
            );
        }

        if !did_work
            && !ctx.stop.load(Ordering::Acquire)
            && let Ok(guard) = ctx.wakeup.0.lock()
            && *guard == wake_seq
            && !ctx.stop.load(Ordering::Acquire)
        {
            if matches!(ctx.lifecycle, EngineLifecycleState::Standby) && ctx.playback.is_none() {
                // Zero-CPU idle park when in Standby with no active cue playback stream.
                drop(ctx.wakeup.1.wait(guard));
            } else {
                drop(ctx.wakeup.1.wait_timeout(guard, WORKER_POLL_INTERVAL));
            }
        }
    }

    if let Some(mut mic) = ctx.mic.take() {
        let _ = mic.port.stop();
    }
    if let Some(mut play) = ctx.playback.take() {
        let _ = play.port.stop();
    }
    if let Some(mut desk) = desktop.take() {
        let _ = desk.port.stop();
    }
}

#[derive(Debug, Clone, Copy)]
struct DeviceReopenState {
    attempt: usize,
    next_at: Instant,
}

impl DeviceReopenState {
    fn schedule_first() -> Self {
        Self {
            attempt: 0,
            next_at: Instant::now() + DEVICE_REOPEN_BACKOFFS[0],
        }
    }

    fn advance(&mut self) -> bool {
        self.attempt += 1;
        if let Some(&delay) = DEVICE_REOPEN_BACKOFFS.get(self.attempt) {
            self.next_at = Instant::now() + delay;
            true
        } else {
            false
        }
    }
}

fn open_and_bind_mic(
    host: &Arc<dyn AudioHost>,
    session: &mut VoiceSessionCore,
    mic_domain: ClockDomain,
    mic_read_buf: &mut Vec<f32>,
) -> Result<CaptureHandle, String> {
    let preferred = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Mono).expect("valid");
    let mut new_mic = host
        .open_microphone(
            session.settings().input_device_id.as_deref(),
            preferred,
            CAPTURE_QUEUE_MS,
            mic_domain,
        )
        .map_err(|e| e.to_string())?;
    if let Err(err) = session.set_mic_input_format(new_mic.port.format()) {
        let _ = new_mic.port.stop();
        return Err(err.to_string());
    }
    mic_read_buf.resize(block_samples(new_mic.port.format(), 20), 0.0);
    Ok(new_mic)
}

fn open_and_bind_playback(
    host: &Arc<dyn AudioHost>,
    session: &mut VoiceSessionCore,
    render_buf: &mut Vec<f32>,
    ref_read_buf: &mut Vec<f32>,
    pending_render: &mut Vec<f32>,
    pending_offset: &mut usize,
) -> Result<PlaybackHandle, String> {
    let preferred = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo).expect("valid");
    let mut new_out = host
        .open_playback(
            session.settings().output_device_id.as_deref(),
            preferred,
            PLAYBACK_QUEUE_MS,
            PLAYBACK_PREBUFFER_MS,
        )
        .map_err(|e| e.to_string())?;
    if let Err(err) = session.set_playback_format(new_out.port.format()) {
        let _ = new_out.port.stop();
        return Err(err.to_string());
    }
    let fmt = new_out.port.format();
    render_buf.resize(block_samples(fmt, 10), 0.0);
    ref_read_buf.resize(block_samples(fmt, 20), 0.0);
    pending_render.clear();
    *pending_offset = 0;
    if let Some(ref_reader) = new_out.reference.as_mut() {
        while ref_reader.pop().is_some() {}
    }
    Ok(new_out)
}

#[allow(clippy::too_many_arguments)]
fn publish_telemetry(
    session: &VoiceSessionCore,
    lifecycle: EngineLifecycleState,
    mic: Option<&CaptureHandle>,
    playback: Option<&PlaybackHandle>,
    desktop: Option<&CaptureHandle>,
    last_error: &Option<String>,
    telemetry_out: &Arc<RwLock<EngineTelemetry>>,
    sink: &Option<Arc<dyn EngineEventSink>>,
) {
    let mut snap = session.telemetry();
    snap.lifecycle = lifecycle;
    snap.capture_port = mic.map(|m| m.telemetry.snapshot());
    snap.playback_port = playback.map(|p| p.telemetry.snapshot());
    snap.desktop_port = desktop.map(|d| d.telemetry.snapshot());
    snap.last_error = last_error.clone();
    if let Ok(mut guard) = telemetry_out.write() {
        *guard = snap.clone();
    }
    if let Some(sink) = sink {
        sink.on_telemetry(snap);
    }
}

fn emit_outbound(
    packet: OutboundPacket,
    sink: &Option<Arc<dyn EngineEventSink>>,
    outbound_tx: &mpsc::SyncSender<OutboundPacket>,
) {
    if let Some(sink) = sink {
        sink.on_outbound_packet(packet);
    } else {
        let _ = outbound_tx.try_send(packet);
    }
}

fn emit_event(sink: &Option<Arc<dyn EngineEventSink>>, event: EngineEvent) {
    if let Some(sink) = sink {
        sink.on_event(event);
    }
}

fn notify_worker(wakeup: &(Mutex<u64>, Condvar)) {
    if let Ok(mut seq) = wakeup.0.lock() {
        *seq = seq.wrapping_add(1);
        wakeup.1.notify_one();
    }
}

fn elapsed_ns(origin: Instant) -> u64 {
    origin.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn is_default_device_unchanged(
    host: &Arc<dyn AudioHost>,
    current_resolved: Option<&str>,
    output: bool,
) -> bool {
    let Some(current) = current_resolved else {
        return false;
    };
    host.default_device_id(output).as_deref() == Some(current)
}

fn open_and_bind_desktop(
    host: &Arc<dyn AudioHost>,
    session: &mut VoiceSessionCore,
    target: DesktopCaptureTarget,
    desktop_domain: ClockDomain,
    desktop_read_buf: &mut Vec<f32>,
) -> Result<CaptureHandle, String> {
    let preferred = AudioFormat::new(PREFERRED_RATE_HZ, ChannelLayout::Stereo).expect("valid");
    let mut handle = open_desktop_stream(host, target, preferred, desktop_domain)
        .map_err(|err| err.to_string())?;
    let fmt = handle.port.format();
    if let Err(err) = session.start_desktop_capture(fmt) {
        let _ = handle.port.stop();
        return Err(err.to_string());
    }
    desktop_read_buf.resize(block_samples(fmt, 20), 0.0);
    Ok(handle)
}

fn open_desktop_stream(
    host: &Arc<dyn AudioHost>,
    target: DesktopCaptureTarget,
    preferred: AudioFormat,
    domain: ClockDomain,
) -> Result<CaptureHandle, EngineError> {
    Ok(host.open_desktop_capture(target, preferred, CAPTURE_QUEUE_MS, domain)?)
}

fn block_samples(format: AudioFormat, ms: u16) -> usize {
    ((u64::from(format.sample_rate_hz()) * u64::from(ms)) / 1_000).max(1) as usize
        * usize::from(format.channels())
}

fn drain_reference_frames(reader: &mut FrameReader, out: &mut [f32]) -> usize {
    let channels = usize::from(reader.format().channels());
    let mut written = 0_usize;
    while written + channels <= out.len() {
        let Some(frame) = reader.pop() else {
            break;
        };
        out[written..written + channels].copy_from_slice(&frame.samples[..channels]);
        written += channels;
    }
    written
}
