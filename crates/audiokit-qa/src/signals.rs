//! Deterministic synthetic test signal and acoustic echo-path generators.
//!
//! All generators are pure Rust and seed-deterministic so the entire QA suite runs
//! offline without external WAV fixtures while still supporting WAV export/import.

use crate::error::{QaError, QaResult};
use audiokit::{AudioFormat, ChannelLayout};
use serde::{Deserialize, Serialize};
use std::f64::consts::{PI, TAU};
use std::path::Path;

/// Lightweight deterministic xorshift64* PRNG with identical output across platforms.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// Creates a new deterministic generator from a caller-supplied seed.
    pub const fn new(seed: u64) -> Self {
        let seed = if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        };
        Self { state: seed }
    }

    /// Returns the next uniformly distributed 64-bit integer.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Returns a float uniformly distributed in `[0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1_u64 << 53) as f64)
    }

    /// Returns a float uniformly distributed in `[-1.0, 1.0)`.
    pub fn next_signed_f64(&mut self) -> f64 {
        self.next_f64() * 2.0 - 1.0
    }

    /// Returns an integer in `0..upper` (or `0` when `upper == 0`).
    pub fn next_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }
}

/// Applies a smooth raised-cosine fade to the start and end of an interleaved buffer
/// so synthetic test signals never introduce artificial edge clicks.
pub fn apply_edge_fade(pcm: &mut [f32], channels: usize, fade_frames: usize) {
    if channels == 0 || fade_frames == 0 {
        return;
    }
    let total_frames = pcm.len() / channels;
    let fade = fade_frames.min(total_frames / 2);
    for frame in 0..fade {
        let gain = 0.5 * (1.0 - (PI * frame as f64 / fade as f64).cos());
        let g = gain as f32;
        for ch in 0..channels {
            pcm[frame * channels + ch] *= g;
            pcm[(total_frames - 1 - frame) * channels + ch] *= g;
        }
    }
}

/// Generates a pure interleaved sine wave with optional stereo phase offset on channel 1.
pub fn sine_wave(
    sample_rate_hz: u32,
    channels: usize,
    frames: usize,
    freq_hz: f64,
    amplitude: f64,
    phase_rad: f64,
) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    let sr = f64::from(sample_rate_hz);
    for i in 0..frames {
        let t = i as f64 / sr;
        for ch in 0..channels {
            let ch_phase = phase_rad + if ch % 2 == 1 { 0.35 } else { 0.0 };
            out.push((amplitude * (TAU * freq_hz * t + ch_phase).sin()) as f32);
        }
    }
    out
}

/// Generates a multi-tone composite signal for intermodulation and stereo fidelity checks.
pub fn multi_tone(
    sample_rate_hz: u32,
    channels: usize,
    frames: usize,
    tones: &[(f64, f64)],
) -> Vec<f32> {
    let mut out = vec![0.0_f32; frames * channels];
    let sr = f64::from(sample_rate_hz);
    for i in 0..frames {
        let t = i as f64 / sr;
        for ch in 0..channels {
            let mut sum = 0.0_f64;
            for (idx, &(freq_hz, amp)) in tones.iter().enumerate() {
                let phase = if ch % 2 == 1 {
                    0.5 + idx as f64 * 0.3
                } else {
                    idx as f64 * 0.2
                };
                sum += amp * (TAU * freq_hz * t + phase).sin();
            }
            out[i * channels + ch] = sum as f32;
        }
    }
    let fade = (sample_rate_hz as usize / 200).max(16);
    apply_edge_fade(&mut out, channels, fade);
    out
}

/// Generates a logarithmic frequency sweep (chirp) from `f_start_hz` to `f_end_hz`.
///
/// Useful for both resampling frequency-response/aliasing checks and sharp cross-correlation
/// latency measurements.
pub fn log_chirp(
    sample_rate_hz: u32,
    channels: usize,
    frames: usize,
    f_start_hz: f64,
    f_end_hz: f64,
    amplitude: f64,
) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    let duration_s = (frames.max(1) as f64) / f64::from(sample_rate_hz);
    let k = (f_end_hz / f_start_hz).ln() / duration_s;
    for i in 0..frames {
        let t = i as f64 / f64::from(sample_rate_hz);
        let phase = TAU * f_start_hz * ((k * t).exp() - 1.0) / k;
        let sample = (amplitude * phase.sin()) as f32;
        for _ in 0..channels {
            out.push(sample);
        }
    }
    let fade = (sample_rate_hz as usize / 200).max(16);
    apply_edge_fade(&mut out, channels, fade);
    out
}

