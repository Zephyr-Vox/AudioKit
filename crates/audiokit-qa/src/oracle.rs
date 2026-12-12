//! Objective DSP quality oracles for automated detection of audio clicks/tears,
//! dropouts, clipping/true-peak overshoot, spectral distortion/aliasing, E2E latency,
//! and AEC echo cancellation performance.
//!
//! All algorithms are self-contained pure Rust and independent of `audiokit`'s
//! production DSP filters so oracle measurements never suffer from circular validation.

use serde::{Deserialize, Serialize};
use std::f64::consts::{PI, TAU};
use std::sync::OnceLock;

/// Minimal complex number representation for radix-2 Cooley-Tukey FFT.
#[derive(Debug, Clone, Copy, Default)]
pub struct Complex {
    /// Real component.
    pub re: f64,
    /// Imaginary component.
    pub im: f64,
}

impl Complex {
    /// Constructs a complex value from real and imaginary components.
    pub const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    /// Returns the squared magnitude (`re^2 + im^2`).
    pub fn norm_sq(self) -> f64 {
        self.re * self.re + self.im * self.im
    }

    /// Returns the Euclidean magnitude.
    pub fn norm(self) -> f64 {
        self.norm_sq().sqrt()
    }

    /// Returns the complex conjugate.
    pub const fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }
}

impl std::ops::Add for Complex {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self {
            re: self.re + other.re,
            im: self.im + other.im,
        }
    }
}

impl std::ops::Sub for Complex {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self {
            re: self.re - other.re,
            im: self.im - other.im,
        }
    }
}

impl std::ops::Mul for Complex {
    type Output = Self;
    fn mul(self, other: Self) -> Self {
        Self {
            re: self.re * other.re - self.im * other.im,
            im: self.re * other.im + self.im * other.re,
        }
    }
}

/// Performs an in-place iterative radix-2 Cooley-Tukey FFT (or inverse FFT when `inverse == true`).
///
/// # Panics
///
/// Panics if `buf.len()` is not a power of two.
pub fn fft_in_place(buf: &mut [Complex], inverse: bool) {
    let n = buf.len();
    assert!(n.is_power_of_two(), "FFT length must be a power of two");
    if n <= 1 {
        return;
    }

    // Bit-reversal permutation.
    let mut j = 0_usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2_usize;
    while len <= n {
        let half = len >> 1;
        let angle = sign * TAU / len as f64;
        let w_step = Complex::new(angle.cos(), angle.sin());
        for start in (0..n).step_by(len) {
            let mut w = Complex::new(1.0, 0.0);
            for offset in 0..half {
                let u = buf[start + offset];
                let v = buf[start + offset + half] * w;
                buf[start + offset] = u + v;
                buf[start + offset + half] = u - v;
                w = w * w_step;
            }
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / n as f64;
        for c in buf {
            c.re *= inv_n;
            c.im *= inv_n;
        }
    }
}

/// Converts a positive linear amplitude to dBFS (clamped at `-140.0` dBFS for exact silence).
pub fn amplitude_to_dbfs(amp: f64) -> f64 {
    if amp <= 1e-7 {
        -140.0
    } else {
        20.0 * amp.log10()
    }
}

/// Converts a power ratio `p` to dB (`10 * log10(p)`), floored at `-140.0` dB.
pub fn power_ratio_to_db(ratio: f64) -> f64 {
    if ratio <= 1e-14 {
        -140.0
    } else {
        10.0 * ratio.log10()
    }
}

/// Extracts a single channel from interleaved PCM.
pub fn extract_channel(pcm: &[f32], channels: usize, channel: usize) -> Vec<f32> {
    if channels == 0 || channel >= channels {
        return Vec::new();
    }
    pcm.chunks_exact(channels).map(|f| f[channel]).collect()
}

/// Configuration for the 3rd-order finite-difference click/pop/tear detector.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ClickDetectorConfig {
    /// Minimum local impulse-to-background ratio in dB (`20 * log10(|d3| / local_d3_rms)`).
    pub ratio_threshold_db: f64,
    /// Minimum absolute 3rd-order finite difference to ignore quantization noise in silence.
    pub min_d3_abs: f64,
    /// Minimum raw adjacent sample delta `|x[n] - x[n-1]|` to qualify as an audible tear.
    pub min_raw_jump: f64,
    /// Half-width of each flanking background window in frames.
    pub window_frames: usize,
    /// Guard half-width around the candidate sample excluded from the background RMS.
    pub guard_frames: usize,
    /// Refractory merge distance in frames so a single tear yields one event.
    pub merge_frames: usize,
}

