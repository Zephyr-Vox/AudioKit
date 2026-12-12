//! CLI entrypoint for the AudioKit automated QA, profiling, localization, and hardware probe suite.

use audiokit_qa::alloc_tracker::TrackingAllocator;
use audiokit_qa::baseline::{QaReport, diff_reports, format_diff_table, format_report_table};
use audiokit_qa::error::{QaError, QaResult};
use audiokit_qa::hardware::{
    HardwareLoopbackConfig, ProcessLoopbackConfig, list_hardware_devices, run_hardware_loopback,
    run_process_loopback_probe,
};
use audiokit_qa::scenarios::{
    SuiteOptions, SuiteProfile, list_scenario_names, run_named_scenario, run_suite,
};
use std::path::PathBuf;
use std::process::ExitCode;

#[global_allocator]
static ALLOC: TrackingAllocator = TrackingAllocator;

fn print_usage() {
    eprintln!(
        "audiokit-qa — AudioKit automated QA, profiling, fault localization, and hardware probe CLI

USAGE:
  audiokit-qa list
  audiokit-qa run [--profile quick|full|bench] [--scenario <name>] [--taps] [--dump-stages <dir>] [--strict-slo] [--save-baseline <path>] [--json]
  audiokit-qa diagnose --scenario <name> [--dump-stages <dir>] [--json]
  audiokit-qa compare --baseline <a.json> --candidate <b.json> [--fail-on-regression] [--json]
  audiokit-qa hw devices [--json]
  audiokit-qa hw loopback [--input <id>] [--output <id>] [--endpoint-loopback] [--duration-secs 4] [--out-dir <dir>] [--json]
  audiokit-qa hw process-loopback --pid <PID> [--exclude-tree] [--duration-secs 4] [--out-dir <dir>] [--json]"
    );
}

fn next_arg(args: &[String], index: &mut usize, flag: &str) -> QaResult<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| QaError::InvalidInput(format!("missing value for {flag}")))
}

fn run_cli() -> QaResult<u8> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return Ok(0);
    }

    match args[0].as_str() {
        "list" => {
            for name in list_scenario_names() {
                println!("{name}");
            }
            Ok(0)
        }
        "run" => cmd_run(&args[1..]),
        "diagnose" => cmd_diagnose(&args[1..]),
        "compare" => cmd_compare(&args[1..]),
        "hw" => cmd_hw(&args[1..]),
        other => Err(QaError::InvalidInput(format!(
            "unknown subcommand: {other}"
        ))),
    }
}

fn cmd_run(args: &[String]) -> QaResult<u8> {
    let mut options = SuiteOptions::default();
    let mut single_scenario: Option<String> = None;
    let mut save_baseline: Option<PathBuf> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                let val = next_arg(args, &mut i, "--profile")?;
                options.profile = match val.as_str() {
                    "quick" => SuiteProfile::Quick,
                    "full" => SuiteProfile::Full,
                    "bench" => SuiteProfile::Bench,
                    _ => {
                        return Err(QaError::InvalidInput(format!(
                            "invalid --profile `{val}` (expected quick|full|bench)"
                        )));
                    }
                };
            }
            "--scenario" => {
                single_scenario = Some(next_arg(args, &mut i, "--scenario")?);
            }
            "--taps" => {
                options.enable_stage_taps = true;
            }
            "--dump-stages" => {
                options.enable_stage_taps = true;
                options.dump_stages_dir =
                    Some(PathBuf::from(next_arg(args, &mut i, "--dump-stages")?));
            }
            "--strict-slo" => {
                options.strict_slo = true;
            }
            "--save-baseline" => {
                save_baseline = Some(PathBuf::from(next_arg(args, &mut i, "--save-baseline")?));
            }
            "--json" => {
                json_output = true;
            }
            other => {
                return Err(QaError::InvalidInput(format!("unknown flag: {other}")));
            }
        }
        i += 1;
    }

    let report = if let Some(name) = single_scenario {
        let scenario = run_named_scenario(&name, &options)?;
        QaReport::from_scenarios(
            vec![scenario],
            audiokit_qa::alloc_tracker::is_tracking_allocator_active(),
        )
    } else {
        run_suite(&options)?
    };

    if let Some(path) = &save_baseline {
        report.save_json(path)?;
        eprintln!("Saved baseline report to {}", path.display());
    }

    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report_table(&report));
    }

    Ok(if report.all_passed { 0 } else { 1 })
}

