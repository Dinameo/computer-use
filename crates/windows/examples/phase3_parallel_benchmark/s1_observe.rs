use std::io::{self, Write};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use agent_desktop_core::{
    Deadline, IncrementalDiffEngine, ObservationRequest, ObservationRoot, ProcessId,
    SnapshotSurface, SnapshotUpdate, TreeOptions, WindowInfo, WindowState,
    extract_structured_snapshot,
};
use agent_desktop_windows::{BulkWalkOptions, walk_uia_subtree_bulk};
use agent_desktop_windows::tree::automation::root_from_hwnd;
use agent_desktop_windows::tree::chromium::diagnose_thin_tree;
use agent_desktop_windows::tree::walk::walker::WalkBudget;
use serde::Serialize;

use crate::cli::BenchConfig;
use crate::fixture::{FixtureFleet, FixtureProfile, verify_all_destroyed};
use crate::stats::{
    BarrierGuard, CancelableBarrier, MetricSummary, ops_per_sec, reduction_pct, round2,
    speedup_ratio, summarize,
};

#[derive(Debug, Clone, Serialize)]
pub struct S1ModeResult {
    pub n_agents: usize,
    pub distinct_tids: usize,
    pub profile: String,
    pub mode: String,
    pub iterations: usize,
    pub warmup: usize,
    pub snapshot_latency_ms: MetricSummary,
    pub batch_wall_ms: MetricSummary,
    pub snapshots_per_sec: f64,
    pub speedup_s_n: f64,
    pub avg_regions: f64,
    pub avg_controls: f64,
    pub thin_tree_count: usize,
    pub full_payload_bytes: usize,
    pub unchanged_delta_bytes: usize,
    pub single_change_delta_bytes: usize,
    pub unchanged_delta_reduction_pct: f64,
    pub single_change_delta_reduction_pct: f64,
    pub delta_hit_rate_pct: f64,
    pub cleanup_verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct S1Report {
    pub scenario: &'static str,
    pub runs: Vec<S1ModeResult>,
    pub all_cleanups_verified: bool,
}

pub fn run(config: &BenchConfig) -> Result<S1Report, String> {
    let mut runs = Vec::new();
    let mut all_cleanups_verified = true;

    for profile in [FixtureProfile::Light, FixtureProfile::Heavy] {
        let mut full_baseline_tput: Option<f64> = None;
        let mut delta_baseline_tput: Option<f64> = None;

        for &n in &config.n_values {
            let fleet = FixtureFleet::spawn(
                n,
                profile,
                &format!("S1-{}", profile.as_str()),
                config.headed_physical,
            )?;
            let hwnds = fleet.hwnds();

            let full_res = run_observe_mode(
                &fleet,
                profile,
                "full",
                false,
                config.warmup,
                config.iterations,
                full_baseline_tput,
            )?;
            if full_baseline_tput.is_none() {
                full_baseline_tput = Some(full_res.snapshots_per_sec);
            }

            let delta_res = run_observe_mode(
                &fleet,
                profile,
                "incremental_delta",
                true,
                config.warmup,
                config.iterations,
                delta_baseline_tput,
            )?;
            if delta_baseline_tput.is_none() {
                delta_baseline_tput = Some(delta_res.snapshots_per_sec);
            }

            drop(fleet);
            let cleanup_ok = verify_all_destroyed(&hwnds);
            if !cleanup_ok {
                all_cleanups_verified = false;
            }

            let mut full_res = full_res;
            full_res.cleanup_verified = cleanup_ok;
            let mut delta_res = delta_res;
            delta_res.cleanup_verified = cleanup_ok;

            print_s1_row(&full_res);
            print_s1_row(&delta_res);

            runs.push(full_res);
            runs.push(delta_res);
        }
    }

    Ok(S1Report {
        scenario: "S1_MultiWindow_Parallel_Observe",
        runs,
        all_cleanups_verified,
    })
}

fn print_s1_row(r: &S1ModeResult) {
    println!(
        "  S1 | {:<5} {:<17} N={:<2} tid={} | snap P50={:>6.2} P95={:>6.2} P99={:>6.2}ms | {:.1} snap/s ({:.2}x) | ctrl={:.0} | delta_red(unch={:.1}%, chg={:.1}%) | clean={}",
        r.profile,
        r.mode,
        r.n_agents,
        r.distinct_tids,
        r.snapshot_latency_ms.p50,
        r.snapshot_latency_ms.p95,
        r.snapshot_latency_ms.p99,
        r.snapshots_per_sec,
        r.speedup_s_n,
        r.avg_controls,
        r.unchanged_delta_reduction_pct,
        r.single_change_delta_reduction_pct,
        r.cleanup_verified
    );
    let _ = io::stdout().flush();
}

#[derive(Default)]
struct AgentObserveOutput {
    latencies_ms: Vec<f64>,
    regions_sum: usize,
    controls_sum: usize,
    thin_tree_count: usize,
    full_bytes_sum: usize,
    unchanged_delta_bytes_sum: usize,
    unchanged_delta_count: usize,
    changed_delta_bytes_sum: usize,
    changed_delta_count: usize,
    delta_hits: usize,
    measured_count: usize,
}

#[allow(clippy::too_many_arguments)]
fn run_observe_mode(
    fleet: &FixtureFleet,
    profile: FixtureProfile,
    mode_label: &str,
    incremental: bool,
    warmup: usize,
    iterations: usize,
    baseline_tput: Option<f64>,
) -> Result<S1ModeResult, String> {
    let n = fleet.windows.len();
    let distinct_tids = fleet.distinct_tids();
    let total_rounds = warmup + iterations;
    let round_barrier = CancelableBarrier::new(n + 1);
    let snap_timeout_ms: u64 = match profile {
        FixtureProfile::Light => 15_000,
        FixtureProfile::Heavy => 30_000,
    };

    let window_specs: Vec<(u64, String)> = fleet
        .windows
        .iter()
        .map(|w| (w.hwnd_u64(), w.title.clone()))
        .collect();

    let mut handles = Vec::with_capacity(n);
    for (idx, (hwnd, title)) in window_specs.into_iter().enumerate() {
        let barrier = BarrierGuard::new(Arc::clone(&round_barrier));
        handles.push(thread::spawn(move || -> Result<AgentObserveOutput, String> {
            let pid = ProcessId::new(std::process::id());
            let win_info = WindowInfo {
                id: format!("w-{hwnd}"),
                title,
                app: "phase3_parallel_benchmark".to_owned(),
                pid,
                process_instance: None,
                bounds: None,
                state: WindowState::default(),
            };
            let root_source = ObservationRoot::Window(&win_info);
            let mut engine = IncrementalDiffEngine::new();
            let mut out = AgentObserveOutput::default();

            if incremental {
                // Prime baseline before warmup + measured incremental rounds.
                let prime_dl = Deadline::after(snap_timeout_ms).map_err(|e| e.to_string())?;
                let (snap, _, _) = capture_structured(&win_info, &root_source, hwnd, "prime", prime_dl)?;
                let _ = engine.diff_and_commit(snap);
            }

            for round in 0..total_rounds {
                // Wait for main coordinator to apply any per-round mutation before starting timing.
                barrier.wait()?;

                let t0 = Instant::now();
                let deadline = Deadline::after(snap_timeout_ms).map_err(|e| e.to_string())?;
                let (snap, thin_tree, _) = capture_structured(
                    &win_info,
                    &root_source,
                    hwnd,
                    &format!("s1-a{idx}-r{round}"),
                    deadline,
                )?;
                let full_bytes = serde_json::to_vec(&snap)
                    .map_err(|e| format!("serialize full snapshot: {e}"))?
                    .len();

                let update = if incremental {
                    engine.diff_and_commit(snap.clone())
                } else {
                    let mut oneshot = IncrementalDiffEngine::new();
                    oneshot.diff_and_commit(snap.clone())
                };
                let update_bytes = serde_json::to_vec(&update)
                    .map_err(|e| format!("serialize update: {e}"))?
                    .len();
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

                if round >= warmup {
                    out.latencies_ms.push(elapsed_ms);
                    out.regions_sum += snap.regions.len();
                    out.controls_sum += snap.controls.len();
                    if thin_tree {
                        out.thin_tree_count += 1;
                    }
                    out.full_bytes_sum += full_bytes;
                    out.measured_count += 1;

                    if incremental {
                        if matches!(update, SnapshotUpdate::Delta { .. }) {
                            out.delta_hits += 1;
                        }
                        if round % 2 == 1 {
                            out.changed_delta_bytes_sum += update_bytes;
                            out.changed_delta_count += 1;
                        } else {
                            out.unchanged_delta_bytes_sum += update_bytes;
                            out.unchanged_delta_count += 1;
                        }
                    }
                }

                // Signal round completion so coordinator can time the batch wall clock cleanly.
                barrier.wait()?;
            }

            barrier.disarm();
            Ok(out)
        }));
    }

    let coord_barrier = BarrierGuard::new(Arc::clone(&round_barrier));
    let mut batch_wall_ms = Vec::with_capacity(iterations);
    let mut coord_err: Option<String> = None;
    for round in 0..total_rounds {
        if incremental && round % 2 == 1 {
            for (idx, win) in fleet.windows.iter().enumerate() {
                win.set_edit_text(&format!("s1-mut-w{idx}-r{round}"));
            }
        }
        if let Err(e) = coord_barrier.wait() {
            coord_err = Some(e);
            break;
        }
        let batch_t0 = Instant::now();
        if let Err(e) = coord_barrier.wait() {
            coord_err = Some(e);
            break;
        }
        if round >= warmup {
            batch_wall_ms.push(batch_t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    if coord_err.is_none() {
        coord_barrier.disarm();
    }

    let mut all_latencies = Vec::with_capacity(n * iterations);
    let mut regions_sum = 0usize;
    let mut controls_sum = 0usize;
    let mut thin_tree_count = 0usize;
    let mut full_bytes_sum = 0usize;
    let mut unchanged_delta_bytes_sum = 0usize;
    let mut unchanged_delta_count = 0usize;
    let mut changed_delta_bytes_sum = 0usize;
    let mut changed_delta_count = 0usize;
    let mut delta_hits = 0usize;
    let mut measured_count = 0usize;

    let mut first_err: Option<String> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(res)) => {
                all_latencies.extend(res.latencies_ms);
                regions_sum += res.regions_sum;
                controls_sum += res.controls_sum;
                thin_tree_count += res.thin_tree_count;
                full_bytes_sum += res.full_bytes_sum;
                unchanged_delta_bytes_sum += res.unchanged_delta_bytes_sum;
                unchanged_delta_count += res.unchanged_delta_count;
                changed_delta_bytes_sum += res.changed_delta_bytes_sum;
                changed_delta_count += res.changed_delta_count;
                delta_hits += res.delta_hits;
                measured_count += res.measured_count;
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("S1 worker thread panicked".to_owned());
                }
            }
        }
    }
    if let Some(e) = first_err.or(coord_err) {
        return Err(e);
    }

