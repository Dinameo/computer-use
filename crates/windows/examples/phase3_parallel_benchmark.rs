//! Phase 3 Automated Parallel Benchmark Suite (`N = 1, 2, 4, 8`).
//!
//! Runs 100% headless by default (no focus steal, no physical mouse movement)
//! unless `--physical-overlay` is explicitly passed.
//!
//! Scenarios implemented:
//! - S1: Multi-Window Parallel Observe (Light ~25 controls & Heavy ~300 controls,
//!   Full Snapshot vs Incremental Delta)
//! - S2: True Parallel Layer-1 Headless Act (SetValue / Invoke / Toggle on N
//!   independent windows, `mouse_moved == false`)
//! - S3: Same-Window FIFO Contention & StaleRef Safety (N = 2, 4, 8)
//! - S4: Mixed Parallel Workload + MultiCursorHub Named Pipe IPC Burst (N = 4, 8)
//! - S5 Direct mode (`--s5-direct`) & Fixture Server mode (`--fixture-server`)
//!   consumed by `scripts/phase3_mcp_cli_parallel_bench.py`.

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("phase3_parallel_benchmark requires Windows (target_os = \"windows\").");
}

#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/cli.rs"]
mod cli;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/fixture.rs"]
mod fixture;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/s1_observe.rs"]
mod s1_observe;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/s2_act.rs"]
mod s2_act;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/s3_contention.rs"]
mod s3_contention;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/s4_hub_mixed.rs"]
mod s4_hub_mixed;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/s5_direct.rs"]
mod s5_direct;
#[cfg(target_os = "windows")]
#[path = "phase3_parallel_benchmark/stats.rs"]
mod stats;

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    match win_entry::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("phase3_parallel_benchmark failed: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "windows")]
mod win_entry {
    use std::fs;
    use std::io::{self, BufRead, Write};
    use std::path::Path;

    use agent_desktop_windows::ensure_owned_process_mta_and_dpi;
    use serde::Serialize;
    use serde_json::json;

    use crate::cli::{BenchConfig, FixtureProfileArg, RunMode, ScenarioId};
    use crate::fixture::{FixtureFleet, FixtureProfile, verify_all_destroyed};
    use crate::s1_observe::{self, S1Report};
    use crate::s2_act::{self, S2Report};
    use crate::s3_contention::{self, S3Report};
    use crate::s4_hub_mixed::{self, S4Report};
    use crate::s5_direct;

    #[derive(Debug, Serialize)]
    struct SuiteReport {
        benchmark: &'static str,
        platform: &'static str,
        arch: &'static str,
        headless_default: bool,
        iterations: usize,
        warmup: usize,
        n_values: Vec<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        s1_observe: Option<S1Report>,
        #[serde(skip_serializing_if = "Option::is_none")]
        s2_act: Option<S2Report>,
        #[serde(skip_serializing_if = "Option::is_none")]
        s3_contention: Option<S3Report>,
        #[serde(skip_serializing_if = "Option::is_none")]
        s4_hub_mixed: Option<S4Report>,
    }

    pub fn run() -> Result<(), String> {
        let config = BenchConfig::parse()?;
        ensure_owned_process_mta_and_dpi().map_err(|e| e.to_string())?;

        match config.mode {
            RunMode::FixtureServer => run_fixture_server(&config),
            RunMode::S5Direct => run_s5_direct(&config),
            RunMode::Benchmark => run_suite(&config),
        }
    }

    fn run_fixture_server(config: &BenchConfig) -> Result<(), String> {
        let profile = match config.fixture_profile {
            FixtureProfileArg::Light => FixtureProfile::Light,
            FixtureProfileArg::Heavy => FixtureProfile::Heavy,
        };
        let fleet = FixtureFleet::spawn(
            config.fixture_count,
            profile,
            "S5Srv",
            config.headed_physical,
        )?;
        let hwnds = fleet.hwnds();
        let windows_json: Vec<_> = fleet
            .windows
            .iter()
            .map(|w| {
                json!({
                    "hwnd": w.hwnd_u64(),
                    "tid": w.tid(),
                    "window_id": format!("w-{}", w.hwnd_u64()),
                    "title": w.title,
                    "profile": profile.as_str(),
                })
            })
            .collect();
        let ready = json!({
            "ready": true,
            "pid": std::process::id(),
            "distinct_tids": fleet.distinct_tids(),
            "headless": !config.headed_physical,
            "windows": windows_json,
        });
        println!("{ready}");
        let _ = io::stdout().flush();

        // Keep windows pumping until parent closes stdin or sends an EOF/quit line.
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) => {
                    let trimmed = text.trim();
                    if trimmed.eq_ignore_ascii_case("quit")
                        || trimmed.eq_ignore_ascii_case("exit")
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }

        drop(fleet);
        if !verify_all_destroyed(&hwnds) {
            return Err("fixture server failed to destroy all Win32 windows".to_owned());
        }
        Ok(())
    }

    fn run_s5_direct(config: &BenchConfig) -> Result<(), String> {
        let out = s5_direct::run(config)?;
        write_or_print_json(config.json_out.as_deref(), &out)?;
        println!(
            "[S5 Direct Rust Executor] runs={} cleanup_verified={}",
            out.runs.len(),
            out.cleanup_verified
        );
        for r in &out.runs {
            println!(
                "  N={:<2} | full={:.2}ms set={:.2}ms inv={:.2}ms tog={:.2}ms delta={:.2}ms | cycle P50={:.2}ms P95={:.2}ms P99={:.2}ms | batch P50={:.2}ms | {:.2} cyc/s ({:.2}x) | err={}",
                r.n_agents,
                r.observe_full_ms.p50,
                r.act_set_value_ms.p50,
                r.act_invoke_ms.p50,
                r.act_toggle_ms.p50,
                r.observe_delta_ms.p50,
                r.cycle_total_ms.p50,
                r.cycle_total_ms.p95,
                r.cycle_total_ms.p99,
                r.batch_wall_ms.p50,
                r.cycles_per_sec,
                r.speedup_s_n,
                r.error_count
            );
        }
        Ok(())
    }

    fn run_suite(config: &BenchConfig) -> Result<(), String> {
        println!("=========================================================================");
        println!(
            "  Phase 3 Parallel Benchmark Suite | headless={} | warmup={} | iterations={} | N={:?}",
            !config.headed_physical, config.warmup, config.iterations, config.n_values
        );
        println!("=========================================================================");

        let s1 = if config.scenarios.contains(&ScenarioId::S1) {
            println!("\n[S1] Running Multi-Window Parallel Observe (Light & Heavy, Full & Delta)...");
            Some(s1_observe::run(config)?)
        } else {
            None
        };

        let s2 = if config.scenarios.contains(&ScenarioId::S2) {
            println!("\n[S2] Running True Parallel Layer-1 Headless Act (SetValue/Invoke/Toggle)...");
            Some(s2_act::run(config)?)
        } else {
            None
        };

        let s3 = if config.scenarios.contains(&ScenarioId::S3) {
            println!("\n[S3] Running Same-Window Contention & StaleRef Safety...");
            Some(s3_contention::run(config)?)
        } else {
            None
        };

        let s4 = if config.scenarios.contains(&ScenarioId::S4) {
            println!("\n[S4] Running Mixed Parallel Workload + MultiCursorHub IPC Burst...");
            Some(s4_hub_mixed::run(config)?)
        } else {
            None
        };

        let report = SuiteReport {
            benchmark: "phase3_parallel_benchmark_suite",
            platform: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            headless_default: !config.headed_physical,
            iterations: config.iterations,
            warmup: config.warmup,
            n_values: config.n_values.clone(),
            s1_observe: s1,
            s2_act: s2,
            s3_contention: s3,
            s4_hub_mixed: s4,
        };

        if let Some(path) = config.json_out.as_deref() {
            write_or_print_json(Some(path), &report)?;
            println!("\nSaved JSON report to {}", path.display());
        }
        Ok(())
    }

    fn write_or_print_json<T: Serialize>(path: Option<&Path>, value: &T) -> Result<(), String> {
        let json_str = serde_json::to_string_pretty(value)
            .map_err(|e| format!("failed to serialize JSON output: {e}"))?;
        if let Some(out_path) = path {
            if let Some(parent) = out_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create dir '{}': {e}", parent.display()))?;
            }
            fs::write(out_path, format!("{json_str}\n"))
                .map_err(|e| format!("failed to write '{}': {e}", out_path.display()))?;
        } else {
            println!("{json_str}");
        }
        Ok(())
    }
}