impl Default for ClickDetectorConfig {
    fn default() -> Self {
        Self {
            ratio_threshold_db: 22.0,
            min_d3_abs: 0.035,
            min_raw_jump: 0.02,
            window_frames: 64,
            guard_frames: 8,
            merge_frames: 24,
        }
    }
}

/// One detected click, pop, discontinuity, or buffer-tear event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickEvent {
    /// Per-channel frame index where the impulse peaked.
    pub frame: usize,
    /// Timestamp in milliseconds relative to the start of the analyzed buffer.
    pub time_ms: f64,
    /// Interleaved channel index where the anomaly occurred.
    pub channel: usize,
    /// Impulse-to-local-background severity in dB.
    pub severity_db: f64,
    /// Adjacent sample jump `|x[n] - x[n-1]|` around the peak.
    pub raw_jump: f64,
}

/// Detects localized waveform discontinuities (clicks, pops, phase tears, sample drops)
/// using a 3rd-order finite difference normalized by flanking background energy.
///
/// Stationary smooth tones (including high-frequency tones) maintain a constant ratio near
/// 0–4 dB and do not trigger false positives, whereas isolated discontinuities produce
/// localized 20–50+ dB spikes.
pub fn detect_clicks(
    pcm: &[f32],
    sample_rate_hz: u32,
    channels: usize,
    config: ClickDetectorConfig,
) -> Vec<ClickEvent> {
    if channels == 0 || sample_rate_hz == 0 {
        return Vec::new();
    }
    let frames = pcm.len() / channels;
    if frames < 8 {
        return Vec::new();
    }

    let ratio_lin = 10_f64.powf(config.ratio_threshold_db / 20.0);
    let mut events = Vec::new();

    for ch in 0..channels {
        let sig = extract_channel(pcm, channels, ch);
        let mut d3 = vec![0.0_f64; frames];
        let mut d3_sq_prefix = vec![0.0_f64; frames + 1];
        for i in 3..frames {
            let v = f64::from(sig[i]) - 3.0 * f64::from(sig[i - 1]) + 3.0 * f64::from(sig[i - 2])
                - f64::from(sig[i - 3]);
            d3[i] = v;
        }
        for i in 0..frames {
            d3_sq_prefix[i + 1] = d3_sq_prefix[i] + d3[i] * d3[i];
        }

        let mut ch_events: Vec<ClickEvent> = Vec::new();
        for (i, &val) in d3.iter().enumerate().skip(3) {
            let mag = val.abs();
            if mag < config.min_d3_abs {
                continue;
            }
            // Flanking background windows `[i - guard - win .. i - guard)` and
            // `(i + guard .. i + guard + win]`, excluding the candidate spike itself.
            let left_end = i.saturating_sub(config.guard_frames);
            let left_start = left_end.saturating_sub(config.window_frames);
            let right_start = (i + config.guard_frames + 1).min(frames);
            let right_end = (right_start + config.window_frames).min(frames);

            let left_count = left_end.saturating_sub(left_start);
            let right_count = right_end.saturating_sub(right_start);
            let total_count = left_count + right_count;
            if total_count == 0 {
                continue;
            }
            let energy = (d3_sq_prefix[left_end] - d3_sq_prefix[left_start])
                + (d3_sq_prefix[right_end] - d3_sq_prefix[right_start]);
            // Small noise floor prevents division by zero during digital silence.
            let bg_rms = (energy / total_count as f64).sqrt().max(1e-4);
            let ratio = mag / bg_rms;
            if ratio < ratio_lin {
                continue;
            }

            // Measure max adjacent raw sample jump in a tiny ±2 frame neighborhood around `i`.
            let lo = i.saturating_sub(2).max(1);
            let hi = (i + 2).min(frames - 1);
            let raw_jump = (lo..=hi)
                .map(|k| f64::from((sig[k] - sig[k - 1]).abs()))
                .fold(0.0_f64, f64::max);
            if raw_jump < config.min_raw_jump {
                continue;
            }

            let severity_db = 20.0 * ratio.log10();
            let candidate = ClickEvent {
                frame: i,
                time_ms: i as f64 * 1000.0 / f64::from(sample_rate_hz),
                channel: ch,
                severity_db,
                raw_jump,
            };
            if let Some(prev) = ch_events.last_mut()
                && i.saturating_sub(prev.frame) <= config.merge_frames
            {
                if candidate.severity_db > prev.severity_db {
                    *prev = candidate;
                }
            } else {
                ch_events.push(candidate);
            }
        }
        events.extend(ch_events);
    }

    events.sort_by_key(|e| (e.frame, e.channel));
    events
}

