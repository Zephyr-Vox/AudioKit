//! Continuous-stream sample-accounting regression checks.
#![cfg(feature = "resampling")]
use audiokit::resample::{ResamplerConfig, ResamplerQuality};
use audiokit::stream_resample::ContinuousResampler;
use audiokit::{AudioFormat, ChannelLayout};

#[test]
fn continuous_resampling_is_independent_of_ingress_chunking_and_drains_once() {
    for (src, dst) in [(44_100_u32, 48_000_u32), (48_000, 44_100), (48_000, 48_000)] {
        for quality in [ResamplerQuality::Balanced, ResamplerQuality::HighQuality] {
            for layout in [ChannelLayout::Mono, ChannelLayout::Stereo] {
                let input = AudioFormat::new(src, layout).unwrap();
                let output = AudioFormat::new(dst, layout).unwrap();
                let config = ResamplerConfig {
                    quality,
                    ..Default::default()
                };
                let count = src as usize / 5 + 17;
                let samples = (0..count)
                    .flat_map(|i| {
                        let v = (std::f32::consts::TAU * 997.0 * i as f32 / src as f32).sin() * 1.5;
                        std::iter::repeat_n(v, usize::from(input.channels()))
                    })
                    .collect::<Vec<_>>();
                let run = |chunk_frames: usize| {
                    let mut converter =
                        ContinuousResampler::new(input, output, 20, config).unwrap();
                    let mut pcm = Vec::new();
                    for chunk in samples.chunks(chunk_frames * usize::from(input.channels())) {
                        pcm.extend(converter.push(chunk).unwrap());
                    }
                    pcm.extend(converter.finish().unwrap());
                    assert!(converter.finish().unwrap().is_empty());
                    assert!(converter.push(&[]).is_err());
                    let accounting = converter.accounting();
                    assert_eq!(accounting.input_frames, count as u64);
                    let expected = (count as u64 * u64::from(dst)).div_ceil(u64::from(src))
                        + accounting.delay_frames as u64;
                    assert_eq!(accounting.output_frames, expected);
                    assert_eq!(pcm.len() as u64, expected * u64::from(output.channels()));
                    assert!(pcm.iter().all(|v| v.is_finite()));
                    assert!(pcm.iter().any(|v| v.abs() > 1.0));
                    pcm
                };
                assert_eq!(run(127), run(997));
            }
        }
    }
}