    let total_wall_secs: f64 = batch_wall_ms.iter().sum::<f64>() / 1000.0;
    let snapshots_per_sec = ops_per_sec(measured_count, total_wall_secs);
    let speedup_s_n = speedup_ratio(snapshots_per_sec, baseline_tput);

    let full_payload_bytes = full_bytes_sum.checked_div(measured_count).unwrap_or(0);
    let unchanged_delta_bytes = if incremental {
        unchanged_delta_bytes_sum
            .checked_div(unchanged_delta_count)
            .unwrap_or(0)
    } else {
        0
    };
    let single_change_delta_bytes = if incremental {
        changed_delta_bytes_sum
            .checked_div(changed_delta_count)
            .unwrap_or(0)
    } else {
        0
    };

    let unchanged_delta_reduction_pct = if incremental {
        reduction_pct(full_payload_bytes, unchanged_delta_bytes)
    } else {
        0.0
    };
    let single_change_delta_reduction_pct = if incremental {
        reduction_pct(full_payload_bytes, single_change_delta_bytes)
    } else {
        0.0
    };
    let delta_hit_rate_pct = if incremental && measured_count > 0 {
        round2((delta_hits as f64 / measured_count as f64) * 100.0)
    } else {
        0.0
    };

    Ok(S1ModeResult {
        n_agents: n,
        distinct_tids,
        profile: profile.as_str().to_owned(),
        mode: mode_label.to_owned(),
        iterations,
        warmup,
        snapshot_latency_ms: summarize(&all_latencies),
        batch_wall_ms: summarize(&batch_wall_ms),
        snapshots_per_sec,
        speedup_s_n,
        avg_regions: round2(regions_sum as f64 / measured_count.max(1) as f64),
        avg_controls: round2(controls_sum as f64 / measured_count.max(1) as f64),
        thin_tree_count,
        full_payload_bytes,
        unchanged_delta_bytes,
        single_change_delta_bytes,
        unchanged_delta_reduction_pct,
        single_change_delta_reduction_pct,
        delta_hit_rate_pct,
        cleanup_verified: true,
    })
}