/// One unexpected silence dropout (audio gap/underrun) inside an active signal region.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DropoutEvent {
    /// Starting per-channel frame index of the dropout.
    pub start_frame: usize,
    /// Duration of the dropout in per-channel frames.
    pub duration_frames: usize,
    /// Start timestamp in milliseconds.
    pub start_ms: f64,
    /// Duration in milliseconds.
    pub duration_ms: f64,
}

/// Detects unexpected silence holes (`>= min_dropout_ms`) inside the active body of a
/// supposedly continuous signal (automatically trimming leading startup silence and trailing tail).
pub fn detect_dropouts(
    pcm: &[f32],
    sample_rate_hz: u32,
    channels: usize,
    silence_dbfs: f64,
    min_dropout_ms: f64,
) -> Vec<DropoutEvent> {
    if channels == 0 || sample_rate_hz == 0 {
        return Vec::new();
    }
    let frames = pcm.len() / channels;
    let hop = ((sample_rate_hz as usize) / 1000).max(1); // 1 ms hops
    if frames < hop * 4 {
        return Vec::new();
    }

    let threshold = 10_f64.powf(silence_dbfs / 20.0);
    let num_hops = frames / hop;
    let mut hop_rms = Vec::with_capacity(num_hops);
    for h in 0..num_hops {
        let start = h * hop * channels;
        let end = (h + 1) * hop * channels;
        let sum_sq: f64 = pcm[start..end]
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum();
        hop_rms.push((sum_sq / (end - start) as f64).sqrt());
    }

    // Locate the first and last genuinely active hop so startup latency & drain tail are ignored.
    let active_threshold = threshold * 10.0;
    let Some(first_active) = hop_rms.iter().position(|&r| r >= active_threshold) else {
        return Vec::new();
    };
    let Some(last_active) = hop_rms.iter().rposition(|&r| r >= active_threshold) else {
        return Vec::new();
    };
    if last_active <= first_active + 2 {
        return Vec::new();
    }

    let min_hops = min_dropout_ms.ceil().max(1.0) as usize;
    let mut events = Vec::new();
    let mut run_start: Option<usize> = None;

    for (h, &rms) in hop_rms
        .iter()
        .enumerate()
        .take(last_active)
        .skip(first_active + 1)
    {
        if rms <= threshold {
            run_start.get_or_insert(h);
        } else if let Some(start_h) = run_start.take() {
            let dur_h = h - start_h;
            if dur_h >= min_hops {
                let start_frame = start_h * hop;
                let duration_frames = dur_h * hop;
                events.push(DropoutEvent {
                    start_frame,
                    duration_frames,
                    start_ms: start_frame as f64 * 1000.0 / f64::from(sample_rate_hz),
                    duration_ms: duration_frames as f64 * 1000.0 / f64::from(sample_rate_hz),
                });
            }
        }
    }
    events
}

const ORACLE_TAPS: usize = 128;
const ORACLE_PHASES: usize = 16;

fn blackman_sinc_oracle_phases() -> &'static [[f64; ORACLE_TAPS]; ORACLE_PHASES] {
    static KERNEL: OnceLock<[[f64; ORACLE_TAPS]; ORACLE_PHASES]> = OnceLock::new();
    KERNEL.get_or_init(|| {
        let mut phases = [[0.0; ORACLE_TAPS]; ORACLE_PHASES];
        for (phase, coeffs) in phases.iter_mut().enumerate() {
            let fraction = phase as f64 / ORACLE_PHASES as f64;
            for (index, coeff) in coeffs.iter_mut().enumerate() {
                let distance = index as f64 - 63.0 - fraction;
                let sinc = if distance.abs() < 1e-12 {
                    1.0
                } else {
                    (PI * distance).sin() / (PI * distance)
                };
                let window = 0.42 - 0.5 * (TAU * index as f64 / (ORACLE_TAPS - 1) as f64).cos()
                    + 0.08 * (2.0 * TAU * index as f64 / (ORACLE_TAPS - 1) as f64).cos();
                *coeff = sinc * window;
            }
            let sum: f64 = coeffs.iter().sum();
            for coeff in coeffs.iter_mut() {
                *coeff /= sum;
            }
        }
        phases
    })
}