/// Generates a speech-band chirp probe surrounded by silence for sub-millisecond E2E latency
/// measurement that survives both Opus VoIP compression and Sonora noise suppression.
pub fn latency_probe_signal(
    sample_rate_hz: u32,
    channels: usize,
    total_frames: usize,
    voice_band: bool,
) -> Vec<f32> {
    let sr = sample_rate_hz as usize;
    let lead_silence = (sr * 150) / 1000;
    let burst_frames = ((sr * 240) / 1000).min(total_frames.saturating_sub(lead_silence));
    let mut out = vec![0.0_f32; total_frames * channels];
    if burst_frames == 0 {
        return out;
    }
    let (f_start, f_end) = if voice_band {
        (300.0, 3_400.0)
    } else {
        (200.0, 14_000.0)
    };
    let chirp = log_chirp(sample_rate_hz, channels, burst_frames, f_start, f_end, 0.35);
    let start_idx = lead_silence * channels;
    let end_idx = (start_idx + chirp.len()).min(out.len());
    out[start_idx..end_idx].copy_from_slice(&chirp[..end_idx - start_idx]);
    out
}

/// Generates a deterministic speech-like formant burst signal with realistic syllabic pauses.
///
/// The smooth harmonic formants (160–220 Hz pitch + 650 Hz / 1550 Hz resonances) exercise
/// Opus VoIP, Sonora NS/AGC2, activity hysteresis, and voice normalization realistically.
pub fn synthetic_speech_burst(
    sample_rate_hz: u32,
    channels: usize,
    frames: usize,
    amplitude: f64,
    seed: u64,
) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let sr = f64::from(sample_rate_hz);
    let pitch_base = 145.0 + rng.next_f64() * 75.0;
    let formant_a = 550.0 + rng.next_f64() * 250.0;
    let formant_b = 1400.0 + rng.next_f64() * 450.0;
    let syllable_period_s = 0.32;
    let active_s = 0.20;
    let ramp_s = 0.015;

    let mut out = Vec::with_capacity(frames * channels);
    let mut phase_f0 = 0.0_f64;
    let mut phase_a = 0.0_f64;
    let mut phase_b = 0.0_f64;

    for i in 0..frames {
        let t = i as f64 / sr;
        let cycle = t % syllable_period_s;
        let env = if cycle < ramp_s {
            0.5 * (1.0 - (PI * cycle / ramp_s).cos())
        } else if cycle < active_s - ramp_s {
            1.0
        } else if cycle < active_s {
            0.5 * (1.0 + (PI * (cycle - (active_s - ramp_s)) / ramp_s).cos())
        } else {
            0.0
        };
        let pitch = pitch_base * (1.0 + 0.08 * (TAU * 2.1 * t).sin());
        phase_f0 += TAU * pitch / sr;
        phase_a += TAU * (formant_a + 120.0 * (TAU * 1.3 * t).sin()) / sr;
        phase_b += TAU * formant_b / sr;

        let voiced = 0.50 * phase_f0.sin()
            + 0.32 * (2.0 * phase_f0).sin()
            + 0.25 * phase_a.sin()
            + 0.14 * phase_b.sin();
        let sample = (voiced * env * amplitude * 0.72) as f32;
        for ch in 0..channels {
            let stereo_scale = if ch % 2 == 1 { 0.92 } else { 1.0 };
            out.push(sample * stereo_scale);
        }
    }
    let fade = (sample_rate_hz as usize / 100).max(16);
    apply_edge_fade(&mut out, channels, fade);
    out
}

/// Generates a phase-shifted high-frequency burst whose analog inter-sample true peak
/// significantly exceeds its discrete sample peak (stress-testing true-peak limiters).
pub fn inter_sample_peak_burst(
    sample_rate_hz: u32,
    channels: usize,
    frames: usize,
    amplitude: f64,
) -> Vec<f32> {
    let mut out = vec![0.0_f32; frames * channels];
    let lead = (sample_rate_hz as usize / 20).min(frames / 8);
    let tail = lead;
    let body_end = frames.saturating_sub(tail);
    let ramp = 64_usize.min((body_end.saturating_sub(lead)) / 4);
    for i in lead..body_end {
        let rel = i - lead;
        let rem = body_end - 1 - i;
        let env = if ramp > 0 && rel < ramp {
            0.5 * (1.0 - (PI * rel as f64 / ramp as f64).cos())
        } else if ramp > 0 && rem < ramp {
            0.5 * (1.0 - (PI * rem as f64 / ramp as f64).cos())
        } else {
            1.0
        };
        // Normalized frequency 0.25 cycles/sample with pi/4 phase produces sqrt(2) (+3.01 dB)
        // inter-sample peaks relative to the discrete sample magnitudes.
        let s = (amplitude * env * (TAU * 0.25 * i as f64 + PI / 4.0).sin()) as f32;
        for ch in 0..channels {
            out[i * channels + ch] = if ch % 2 == 1 { -s * 0.85 } else { s };
        }
    }
    out
}

