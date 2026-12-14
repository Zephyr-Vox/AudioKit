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

/// Bug: `OpusEncoder::new` truncates the payload bitrate budget via kbps integer division before
/// applying the 90% headroom factor, while `set_target_bitrate_bps` computes exact bps. At
/// `max_payload = 178` bytes and `Ms20`, `64_000 bps` fits the 64_080 bps budget, so
/// `set_target_bitrate_bps(64_000)` accepts it yet `OpusEncoder::new` rejects it (truncating to 63 kbps).
#[test]
fn opus_encoder_new_and_set_target_bitrate_agree_on_payload_budget() {
    let cfg = OpusConfig {
        voice_bitrate_kbps: 64,
        ..OpusConfig::default()
    };
    let mut encoder = OpusEncoder::new(mono(), PacketDuration::Ms20, OpusProfile::Voice, cfg, 178)
        .expect("178-byte 20 ms payload yields 64,080 bps budget (>= 64,000 bps voice minimum)");
    encoder
        .set_target_bitrate_bps(64_000)
        .expect("set_target_bitrate_bps(64_000) must agree with OpusEncoder::new");
    assert!(
        encoder.set_target_bitrate_bps(64_081).is_err(),
        "bitrate above 64,080 bps budget must still be rejected"
    );
}