fn cmd_diagnose(args: &[String]) -> QaResult<u8> {
    let mut scenario_name: Option<String> = None;
    let mut dump_dir: Option<PathBuf> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scenario" => {
                scenario_name = Some(next_arg(args, &mut i, "--scenario")?);
            }
            "--dump-stages" => {
                dump_dir = Some(PathBuf::from(next_arg(args, &mut i, "--dump-stages")?));
            }
            "--json" => {
                json_output = true;
            }
            other => {
                return Err(QaError::InvalidInput(format!("unknown flag: {other}")));
            }
        }
        i += 1;
    }

    let name = scenario_name.ok_or_else(|| QaError::InvalidInput("missing --scenario".into()))?;
    let options = SuiteOptions {
        profile: SuiteProfile::Full,
        enable_stage_taps: true,
        dump_stages_dir: dump_dir,
        strict_slo: false,
    };
    let scenario = run_named_scenario(&name, &options)?;
    let report = QaReport::from_scenarios(
        vec![scenario],
        audiokit_qa::alloc_tracker::is_tracking_allocator_active(),
    );
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report_table(&report));
        if let Some(loc) = report
            .scenarios
            .first()
            .and_then(|s| s.localization.as_ref())
        {
            println!("Stage-by-stage progression:");
            for st in &loc.stages {
                println!(
                    "  - {:<24} frames={:<7} peak={:>6.2}dBFS tp={:>6.2}dBTP clicks={:<3} dropouts={:<3} lat={}",
                    st.stage_name,
                    st.quality.frames,
                    st.quality.peaks.sample_peak_dbfs,
                    st.quality.peaks.true_peak_dbtp,
                    st.quality.click_count,
                    st.quality.dropout_count,
                    st.latency_vs_input_ms
                        .map_or_else(|| "-".to_owned(), |l| format!("{l:.2}ms")),
                );
            }
            if !loc.dumped_files.is_empty() {
                println!("Dumped stage WAV files:");
                for path in &loc.dumped_files {
                    println!("  {path}");
                }
            }
        }
    }
    Ok(if report.all_passed { 0 } else { 1 })
}

