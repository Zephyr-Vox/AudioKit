//! Cross-platform audio device host and desktop-capture backend abstractions.
//!
//! Windows implements native microphone/playback streams via CPAL and desktop loopback via
//! WASAPI endpoint & process-tree loopback. macOS (CoreAudio Process Tap) and Linux (PipeWire)
//! desktop capture plug into the exact same [`AudioHost`] trait cleanly later.

use crate::ports::{
    self, CaptureIngress, DeviceFrame, FrameReader, FrameWriter, PlaybackEgress, PortTelemetry,
};
use audiokit::backend::{CapturePort, CaptureRead, PlaybackPort};
use audiokit::{
    AudioError, AudioFormat, AudioResult, ClockDomain, ClockTimestamp, SampleFrames,
    TimestampQuality,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Platform-neutral description of one enumerated audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceDescriptor {
    /// Stable platform endpoint identifier.
    pub id: String,
    /// Human-readable device name.
    pub name: String,
    /// Whether this endpoint supports audio capture.
    pub input: bool,
    /// Whether this endpoint supports audio playback.
    pub output: bool,
    /// Whether this is the current system default input endpoint.
    pub default_input: bool,
    /// Whether this is the current system default output endpoint.
    pub default_output: bool,
}

#[cfg(feature = "native-cpal")]
impl From<crate::cpal::AudioDeviceInfo> for DeviceDescriptor {
    fn from(value: crate::cpal::AudioDeviceInfo) -> Self {
        Self {
            id: value.id,
            name: value.name,
            input: value.input,
            output: value.output,
            default_input: value.default_input,
            default_output: value.default_output,
        }
    }
}

/// Target selector for local desktop/application audio loopback capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DesktopCaptureTarget {
    /// Captures the full audio mix of an output device endpoint (`None` = system default output).
    SystemLoopback {
        /// Optional output device identifier.
        output_device_id: Option<String>,
    },
    /// Captures (or excludes) a single target OS process tree (Windows 10 20348+ WASAPI loopback,
    /// future macOS CoreAudio Process Tap / Linux PipeWire stream capture).
    ProcessTree {
        /// Non-zero OS process identifier (must not be the voice client's own PID).
        process_id: u32,
        /// `true` captures only the target process tree; `false` captures all other audio.
        include_tree: bool,
    },
}

/// Runtime capability summary for desktop audio capture on the current OS/build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DesktopCaptureCapabilities {
    /// Whether full output-endpoint loopback capture is supported.
    pub system_loopback: bool,
    /// Whether per-process / per-application loopback capture is supported.
    pub process_loopback: bool,
    /// Short human-readable platform backend note.
    pub platform_note: &'static str,
}

/// Errors returned by [`AudioHost`] device discovery and stream opening.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AudioHostError {
    /// OS privacy permission denied access to microphone or system audio.
    #[error("audio permission denied: {0}")]
    PermissionDenied(String),
    /// Requested device or target process is unavailable.
    #[error("audio device or source unavailable: {0}")]
    Unavailable(String),
    /// Requested format or queue parameter is unsupported.
    #[error("unsupported audio configuration: {0}")]
    UnsupportedConfig(String),
    /// Feature or capture mode is not supported on this platform/build.
    #[error("unsupported on this platform: {0}")]
    UnsupportedPlatform(String),
    /// Unclassified host backend failure.
    #[error("audio host backend error: {0}")]
    Backend(String),
}

#[cfg(feature = "native-cpal")]
impl From<crate::cpal::NativeAudioError> for AudioHostError {
    fn from(error: crate::cpal::NativeAudioError) -> Self {
        match error {
            crate::cpal::NativeAudioError::PermissionDenied { direction } => {
                Self::PermissionDenied(format!("{direction} access denied"))
            }
            crate::cpal::NativeAudioError::DeviceUnavailable { direction, detail } => {
                Self::Unavailable(format!("{direction}: {detail}"))
            }
            crate::cpal::NativeAudioError::UnsupportedConfig(msg) => Self::UnsupportedConfig(msg),
            crate::cpal::NativeAudioError::UnsupportedPlatform(msg) => {
                Self::UnsupportedPlatform(msg)
            }
            crate::cpal::NativeAudioError::Backend(msg) => Self::Backend(msg),
        }
    }
}