fn capture_structured(
    win_info: &WindowInfo,
    root_source: &ObservationRoot<'_>,
    hwnd: u64,
    snapshot_id: &str,
    deadline: Deadline,
) -> Result<(agent_desktop_core::StructuredSnapshot, bool, usize), String> {
    let hwnd_isize = isize::try_from(hwnd).map_err(|_| format!("hwnd {hwnd} out of range"))?;
    let uia_root = root_from_hwnd(hwnd_isize, deadline).map_err(|e| e.to_string())?;
    let walk = walk_uia_subtree_bulk(
        &uia_root,
        root_source,
        SnapshotSurface::Window,
        WalkBudget::new(12, deadline),
        BulkWalkOptions::default(),
    )
    .map_err(|e| e.to_string())?;
    let walk_stats = walk.stats.clone();
    let (tree, complete, nodes_observed) = walk
        .tree
        .into_accessibility_tree_partial()
        .map_err(|e| e.to_string())?;
    let mut snap = extract_structured_snapshot(
        &win_info.id,
        &win_info.app,
        Some(snapshot_id.to_owned()),
        &tree,
        12,
        false,
        complete,
    );
    let obs_req = ObservationRequest::snapshot(
        &TreeOptions {
            max_depth: 12,
            ..TreeOptions::default()
        },
        deadline,
    );
    let diag = diagnose_thin_tree(&walk_stats, &obs_req, false, snap.controls.len(), complete);
    if diag.thin_tree && !snap.thin_tree {
        snap.thin_tree = true;
        snap.thin_tree_reason = diag.reason.clone();
        snap.diagnostics = diag;
    }
    let is_thin = snap.thin_tree;
    Ok((snap, is_thin, nodes_observed))
}