/// Independent 16x oversampled, 128-tap Blackman-windowed sinc true-peak oracle.
///
/// For buffers up to 16,384 frames, evaluates every single frame exhaustively. For longer
/// buffers, evaluates a generous `±64`-frame neighborhood around every frame whose magnitude
/// exceeds `0.35 * sample_peak`, preserving exact true-peak accuracy while staying fast.
pub fn true_peak_oracle(pcm: &[f32], channels: usize) -> f64 {
    if channels == 0 || pcm.is_empty() {
        return 0.0;
    }
    let frames = pcm.len() / channels;
    let sample_peak = pcm
        .iter()
        .map(|s| f64::from(s.abs()))
        .fold(0.0_f64, f64::max);
    if sample_peak == 0.0 {
        return 0.0;
    }

    let phases = blackman_sinc_oracle_phases();
    let exhaustive = frames <= 16_384;
    let trigger = sample_peak * 0.35;

    // Build merged candidate intervals `[start, end)` in frame coordinates (including ±64 tail).
    let mut intervals: Vec<(isize, isize)> = Vec::new();
    if exhaustive {
        intervals.push((-64, frames as isize + 64));
    } else {
        for frame in 0..frames {
            let base = frame * channels;
            let frame_peak = pcm[base..base + channels]
                .iter()
                .map(|s| f64::from(s.abs()))
                .fold(0.0_f64, f64::max);
            if frame_peak >= trigger {
                let start = frame as isize - 64;
                let end = frame as isize + 65;
                if let Some(last) = intervals.last_mut()
                    && start <= last.1
                {
                    last.1 = last.1.max(end);
                } else {
                    intervals.push((start, end));
                }
            }
        }
    }

    let mut peak = sample_peak;
    for &(start, end) in &intervals {
        for center in start..end {
            for ch in 0..channels {
                for coeffs in &phases[1..] {
                    let mut acc = 0.0_f64;
                    for (idx, &weight) in coeffs.iter().enumerate() {
                        let f = center + idx as isize - 63;
                        if f >= 0 && (f as usize) < frames {
                            acc += f64::from(pcm[f as usize * channels + ch]) * weight;
                        }
                    }
                    peak = peak.max(acc.abs());
                }
            }
        }
    }
    peak
}

/// Exhaustive 16x Blackman-sinc true-peak oracle over every frame (for verifying fast candidate mode).
pub fn true_peak_oracle_exhaustive(pcm: &[f32], channels: usize) -> f64 {
    if channels == 0 || pcm.is_empty() {
        return 0.0;
    }
    let frames = pcm.len() / channels;
    let phases = blackman_sinc_oracle_phases();
    let mut peak = pcm
        .iter()
        .map(|s| f64::from(s.abs()))
        .fold(0.0_f64, f64::max);
    for center in -64..frames as isize + 64 {
        for ch in 0..channels {
            for coeffs in &phases[1..] {
                let mut acc = 0.0_f64;
                for (idx, &weight) in coeffs.iter().enumerate() {
                    let f = center + idx as isize - 63;
                    if f >= 0 && (f as usize) < frames {
                        acc += f64::from(pcm[f as usize * channels + ch]) * weight;
                    }
                }
                peak = peak.max(acc.abs());
            }
        }
    }
    peak
}

/// Amplitude, clipping, DC offset, and true-peak report for an audio buffer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeakAndClippingReport {
    /// Highest discrete sample magnitude in dBFS.
    pub sample_peak_dbfs: f64,
    /// Independent 16x Blackman-sinc reconstructed true peak in dBTP.
    pub true_peak_dbtp: f64,
    /// Overall RMS level in dBFS.
    pub rms_dbfs: f64,
    /// Worst-channel DC offset magnitude in dBFS.
    pub dc_offset_dbfs: f64,
    /// Count of non-finite (`NaN` or `±inf`) samples.
    pub non_finite_samples: u64,
    /// Count of samples with `|x| >= 0.9999`.
    pub full_scale_samples: u64,
    /// Number of flat-top clipping runs (`>= 3` consecutive samples at `>= clip_threshold`).
    pub consecutive_clipped_runs: u64,
    /// Longest run of consecutive clipped samples on any channel.
    pub max_consecutive_clipped: u64,
}

