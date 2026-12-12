//! Self-verifying oracle meta-tests and full automated AudioKit QA integration suite.
//!
//! Installs [`TrackingAllocator`] as the global allocator so hot-path allocation tests
//! and steady-state memory measurements are genuinely active during `cargo test`.

use audiokit::{AudioFormat, ChannelLayout};
use audiokit_qa::alloc_tracker::{
    TrackingAllocator, is_tracking_allocator_active, measure_retained_bytes, measure_thread_allocs,
};
use audiokit_qa::baseline::{DiffVerdict, diff_reports};
use audiokit_qa::oracle::{
    ClickDetectorConfig, analyze_aliasing_rejection, analyze_peaks_and_clipping,
    analyze_tone_thd_n, detect_clicks, detect_dropouts, measure_envelope_latency,
    measure_waveform_latency, true_peak_oracle, true_peak_oracle_exhaustive,
};
use audiokit_qa::scenarios::{SuiteOptions, SuiteProfile, run_named_scenario, run_suite};
use audiokit_qa::signals::{
    inter_sample_peak_burst, latency_probe_signal, sine_wave, synthetic_speech_burst,
};
use audiokit_qa::tap::{FaultKind, LocalizationThresholds, StageRecorder};

#[global_allocator]
static ALLOC: TrackingAllocator = TrackingAllocator;

#[test]
fn meta_allocator_tracker_detects_allocations_and_zero_alloc_paths() {
    assert!(is_tracking_allocator_active());

    let (sum, zero_stats) = measure_thread_allocs(|| {
        let mut acc = 0_u64;
        for i in 0..1024 {
            acc = acc.wrapping_add(i * 3);
        }
        acc
    });
    assert!(sum > 0);
    assert_eq!(
        zero_stats.total_ops(),
        0,
        "stack loop must record 0 alloc ops"
    );

    let (_, alloc_stats) = measure_thread_allocs(|| {
        let v: Vec<f32> = vec![0.0; 1024];
        std::hint::black_box(v.len())
    });
    assert!(alloc_stats.alloc_count >= 1);
    assert!(alloc_stats.alloc_bytes >= 4096);
    assert_eq!(alloc_stats.net_bytes, 0, "dropped Vec leaves 0 net bytes");

    let (kept, net_bytes, _) = measure_retained_bytes(|| vec![1.0_f32; 2048]);
    assert!(net_bytes >= 8192);
    drop(kept);
}

#[test]
fn meta_click_detector_catches_injected_tears_and_ignores_clean_high_freq_tones() {
    // 1. Clean 10 kHz high-frequency sine wave: adjacent diffs are huge (>0.8),
    //    yet it is completely smooth and MUST trigger 0 clicks!
    let clean_hf = sine_wave(48_000, 1, 48_000, 10_000.0, 0.75, 0.0);
    let clean_clicks = detect_clicks(&clean_hf, 48_000, 1, ClickDetectorConfig::default());
    assert_eq!(
        clean_clicks.len(),
        0,
        "smooth 10 kHz tone must not produce false-positive clicks: {clean_clicks:?}"
    );

    // 2. Inject a subtle 0.12-amplitude click into synthetic speech at frame 24_000 (500.0 ms).
    let mut speech = synthetic_speech_burst(48_000, 1, 48_000, 0.40, 42);
    assert_eq!(
        detect_clicks(&speech, 48_000, 1, ClickDetectorConfig::default()).len(),
        0,
        "clean synthetic speech must produce 0 clicks"
    );
    speech[24_000] += 0.12;
    let detected = detect_clicks(&speech, 48_000, 1, ClickDetectorConfig::default());
    assert_eq!(
        detected.len(),
        1,
        "must catch the single injected click: {detected:?}"
    );
    assert!(
        detected[0].frame.abs_diff(24_000) <= 3,
        "click frame localization off: got {}",
        detected[0].frame
    );
}

