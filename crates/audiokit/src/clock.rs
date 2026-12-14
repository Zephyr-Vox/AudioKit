//! Low-frequency sample-clock drift estimation from monotonic frame positions.
use crate::{AudioError, AudioResult};

/// Rate inferred from host arrivals/presentation demand; this is not a synchronized remote timestamp.
#[derive(Debug, Clone, Copy)]
pub struct RateEstimate {
    /// Actual per-host-time sample rate relative to nominal, in parts per million.
    pub drift_ppm: f64,
    /// Observation duration in host monotonic nanoseconds.
    pub window_ns: u64,
}

/// Low-frequency sample-clock estimate from monotonic frame positions in one host clock.
/// Network arrival jitter remains an uncertainty source; large disturbances reset the window.
pub struct SampleRateEstimator {
    nominal_rate: u32,
    window_ns: u64,
    anchor: Option<(u64, u64)>,
    last: Option<(u64, u64)>,
    burst_deficit_ns: f64,
    estimate: Option<RateEstimate>,
}
impl SampleRateEstimator {
    /// Uses a 1..=60 second inference window. Caller labels source arrivals as estimated time.
    pub fn new(nominal_rate: u32, window_ms: u16) -> AudioResult<Self> {
        if nominal_rate == 0 || !(1000..=60_000).contains(&window_ms) {
            return Err(AudioError::InvalidConfig(
                "invalid sample-clock inference window/rate".into(),
            ));
        }
        Ok(Self {
            nominal_rate,
            window_ns: u64::from(window_ms) * 1_000_000,
            anchor: None,
            last: None,
            burst_deficit_ns: 0.0,
            estimate: None,
        })
    }
    /// Clears inferred rate on epoch changes, host pauses, rebuffering and burst discontinuities.
    pub fn reset(&mut self) {
        self.anchor = None;
        self.last = None;
        self.burst_deficit_ns = 0.0;
        self.estimate = None;
    }
    /// Observes a forward sample position in the same host monotonic clock.
    /// Reordered/duplicate media positions are ignored; `u64` position wraparound is handled
    /// cleanly. Regressing host time, single-step disturbances (>100 ms), or cumulative
    /// multi-packet / prebuffer bursts reset instead of becoming a hardware correction.
    pub fn observe(&mut self, position: u64, host_ns: u64) -> Option<RateEstimate> {
        let mut disturbed = false;
        if let Some((last_position, last_ns)) = self.last {
            if host_ns < last_ns {
                self.reset();
                disturbed = true;
            } else {
                let delta_pos = position.wrapping_sub(last_position);
                if delta_pos == 0 || delta_pos >= (1_u64 << 63) {
                    return self.estimate;
                }
                let elapsed = host_ns - last_ns;
                let media_ns = delta_pos as f64 * 1_000_000_000.0 / f64::from(self.nominal_rate);
                if (elapsed as f64 - media_ns).abs() > 100_000_000.0 {
                    self.reset();
                    disturbed = true;
                } else {
                    // Leaky-bucket burst detector: permit legitimate steady clock drift beyond the
                    // 5,000 ppm sanity ceiling (6,000 ppm headroom) and decay brief network jitter
                    // with a 500 ms time constant, while still resetting on multi-packet bursts.
                    let decay = (-(elapsed as f64) / 500_000_000.0).exp();
                    let burst_excess_ns = media_ns - elapsed as f64 * 1.006;
                    self.burst_deficit_ns =
                        (self.burst_deficit_ns * decay + burst_excess_ns).max(0.0);
                    if self.burst_deficit_ns > 30_000_000.0 {
                        self.reset();
                        disturbed = true;
                    }
                }
            }
        }
        self.last = Some((position, host_ns));
        if disturbed {
            // Do not anchor on the offending burst/stall sample; wait for the next clean step.
            return self.estimate;
        }
        let (start_position, start_ns) = *self.anchor.get_or_insert((position, host_ns));
        let elapsed = host_ns.saturating_sub(start_ns);
        let span_pos = position.wrapping_sub(start_position);
        if span_pos >= (1_u64 << 63) {
            self.reset();
            self.last = Some((position, host_ns));
            return self.estimate;
        }
        // Guard against startup prebuffer bursts before the first second settles.
        if elapsed < 1_000_000_000 {
            let cum_media_ns = span_pos as f64 * 1_000_000_000.0 / f64::from(self.nominal_rate);
            if (cum_media_ns - elapsed as f64).abs() > 25_000_000.0 {
                self.reset();
                self.last = Some((position, host_ns));
                return self.estimate;
            }
        }
        let warmup_ns = (self.window_ns / 4).max(2_000_000_000).min(self.window_ns);
        if elapsed >= self.window_ns {
            let actual = span_pos as f64 * 1_000_000_000.0 / elapsed as f64;
            let ppm = (actual / f64::from(self.nominal_rate) - 1.0) * 1_000_000.0;
            self.estimate = if ppm.is_finite() && ppm.abs() <= 5000.0 {
                Some(RateEstimate {
                    drift_ppm: ppm,
                    window_ns: elapsed,
                })
            } else {
                None
            };
            self.anchor = Some((position, host_ns));
            self.burst_deficit_ns = 0.0;
        } else if self.estimate.is_none() && elapsed >= warmup_ns {
            // Fast cold-start estimate before the first full window completes; anchor stays put
            // so precision continues refining through the full `window_ns`.
            let actual = span_pos as f64 * 1_000_000_000.0 / elapsed as f64;
            let ppm = (actual / f64::from(self.nominal_rate) - 1.0) * 1_000_000.0;
            if ppm.is_finite() && ppm.abs() <= 5000.0 {
                self.estimate = Some(RateEstimate {
                    drift_ppm: ppm,
                    window_ns: elapsed,
                });
            }
        }
        self.estimate
    }
    /// Returns the latest rate inference, or None before a complete undisturbed window.
    pub fn estimate(&self) -> Option<RateEstimate> {
        self.estimate
    }
}
