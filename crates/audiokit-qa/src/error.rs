//! Structured error types for the AudioKit QA and profiling suite.

use thiserror::Error;

/// Errors returned by QA scenarios, signal oracles, baseline diffing, or hardware probes.
#[derive(Debug, Error)]
pub enum QaError {
    /// Core AudioKit processing or graph failure.
    #[error("audiokit error: {0}")]
    Audio(#[from] audiokit::AudioError),
    /// Native audio device or platform capture error.
    #[cfg(feature = "native-cpal")]
    #[error("native audio error: {0}")]
    Native(#[from] audiokit_platform::cpal::NativeAudioError),
    /// Invalid QA configuration, CLI argument, or signal precondition.
    #[error("invalid QA input: {0}")]
    InvalidInput(String),
    /// Unsupported feature or platform capability.
    #[error("unsupported platform or feature: {0}")]
    Unsupported(String),
    /// Filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// WAV reading or writing failure.
    #[error("WAV error: {0}")]
    Wav(#[from] hound::Error),
    /// Internal runtime or thread failure during a stress test.
    #[error("execution error: {0}")]
    Execution(String),
}

/// Convenience result alias for `audiokit-qa`.
pub type QaResult<T> = Result<T, QaError>;