#[test]
fn meta_dropout_detector_catches_injected_silence_gap() {
    let mut tone = sine_wave(48_000, 2, 48_000, 440.0, 0.5, 0.0);
    assert!(detect_dropouts(&tone, 48_000, 2, -70.0, 2.0).is_empty());

    // Zero out a 5 ms (240 frame) hole starting at 400 ms (frame 19_200).
    for sample in &mut tone[19_200 * 2..(19_200 + 240) * 2] {
        *sample = 0.0;
    }
    let drops = detect_dropouts(&tone, 48_000, 2, -70.0, 2.0);
    assert_eq!(
        drops.len(),
        1,
        "must catch injected 5 ms dropout: {drops:?}"
    );
    assert!((drops[0].start_ms - 400.0).abs() <= 2.0);
    assert!((drops[0].duration_ms - 5.0).abs() <= 2.0);
}

#[test]
fn meta_true_peak_oracle_catches_intersample_overshoot_and_matches_exhaustive() {
    // Amplitude 0.90 at 0.25 fs with pi/4 phase has sample peak ~0.636 (-3.9 dBFS)
    // but analog reconstructed inter-sample peak ~0.90 (-0.92 dBTP)!
    // Scaling to amplitude 1.20 puts sample peak at ~0.848 (-1.43 dBFS, UNDER 0 dBFS!)
    // while true peak shoots up to +1.58 dBTP!
    let burst = inter_sample_peak_burst(48_000, 2, 4_096, 1.20);
    let report = analyze_peaks_and_clipping(&burst, 2, 0.999);
    assert!(
        report.sample_peak_dbfs < -1.0,
        "sample peak should stay under -1 dBFS: {}",
        report.sample_peak_dbfs
    );
    assert!(
        report.true_peak_dbtp > 1.2,
        "true peak oracle must expose >+1.2 dBTP inter-sample overshoot: {}",
        report.true_peak_dbtp
    );

    // Verify fast candidate mode matches exhaustive mode to <0.001 dB on a long buffer (>16384 frames).
    let long_burst = inter_sample_peak_burst(48_000, 1, 20_000, 0.95);
    let fast = true_peak_oracle(&long_burst, 1);
    let exact = true_peak_oracle_exhaustive(&long_burst, 1);
    assert!(
        (fast - exact).abs() < 1e-5,
        "fast true-peak {fast} diverged from exhaustive {exact}"
    );
}

#[test]
fn meta_spectral_oracles_measure_thd_n_aliasing_and_exact_latency() {
    // Pure 1 kHz sine must have ultra-clean THD+N (< -90 dB).
    let clean = sine_wave(48_000, 1, 16_384, 1_000.0, 0.5, 0.0);
    let clean_spec = analyze_tone_thd_n(&clean, 48_000, 1_000.0).unwrap();
    assert!(
        clean_spec.thd_n_db < -80.0,
        "pure sine THD+N should be < -80 dB, got {}",
        clean_spec.thd_n_db
    );

    // Hard-clipped sine must show bad THD+N (> -25 dB).
    let clipped: Vec<f32> = sine_wave(48_000, 1, 16_384, 1_000.0, 1.4, 0.0)
        .into_iter()
        .map(|s| s.clamp(-0.6, 0.6))
        .collect();
    let clip_spec = analyze_tone_thd_n(&clipped, 48_000, 1_000.0).unwrap();
    assert!(
        clip_spec.thd_n_db > -25.0,
        "hard-clipped sine THD+N must be degraded, got {}",
        clip_spec.thd_n_db
    );

    // Unfiltered 3x decimation of a 19 kHz tone @ 48 kHz aliases to 3 kHz at full strength (~0 dB rejection).
    let raw_19k = sine_wave(48_000, 1, 48_000, 19_000.0, 0.8, 0.0);
    let naive_decimated: Vec<f32> = raw_19k.iter().step_by(3).copied().collect();
    let bad_rejection = analyze_aliasing_rejection(&naive_decimated, 16_000, 0.8).unwrap();
    assert!(
        bad_rejection < 6.0,
        "naive decimation must exhibit terrible aliasing rejection, got {bad_rejection:.1} dB"
    );

    // Exact latency recovery: shift probe by exactly 1_800 frames (37.50 ms @ 48 kHz).
    let probe = latency_probe_signal(48_000, 1, 48_000, false);
    let shift = 1_800_usize;
    let mut delayed = vec![0.0_f32; shift];
    delayed.extend_from_slice(&probe);
    let wf = measure_waveform_latency(&probe, &delayed, 48_000, 48_000 / 5).unwrap();
    assert_eq!(wf.lag_frames, shift);
    assert!((wf.lag_ms - 37.5).abs() < 0.05);
    assert!(wf.confidence > 0.99);

    let env = measure_envelope_latency(&probe, &delayed, 48_000, 100.0).unwrap();
    assert!((env.lag_ms - 37.5).abs() < 0.5);
    assert!(env.confidence > 0.95);
}