/// Generates deterministic white noise with uniform distribution in `[-amplitude, +amplitude]`.
pub fn white_noise(channels: usize, frames: usize, amplitude: f64, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(frames * channels);
    for _ in 0..frames * channels {
        out.push((rng.next_signed_f64() * amplitude) as f32);
    }
    out
}

/// Configuration for the synthetic acoustic echo path used in closed-loop AEC3 testing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct EchoPathConfig {
    /// Sample rate in Hz (must be supported by Sonora, e.g., 48_000).
    pub sample_rate_hz: u32,
    /// Acoustic propagation delay from speaker render reference to microphone capture in ms.
    pub acoustic_delay_ms: u32,
    /// Direct echo attenuation in dB (Echo Return Loss, e.g. `6.0` dB).
    pub echo_return_loss_db: f64,
    /// Microphone ambient noise floor in dBFS (e.g. `-60.0`).
    pub mic_noise_dbfs: f64,
    /// Deterministic PRNG seed for the synthetic room impulse response and mic noise.
    pub seed: u64,
}

impl Default for EchoPathConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: 48_000,
            acoustic_delay_ms: 40,
            echo_return_loss_db: 6.0,
            mic_noise_dbfs: -60.0,
            seed: 0xAE03_2026,
        }
    }
}

/// Multi-phase acoustic echo test bundle for closed-loop AEC evaluation.
///
/// Segment layout (total 5.5 s by default):
/// - `0.0..1.5s`: far-end speech only (AEC convergence warmup)
/// - `1.5..3.0s`: far-end speech only (steady-state ERLE measurement window)
/// - `3.0..4.5s`: double-talk (far-end + near-end speech simultaneously)
/// - `4.5..5.5s`: near-end speech only (near-end transparency check)
pub struct EchoScenario {
    /// Sample rate in Hz.
    pub sample_rate_hz: u32,
    /// Mono far-end render reference delivered to the speaker and AEC `analyze_render`.
    pub far_end_reference: Vec<f32>,
    /// Mono microphone capture (`echo_component + near_end_speech + ambient_noise`).
    pub mic_capture: Vec<f32>,
    /// Pure acoustic echo component arriving at the microphone (for exact ERLE math).
    pub echo_component: Vec<f32>,
    /// Pure near-end target speech component (for double-talk preservation math).
    pub near_end_component: Vec<f32>,
    /// Frame range `(start, end)` for steady-state far-end-only ERLE evaluation.
    pub erle_window: (usize, usize),
    /// Frame range `(start, end)` for double-talk evaluation.
    pub double_talk_window: (usize, usize),
    /// Frame range `(start, end)` for near-end-only evaluation.
    pub near_end_only_window: (usize, usize),
}

