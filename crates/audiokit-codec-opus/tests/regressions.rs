//! Permanent deterministic regression tests for `audiokit-codec-opus`.

use audiokit::backend::AudioEncoder;
use audiokit::{AudioFormat, ChannelLayout, PacketDuration};
use audiokit_codec_opus::{MAX_OPUS_PACKET, OpusConfig, OpusEncoder, OpusProfile};

fn mono() -> AudioFormat {
    AudioFormat::new(48_000, ChannelLayout::Mono).unwrap()
}

/// Bug: `OpusEncoder::encode_into` only checks `is_finite()`, allowing huge finite floats
/// (e.g. `1e30`) directly into C `opus_encode_float` where internal squaring overflows to Inf/NaN.
#[test]
fn opus_encoder_rejects_extreme_finite_floats() {
    let mut encoder = OpusEncoder::new(
        mono(),
        PacketDuration::Ms20,
        OpusProfile::Voice,
        OpusConfig::default(),
        MAX_OPUS_PACKET,
    )
    .unwrap();
    let extreme = vec![1e30_f32; 960];
    let mut out = [0_u8; MAX_OPUS_PACKET];
    let res = encoder.encode_into(&extreme, &mut out);
    assert!(
        res.is_err(),
        "OpusEncoder accepted extreme finite float 1e30 into C libopus: {res:?}"
    );
}

/// Bug: `OpusProfile::Other` skips payload budget validation and allows impossible budgets
/// like `max_payload = 1`, which always fail on the first `encode_into`.
#[test]
fn opus_other_profile_rejects_impossible_one_byte_budget() {
    let res = OpusEncoder::new(
        mono(),
        PacketDuration::Ms20,
        OpusProfile::Other,
        OpusConfig::default(),
        1,
    );
    assert!(
        res.is_err(),
        "OpusProfile::Other accepted impossible 1-byte max_payload budget"
    );
}
