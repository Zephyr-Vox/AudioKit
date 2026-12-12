//! Structured QA report schema, baseline persistence, regression diffing, and terminal formatting.

use crate::error::QaResult;
use crate::metrics::{ResourceProfile, TimingSummary};
use crate::oracle::SignalQualityReport;
use crate::tap::StageLocalizationReport;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current schema version for serialized [`QaReport`] baseline files.
pub const QA_REPORT_SCHEMA_VERSION: u32 = 1;

/// One explicit quality or performance SLO check inside a scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SloCheck {
    /// Stable check identifier.
    pub id: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Human-readable observed measurement.
    pub actual: String,
    /// Human-readable target threshold.
    pub target: String,
}

/// Complete report for one automated QA or benchmark scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioReport {
    /// Stable scenario name (for example `"voice_clean_roundtrip"`).
    pub name: String,
    /// Functional group (`"quality"`, `"stress"`, `"concurrency"`, `"benchmark"`, `"aec"`).
    pub category: String,
    /// `true` if every [`SloCheck`] in this scenario passed.
    pub passed: bool,
    /// Short human-readable overview of what was exercised.
    pub summary: String,
    /// Signal defect oracle report on the scenario's primary audio output (when applicable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<SignalQualityReport>,
    /// Capture worker CPU timing percentiles (when applicable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_capture: Option<TimingSummary>,
    /// Receive/render worker CPU timing percentiles (when applicable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_render: Option<TimingSummary>,
    /// Hot-path heap allocation and steady-state memory footprint metrics.
    pub resources: ResourceProfile,
    /// Scenario-specific structured diagnostics (packet loss, drift ppm, SPSC counters, etc.).
    #[serde(default)]
    pub extra: serde_json::Value,
    /// Explicit quality and resource checks evaluated for this scenario.
    pub checks: Vec<SloCheck>,
    /// Optional stage-by-stage fault localization report when stage taps were enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub localization: Option<StageLocalizationReport>,
}

impl ScenarioReport {
    /// Recomputes `passed` from the current `checks` vector.
    pub fn recompute_passed(&mut self) {
        self.passed = self.checks.iter().all(|c| c.passed);
    }
}

/// Complete suite report persisted as a JSON baseline or candidate snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QaReport {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Unix timestamp in seconds when the report was generated.
    pub timestamp_unix_s: u64,
    /// Cargo build profile (`"release"` or `"debug"`).
    pub build_profile: String,
    /// Operating system target (`std::env::consts::OS`).
    pub os: String,
    /// CPU architecture (`std::env::consts::ARCH`).
    pub arch: String,
    /// Whether `TrackingAllocator` was active during this run.
    pub allocator_tracking_active: bool,
    /// Ordered list of executed scenarios.
    pub scenarios: Vec<ScenarioReport>,
    /// `true` if every executed scenario passed all checks.
    pub all_passed: bool,
}

impl QaReport {
    /// Constructs a report from completed scenario results with host metadata populated.
    pub fn from_scenarios(scenarios: Vec<ScenarioReport>, allocator_tracking_active: bool) -> Self {
        let all_passed = scenarios.iter().all(|s| s.passed);
        let timestamp_unix_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            schema_version: QA_REPORT_SCHEMA_VERSION,
            timestamp_unix_s,
            build_profile: if cfg!(debug_assertions) {
                "debug".into()
            } else {
                "release".into()
            },
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            allocator_tracking_active,
            scenarios,
            all_passed,
        }
    }

    /// Writes this report as pretty-printed JSON to `path`.
    pub fn save_json(&self, path: &Path) -> QaResult<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        std::fs::write(path, bytes)?;
        Ok(())
    }

    /// Loads a previously saved [`QaReport`] from `path`.
    pub fn load_json(path: &Path) -> QaResult<Self> {
        let data = std::fs::read(path)?;
        let report: Self = serde_json::from_slice(&data)?;
        Ok(report)
    }
}

/// Direction of a metric comparison between baseline and candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffVerdict {
    /// Measurable improvement over baseline.
    Improved,
    /// Within expected noise tolerance.
    Unchanged,
    /// Measurable quality or performance regression.
    Regressed,
}

/// One metric delta entry for a scenario comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricDelta {
    /// Metric name (for example `"cpu_render_p99_us"` or `"e2e_latency_ms"`).
    pub metric: String,
    /// Baseline observed value.
    pub baseline: f64,
    /// Candidate observed value.
    pub candidate: f64,
    /// Absolute change (`candidate - baseline`).
    pub delta: f64,
    /// Relative percentage change when `baseline != 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_pct: Option<f64>,
    /// Classification verdict.
    pub verdict: DiffVerdict,
}