/// Measures peaks, independent 16x true peak, RMS, DC offset, and flat-top clipping runs.
pub fn analyze_peaks_and_clipping(
    pcm: &[f32],
    channels: usize,
    clip_threshold: f32,
) -> PeakAndClippingReport {
    if channels == 0 || pcm.is_empty() {
        return PeakAndClippingReport {
            sample_peak_dbfs: -140.0,
            true_peak_dbtp: -140.0,
            rms_dbfs: -140.0,
            dc_offset_dbfs: -140.0,
            non_finite_samples: 0,
            full_scale_samples: 0,
            consecutive_clipped_runs: 0,
            max_consecutive_clipped: 0,
        };
    }

    let mut non_finite = 0_u64;
    let mut full_scale = 0_u64;
    let mut sample_peak = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut finite_count = 0_u64;

    for &s in pcm {
        if !s.is_finite() {
            non_finite += 1;
            continue;
        }
        finite_count += 1;
        let a = f64::from(s.abs());
        sample_peak = sample_peak.max(a);
        sum_sq += a * a;
        if s.abs() >= 0.9999 {
            full_scale += 1;
        }
    }

    let frames = pcm.len() / channels;
    let mut worst_dc = 0.0_f64;
    let mut clipped_runs = 0_u64;
    let mut max_run = 0_u64;
    for ch in 0..channels {
        let mut dc_sum = 0.0_f64;
        let mut run = 0_u64;
        for f in 0..frames {
            let s = pcm[f * channels + ch];
            if s.is_finite() {
                dc_sum += f64::from(s);
            }
            if s.is_finite() && s.abs() >= clip_threshold {
                run += 1;
                max_run = max_run.max(run);
            } else {
                if run >= 3 {
                    clipped_runs += 1;
                }
                run = 0;
            }
        }
        if run >= 3 {
            clipped_runs += 1;
        }
        if frames > 0 {
            worst_dc = worst_dc.max((dc_sum / frames as f64).abs());
        }
    }

    let rms = if finite_count > 0 {
        (sum_sq / finite_count as f64).sqrt()
    } else {
        0.0
    };
    let true_peak = if non_finite == 0 {
        true_peak_oracle(pcm, channels)
    } else {
        sample_peak
    };

    PeakAndClippingReport {
        sample_peak_dbfs: amplitude_to_dbfs(sample_peak),
        true_peak_dbtp: amplitude_to_dbfs(true_peak),
        rms_dbfs: amplitude_to_dbfs(rms),
        dc_offset_dbfs: amplitude_to_dbfs(worst_dc),
        non_finite_samples: non_finite,
        full_scale_samples: full_scale,
        consecutive_clipped_runs: clipped_runs,
        max_consecutive_clipped: max_run,
    }
}

/// Spectral distortion and noise report for a single-tone steady-state test.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToneSpectralReport {
    /// Detected fundamental peak frequency in Hz.
    pub fundamental_hz: f64,
    /// Fundamental tone level in dBFS.
    pub fundamental_dbfs: f64,
    /// Total Harmonic Distortion plus Noise relative to fundamental in dB (more negative is cleaner).
    pub thd_n_db: f64,
    /// Signal-to-Noise-and-Distortion ratio in dB (`-thd_n_db`, higher is cleaner).
    pub sinad_db: f64,
    /// Median background FFT bin level in dBFS.
    pub noise_floor_dbfs: f64,
}