/// Opened capture port paired with its callback-safe telemetry handle.
pub struct CaptureHandle {
    /// Worker-owned nonblocking PCM capture port.
    pub port: Box<dyn CapturePort>,
    /// Lock-free atomic callback/port telemetry.
    pub telemetry: Arc<PortTelemetry>,
}

/// Opened playback port paired with its actual-consumed AEC reference stream and telemetry.
pub struct PlaybackHandle {
    /// Worker-owned nonblocking PCM playback port.
    pub port: Box<dyn PlaybackPort>,
    /// Actual-presented post-conversion playback reference frames for AEC.
    pub reference: Option<FrameReader>,
    /// Lock-free atomic callback/port telemetry.
    pub telemetry: Arc<PortTelemetry>,
}

/// Platform-agnostic factory for audio device enumeration and stream creation.
pub trait AudioHost: Send + Sync {
    /// Enumerates currently available input and output audio endpoints.
    fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, AudioHostError>;

    /// Reports desktop audio loopback support for this host/OS.
    fn desktop_capabilities(&self) -> DesktopCaptureCapabilities;

    /// Opens a microphone capture stream on `device_id` (`None` = system default input).
    fn open_microphone(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: ClockDomain,
    ) -> Result<CaptureHandle, AudioHostError>;

    /// Opens a speaker/headphone playback stream on `device_id` (`None` = system default output).
    fn open_playback(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        prebuffer_ms: u16,
    ) -> Result<PlaybackHandle, AudioHostError>;

    /// Opens a desktop or per-process audio loopback capture stream.
    fn open_desktop_capture(
        &self,
        target: DesktopCaptureTarget,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: ClockDomain,
    ) -> Result<CaptureHandle, AudioHostError>;
}

/// Production native audio host backed by CPAL and OS-specific loopback backends.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeAudioHost;

impl AudioHost for NativeAudioHost {
    fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, AudioHostError> {
        #[cfg(feature = "native-cpal")]
        {
            Ok(crate::cpal::list_devices()?
                .into_iter()
                .map(DeviceDescriptor::from)
                .collect())
        }
        #[cfg(not(feature = "native-cpal"))]
        {
            Err(AudioHostError::UnsupportedPlatform(
                "audiokit-platform built without `native-cpal` feature".into(),
            ))
        }
    }

