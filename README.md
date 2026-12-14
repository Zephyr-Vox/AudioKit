# AudioKit

Shared Rust audio DSP, codec, device-port, duplex engine, and automated QA crates for ZephyrVox clients. Transport framing, account state, UI, and OS permission prompts belong to the host runtime.

Minimum Rust version: **1.92**.

## Workspace Crates

| Crate | Purpose |
| :--- | :--- |
| `audiokit` | Core validated audio contracts, channel mapping, continuous resampling, clock-drift estimation, linked-channel sample/true-peak limiters, signal diagnostics, SPSC rings, and `CaptureGraph` / `ReceiveGraph` / `RenderGraph`. Zero async runtime or native-device dependencies. |
| `audiokit-codec-opus` | Exclusive worker `OpusEncoder` (VoIP mono 64–128 kbps, Desktop stereo 128–320 kbps, live bps congestion control) and `OpusDecoder` (FEC/PLC) over `f32` slices. |
| `audiokit-processing-sonora` | Synchronous 10 ms Sonora APM backend (AEC3, noise suppression, HPF, AGC2) with zero-alloc bypass and mono fast path. |
| `audiokit-platform` | Cross-platform `AudioHost` trait (`NativeAudioHost`, `VirtualAudioHost`), lock-free callback-safe CPAL capture/playback/reference ports (`native-cpal`), and Windows 10 20348+ WASAPI per-process/tree loopback (`windows-process-loopback`). |
| `audiokit-engine` | High-level duplex `AudioEngine` and deterministic `VoiceSessionCore` for client runtimes: standby/active/listen-only lifecycle, push-mode `EngineEventSink`, post-APM VAD/PTT/server-mute gating, desktop audio sharing, and cached UI sound cues. |
| `audiokit-qa` | Automated quality oracle, zero-allocation verifier, latency/CPU/memory SLO profiler, fault localizer, regression comparator, and real-hardware loopback/process-loopback CLI probes. |

## Verification & QA Commands

```sh
# Workspace tests (offline)
cargo test --workspace --release --offline

# Core crate without resampling/native dependencies
cargo test -p audiokit --no-default-features --offline

# Headless platform check
cargo clippy -p audiokit-platform --no-default-features --all-targets -- -D warnings

# Full automated audio quality & performance SLO suite
cargo run -p audiokit-qa --release --offline -- run --profile full --strict-slo

# Hardware device discovery and real loopback probes (Windows / native host)
cargo run -p audiokit-qa --release -- hw devices --json
cargo run -p audiokit-qa --release -- hw loopback --endpoint-loopback --duration-secs 4 --json
```