/// Scenario-level comparison between a baseline snapshot and a candidate snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioDiff {
    /// Scenario name.
    pub name: String,
    /// Baseline pass/fail status.
    pub baseline_passed: bool,
    /// Candidate pass/fail status.
    pub candidate_passed: bool,
    /// Numeric metric deltas.
    pub metrics: Vec<MetricDelta>,
    /// Regressions detected in this scenario.
    pub regressions: Vec<String>,
}

/// Full comparison output between two [`QaReport`] snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineDiff {
    /// Build profile of baseline report.
    pub baseline_profile: String,
    /// Build profile of candidate report.
    pub candidate_profile: String,
    /// Per-scenario comparison entries.
    pub scenarios: Vec<ScenarioDiff>,
    /// Scenarios present only in baseline.
    pub removed_scenarios: Vec<String>,
    /// Scenarios present only in candidate.
    pub added_scenarios: Vec<String>,
    /// `true` if any scenario regressed in quality, latency, CPU, or allocations.
    pub has_regressions: bool,
}

struct DeltaRule {
    lower_is_better: bool,
    abs_tolerance: f64,
    rel_regression_pct: f64,
}

fn push_delta(
    out: &mut Vec<MetricDelta>,
    regressions: &mut Vec<String>,
    metric: &str,
    baseline: f64,
    candidate: f64,
    rule: DeltaRule,
) {
    let delta = candidate - baseline;
    let delta_pct = if baseline.abs() > 1e-9 {
        Some(delta * 100.0 / baseline.abs())
    } else {
        None
    };

    let improved_sign = if rule.lower_is_better { -delta } else { delta };
    let worsened_sign = -improved_sign;

    let regressed = if worsened_sign > rule.abs_tolerance {
        match delta_pct {
            Some(pct) => {
                let worsened_pct = if rule.lower_is_better { pct } else { -pct };
                worsened_pct > rule.rel_regression_pct
            }
            None => true,
        }
    } else {
        false
    };

    let improved =
        improved_sign > rule.abs_tolerance && delta_pct.is_none_or(|pct| pct.abs() > 2.0);

    let verdict = if regressed {
        regressions.push(format!(
            "{metric}: {baseline:.2} -> {candidate:.2} ({delta:+.2})"
        ));
        DiffVerdict::Regressed
    } else if improved {
        DiffVerdict::Improved
    } else {
        DiffVerdict::Unchanged
    };

    out.push(MetricDelta {
        metric: metric.into(),
        baseline,
        candidate,
        delta,
        delta_pct,
        verdict,
    });
}