    fn desktop_capabilities(&self) -> DesktopCaptureCapabilities {
        #[cfg(all(windows, feature = "windows-process-loopback"))]
        {
            DesktopCaptureCapabilities {
                system_loopback: true,
                process_loopback: true,
                platform_note: "Windows WASAPI endpoint & process-tree loopback",
            }
        }
        #[cfg(all(
            windows,
            feature = "native-cpal",
            not(feature = "windows-process-loopback")
        ))]
        {
            DesktopCaptureCapabilities {
                system_loopback: true,
                process_loopback: false,
                platform_note: "Windows WASAPI endpoint loopback (process loopback feature disabled)",
            }
        }
        #[cfg(target_os = "macos")]
        {
            DesktopCaptureCapabilities {
                system_loopback: false,
                process_loopback: false,
                platform_note: "macOS CoreAudio Process Tap backend reserved (not yet implemented)",
            }
        }
        #[cfg(target_os = "linux")]
        {
            DesktopCaptureCapabilities {
                system_loopback: false,
                process_loopback: false,
                platform_note: "Linux PipeWire desktop loopback backend reserved (not yet implemented)",
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "linux",
            all(windows, feature = "native-cpal")
        )))]
        {
            DesktopCaptureCapabilities {
                system_loopback: false,
                process_loopback: false,
                platform_note: "Native desktop loopback unavailable in this build",
            }
        }
    }

    fn open_microphone(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: ClockDomain,
    ) -> Result<CaptureHandle, AudioHostError> {
        #[cfg(feature = "native-cpal")]
        {
            let capture = crate::cpal::CpalCapture::open(
                device_id,
                crate::cpal::DeviceDirection::Input,
                preferred,
                queue_ms,
                domain,
            )?;
            let telemetry = capture.telemetry();
            Ok(CaptureHandle {
                port: Box::new(capture),
                telemetry,
            })
        }
        #[cfg(not(feature = "native-cpal"))]
        {
            let _ = (device_id, preferred, queue_ms, domain);
            Err(AudioHostError::UnsupportedPlatform(
                "audiokit-platform built without `native-cpal` feature".into(),
            ))
        }
    }

    fn open_playback(
        &self,
        device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        prebuffer_ms: u16,
    ) -> Result<PlaybackHandle, AudioHostError> {
        #[cfg(feature = "native-cpal")]
        {
            let mut playback =
                crate::cpal::CpalPlayback::open(device_id, preferred, queue_ms, prebuffer_ms)?;
            let reference = playback.take_reference();
            let telemetry = playback.telemetry();
            Ok(PlaybackHandle {
                port: Box::new(playback),
                reference,
                telemetry,
            })
        }
        #[cfg(not(feature = "native-cpal"))]
        {
            let _ = (device_id, preferred, queue_ms, prebuffer_ms);
            Err(AudioHostError::UnsupportedPlatform(
                "audiokit-platform built without `native-cpal` feature".into(),
            ))
        }
    }

    fn open_desktop_capture(
        &self,
        target: DesktopCaptureTarget,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: ClockDomain,
    ) -> Result<CaptureHandle, AudioHostError> {
        match target {
            DesktopCaptureTarget::SystemLoopback { output_device_id } => {
                #[cfg(all(windows, feature = "native-cpal"))]
                {
                    let capture = crate::cpal::CpalCapture::open(
                        output_device_id.as_deref(),
                        crate::cpal::DeviceDirection::Output,
                        preferred,
                        queue_ms,
                        domain,
                    )?;
                    let telemetry = capture.telemetry();
                    Ok(CaptureHandle {
                        port: Box::new(capture),
                        telemetry,
                    })
                }
                #[cfg(not(all(windows, feature = "native-cpal")))]
                {
                    let _ = (output_device_id, preferred, queue_ms, domain);
                    Err(AudioHostError::UnsupportedPlatform(
                        self.desktop_capabilities().platform_note.to_owned(),
                    ))
                }
            }
            DesktopCaptureTarget::ProcessTree {
                process_id,
                include_tree,
            } => {
                #[cfg(all(windows, feature = "windows-process-loopback"))]
                {
                    let capture = crate::wasapi_process::WasapiProcessCapture::open_with_domain(
                        process_id,
                        include_tree,
                        preferred,
                        queue_ms,
                        domain,
                    )?;
                    let telemetry = capture.telemetry();
                    Ok(CaptureHandle {
                        port: Box::new(capture),
                        telemetry,
                    })
                }
                #[cfg(not(all(windows, feature = "windows-process-loopback")))]
                {
                    let _ = (process_id, include_tree, preferred, queue_ms, domain);
                    Err(AudioHostError::UnsupportedPlatform(
                        self.desktop_capabilities().platform_note.to_owned(),
                    ))
                }
            }
        }
    }
}

/// Callback-side virtual port adapter implementing [`CapturePort`] over [`FrameReader`].
pub struct VirtualCapturePort {
    reader: FrameReader,
    pending: Option<DeviceFrame>,
    next_position: Option<u64>,
    domain: ClockDomain,
}

impl VirtualCapturePort {
    /// Wraps a worker-side [`FrameReader`] as a [`CapturePort`].
    pub fn new(reader: FrameReader, domain: ClockDomain) -> Self {
        Self {
            reader,
            pending: None,
            next_position: None,
            domain,
        }
    }
}

impl CapturePort for VirtualCapturePort {
    fn format(&self) -> AudioFormat {
        self.reader.format()
    }

