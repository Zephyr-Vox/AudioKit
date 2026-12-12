//! Stage-tap recorder and automated root-cause fault localizer.
//!
//! When an audio defect (click, tear, dropout, clipping, true-peak overshoot, or THD+N
//! degradation) appears at the end of the pipeline, [`StageRecorder::localize_faults`]
//! walks intermediate taps in pipeline order and pinpoints the exact first stage where
//! each anomaly originated.

use crate::error::QaResult;
use crate::oracle::{
    ClickDetectorConfig, SignalQualityReport, analyze_signal, analyze_tone_thd_n, extract_channel,
    measure_envelope_latency, measure_waveform_latency,
};
use crate::signals::write_wav_f32;
use audiokit::AudioFormat;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One captured intermediate PCM tap along an audio processing chain.
#[derive(Debug, Clone)]
pub struct StageTap {
    /// Ordered stage name (for example `"01_native_input"`, `"04_opus_decoded"`).
    pub name: String,
    /// PCM format at this stage boundary.
    pub format: AudioFormat,
    /// Interleaved `f32` PCM samples captured at this stage.
    pub samples: Vec<f32>,
}

/// Collects optional per-stage PCM snapshots during a diagnostic scenario run.
#[derive(Debug, Default)]
pub struct StageRecorder {
    enabled: bool,
    stages: Vec<StageTap>,
}

