//! Permanent cross-crate regression tests for `audiokit-testkit`.
#![cfg(feature = "processing-sonora")]

use audiokit::graph::GraphState;
use audiokit::graph::capture_pcm::{CapturePcmConfig, CapturePcmGraph};
use audiokit::resample::ResamplerConfig;
use audiokit::{AudioFormat, ChannelLayout, StreamKind};
use audiokit_processing_sonora::{AudioProcessingOptions, SonoraProcessor};

/// Bug (CRITICAL): Valid in-range `[-1.0, 1.0]` 44.1 kHz microphone PCM resampled to 48 kHz
/// produces Gibbs ringing slightly > 1.0; `CapturePcmGraph` feeds it unclamped into
/// `SonoraProcessor`, which rejects `|s| > 1.0` and causes `CapturePcmGraph` to permanently
/// abort the entire capture pipeline.
#[test]
fn capture_pcm_graph_with_sonora_survives_44100_to_48000_overshoot() {
    let input_fmt = AudioFormat::new(44_100, ChannelLayout::Mono).unwrap();
    let output_fmt = AudioFormat::new(48_000, ChannelLayout::Mono).unwrap();
    let processor = SonoraProcessor::new(
        output_fmt,
        output_fmt,
        false,
        AudioProcessingOptions::default(),
    )
    .unwrap();
    let mut graph = CapturePcmGraph::new(
        CapturePcmConfig {
            input_format: input_fmt,
            output_format: output_fmt,
            kind: StreamKind::Voice,
            resampler: ResamplerConfig::default(),
            max_ingress_ms: 200,
        },
        Some(Box::new(processor)),
    )
    .unwrap();

    // 100% valid in-range [-1.0, 1.0] 44.1 kHz audio containing a sharp full-scale transient
    // (e.g., clipped plosive/step), which causes sinc resampler ringing > 1.0.
    let mut pcm = vec![0.0_f32; 4_410]; // 100 ms
    for sample in &mut pcm[1_000..1_200] {
        *sample = 1.0;
    }
    for sample in &mut pcm[1_200..1_400] {
        *sample = -1.0;
    }
    let result = graph.push_native(&pcm);
    assert!(
        result.is_ok(),
        "valid [-1.0, 1.0] 44.1 kHz input fatally aborted CapturePcmGraph+Sonora: {:?} (state={:?})",
        result.err(),
        graph.state()
    );
    assert_eq!(graph.state(), GraphState::Running);
}