/// Synthesizes a deterministic 5.5-second multi-phase acoustic echo scenario with a
/// multi-tap decaying room impulse response (RIR) and ambient mic noise.
pub fn build_echo_scenario(config: EchoPathConfig) -> EchoScenario {
    let sr = config.sample_rate_hz as usize;
    let total_frames = (sr * 55) / 10; // 5.5 seconds
    let erle_start = (sr * 15) / 10;
    let dt_start = sr * 3;
    let near_only_start = (sr * 45) / 10;

    // Far-end active over 0.0..4.5s, silent during 4.5..5.5s.
    let mut far_end =
        synthetic_speech_burst(config.sample_rate_hz, 1, total_frames, 0.55, config.seed);
    for s in &mut far_end[near_only_start..] {
        *s = 0.0;
    }
    // Smooth fade out of far-end at near_only_start.
    let fade = (sr / 100).max(16);
    for i in 0..fade {
        let idx = near_only_start.saturating_sub(fade) + i;
        let g = 0.5 * (1.0 + (PI * i as f64 / fade as f64).cos());
        far_end[idx] *= g as f32;
    }

    // Near-end speech active during 3.0..5.5s with a different pitch/formant seed.
    let mut near_end = synthetic_speech_burst(
        config.sample_rate_hz,
        1,
        total_frames,
        0.50,
        config.seed ^ 0x55AA_1234,
    );
    for s in &mut near_end[..dt_start] {
        *s = 0.0;
    }
    for i in 0..fade {
        let g = 0.5 * (1.0 - (PI * i as f64 / fade as f64).cos());
        near_end[dt_start + i] *= g as f32;
    }

    // Build sparse decaying multi-tap room impulse response starting at `acoustic_delay_ms`.
    let delay_frames = (sr * config.acoustic_delay_ms as usize) / 1000;
    let direct_gain = 10_f64.powf(-config.echo_return_loss_db / 20.0);
    let rir_taps: [(usize, f64); 8] = [
        (0, 1.0),
        (sr * 3 / 1000, -0.42),
        (sr * 7 / 1000, 0.28),
        (sr * 13 / 1000, -0.19),
        (sr * 21 / 1000, 0.13),
        (sr * 32 / 1000, -0.08),
        (sr * 47 / 1000, 0.05),
        (sr * 65 / 1000, -0.03),
    ];
    // Normalize tap energy so total ERL matches `config.echo_return_loss_db`.
    let energy_norm = rir_taps.iter().map(|(_, g)| g * g).sum::<f64>().sqrt();

    let mut echo = vec![0.0_f32; total_frames];
    for (tap_offset, tap_gain) in rir_taps {
        let shift = delay_frames + tap_offset;
        let scale = (direct_gain * tap_gain / energy_norm) as f32;
        if shift < total_frames {
            for i in shift..total_frames {
                echo[i] += far_end[i - shift] * scale;
            }
        }
    }

    let noise_amp = 10_f64.powf(config.mic_noise_dbfs / 20.0) * 1.732;
    let noise = white_noise(1, total_frames, noise_amp, config.seed ^ 0x9999);
    let mut mic = vec![0.0_f32; total_frames];
    for i in 0..total_frames {
        mic[i] = (echo[i] + near_end[i] + noise[i]).clamp(-0.999, 0.999);
    }

    EchoScenario {
        sample_rate_hz: config.sample_rate_hz,
        far_end_reference: far_end,
        mic_capture: mic,
        echo_component: echo,
        near_end_component: near_end,
        erle_window: (erle_start, dt_start),
        double_talk_window: (dt_start, near_only_start),
        near_end_only_window: (near_only_start, total_frames),
    }
}

/// Writes interleaved `f32` PCM samples to a 32-bit float WAV file.
pub fn write_wav_f32(path: &Path, format: AudioFormat, pcm: &[f32]) -> QaResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let spec = hound::WavSpec {
        channels: u16::from(format.channels()),
        sample_rate: format.sample_rate_hz(),
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for &sample in pcm {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    Ok(())
}

/// Reads a mono or stereo WAV file (float32 or signed integer 16/24/32) into interleaved `f32`.
pub fn read_wav_f32(path: &Path) -> QaResult<(AudioFormat, Vec<f32>)> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let layout = match spec.channels {
        1 => ChannelLayout::Mono,
        2 => ChannelLayout::Stereo,
        n => {
            return Err(QaError::InvalidInput(format!(
                "unsupported WAV channel count: {n}"
            )));
        }
    };
    let format = AudioFormat::new(spec.sample_rate, layout)?;
    let samples = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            reader.samples::<f32>().collect::<Result<Vec<_>, _>>()?
        }
        (hound::SampleFormat::Int, 16) => reader
            .samples::<i16>()
            .map(|r| r.map(|v| f32::from(v) / 32_768.0))
            .collect::<Result<Vec<_>, _>>()?,
        (hound::SampleFormat::Int, 24) => reader
            .samples::<i32>()
            .map(|r| r.map(|v| v as f32 / 8_388_608.0))
            .collect::<Result<Vec<_>, _>>()?,
        (hound::SampleFormat::Int, 32) => reader
            .samples::<i32>()
            .map(|r| r.map(|v| v as f32 / 2_147_483_648.0))
            .collect::<Result<Vec<_>, _>>()?,
        (fmt, bits) => {
            return Err(QaError::InvalidInput(format!(
                "unsupported WAV format: {fmt:?} {bits}-bit"
            )));
        }
    };
    Ok((format, samples))
}