/// Computes Hann-windowed FFT THD+N and SINAD on a steady-state single-channel tone segment.
pub fn analyze_tone_thd_n(
    mono: &[f32],
    sample_rate_hz: u32,
    expected_freq_hz: f64,
) -> Option<ToneSpectralReport> {
    if mono.len() < 1024 || sample_rate_hz == 0 {
        return None;
    }
    // Use the largest power-of-two window up to 16384 centered in the steady-state middle.
    let mut n = 1024_usize;
    while n * 2 <= mono.len() && n * 2 <= 16_384 {
        n *= 2;
    }
    let start = (mono.len() - n) / 2;
    let slice = &mono[start..start + n];

    let mut buf = Vec::with_capacity(n);
    let mut win_sum = 0.0_f64;
    // 4-term Blackman-Harris window (-92 dB sidelobes) prevents spectral leakage
    // from contaminating THD+N on non-bin-centered test frequencies.
    for (i, &s) in slice.iter().enumerate() {
        let phase = TAU * i as f64 / n as f64;
        let w = 0.35875 - 0.48829 * phase.cos() + 0.14128 * (2.0 * phase).cos()
            - 0.01168 * (3.0 * phase).cos();
        win_sum += w;
        buf.push(Complex::new(f64::from(s) * w, 0.0));
    }
    fft_in_place(&mut buf, false);

    let half = n / 2;
    let bin_hz = f64::from(sample_rate_hz) / n as f64;
    let expected_bin = (expected_freq_hz / bin_hz).round() as usize;
    let search_lo = expected_bin.saturating_sub(8).max(5);
    let search_hi = (expected_bin + 8).min(half - 1);

    let mut peak_bin = search_lo;
    let mut peak_power = 0.0_f64;
    for (bin, c) in buf.iter().enumerate().take(search_hi + 1).skip(search_lo) {
        let p = c.norm_sq();
        if p > peak_power {
            peak_power = p;
            peak_bin = bin;
        }
    }

    // 4-term Blackman-Harris main lobe occupies ±5 bins around the fundamental.
    let lobe_lo = peak_bin.saturating_sub(5).max(1);
    let lobe_hi = (peak_bin + 5).min(half - 1);
    let mut sig_power = 0.0_f64;
    let mut dist_noise_power = 0.0_f64;
    let mut bin_powers = Vec::with_capacity(half);

    for (bin, c) in buf.iter().enumerate().take(half).skip(6) {
        let p = c.norm_sq();
        if bin >= lobe_lo && bin <= lobe_hi {
            sig_power += p;
        } else {
            dist_noise_power += p;
            bin_powers.push(p);
        }
    }
    if sig_power <= 1e-20 {
        return None;
    }

    bin_powers.sort_by(|a, b| a.total_cmp(b));
    let median_p = bin_powers.get(bin_powers.len() / 2).copied().unwrap_or(0.0);
    // Coherent gain normalization: single-sided sine amplitude = 2 * |X| / win_sum.
    let fund_amp = 2.0 * sig_power.sqrt() / win_sum;
    let floor_amp = 2.0 * median_p.sqrt() / win_sum;
    let thd_n_db = power_ratio_to_db(dist_noise_power / sig_power);

    Some(ToneSpectralReport {
        fundamental_hz: peak_bin as f64 * bin_hz,
        fundamental_dbfs: amplitude_to_dbfs(fund_amp),
        thd_n_db,
        sinad_db: -thd_n_db,
        noise_floor_dbfs: amplitude_to_dbfs(floor_amp),
    })
}

/// Measures stopband aliasing rejection in dB for an out-of-band tone downsampled to `output_rate_hz`.
///
/// Feed a pure sine wave with amplitude `input_amplitude` above `output_rate_hz / 2` into the
/// resampler; any residual peak in the output spectrum is aliased energy.
/// Returns attenuation in dB (higher is better; e.g., `> 75 dB`).
pub fn analyze_aliasing_rejection(
    output_mono: &[f32],
    output_rate_hz: u32,
    input_amplitude: f64,
) -> Option<f64> {
    if output_mono.len() < 1024 || output_rate_hz == 0 || input_amplitude <= 0.0 {
        return None;
    }
    let mut n = 1024_usize;
    while n * 2 <= output_mono.len() && n * 2 <= 16_384 {
        n *= 2;
    }
    let start = (output_mono.len() - n) / 2;
    let slice = &output_mono[start..start + n];

    let mut buf = Vec::with_capacity(n);
    let mut win_sum = 0.0_f64;
    for (i, &s) in slice.iter().enumerate() {
        let phase = TAU * i as f64 / n as f64;
        let w = 0.35875 - 0.48829 * phase.cos() + 0.14128 * (2.0 * phase).cos()
            - 0.01168 * (3.0 * phase).cos();
        win_sum += w;
        buf.push(Complex::new(f64::from(s) * w, 0.0));
    }
    fft_in_place(&mut buf, false);

    let max_bin_amp = buf[6..n / 2]
        .iter()
        .map(|c| 2.0 * c.norm() / win_sum)
        .fold(0.0_f64, f64::max);
    let ratio = max_bin_amp / input_amplitude;
    Some(-amplitude_to_dbfs(ratio))
}

/// Cross-correlation latency measurement between reference input and processed output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyMeasurement {
    /// Measured lag in output sample frames.
    pub lag_frames: usize,
    /// Measured lag in milliseconds.
    pub lag_ms: f64,
    /// Normalized correlation peak in `[0.0, 1.0]` (`> 0.7` indicates high confidence).
    pub confidence: f64,
    /// Alignment method used (`"waveform_xcorr"` or `"envelope_xcorr"`).
    pub method: String,
}

