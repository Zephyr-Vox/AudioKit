//! Energy activity with hysteresis/hangover. It is a mixing policy, not a speech classifier.
use crate::{AudioError, AudioResult};
use serde::{Deserialize, Serialize};

/// Configurable activity envelope. Thresholds are RMS dBFS, not sample peaks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActivityConfig {
    /// RMS threshold for an inactive stream to enter activity.
    pub enter_dbfs: f32,
    /// Lower RMS threshold for active streams to start their hangover countdown.
    pub exit_dbfs: f32,
    /// Energy envelope attack time constant in milliseconds.
    pub attack_ms: f32,
    /// Energy envelope release time constant in milliseconds.
    pub release_ms: f32,
    /// Hold time below the exit threshold before activity ends.
    pub hangover_ms: f32,
}
impl Default for ActivityConfig {
    fn default() -> Self {
        Self {
            enter_dbfs: -45.0,
            exit_dbfs: -50.0,
            attack_ms: 10.0,
            release_ms: 120.0,
            hangover_ms: 150.0,
        }
    }
}
impl ActivityConfig {
    /// Validates finite thresholds and nonnegative, bounded physical durations.
    pub fn validate(self) -> AudioResult<Self> {
        if !self.enter_dbfs.is_finite()
            || !self.exit_dbfs.is_finite()
            || !(-100.0..=0.0).contains(&self.enter_dbfs)
            || !(-100.0..=self.enter_dbfs).contains(&self.exit_dbfs)
            || !self.attack_ms.is_finite()
            || !(0.1..=1000.0).contains(&self.attack_ms)
            || !self.release_ms.is_finite()
            || !(0.1..=2000.0).contains(&self.release_ms)
            || !self.hangover_ms.is_finite()
            || !(0.0..=2000.0).contains(&self.hangover_ms)
        {
            return Err(AudioError::InvalidConfig(
                "invalid activity thresholds/time constants".into(),
            ));
        }
        Ok(self)
    }
}

/// Persistent per-source activity state. A silent newly registered source is inactive.
pub struct ActivityDetector {
    config: ActivityConfig,
    enter_power: f64,
    exit_power: f64,
    cached_sample_rate: u32,
    dt_ms: f64,
    attack_alpha: f64,
    release_alpha: f64,
    power: f64,
    active: bool,
    below_ms: f64,
}
impl ActivityDetector {
    /// Creates a validated detector with zero energy and no hangover.
    pub fn new(config: ActivityConfig) -> AudioResult<Self> {
        let config = config.validate()?;
        Ok(Self {
            enter_power: 10_f64.powf(f64::from(config.enter_dbfs) / 10.0),
            exit_power: 10_f64.powf(f64::from(config.exit_dbfs) / 10.0),
            config,
            cached_sample_rate: 0,
            dt_ms: 0.0,
            attack_alpha: 0.0,
            release_alpha: 0.0,
            power: 0.0,
            active: false,
            below_ms: 0.0,
        })
    }
    /// Updates the envelope from finite interleaved PCM and its per-channel duration.
    /// Time constants are applied per frame, so callback/block length does not change the detector.
    pub fn observe(&mut self, pcm: &[f32], channels: u8, sample_rate: u32) -> AudioResult<bool> {
        let ch = usize::from(channels);
        if ch == 0 || sample_rate == 0 || !pcm.len().is_multiple_of(ch) {
            return Err(AudioError::InvalidFrame("invalid activity PCM".into()));
        }
        let mut max_abs = 0.0_f32;
        for &s in pcm {
            if !s.is_finite() {
                return Err(AudioError::InvalidFrame("invalid activity PCM".into()));
            }
            max_abs = max_abs.max(s.abs());
        }
        if max_abs == 0.0 && self.power == 0.0 && !self.active {
            return Ok(false);
        }
        if self.cached_sample_rate != sample_rate {
            let dt_ms = 1000.0 / f64::from(sample_rate);
            self.dt_ms = dt_ms;
            self.attack_alpha = 1.0 - (-dt_ms / f64::from(self.config.attack_ms)).exp();
            self.release_alpha = 1.0 - (-dt_ms / f64::from(self.config.release_ms)).exp();
            self.cached_sample_rate = sample_rate;
        }
        let dt_ms = self.dt_ms;
        let enter = self.enter_power;
        let exit = self.exit_power;
        let attack_alpha = self.attack_alpha;
        let release_alpha = self.release_alpha;
        let hangover_ms = f64::from(self.config.hangover_ms);
        let mut power_state = self.power;
        let mut active = self.active;
        let mut below_ms = self.below_ms;

        let mut step = |inst_power: f64| {
            let alpha = if inst_power > power_state {
                attack_alpha
            } else {
                release_alpha
            };
            power_state += (inst_power - power_state) * alpha;
            if power_state < 1e-30 {
                power_state = 0.0;
            }
            if !active && power_state >= enter {
                active = true;
                below_ms = 0.0;
            }
            if active {
                if power_state < exit {
                    below_ms += dt_ms;
                    if below_ms >= hangover_ms {
                        active = false;
                    }
                } else {
                    below_ms = 0.0;
                }
            }
        };

        match ch {
            1 => {
                for &s in pcm {
                    let v = f64::from(s);
                    step(v * v);
                }
            }
            2 => {
                for frame in pcm.as_chunks::<2>().0 {
                    let l = f64::from(frame[0]);
                    let r = f64::from(frame[1]);
                    step((l * l + r * r) * 0.5);
                }
            }
            _ => {
                let inv_ch = 1.0 / ch as f64;
                for frame in pcm.chunks_exact(ch) {
                    let mut sum = 0.0_f64;
                    for &s in frame {
                        let v = f64::from(s);
                        sum += v * v;
                    }
                    step(sum * inv_ch);
                }
            }
        }
        self.power = power_state;
        self.active = active;
        self.below_ms = below_ms;
        Ok(self.active)
    }
    /// Returns the filtered RMS power as dBFS; silence is negative infinity.
    pub fn envelope_dbfs(&self) -> f64 {
        10.0 * self.power.log10()
    }
}