    fn read_into(&mut self, output: &mut [f32]) -> AudioResult<Option<CaptureRead>> {
        let format = self.reader.format();
        format.frames_in(output.len())?;
        if output.is_empty() {
            return Ok(None);
        }
        if self.reader.telemetry().snapshot().error_code != 0 {
            return Err(AudioError::DeviceLost(
                "virtual capture port reported terminal error".into(),
            ));
        }
        let Some(first) = self.pending.take().or_else(|| self.reader.pop()) else {
            return Ok(None);
        };
        let gap = self
            .next_position
            .map(|p| first.sample_position.saturating_sub(p))
            .unwrap_or(0);
        let channels = usize::from(format.channels());
        output[..channels].copy_from_slice(&first.samples[..channels]);
        let mut frames = 1_u64;
        let mut next = first.sample_position.wrapping_add(1);
        for destination in output[channels..].chunks_exact_mut(channels) {
            let Some(frame) = self.reader.pop() else {
                break;
            };
            if frame.sample_position != next || frame.flags.discontinuity {
                self.pending = Some(frame);
                break;
            }
            destination.copy_from_slice(&frame.samples[..channels]);
            frames += 1;
            next = next.wrapping_add(1);
        }
        self.next_position = Some(next);
        Ok(Some(CaptureRead {
            frames: SampleFrames::new(frames),
            gap_before: SampleFrames::new(gap),
            timestamp: ClockTimestamp {
                domain: self.domain,
                sample_position: first.sample_position,
                monotonic_ns: first.host_handoff_ns,
                quality: if first.host_handoff_ns.is_some() {
                    TimestampQuality::Estimated
                } else {
                    TimestampQuality::Unavailable
                },
                uncertainty_ns: None,
            },
        }))
    }

    fn stop(&mut self) -> AudioResult<()> {
        self.reader.telemetry().stop();
        Ok(())
    }
}

/// Callback-side virtual port adapter implementing [`PlaybackPort`] over [`FrameWriter`].
pub struct VirtualPlaybackPort {
    writer: FrameWriter,
}

impl VirtualPlaybackPort {
    /// Wraps a worker-side [`FrameWriter`] as a [`PlaybackPort`].
    pub fn new(writer: FrameWriter) -> Self {
        Self { writer }
    }
}

impl PlaybackPort for VirtualPlaybackPort {
    fn format(&self) -> AudioFormat {
        self.writer.format()
    }

    fn write(&mut self, pcm: &[f32]) -> AudioResult<SampleFrames> {
        if self.writer.telemetry().snapshot().error_code != 0 {
            return Err(AudioError::DeviceLost(
                "virtual playback port reported terminal error".into(),
            ));
        }
        self.writer.write(pcm)
    }

    fn presented_frames(&self) -> SampleFrames {
        SampleFrames::new(self.writer.telemetry().snapshot().device_frames)
    }

    fn queued_frames(&self) -> SampleFrames {
        SampleFrames::new(self.writer.queued_frames() as u64)
    }

    fn stop(&mut self) -> AudioResult<()> {
        self.writer.telemetry().stop();
        Ok(())
    }
}

/// Deterministic headless [`AudioHost`] backed by [`ports::capture_pair`] / [`ports::playback_pair`].
///
/// Enables full-duplex engine testing on Linux/CI without any hardware sound card.
pub struct VirtualAudioHost {
    devices: Vec<DeviceDescriptor>,
    mic_ingresses: Mutex<VecDeque<CaptureIngress>>,
    desktop_ingresses: Mutex<VecDeque<CaptureIngress>>,
    playback_egresses: Mutex<VecDeque<PlaybackEgress>>,
}

impl Default for VirtualAudioHost {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualAudioHost {
    /// Creates a virtual host exposing one default virtual microphone and speaker.
    pub fn new() -> Self {
        Self {
            devices: vec![
                DeviceDescriptor {
                    id: "virtual:mic".into(),
                    name: "Virtual Microphone".into(),
                    input: true,
                    output: false,
                    default_input: true,
                    default_output: false,
                },
                DeviceDescriptor {
                    id: "virtual:speaker".into(),
                    name: "Virtual Speaker".into(),
                    input: false,
                    output: true,
                    default_input: false,
                    default_output: true,
                },
            ],
            mic_ingresses: Mutex::new(VecDeque::new()),
            desktop_ingresses: Mutex::new(VecDeque::new()),
            playback_egresses: Mutex::new(VecDeque::new()),
        }
    }