impl StageRecorder {
    /// Creates a new recorder; when `enabled == false`, all recording calls are no-ops.
    pub const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            stages: Vec::new(),
        }
    }

    /// Returns `true` when stage recording is active.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Pre-declares a stage in pipeline topological order so out-of-order first blocks
    /// (for example 10 ms render calls before the first 20 ms encoded packet) preserve order.
    pub fn declare_stage(&mut self, stage_name: impl Into<String>, format: AudioFormat) {
        if !self.enabled {
            return;
        }
        let name = stage_name.into();
        if !self.stages.iter().any(|s| s.name == name) {
            self.stages.push(StageTap {
                name,
                format,
                samples: Vec::new(),
            });
        }
    }

    /// Appends samples to the named stage (creating the stage on first encounter).
    pub fn record(&mut self, stage_name: &str, format: AudioFormat, pcm: &[f32]) {
        if !self.enabled {
            return;
        }
        if let Some(existing) = self.stages.iter_mut().find(|s| s.name == stage_name) {
            existing.samples.extend_from_slice(pcm);
        } else {
            self.stages.push(StageTap {
                name: stage_name.to_owned(),
                format,
                samples: pcm.to_vec(),
            });
        }
    }

    /// Records a complete stage buffer in one call.
    pub fn push_stage(
        &mut self,
        stage_name: impl Into<String>,
        format: AudioFormat,
        pcm: Vec<f32>,
    ) {
        if !self.enabled {
            return;
        }
        self.stages.push(StageTap {
            name: stage_name.into(),
            format,
            samples: pcm,
        });
    }

    /// Borrows all recorded stages in insertion order.
    pub fn stages(&self) -> &[StageTap] {
        &self.stages
    }

    /// Exports every recorded stage as a 32-bit float WAV file into `dir` for manual audition.
    pub fn dump_wavs(&self, dir: &Path) -> QaResult<Vec<String>> {
        std::fs::create_dir_all(dir)?;
        let mut written = Vec::with_capacity(self.stages.len());
        for (idx, stage) in self.stages.iter().enumerate() {
            let safe_name: String = stage
                .name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let filename = format!("{:02}_{safe_name}.wav", idx + 1);
            let path = dir.join(&filename);
            write_wav_f32(&path, stage.format, &stage.samples)?;
            written.push(path.display().to_string());
        }
        Ok(written)
    }

    /// Analyzes every recorded stage and pinpoints the exact first stage introducing each fault.
    pub fn localize_faults(&self, thresholds: LocalizationThresholds) -> StageLocalizationReport {
        let mut inspections = Vec::with_capacity(self.stages.len());
        let first_ref = self.stages.first().map(|s| {
            (
                s.format.sample_rate_hz(),
                extract_channel(&s.samples, usize::from(s.format.channels()), 0),
            )
        });

        for (idx, stage) in self.stages.iter().enumerate() {
            let channels = usize::from(stage.format.channels());
            let sr = stage.format.sample_rate_hz();
            let mut quality = analyze_signal(
                &stage.samples,
                sr,
                channels,
                thresholds.click_config,
                thresholds.check_dropouts,
            );

            if let Some(freq_hz) = thresholds.expected_tone_hz {
                let ch0 = extract_channel(&stage.samples, channels, 0);
                quality.tone_spectral = analyze_tone_thd_n(&ch0, sr, freq_hz);
            }

            let latency_vs_input_ms = if idx == 0 {
                Some(0.0)
            } else if let Some((ref_sr, ref_ch0)) = &first_ref
                && *ref_sr == sr
            {
                let ch0 = extract_channel(&stage.samples, channels, 0);
                let max_lag_frames =
                    ((thresholds.max_latency_ms * f64::from(sr)) / 1000.0) as usize;
                let wf = measure_waveform_latency(ref_ch0, &ch0, sr, max_lag_frames);
                let env = measure_envelope_latency(ref_ch0, &ch0, sr, thresholds.max_latency_ms);
                // Prefer waveform xcorr when correlation is high, fall back to envelope xcorr
                // for phase-shifting stages like Opus VoIP or Sonora APM.
                match (wf, env) {
                    (Some(w), _) if w.confidence >= 0.70 => Some(w.lag_ms),
                    (_, Some(e)) if e.confidence >= 0.60 => Some(e.lag_ms),
                    (Some(w), _) => Some(w.lag_ms),
                    _ => None,
                }
            } else {
                None
            };

            inspections.push(StageInspection {
                stage_name: stage.name.clone(),
                quality,
                latency_vs_input_ms,
            });
        }

        let mut findings = Vec::new();
        // Track first-appearance stage for each defect class.
        let mut reported_nan = false;
        let mut reported_click = false;
        let mut reported_dropout = false;
        let mut reported_true_peak = false;
        let mut reported_clipping = false;
        let mut reported_dc = false;
        let mut reported_thd = false;

        for (idx, insp) in inspections.iter().enumerate() {
            let prev_name = idx
                .checked_sub(1)
                .map(|p| inspections[p].stage_name.clone());
            let q = &insp.quality;

            if !reported_nan && q.peaks.non_finite_samples > 0 {
                reported_nan = true;
                findings.push(FaultFinding {
                    kind: FaultKind::NonFinite,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: None,
                    detail: format!(
                        "{} non-finite samples first appeared",
                        q.peaks.non_finite_samples
                    ),
                });
            }

            if !reported_click && q.click_count > thresholds.max_allowed_clicks {
                reported_click = true;
                let first_event = q.clicks_sample.first();
                findings.push(FaultFinding {
                    kind: FaultKind::ClickOrTear,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: first_event.map(|e| e.time_ms),
                    detail: format!(
                        "{} click/tear event(s) (max {:.1} dB, first at {:.2} ms, raw jump {:.3})",
                        q.click_count,
                        q.max_click_severity_db.unwrap_or(0.0),
                        first_event.map_or(0.0, |e| e.time_ms),
                        first_event.map_or(0.0, |e| e.raw_jump),
                    ),
                });
            }

            if !reported_dropout && q.dropout_count > thresholds.max_allowed_dropouts {
                reported_dropout = true;
                let first_drop = q.dropouts_sample.first();
                findings.push(FaultFinding {
                    kind: FaultKind::Dropout,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: first_drop.map(|d| d.start_ms),
                    detail: format!(
                        "{} silence dropout(s) totaling {:.1} ms (first at {:.2} ms)",
                        q.dropout_count,
                        q.total_dropout_ms,
                        first_drop.map_or(0.0, |d| d.start_ms),
                    ),
                });
            }

            if !reported_true_peak && q.peaks.true_peak_dbtp > thresholds.max_true_peak_dbtp {
                reported_true_peak = true;
                findings.push(FaultFinding {
                    kind: FaultKind::TruePeakOvershoot,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: None,
                    detail: format!(
                        "true peak {:.2} dBTP exceeds ceiling {:.2} dBTP (sample peak {:.2} dBFS)",
                        q.peaks.true_peak_dbtp,
                        thresholds.max_true_peak_dbtp,
                        q.peaks.sample_peak_dbfs,
                    ),
                });
            }

            if !reported_clipping && q.peaks.consecutive_clipped_runs > 0 {
                reported_clipping = true;
                findings.push(FaultFinding {
                    kind: FaultKind::FlatClipping,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: None,
                    detail: format!(
                        "{} flat-top clipping run(s) (longest {} samples)",
                        q.peaks.consecutive_clipped_runs, q.peaks.max_consecutive_clipped,
                    ),
                });
            }

            if !reported_dc && q.peaks.dc_offset_dbfs > thresholds.max_dc_offset_dbfs {
                reported_dc = true;
                findings.push(FaultFinding {
                    kind: FaultKind::DcOffset,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: None,
                    detail: format!(
                        "DC offset {:.2} dBFS exceeds {:.2} dBFS",
                        q.peaks.dc_offset_dbfs, thresholds.max_dc_offset_dbfs,
                    ),
                });
            }

            if !reported_thd
                && let Some(max_thd) = thresholds.max_thd_n_db
                && let Some(spec) = &q.tone_spectral
                && spec.thd_n_db > max_thd
            {
                reported_thd = true;
                findings.push(FaultFinding {
                    kind: FaultKind::SpectralDegradation,
                    first_stage: insp.stage_name.clone(),
                    previous_clean_stage: prev_name.clone(),
                    time_ms: None,
                    detail: format!(
                        "THD+N degraded to {:.2} dB (limit {:.2} dB, SINAD {:.2} dB)",
                        spec.thd_n_db, max_thd, spec.sinad_db,
                    ),
                });
            }
        }

        StageLocalizationReport {
            stages: inspections,
            findings,
            dumped_files: Vec::new(),
        }
    }
}