/// Computes normalized FFT cross-correlation over `0..=max_lag_frames` between two mono signals.
pub fn measure_waveform_latency(
    reference_mono: &[f32],
    output_mono: &[f32],
    sample_rate_hz: u32,
    max_lag_frames: usize,
) -> Option<LatencyMeasurement> {
    if reference_mono.is_empty() || output_mono.is_empty() || sample_rate_hz == 0 {
        return None;
    }
    let total = reference_mono.len().max(output_mono.len()) + max_lag_frames;
    let n = total.next_power_of_two();

    let mut a = vec![Complex::default(); n];
    let mut b = vec![Complex::default(); n];
    let mut ref_energy = 0.0_f64;
    for (i, &s) in reference_mono.iter().enumerate() {
        let v = f64::from(s);
        a[i].re = v;
        ref_energy += v * v;
    }
    let mut out_energy = 0.0_f64;
    for (i, &s) in output_mono.iter().enumerate() {
        let v = f64::from(s);
        b[i].re = v;
        out_energy += v * v;
    }
    if ref_energy <= 1e-12 || out_energy <= 1e-12 {
        return None;
    }

    fft_in_place(&mut a, false);
    fft_in_place(&mut b, false);
    // Cross-correlation R[lag] = sum_t output[t + lag] * ref[t] = IFFT(FFT(output) * conj(FFT(ref))).
    for i in 0..n {
        b[i] = b[i] * a[i].conj();
    }
    fft_in_place(&mut b, true);

    let limit = max_lag_frames.min(output_mono.len().saturating_sub(1));
    let norm = (ref_energy * out_energy).sqrt();
    let mut best_lag = 0_usize;
    let mut best_val = f64::NEG_INFINITY;
    for (lag, c) in b.iter().enumerate().take(limit + 1) {
        let score = c.re.abs() / norm;
        if score > best_val {
            best_val = score;
            best_lag = lag;
        }
    }

    Some(LatencyMeasurement {
        lag_frames: best_lag,
        lag_ms: best_lag as f64 * 1000.0 / f64::from(sample_rate_hz),
        confidence: best_val.clamp(0.0, 1.0),
        method: "waveform_xcorr".into(),
    })
}

/// Measures E2E latency using 0.5 ms RMS energy-envelope cross-correlation.
///
/// Robust against lossy codecs (Opus VoIP) and all-pass / phase-shifting processors (Sonora)
/// where waveform phase may rotate while the time-domain energy envelope stays aligned.
pub fn measure_envelope_latency(
    reference_mono: &[f32],
    output_mono: &[f32],
    sample_rate_hz: u32,
    max_lag_ms: f64,
) -> Option<LatencyMeasurement> {
    if reference_mono.is_empty() || output_mono.is_empty() || sample_rate_hz == 0 {
        return None;
    }
    // 0.25 ms envelope bins give 0.25 ms resolution while remaining invariant to phase shifts.
    let bin_frames = ((sample_rate_hz as usize) / 4000).max(1);
    let to_env = |sig: &[f32]| -> Vec<f32> {
        sig.chunks_exact(bin_frames)
            .map(|c| {
                let p: f64 = c.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
                (p / c.len() as f64).sqrt() as f32
            })
            .collect()
    };
    let env_ref = to_env(reference_mono);
    let env_out = to_env(output_mono);
    let max_lag_bins =
        ((max_lag_ms * f64::from(sample_rate_hz) / 1000.0) / bin_frames as f64).ceil() as usize;

    let raw = measure_waveform_latency(
        &env_ref,
        &env_out,
        sample_rate_hz / bin_frames as u32,
        max_lag_bins,
    )?;
    let lag_frames = raw.lag_frames * bin_frames;
    Some(LatencyMeasurement {
        lag_frames,
        lag_ms: lag_frames as f64 * 1000.0 / f64::from(sample_rate_hz),
        confidence: raw.confidence,
        method: "envelope_xcorr".into(),
    })
}

/// Closed-loop Acoustic Echo Cancellation (AEC) quality metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AecQualityReport {
    /// Echo Return Loss Enhancement in dB during steady-state far-end-only speech (higher is better).
    pub erle_db: f64,
    /// Residual echo level in dBFS during the steady-state far-end-only window.
    pub residual_echo_dbfs: f64,
    /// Near-end speech level ratio in dB during double-talk (`output_rms / near_end_rms`, close to 0 dB is ideal).
    pub double_talk_level_diff_db: f64,
    /// Near-end speech level ratio in dB during near-end-only speech (close to 0 dB is ideal).
    pub near_end_only_level_diff_db: f64,
}