/// Compares `baseline` and `candidate` reports across all shared scenarios.
pub fn diff_reports(baseline: &QaReport, candidate: &QaReport) -> BaselineDiff {
    let base_map: BTreeMap<&str, &ScenarioReport> = baseline
        .scenarios
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();
    let cand_map: BTreeMap<&str, &ScenarioReport> = candidate
        .scenarios
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();

    let mut scenarios = Vec::new();
    let mut removed_scenarios = Vec::new();
    let mut added_scenarios = Vec::new();
    let mut has_regressions = false;

    for (name, base) in &base_map {
        let Some(cand) = cand_map.get(name) else {
            removed_scenarios.push((*name).to_owned());
            continue;
        };
        let mut metrics = Vec::new();
        let mut regressions = Vec::new();

        if base.passed && !cand.passed {
            regressions.push("scenario status regressed from PASS to FAIL".into());
        }

        if let (Some(b_cpu), Some(c_cpu)) = (&base.cpu_render, &cand.cpu_render) {
            push_delta(
                &mut metrics,
                &mut regressions,
                "cpu_render_mean_us",
                b_cpu.mean_us,
                c_cpu.mean_us,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 20.0,
                    rel_regression_pct: 15.0,
                },
            );
            push_delta(
                &mut metrics,
                &mut regressions,
                "cpu_render_p99_us",
                b_cpu.p99_us,
                c_cpu.p99_us,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 30.0,
                    rel_regression_pct: 15.0,
                },
            );
        }
        if let (Some(b_cpu), Some(c_cpu)) = (&base.cpu_capture, &cand.cpu_capture) {
            push_delta(
                &mut metrics,
                &mut regressions,
                "cpu_capture_p99_us",
                b_cpu.p99_us,
                c_cpu.p99_us,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 30.0,
                    rel_regression_pct: 15.0,
                },
            );
        }

        if base.resources.hot_path_calls > 0 && cand.resources.hot_path_calls > 0 {
            push_delta(
                &mut metrics,
                &mut regressions,
                "allocs_per_call",
                base.resources.hot_path_allocs_per_call,
                cand.resources.hot_path_allocs_per_call,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 0.01,
                    rel_regression_pct: 5.0,
                },
            );
            push_delta(
                &mut metrics,
                &mut regressions,
                "alloc_bytes_per_call",
                base.resources.hot_path_alloc_bytes_per_call,
                cand.resources.hot_path_alloc_bytes_per_call,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 64.0,
                    rel_regression_pct: 5.0,
                },
            );
        }

        if let (Some(b_kb), Some(c_kb)) = (
            base.resources.memory_per_source_kb,
            cand.resources.memory_per_source_kb,
        ) {
            push_delta(
                &mut metrics,
                &mut regressions,
                "memory_per_source_kb",
                b_kb,
                c_kb,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 4.0,
                    rel_regression_pct: 10.0,
                },
            );
        }

        if let (Some(b_sig), Some(c_sig)) = (&base.signal, &cand.signal) {
            push_delta(
                &mut metrics,
                &mut regressions,
                "click_count",
                b_sig.click_count as f64,
                c_sig.click_count as f64,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 0.0,
                    rel_regression_pct: 0.0,
                },
            );
            push_delta(
                &mut metrics,
                &mut regressions,
                "dropout_count",
                b_sig.dropout_count as f64,
                c_sig.dropout_count as f64,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 0.0,
                    rel_regression_pct: 0.0,
                },
            );
            push_delta(
                &mut metrics,
                &mut regressions,
                "true_peak_dbtp",
                b_sig.peaks.true_peak_dbtp,
                c_sig.peaks.true_peak_dbtp,
                DeltaRule {
                    lower_is_better: true,
                    abs_tolerance: 0.15,
                    rel_regression_pct: 0.0,
                },
            );
            if let (Some(b_lat), Some(c_lat)) = (&b_sig.measured_latency, &c_sig.measured_latency) {
                push_delta(
                    &mut metrics,
                    &mut regressions,
                    "e2e_latency_ms",
                    b_lat.lag_ms,
                    c_lat.lag_ms,
                    DeltaRule {
                        lower_is_better: true,
                        abs_tolerance: 1.5,
                        rel_regression_pct: 5.0,
                    },
                );
            }
            if let (Some(b_sp), Some(c_sp)) = (&b_sig.tone_spectral, &c_sig.tone_spectral) {
                push_delta(
                    &mut metrics,
                    &mut regressions,
                    "thd_n_db",
                    b_sp.thd_n_db,
                    c_sp.thd_n_db,
                    DeltaRule {
                        lower_is_better: true,
                        abs_tolerance: 1.5,
                        rel_regression_pct: 0.0,
                    },
                );
            }
            if let (Some(b_al), Some(c_al)) =
                (b_sig.aliasing_rejection_db, c_sig.aliasing_rejection_db)
            {
                push_delta(
                    &mut metrics,
                    &mut regressions,
                    "aliasing_rejection_db",
                    b_al,
                    c_al,
                    DeltaRule {
                        lower_is_better: false,
                        abs_tolerance: 2.0,
                        rel_regression_pct: 0.0,
                    },
                );
            }
            if let (Some(b_aec), Some(c_aec)) = (&b_sig.aec, &c_sig.aec) {
                push_delta(
                    &mut metrics,
                    &mut regressions,
                    "aec_erle_db",
                    b_aec.erle_db,
                    c_aec.erle_db,
                    DeltaRule {
                        lower_is_better: false,
                        abs_tolerance: 1.5,
                        rel_regression_pct: 0.0,
                    },
                );
            }
        }

        if !regressions.is_empty() {
            has_regressions = true;
        }
        scenarios.push(ScenarioDiff {
            name: (*name).to_owned(),
            baseline_passed: base.passed,
            candidate_passed: cand.passed,
            metrics,
            regressions,
        });
    }

    for name in cand_map.keys() {
        if !base_map.contains_key(name) {
            added_scenarios.push((*name).to_owned());
        }
    }

    BaselineDiff {
        baseline_profile: baseline.build_profile.clone(),
        candidate_profile: candidate.build_profile.clone(),
        scenarios,
        removed_scenarios,
        added_scenarios,
        has_regressions,
    }
}

