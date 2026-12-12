//! High-resolution timing percentile and hot-path resource profiling models.

use crate::alloc_tracker::AllocStats;
use serde::{Deserialize, Serialize};

/// Exact percentile latency and deadline-miss summary for a synchronous audio worker stage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimingSummary {
    /// Number of measured ordinary calls (warmup calls excluded).
    pub count: u64,
    /// Mean call duration in microseconds.
    pub mean_us: f64,
    /// Median (p50) call duration in microseconds.
    pub p50_us: f64,
    /// 95th percentile call duration in microseconds.
    pub p95_us: f64,
    /// 99th percentile call duration in microseconds.
    pub p99_us: f64,
    /// 99.9th percentile call duration in microseconds.
    pub p99_9_us: f64,
    /// Worst-case call duration in microseconds.
    pub max_us: f64,
    /// Real-time call budget in microseconds (for example, `10_000.0` for a 10 ms render period).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_us: Option<f64>,
    /// Number of calls exceeding `budget_us`.
    pub over_budget_count: u64,
    /// Percentage of calls exceeding `budget_us` (`0.0..=100.0`).
    pub over_budget_pct: f64,
    /// Mean CPU utilization relative to `budget_us` (`mean_us / budget_us * 100.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_budget_utilization_pct: Option<f64>,
    /// p99 CPU utilization relative to `budget_us` (`p99_us / budget_us * 100.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_budget_utilization_pct: Option<f64>,
}

impl TimingSummary {
    /// Builds an exact percentile summary from raw nanosecond samples.
    pub fn from_nanos(samples_ns: &[u64], budget_us: Option<f64>) -> Option<Self> {
        if samples_ns.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = samples_ns.to_vec();
        sorted.sort_unstable();
        let count = sorted.len() as u64;
        let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
        let mean_us = (sum as f64 / count as f64) / 1_000.0;
        let pct = |q: f64| -> f64 {
            let idx = ((sorted.len() as f64 - 1.0) * q).round() as usize;
            sorted[idx.min(sorted.len() - 1)] as f64 / 1_000.0
        };
        let p50_us = pct(0.50);
        let p95_us = pct(0.95);
        let p99_us = pct(0.99);
        let p99_9_us = pct(0.999);
        let max_us = sorted[sorted.len() - 1] as f64 / 1_000.0;

        let (over_budget_count, over_budget_pct, mean_util, p99_util) =
            if let Some(budget) = budget_us.filter(|&b| b > 0.0) {
                let budget_ns = (budget * 1_000.0).round() as u64;
                let over = sorted.iter().filter(|&&v| v > budget_ns).count() as u64;
                (
                    over,
                    over as f64 * 100.0 / count as f64,
                    Some(mean_us * 100.0 / budget),
                    Some(p99_us * 100.0 / budget),
                )
            } else {
                (0, 0.0, None, None)
            };

        Some(Self {
            count,
            mean_us,
            p50_us,
            p95_us,
            p99_us,
            p99_9_us,
            max_us,
            budget_us,
            over_budget_count,
            over_budget_pct,
            mean_budget_utilization_pct: mean_util,
            p99_budget_utilization_pct: p99_util,
        })
    }
}

/// Hot-path heap allocation and steady-state memory footprint report for a scenario.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceProfile {
    /// Number of steady-state hot-path calls profiled.
    pub hot_path_calls: u64,
    /// Total heap allocations (`alloc` + `realloc`) across all profiled hot-path calls.
    pub hot_path_allocs_total: u64,
    /// Average heap allocations per hot-path call (refactor target: `0.0`).
    pub hot_path_allocs_per_call: f64,
    /// Average allocator operations (`alloc + dealloc + realloc`) per hot-path call.
    pub hot_path_ops_per_call: f64,
    /// Total heap bytes allocated across all profiled hot-path calls.
    pub hot_path_alloc_bytes_total: u64,
    /// Average heap bytes allocated per hot-path call (refactor target: `0.0`).
    pub hot_path_alloc_bytes_per_call: f64,
    /// Base graph heap footprint in KiB before registering sources (if measured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_memory_kb: Option<f64>,
    /// Incremental heap footprint in KiB per registered source/stream (if measured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_per_source_kb: Option<f64>,
    /// Peak net heap delta observed during the measured scope in KiB.
    pub peak_heap_delta_kb: f64,
    /// Net retained heap growth over a long soak or after teardown in KiB (leak indicator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_leak_kb: Option<f64>,
}

impl ResourceProfile {
    /// Populates hot-path allocation rates from accumulated [`AllocStats`].
    pub fn from_hot_path(calls: u64, stats: AllocStats) -> Self {
        let allocs = stats.alloc_count.saturating_add(stats.realloc_count);
        let denom = calls.max(1) as f64;
        Self {
            hot_path_calls: calls,
            hot_path_allocs_total: allocs,
            hot_path_allocs_per_call: allocs as f64 / denom,
            hot_path_ops_per_call: stats.total_ops() as f64 / denom,
            hot_path_alloc_bytes_total: stats.alloc_bytes,
            hot_path_alloc_bytes_per_call: stats.alloc_bytes as f64 / denom,
            base_memory_kb: None,
            memory_per_source_kb: None,
            peak_heap_delta_kb: stats.peak_net_bytes.max(0) as f64 / 1024.0,
            retained_leak_kb: None,
        }
    }
}