    /// Takes the callback-side producer for the most recently opened virtual microphone.
    pub fn take_mic_ingress(&self) -> Option<CaptureIngress> {
        self.mic_ingresses.lock().ok()?.pop_front()
    }

    /// Takes the callback-side producer for the most recently opened virtual desktop capture.
    pub fn take_desktop_ingress(&self) -> Option<CaptureIngress> {
        self.desktop_ingresses.lock().ok()?.pop_front()
    }

    /// Takes the callback-side consumer for the most recently opened virtual playback stream.
    pub fn take_playback_egress(&self) -> Option<PlaybackEgress> {
        self.playback_egresses.lock().ok()?.pop_front()
    }
}

impl AudioHost for VirtualAudioHost {
    fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, AudioHostError> {
        Ok(self.devices.clone())
    }

    fn desktop_capabilities(&self) -> DesktopCaptureCapabilities {
        DesktopCaptureCapabilities {
            system_loopback: true,
            process_loopback: true,
            platform_note: "Virtual headless loopback host",
        }
    }

    fn open_microphone(
        &self,
        _device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: ClockDomain,
    ) -> Result<CaptureHandle, AudioHostError> {
        let cap = ((u64::from(preferred.sample_rate_hz()) * u64::from(queue_ms)).div_ceil(1000)
            as usize)
            .max(1);
        let (ingress, reader) = ports::capture_pair(preferred, cap)
            .map_err(|e| AudioHostError::UnsupportedConfig(e.to_string()))?;
        let telemetry = reader.telemetry();
        self.mic_ingresses
            .lock()
            .map_err(|_| AudioHostError::Backend("virtual host mutex poisoned".into()))?
            .push_back(ingress);
        Ok(CaptureHandle {
            port: Box::new(VirtualCapturePort::new(reader, domain)),
            telemetry,
        })
    }

    fn open_playback(
        &self,
        _device_id: Option<&str>,
        preferred: AudioFormat,
        queue_ms: u16,
        prebuffer_ms: u16,
    ) -> Result<PlaybackHandle, AudioHostError> {
        let cap = ((u64::from(preferred.sample_rate_hz()) * u64::from(queue_ms)).div_ceil(1000)
            as usize)
            .max(1);
        let pre = (u64::from(preferred.sample_rate_hz()) * u64::from(prebuffer_ms)).div_ceil(1000)
            as usize;
        let (writer, egress, reference) = ports::playback_pair(preferred, cap, pre)
            .map_err(|e| AudioHostError::UnsupportedConfig(e.to_string()))?;
        let telemetry = writer.telemetry();
        self.playback_egresses
            .lock()
            .map_err(|_| AudioHostError::Backend("virtual host mutex poisoned".into()))?
            .push_back(egress);
        Ok(PlaybackHandle {
            port: Box::new(VirtualPlaybackPort::new(writer)),
            reference: Some(reference),
            telemetry,
        })
    }

    fn open_desktop_capture(
        &self,
        _target: DesktopCaptureTarget,
        preferred: AudioFormat,
        queue_ms: u16,
        domain: ClockDomain,
    ) -> Result<CaptureHandle, AudioHostError> {
        let cap = ((u64::from(preferred.sample_rate_hz()) * u64::from(queue_ms)).div_ceil(1000)
            as usize)
            .max(1);
        let (ingress, reader) = ports::capture_pair(preferred, cap)
            .map_err(|e| AudioHostError::UnsupportedConfig(e.to_string()))?;
        let telemetry = reader.telemetry();
        self.desktop_ingresses
            .lock()
            .map_err(|_| AudioHostError::Backend("virtual host mutex poisoned".into()))?
            .push_back(ingress);
        Ok(CaptureHandle {
            port: Box::new(VirtualCapturePort::new(reader, domain)),
            telemetry,
        })
    }
}