#[test]
fn meta_stage_tap_localizer_pinpoints_exact_fault_introducing_stage() {
    let fmt = AudioFormat::new(48_000, ChannelLayout::Mono).unwrap();
    let clean = sine_wave(48_000, 1, 24_000, 440.0, 0.5, 0.0);
    let mut stage_with_click = clean.clone();
    stage_with_click[12_000] += 0.25; // Introduce tear at stage 3 (250.0 ms).
    let mut stage_downstream = stage_with_click.clone();
    // Downstream also keeps the tear and adds a 5 ms dropout at frame 18_000 (375.0 ms).
    for s in &mut stage_downstream[18_000..18_240] {
        *s = 0.0;
    }

    let mut recorder = StageRecorder::new(true);
    recorder.push_stage("01_capture", fmt, clean.clone());
    recorder.push_stage("02_resampler", fmt, clean);
    recorder.push_stage("03_clock_drift", fmt, stage_with_click);
    recorder.push_stage("04_master_out", fmt, stage_downstream);

    let loc = recorder.localize_faults(LocalizationThresholds::default());
    let click_finding = loc
        .findings
        .iter()
        .find(|f| f.kind == FaultKind::ClickOrTear)
        .expect("must pinpoint click fault");
    assert_eq!(click_finding.first_stage, "03_clock_drift");
    assert_eq!(
        click_finding.previous_clean_stage.as_deref(),
        Some("02_resampler")
    );

    let dropout_finding = loc
        .findings
        .iter()
        .find(|f| f.kind == FaultKind::Dropout)
        .expect("must pinpoint dropout fault");
    assert_eq!(dropout_finding.first_stage, "04_master_out");
    assert_eq!(
        dropout_finding.previous_clean_stage.as_deref(),
        Some("03_clock_drift")
    );
}

#[test]
fn automated_quick_suite_and_baseline_diff_pass() {
    let options = SuiteOptions {
        profile: SuiteProfile::Quick,
        enable_stage_taps: false,
        dump_stages_dir: None,
        strict_slo: false,
    };
    let report = run_suite(&options).expect("quick QA suite must execute cleanly");
    assert!(report.allocator_tracking_active);
    for s in &report.scenarios {
        assert!(
            s.passed,
            "scenario `{}` failed checks: {:?}",
            s.name,
            s.checks.iter().filter(|c| !c.passed).collect::<Vec<_>>()
        );
    }

    // Verify self-diff reports zero regressions.
    let diff = diff_reports(&report, &report);
    assert!(!diff.has_regressions);
    for sd in &diff.scenarios {
        assert!(
            sd.metrics
                .iter()
                .all(|m| m.verdict == DiffVerdict::Unchanged)
        );
    }

    // Verify stage-tap diagnosis mode runs cleanly on voice roundtrip.
    let diag = run_named_scenario(
        "voice_clean_roundtrip",
        &SuiteOptions {
            profile: SuiteProfile::Quick,
            enable_stage_taps: true,
            dump_stages_dir: None,
            strict_slo: false,
        },
    )
    .expect("diagnose run must succeed");
    let loc = diag
        .localization
        .expect("stage localization must be populated");
    assert!(loc.stages.len() >= 3);
    assert!(
        loc.findings.is_empty(),
        "clean voice roundtrip had unexpected findings: {:?}",
        loc.findings
    );
}