fn cmd_compare(args: &[String]) -> QaResult<u8> {
    let mut baseline_path: Option<PathBuf> = None;
    let mut candidate_path: Option<PathBuf> = None;
    let mut fail_on_regression = false;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--baseline" => {
                baseline_path = Some(PathBuf::from(next_arg(args, &mut i, "--baseline")?));
            }
            "--candidate" => {
                candidate_path = Some(PathBuf::from(next_arg(args, &mut i, "--candidate")?));
            }
            "--fail-on-regression" => {
                fail_on_regression = true;
            }
            "--json" => {
                json_output = true;
            }
            other => {
                return Err(QaError::InvalidInput(format!("unknown flag: {other}")));
            }
        }
        i += 1;
    }

    let base_p =
        baseline_path.ok_or_else(|| QaError::InvalidInput("missing --baseline <path>".into()))?;
    let cand_p =
        candidate_path.ok_or_else(|| QaError::InvalidInput("missing --candidate <path>".into()))?;
    let baseline = QaReport::load_json(&base_p)?;
    let candidate = QaReport::load_json(&cand_p)?;
    let diff = diff_reports(&baseline, &candidate);

    if json_output {
        println!("{}", serde_json::to_string_pretty(&diff)?);
    } else {
        print!("{}", format_diff_table(&diff));
    }

    if fail_on_regression && diff.has_regressions {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn cmd_hw(args: &[String]) -> QaResult<u8> {
    if args.is_empty() {
        return Err(QaError::InvalidInput(
            "expected `hw devices`, `hw loopback`, or `hw process-loopback`".into(),
        ));
    }
    match args[0].as_str() {
        "devices" => {
            let json_output = args[1..].iter().any(|a| a == "--json");
            let report = list_hardware_devices()?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Platform: {}/{} | cpal={} endpoint_loopback={} process_loopback={}",
                    report.capabilities.os,
                    report.capabilities.arch,
                    report.capabilities.native_cpal,
                    report.capabilities.endpoint_loopback,
                    report.capabilities.process_loopback
                );
                for dev in &report.devices {
                    let tags = format!(
                        "{}{}{}{}",
                        if dev.input { "IN " } else { "" },
                        if dev.output { "OUT " } else { "" },
                        if dev.default_input {
                            "[DEFAULT_IN] "
                        } else {
                            ""
                        },
                        if dev.default_output {
                            "[DEFAULT_OUT]"
                        } else {
                            ""
                        },
                    );
                    println!("  - {} | id={} | {}", dev.name, dev.id, tags.trim());
                }
            }
            Ok(0)
        }
        "loopback" => {
            let mut cfg = HardwareLoopbackConfig::default();
            let mut json_output = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--input" => cfg.input_device_id = Some(next_arg(args, &mut i, "--input")?),
                    "--output" => cfg.output_device_id = Some(next_arg(args, &mut i, "--output")?),
                    "--endpoint-loopback" => cfg.endpoint_loopback = true,
                    "--duration-secs" => {
                        let v = next_arg(args, &mut i, "--duration-secs")?;
                        cfg.duration_secs = v.parse().map_err(|_| {
                            QaError::InvalidInput(format!("invalid --duration-secs: {v}"))
                        })?;
                    }
                    "--out-dir" => {
                        cfg.out_dir = Some(PathBuf::from(next_arg(args, &mut i, "--out-dir")?));
                    }
                    "--json" => json_output = true,
                    other => {
                        return Err(QaError::InvalidInput(format!("unknown flag: {other}")));
                    }
                }
                i += 1;
            }
            let report = run_hardware_loopback(&cfg)?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Hardware Loopback [{}] => {}",
                    report.mode,
                    if report.passed { "PASS" } else { "FAIL" }
                );
                if let Some(lat) = &report.loopback_latency {
                    println!(
                        "  Measured latency: {:.2} ms (conf={:.2}, method={})",
                        lat.lag_ms, lat.confidence, lat.method
                    );
                }
                println!(
                    "  Captured: frames={} peak={:.2}dBFS tp={:.2}dBTP clicks={}",
                    report.captured_signal.frames,
                    report.captured_signal.peaks.sample_peak_dbfs,
                    report.captured_signal.peaks.true_peak_dbtp,
                    report.captured_signal.click_count
                );
                for c in &report.checks {
                    println!(
                        "  [{}] {}: {} (target={})",
                        if c.passed { "PASS" } else { "FAIL" },
                        c.id,
                        c.actual,
                        c.target
                    );
                }
            }
            Ok(if report.passed { 0 } else { 1 })
        }
        "process-loopback" => {
            let mut pid: Option<u32> = None;
            let mut include_tree = true;
            let mut duration_secs = 4_u64;
            let mut out_dir: Option<PathBuf> = None;
            let mut json_output = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--pid" => {
                        let v = next_arg(args, &mut i, "--pid")?;
                        pid =
                            Some(v.parse().map_err(|_| {
                                QaError::InvalidInput(format!("invalid --pid: {v}"))
                            })?);
                    }
                    "--exclude-tree" => include_tree = false,
                    "--duration-secs" => {
                        let v = next_arg(args, &mut i, "--duration-secs")?;
                        duration_secs = v.parse().map_err(|_| {
                            QaError::InvalidInput(format!("invalid --duration-secs: {v}"))
                        })?;
                    }
                    "--out-dir" => {
                        out_dir = Some(PathBuf::from(next_arg(args, &mut i, "--out-dir")?));
                    }
                    "--json" => json_output = true,
                    other => {
                        return Err(QaError::InvalidInput(format!("unknown flag: {other}")));
                    }
                }
                i += 1;
            }
            let process_id = pid.ok_or_else(|| QaError::InvalidInput("missing --pid".into()))?;
            let report = run_process_loopback_probe(&ProcessLoopbackConfig {
                process_id,
                include_tree,
                duration_secs,
                out_dir,
            })?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "WASAPI Process Loopback [pid={} include_tree={}] => {}",
                    report.process_id,
                    report.include_tree,
                    if report.passed { "PASS" } else { "FAIL" }
                );
                for c in &report.checks {
                    println!(
                        "  [{}] {}: {} (target={})",
                        if c.passed { "PASS" } else { "FAIL" },
                        c.id,
                        c.actual,
                        c.target
                    );
                }
            }
            Ok(if report.passed { 0 } else { 1 })
        }
        other => Err(QaError::InvalidInput(format!(
            "unknown `hw` subcommand: {other}"
        ))),
    }
}

fn main() -> ExitCode {
    match run_cli() {
        Ok(code) => ExitCode::from(code),
        Err(QaError::InvalidInput(msg)) => {
            eprintln!("error: {msg}");
            ExitCode::from(2)
        }
        Err(QaError::Unsupported(msg)) => {
            eprintln!("unsupported: {msg}");
            ExitCode::from(3)
        }
        Err(err) => {
            eprintln!("failed: {err}");
            ExitCode::from(4)
        }
    }
}
