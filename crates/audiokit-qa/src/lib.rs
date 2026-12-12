//! Automated audio quality oracles, hot-path resource profiler, stage-tap fault localizer,
//! baseline regression diff engine, and Windows-first hardware probes for AudioKit.

pub mod alloc_tracker;
pub mod baseline;
pub mod error;
pub mod hardware;
pub mod metrics;
pub mod oracle;
pub mod scenarios;
pub mod signals;
pub mod tap;