/// Threshold policy used by [`StageRecorder::localize_faults`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LocalizationThresholds {
    /// Click detector parameters.
    pub click_config: ClickDetectorConfig,
    /// Maximum allowed clicks before reporting a fault.
    pub max_allowed_clicks: usize,
    /// Whether to run active-region silence-dropout detection.
    pub check_dropouts: bool,
    /// Maximum allowed dropouts before reporting a fault.
    pub max_allowed_dropouts: usize,
    /// Maximum allowed 16x true peak in dBTP.
    pub max_true_peak_dbtp: f64,
    /// Maximum allowed DC offset in dBFS.
    pub max_dc_offset_dbfs: f64,
    /// Optional expected single-tone frequency for per-stage THD+N tracking.
    pub expected_tone_hz: Option<f64>,
    /// Optional maximum allowed THD+N in dB when `expected_tone_hz` is set.
    pub max_thd_n_db: Option<f64>,
    /// Maximum latency search window in ms for per-stage cumulative delay tracking.
    pub max_latency_ms: f64,
}

impl Default for LocalizationThresholds {
    fn default() -> Self {
        Self {
            click_config: ClickDetectorConfig::default(),
            max_allowed_clicks: 0,
            check_dropouts: true,
            max_allowed_dropouts: 0,
            max_true_peak_dbtp: 0.0,
            max_dc_offset_dbfs: -45.0,
            expected_tone_hz: None,
            max_thd_n_db: None,
            max_latency_ms: 250.0,
        }
    }
}

/// Defect category pinpointed by the stage-tap localizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    /// NaN or infinite floating-point sample.
    NonFinite,
    /// Localized click, pop, sample tear, or discontinuity.
    ClickOrTear,
    /// Unexpected zero/silence gap inside an active signal.
    Dropout,
    /// Independent 16x true peak exceeded ceiling.
    TruePeakOvershoot,
    /// Consecutive flat-top clipped samples.
    FlatClipping,
    /// Excessive DC offset introduced by a processing stage.
    DcOffset,
    /// Spectral THD+N degraded past threshold.
    SpectralDegradation,
}

/// One pinpointed first-appearance fault finding produced by walking stage taps in order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultFinding {
    /// Defect category.
    pub kind: FaultKind,
    /// Exact first pipeline stage where the defect crossed threshold.
    pub first_stage: String,
    /// Immediately preceding clean stage (when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_clean_stage: Option<String>,
    /// First detected defect timestamp in milliseconds (when time-localized).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_ms: Option<f64>,
    /// Human-readable diagnostic explanation.
    pub detail: String,
}

/// Signal metrics measured at one recorded pipeline tap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageInspection {
    /// Pipeline stage name.
    pub stage_name: String,
    /// Full signal quality metrics at this tap.
    pub quality: SignalQualityReport,
    /// Cumulative signal delay relative to the first recorded stage in ms (when measurable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_vs_input_ms: Option<f64>,
}

/// Full stage-by-stage diagnostic breakdown and root-cause fault list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageLocalizationReport {
    /// Per-stage quality and cumulative delay progression.
    pub stages: Vec<StageInspection>,
    /// Pinpointed first-appearance fault findings (empty when clean).
    pub findings: Vec<FaultFinding>,
    /// Paths of dumped stage WAV files if `--dump-stages` was supplied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dumped_files: Vec<String>,
}
