//! High-level duplex audio engine composing AudioKit DSP, Opus, Sonora APM, and native ports.
//!
//! Designed for direct integration into desktop client runtimes (such as ZephyrVox `DesktopNative`):
//! - [`VoiceSessionCore`] provides a deterministic, synchronous, zero-thread-dependency duplex DSP
//!   session ideal for unit/QA testing and custom worker loops.
//! - [`AudioEngine`] provides a thread-safe, fire-and-forget runtime handle owning a dedicated
//!   audio worker thread over any [`audiokit_platform::host::AudioHost`] (native hardware or
//!   [`audiokit_platform::host::VirtualAudioHost`]).

pub mod config;
pub mod cue;
pub mod engine;
pub mod session;

pub use audiokit_platform::host::{
    AudioHost, AudioHostError, DesktopCaptureCapabilities, DesktopCaptureTarget, DeviceDescriptor,
    NativeAudioHost, VirtualAudioHost,
};
pub use config::{
    AiNoiseSuppressionMode, EngineAudioSettings, EngineCommand, EngineDeviceDirection, EngineError,
    EngineEvent, EngineEventSink, EngineLifecycleState, EngineTelemetry, InboundPacket, InputMode,
    OutboundPacket, SoundCuePcm, VoiceDspSettings,
};
pub use engine::AudioEngine;
pub use session::{SettingsUpdateOutcome, VoiceSessionCore};
