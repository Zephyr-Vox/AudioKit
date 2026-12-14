//! Opaque source identity and clock timestamps, without server-specific metadata.

use crate::{AudioError, AudioResult};
use serde::{Deserialize, Serialize};
use std::num::{NonZeroU16, NonZeroU64};

/// A nonzero opaque source identity chosen by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SourceId(NonZeroU64);
impl SourceId {
    /// Constructs an opaque identity; zero is reserved for absent source metadata.
    pub fn new(value: u64) -> AudioResult<Self> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or_else(|| AudioError::InvalidConfig("source id must be nonzero".into()))
    }
    /// Returns the host-assigned identity, without interpreting it as an account ID.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// A nonzero logical stream identity within a source, mapped by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StreamId(NonZeroU16);
impl StreamId {
    /// Constructs a stream identity; transport heartbeats are not audio streams.
    pub fn new(value: u16) -> AudioResult<Self> {
        NonZeroU16::new(value)
            .map(Self)
            .ok_or_else(|| AudioError::InvalidConfig("stream id must be nonzero".into()))
    }
    /// Returns the host-assigned stream identity.
    pub const fn get(self) -> u16 {
        self.0.get()
    }
}

/// A source and logical stream. Decoder/DSP state must be isolated by this key and epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SourceKey {
    /// Opaque source identity.
    pub source: SourceId,
    /// Logical stream identity within that source.
    pub stream: StreamId,
}

/// A host-assigned generation that changes after reconnect or source restart.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct StreamEpoch(pub u64);

/// The processing policy associated with a stream, independent of protocol numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// Mono speech, with optional voice enhancement and a speech codec profile.
    Voice,
    /// Stereo desktop/media audio, bypassing voice enhancement.
    Desktop,
    /// A registered host-defined stream requiring explicit policy.
    Other,
}

/// A sample clock domain. Values from different domains cannot be directly subtracted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClockDomain(NonZeroU64);
impl ClockDomain {
    /// Constructs a domain identity assigned by the host for a device or source epoch.
    pub fn new(value: u64) -> AudioResult<Self> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or_else(|| AudioError::InvalidConfig("clock domain must be nonzero".into()))
    }
    /// Returns the domain identity; this is not a wall-clock time or frequency.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// Whether a clock observation is measured, inferred or unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimestampQuality {
    /// Reported by the device/host with a valid monotonic timestamp.
    Measured,
    /// Derived from sample counts or a host scheduling observation.
    Estimated,
    /// No valid mapping to the host monotonic clock is available.
    Unavailable,
}

/// Time of a block's first sample, in its own sample clock and the host monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawClockTimestamp")]
pub struct ClockTimestamp {
    /// Domain of the sample cursor and its mapping to host monotonic time.
    pub domain: ClockDomain,
    /// First sample's per-channel frame position since this domain/epoch began.
    pub sample_position: u64,
    /// Nanoseconds in the host monotonic clock; never a Unix timestamp.
    pub monotonic_ns: Option<u64>,
    /// How this timestamp was obtained.
    pub quality: TimestampQuality,
    /// Estimated mapping error in nanoseconds; None means unknown, not zero.
    pub uncertainty_ns: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClockTimestamp {
    domain: ClockDomain,
    sample_position: u64,
    monotonic_ns: Option<u64>,
    quality: TimestampQuality,
    uncertainty_ns: Option<u64>,
}

impl TryFrom<RawClockTimestamp> for ClockTimestamp {
    type Error = AudioError;
    fn try_from(raw: RawClockTimestamp) -> Result<Self, Self::Error> {
        Self {
            domain: raw.domain,
            sample_position: raw.sample_position,
            monotonic_ns: raw.monotonic_ns,
            quality: raw.quality,
            uncertainty_ns: raw.uncertainty_ns,
        }
        .validate()
    }
}

impl ClockTimestamp {
    /// Rejects a measured/estimated mapping without a timestamp, or an unavailable mapping with one.
    pub fn validate(self) -> AudioResult<Self> {
        match self.quality {
            TimestampQuality::Measured | TimestampQuality::Estimated => {
                if self.monotonic_ns.is_none() {
                    return Err(AudioError::InvalidConfig(
                        "measured or estimated timestamp requires monotonic_ns".into(),
                    ));
                }
            }
            TimestampQuality::Unavailable => {
                if self.monotonic_ns.is_some() || self.uncertainty_ns.is_some() {
                    return Err(AudioError::InvalidConfig(
                        "unavailable timestamp cannot carry monotonic_ns or uncertainty_ns".into(),
                    ));
                }
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps_and_identifiers_do_not_accept_fabricated_values() {
        assert!(SourceId::new(0).is_err());
        assert!(serde_json::from_str::<StreamId>("0").is_err());
        let mut timestamp = ClockTimestamp {
            domain: ClockDomain::new(1).unwrap(),
            sample_position: 0,
            monotonic_ns: None,
            quality: TimestampQuality::Unavailable,
            uncertainty_ns: None,
        };
        timestamp.quality = TimestampQuality::Measured;
        assert!(timestamp.validate().is_err());
        timestamp.monotonic_ns = Some(50);
        assert!(timestamp.validate().is_ok());
    }
}