/// Evaluates AEC3 echo cancellation effectiveness and double-talk preservation against
/// the known synthetic ground-truth components from [`crate::signals::EchoScenario`].
pub fn measure_aec_metrics(
    scenario: &crate::signals::EchoScenario,
    aec_output: &[f32],
) -> Option<AecQualityReport> {
    let mean_power = |sig: &[f32], (s, e): (usize, usize)| -> f64 {
        let end = e.min(sig.len());
        if end <= s {
            return 0.0;
        }
        let sum: f64 = sig[s..end]
            .iter()
            .map(|&v| f64::from(v) * f64::from(v))
            .sum();
        sum / (end - s) as f64
    };

    let echo_in_p = mean_power(&scenario.echo_component, scenario.erle_window);
    let echo_out_p = mean_power(aec_output, scenario.erle_window);
    if echo_in_p <= 1e-12 {
        return None;
    }
    let erle_db = power_ratio_to_db(echo_in_p / echo_out_p.max(1e-14));
    let residual_echo_dbfs = amplitude_to_dbfs(echo_out_p.sqrt());

    let near_dt_p = mean_power(&scenario.near_end_component, scenario.double_talk_window);
    let out_dt_p = mean_power(aec_output, scenario.double_talk_window);
    let double_talk_level_diff_db = if near_dt_p > 1e-12 {
        power_ratio_to_db(out_dt_p / near_dt_p)
    } else {
        0.0
    };

    let near_only_p = mean_power(&scenario.near_end_component, scenario.near_end_only_window);
    let out_only_p = mean_power(aec_output, scenario.near_end_only_window);
    let near_end_only_level_diff_db = if near_only_p > 1e-12 {
        power_ratio_to_db(out_only_p / near_only_p)
    } else {
        0.0
    };

    Some(AecQualityReport {
        erle_db,
        residual_echo_dbfs,
        double_talk_level_diff_db,
        near_end_only_level_diff_db,
    })
}

/// Comprehensive signal quality bundle combining all objective defect oracles for one audio buffer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalQualityReport {
    /// Sample rate of the analyzed buffer in Hz.
    pub sample_rate_hz: u32,
    /// Interleaved channel count.
    pub channels: usize,
    /// Per-channel frame count.
    pub frames: usize,
    /// Amplitude, independent 16x true peak, DC offset, and clipping statistics.
    pub peaks: PeakAndClippingReport,
    /// Number of detected click/pop/tear discontinuities.
    pub click_count: usize,
    /// Worst detected click severity in dB (`None` when zero clicks were detected).
    pub max_click_severity_db: Option<f64>,
    /// Up to the first 16 click events for pinpoint localization.
    pub clicks_sample: Vec<ClickEvent>,
    /// Number of unexpected silence dropouts inside the active signal body.
    pub dropout_count: usize,
    /// Total duration of all detected dropouts in milliseconds.
    pub total_dropout_ms: f64,
    /// Up to the first 16 dropout events.
    pub dropouts_sample: Vec<DropoutEvent>,
    /// Optional single-tone spectral distortion report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone_spectral: Option<ToneSpectralReport>,
    /// Optional resampling aliasing rejection in dB (higher is better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliasing_rejection_db: Option<f64>,
    /// Optional measured end-to-end signal latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_latency: Option<LatencyMeasurement>,
    /// Optional closed-loop AEC quality metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aec: Option<AecQualityReport>,
}

/// Runs the core time-domain defect oracles (peaks, 16x true-peak, clipping, clicks, dropouts)
/// on an interleaved `f32` PCM buffer.
pub fn analyze_signal(
    pcm: &[f32],
    sample_rate_hz: u32,
    channels: usize,
    click_config: ClickDetectorConfig,
    check_dropouts: bool,
) -> SignalQualityReport {
    let frames = pcm.len().checked_div(channels).unwrap_or(0);
    let peaks = analyze_peaks_and_clipping(pcm, channels, 0.999);
    let clicks = detect_clicks(pcm, sample_rate_hz, channels, click_config);
    let max_click_severity_db = clicks
        .iter()
        .map(|c| c.severity_db)
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        });
    let dropouts = if check_dropouts {
        detect_dropouts(pcm, sample_rate_hz, channels, -70.0, 2.0)
    } else {
        Vec::new()
    };
    let total_dropout_ms: f64 = dropouts.iter().map(|d| d.duration_ms).sum();

    SignalQualityReport {
        sample_rate_hz,
        channels,
        frames,
        peaks,
        click_count: clicks.len(),
        max_click_severity_db,
        clicks_sample: clicks.into_iter().take(16).collect(),
        dropout_count: dropouts.len(),
        total_dropout_ms,
        dropouts_sample: dropouts.into_iter().take(16).collect(),
        tone_spectral: None,
        aliasing_rejection_db: None,
        measured_latency: None,
        aec: None,
    }
}
