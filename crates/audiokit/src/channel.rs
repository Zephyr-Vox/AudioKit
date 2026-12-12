//! Explicit worker-side channel mapping; preserves stereo L/R across discrete layouts.
use crate::{AudioError, AudioFormat, AudioResult, ChannelLayout};

fn is_identity_layout(input: AudioFormat, output: AudioFormat) -> bool {
    let in_ch = usize::from(input.channels());
    let out_ch = usize::from(output.channels());
    input.layout() == output.layout()
        || (in_ch == out_ch
            && matches!(
                (input.layout(), output.layout()),
                (ChannelLayout::Mono, ChannelLayout::Discrete(1))
                    | (ChannelLayout::Discrete(1), ChannelLayout::Mono)
                    | (ChannelLayout::Stereo, ChannelLayout::Discrete(2))
                    | (ChannelLayout::Discrete(2), ChannelLayout::Stereo)
            ))
}

/// Maps complete f32 frames into a reusable caller-owned vector without reallocating once sized.
///
/// Clears `dest` before writing. Preserves overdrive for downstream protection.
pub fn map_channels_into(
    input: AudioFormat,
    output: AudioFormat,
    pcm: &[f32],
    dest: &mut Vec<f32>,
) -> AudioResult<()> {
    if input.sample_rate_hz() != output.sample_rate_hz() {
        return Err(AudioError::InvalidConfig(
            "channel mapper cannot change sample rate".into(),
        ));
    }
    let frames = input.frames_in(pcm.len())?;
    if !pcm.iter().all(|v| v.is_finite()) {
        return Err(AudioError::InvalidFrame("non-finite channel input".into()));
    }
    dest.clear();
    let out_samples = frames.interleaved_samples(output)?;
    if dest.capacity() < out_samples {
        dest.reserve(out_samples - dest.len());
    }
    if is_identity_layout(input, output) {
        dest.extend_from_slice(pcm);
        return Ok(());
    }
    let in_ch = usize::from(input.channels());
    let out_ch = usize::from(output.channels());
    match (in_ch, out_ch) {
        // Mono -> stereo / multi-channel: feed front L/R and keep surround/LFE silent.
        (1, n) => {
            let front = n.min(2);
            for &s in pcm {
                dest.extend(std::iter::repeat_n(s, front));
                dest.extend(std::iter::repeat_n(0.0, n - front));
            }
        }
        // Stereo / Discrete(2) -> multi-channel: preserve front L/R, keep extra channels silent.
        (2, n) if n > 2 => {
            for frame in pcm.as_chunks::<2>().0 {
                dest.push(frame[0]);
                dest.push(frame[1]);
                dest.extend(std::iter::repeat_n(0.0, n - 2));
            }
        }
        // Multi-channel -> stereo / Discrete(2): take front L/R without collapsing image.
        (n, 2) if n > 2 => {
            for frame in pcm.chunks_exact(n) {
                dest.push(frame[0]);
                dest.push(frame[1]);
            }
        }
        // Any multi-channel -> mono: gain-neutral average across input channels.
        (n, 1) => {
            for frame in pcm.chunks_exact(n) {
                let sample = frame.iter().map(|s| f64::from(*s)).sum::<f64>() / n as f64;
                dest.push(sample as f32);
            }
        }
        // Distinct discrete-to-discrete fallback: copy shared leading channels, zero-fill rest.
        (in_n, out_n) => {
            let shared = in_n.min(out_n);
            for frame in pcm.chunks_exact(in_n) {
                dest.extend_from_slice(&frame[..shared]);
                dest.extend(std::iter::repeat_n(0.0, out_n - shared));
            }
        }
    }
    Ok(())
}

/// Fuses channel mapping with additive bus summation directly into `bus` without any allocation.
///
/// Equivalent to `map_channels(input, output, pcm)` followed by elementwise `bus[i] += mapped[i]`.
pub fn accumulate_mapped_into(
    input: AudioFormat,
    output: AudioFormat,
    pcm: &[f32],
    bus: &mut [f32],
) -> AudioResult<()> {
    if input.sample_rate_hz() != output.sample_rate_hz() {
        return Err(AudioError::InvalidConfig(
            "channel mapper cannot change sample rate".into(),
        ));
    }
    let frames = input.frames_in(pcm.len())?;
    let expected_bus_len = frames.interleaved_samples(output)?;
    if bus.len() != expected_bus_len {
        return Err(AudioError::InvalidFrame(
            "bus slice length does not match mapped output frames".into(),
        ));
    }
    if !pcm.iter().all(|v| v.is_finite()) {
        return Err(AudioError::InvalidFrame("non-finite channel input".into()));
    }
    if is_identity_layout(input, output) {
        for (dst, &src) in bus.iter_mut().zip(pcm.iter()) {
            *dst += src;
        }
        return Ok(());
    }
    let in_ch = usize::from(input.channels());
    let out_ch = usize::from(output.channels());
    match (in_ch, out_ch) {
        // Mono -> stereo fast path (most common voice mix path).
        (1, 2) => {
            for (&s, dst) in pcm.iter().zip(bus.as_chunks_mut::<2>().0.iter_mut()) {
                dst[0] += s;
                dst[1] += s;
            }
        }
        (1, n) => {
            let front = n.min(2);
            for (&s, dst) in pcm.iter().zip(bus.chunks_exact_mut(n)) {
                for slot in &mut dst[..front] {
                    *slot += s;
                }
            }
        }
        (2, n) if n > 2 => {
            for (src, dst) in pcm.as_chunks::<2>().0.iter().zip(bus.chunks_exact_mut(n)) {
                dst[0] += src[0];
                dst[1] += src[1];
            }
        }
        (n, 2) if n > 2 => {
            for (src, dst) in pcm
                .chunks_exact(n)
                .zip(bus.as_chunks_mut::<2>().0.iter_mut())
            {
                dst[0] += src[0];
                dst[1] += src[1];
            }
        }
        (n, 1) => {
            for (src, dst) in pcm.chunks_exact(n).zip(bus.iter_mut()) {
                let sample = src.iter().map(|s| f64::from(*s)).sum::<f64>() / n as f64;
                *dst += sample as f32;
            }
        }
        (in_n, out_n) => {
            let shared = in_n.min(out_n);
            for (src, dst) in pcm.chunks_exact(in_n).zip(bus.chunks_exact_mut(out_n)) {
                for (d, &s) in dst[..shared].iter_mut().zip(&src[..shared]) {
                    *d += s;
                }
            }
        }
    }
    Ok(())
}

/// Maps complete f32 frames. Preserves overdrive for downstream protection.
/// Equal channel-role layouts copy directly; stereo maps to front L/R without collapsing
/// to mono or leaking into surround/LFE channels; downmix to mono uses a gain-neutral average.
pub fn map_channels(input: AudioFormat, output: AudioFormat, pcm: &[f32]) -> AudioResult<Vec<f32>> {
    let mut result = Vec::new();
    map_channels_into(input, output, pcm, &mut result)?;
    Ok(result)
}