/// Renders a concise, readable terminal summary table for a [`QaReport`].
pub fn format_report_table(report: &QaReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "AudioKit QA Report [profile={} os={}/{} alloc_tracking={} overall={}]",
        report.build_profile,
        report.os,
        report.arch,
        report.allocator_tracking_active,
        if report.all_passed { "PASS" } else { "FAIL" }
    );
    let _ = writeln!(out, "{:-<116}", "");
    let _ = writeln!(
        out,
        "{:<30} {:<6} {:>9} {:>10} {:>10} {:>10} {:>8} {:>9} {:>8}",
        "Scenario",
        "Status",
        "Lat(ms)",
        "CPU p99",
        "Allocs/op",
        "Bytes/op",
        "Clicks",
        "TP(dBTP)",
        "Mem/Src"
    );
    let _ = writeln!(out, "{:-<116}", "");

    for s in &report.scenarios {
        let status = if s.passed { "PASS" } else { "FAIL" };
        let lat = s
            .signal
            .as_ref()
            .and_then(|sig| sig.measured_latency.as_ref())
            .map_or_else(|| "-".to_owned(), |l| format!("{:.1}", l.lag_ms));
        let cpu = s
            .cpu_render
            .as_ref()
            .or(s.cpu_capture.as_ref())
            .map_or_else(|| "-".to_owned(), |c| format!("{:.0}us", c.p99_us));
        let allocs = if s.resources.hot_path_calls > 0 {
            format!("{:.1}", s.resources.hot_path_allocs_per_call)
        } else {
            "-".to_owned()
        };
        let bytes = if s.resources.hot_path_calls > 0 {
            format!("{:.0}B", s.resources.hot_path_alloc_bytes_per_call)
        } else {
            "-".to_owned()
        };
        let clicks = s
            .signal
            .as_ref()
            .map_or_else(|| "-".to_owned(), |sig| sig.click_count.to_string());
        let tp = s.signal.as_ref().map_or_else(
            || "-".to_owned(),
            |sig| format!("{:.2}", sig.peaks.true_peak_dbtp),
        );
        let mem = s
            .resources
            .memory_per_source_kb
            .map_or_else(|| "-".to_owned(), |kb| format!("{kb:.1}KB"));

        let _ = writeln!(
            out,
            "{:<30} {:<6} {:>9} {:>10} {:>10} {:>10} {:>8} {:>9} {:>8}",
            s.name, status, lat, cpu, allocs, bytes, clicks, tp, mem
        );
        for check in &s.checks {
            if !check.passed {
                let _ = writeln!(
                    out,
                    "  [FAIL] {}: actual={} (target={})",
                    check.id, check.actual, check.target
                );
            }
        }
        if let Some(loc) = &s.localization {
            for finding in &loc.findings {
                let prev = finding.previous_clean_stage.as_deref().unwrap_or("<input>");
                let _ = writeln!(
                    out,
                    "  [LOCALIZED {:?}] clean at [{}] -> FIRST APPEARED at [{}]: {}",
                    finding.kind, prev, finding.first_stage, finding.detail
                );
            }
        }
    }
    let _ = writeln!(out, "{:-<116}", "");
    out
}

/// Renders a readable Baseline-vs-Candidate comparison table.
pub fn format_diff_table(diff: &BaselineDiff) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "AudioKit QA Baseline Diff [{} -> {} | regressions={}]",
        diff.baseline_profile, diff.candidate_profile, diff.has_regressions
    );
    let _ = writeln!(out, "{:-<104}", "");
    let _ = writeln!(
        out,
        "{:<28} {:<24} {:>12} {:>12} {:>12} {:<10}",
        "Scenario", "Metric", "Baseline", "Candidate", "Delta", "Verdict"
    );
    let _ = writeln!(out, "{:-<104}", "");

    for s in &diff.scenarios {
        for m in &s.metrics {
            let delta_str = match m.delta_pct {
                Some(pct) => format!("{:+.1} ({:+.1}%)", m.delta, pct),
                None => format!("{:+.2}", m.delta),
            };
            let verdict = match m.verdict {
                DiffVerdict::Improved => "IMPROVED",
                DiffVerdict::Unchanged => "ok",
                DiffVerdict::Regressed => "REGRESSED",
            };
            let _ = writeln!(
                out,
                "{:<28} {:<24} {:>12.2} {:>12.2} {:>12} {:<10}",
                s.name, m.metric, m.baseline, m.candidate, delta_str, verdict
            );
        }
        for reg in &s.regressions {
            let _ = writeln!(out, "  [REGRESSION] {}: {}", s.name, reg);
        }
    }
    let _ = writeln!(out, "{:-<104}", "");
    out
}
