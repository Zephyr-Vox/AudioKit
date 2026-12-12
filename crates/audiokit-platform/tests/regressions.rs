//! Permanent deterministic regression tests for `audiokit-platform::ports`.

use audiokit::{AudioFormat, ChannelLayout};
use audiokit_platform::ports::playback_pair;

/// Bug: `FrameWriter::write` adds `frames - accepted` to `telemetry.dropped_frames` on every
/// partial write, even though callers follow the documented retry contract and deliver 100%
/// of frames with zero actual loss.
#[test]
fn frame_writer_retried_backpressure_does_not_inflate_dropped_frames() {
    let stereo = AudioFormat::new(48_000, ChannelLayout::Stereo).unwrap();
    let (mut writer, mut egress, _reference) = playback_pair(stereo, 4, 0).unwrap();
    let telemetry = writer.telemetry();

    // Fill the 4-frame ring completely.
    assert_eq!(writer.write(&[0.25; 8]).unwrap().get(), 4);

    // Deliver 4 more frames using normal backpressure retry as egress drains.
    let pending = [0.5_f32; 8];
    let mut offset_frames = 0_usize;
    while offset_frames < 4 {
        let accepted = writer.write(&pending[offset_frames * 2..]).unwrap().get() as usize;
        offset_frames += accepted;
        if offset_frames < 4 {
            egress.begin_callback();
            let _ = egress.next_frame(None);
        }
    }
    assert_eq!(
        telemetry.snapshot().dropped_frames,
        0,
        "normal retried backpressure falsely reported {} dropped frames when 0 frames were lost",
        telemetry.snapshot().dropped_frames
    );
}
