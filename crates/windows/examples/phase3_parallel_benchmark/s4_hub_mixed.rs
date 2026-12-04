use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use agent_desktop_core::multi_agent::{AgentCursorState, HubResponse, LeaseConfig, hub_pipe_name};
use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, ExpectedOutcome, IncrementalDiffEngine,
    ObservationRoot, PhysicalFallbackPolicy, ProcessId, SnapshotSurface, SnapshotUpdate,
    VerificationVerdict, WindowInfo, WindowState, extract_structured_snapshot,
};
use agent_desktop_windows::{BulkWalkOptions, walk_uia_subtree_bulk};
use agent_desktop_windows::control::{HybridExecutor, HybridExecutorConfig, observe_state};
use agent_desktop_windows::multi_cursor::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig,
};
use agent_desktop_windows::tree::automation::{automation_client, root_from_hwnd};
use agent_desktop_windows::tree::walk::walker::WalkBudget;
use agent_desktop_windows::tree::element::UIAElement;
use serde::Serialize;

use crate::cli::BenchConfig;
use crate::fixture::{FixtureFleet, FixtureHandles, FixtureProfile, verify_all_destroyed};
use crate::stats::{
    BarrierGuard, CancelableBarrier, MetricSummary, ops_per_sec, round2, summarize,
};

static S4_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

const AGENT_PROFILES: [(&str, &str); 8] = [
    ("Agent-1", "#2563EB"),
    ("Agent-2", "#EA580C"),
    ("Agent-3", "#7C3AED"),
    ("Agent-4", "#059669"),
    ("Agent-5", "#DC2626"),
    ("Agent-6", "#0891B2"),
    ("Agent-7", "#D97706"),
    ("Agent-8", "#DB2777"),
];

#[derive(Debug, Clone, Serialize)]
pub struct S4RunResult {
    pub n_agents: usize,
    pub distinct_tids: usize,
    pub iterations: usize,
    pub warmup: usize,
    pub total_ipc_messages: usize,
    pub total_layer1_actions: usize,
    pub delivered_verified_pct: f64,
    pub solo_baseline_ipc_rtt_us: MetricSummary,
    pub hub_ipc_rtt_us: MetricSummary,
    pub update_cursor_rtt_us: MetricSummary,
    pub ipc_msgs_per_sec: f64,
    pub layer1_act_total_ms: MetricSummary,
    pub batch_wall_ms: MetricSummary,
    pub delta_hits: usize,
    pub ipc_error_count: usize,
    pub cross_blocking_events: usize,
    pub cross_blocking_detected: bool,
    pub profile_overwritten_count: usize,
    pub profile_integrity_verified: bool,
    pub cleanup_verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct S4Report {
    pub scenario: &'static str,
    pub runs: Vec<S4RunResult>,
    pub all_cleanups_verified: bool,
}

#[derive(Default)]
struct S4WorkerOut {
    all_ipc_us: Vec<f64>,
    cursor_ipc_us: Vec<f64>,
    layer1_total_ms: Vec<f64>,
    actions_total: usize,
    actions_verified: usize,
    delta_hits: usize,
    ipc_errors: usize,
    cross_blocking: usize,
    mid_profile_overwrites: usize,
}

pub fn run(config: &BenchConfig) -> Result<S4Report, String> {
    let mut runs = Vec::new();
    let mut all_cleanups_verified = true;

    for n in config.s4_n_values() {
        let fleet = FixtureFleet::spawn(n, FixtureProfile::Light, "S4", config.headed_physical)?;
        let hwnds = fleet.hwnds();
        let res = run_n(&fleet, config)?;
        drop(fleet);
        let cleanup_ok = verify_all_destroyed(&hwnds);
        if !cleanup_ok {
            all_cleanups_verified = false;
        }
        let mut res = res;
        res.cleanup_verified = cleanup_ok;
        println!(
            "  S4 | N={:<2} tid={} | IPC RTT P50={:.1} P95={:.1} P99={:.1}us | UpdateCursor P50={:.1}us | {:.0} msg/s | L1 tot P50={:.2}ms | overwrites={} | cross_block={} | clean={}",
            res.n_agents,
            res.distinct_tids,
            res.hub_ipc_rtt_us.p50,
            res.hub_ipc_rtt_us.p95,
            res.hub_ipc_rtt_us.p99,
            res.update_cursor_rtt_us.p50,
            res.ipc_msgs_per_sec,
            res.layer1_act_total_ms.p50,
            res.profile_overwritten_count,
            res.cross_blocking_detected,
            res.cleanup_verified
        );
        let _ = io::stdout().flush();
        runs.push(res);
    }

    Ok(S4Report {
        scenario: "S4_Mixed_Workload_And_MultiCursorHub_IPC_Burst",
        runs,
        all_cleanups_verified,
    })
}

fn run_n(fleet: &FixtureFleet, config: &BenchConfig) -> Result<S4RunResult, String> {
    let n = fleet.windows.len();
    let distinct_tids = fleet.distinct_tids();
    let seq = S4_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe = hub_pipe_name(Some(&format!("p3-s4-n{n}-{}-{seq}", std::process::id())));
    let hub_cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: config.headed_physical,
        lease_config: LeaseConfig {
            default_window_ttl: Duration::from_secs(30),
            default_window_wait_timeout: Duration::from_secs(3),
            default_physical_ttl: Duration::from_millis(500),
            default_physical_wait_timeout: Duration::from_millis(500),
        },
        ..MultiCursorHubConfig::default()
    };
    let hub = MultiCursorHub::start(hub_cfg).map_err(|e| format!("S4 hub start: {e}"))?;

    let mut expected_profiles: Vec<(String, String, String)> = Vec::with_capacity(n);
    for idx in 0..n {
        let (name, color) = AGENT_PROFILES[idx % AGENT_PROFILES.len()];
        let aid = format!("s4-agent-{}", idx + 1);
        let display_name = if idx < AGENT_PROFILES.len() {
            name.to_owned()
        } else {
            format!("Agent-{}", idx + 1)
        };
        expected_profiles.push((aid, display_name, color.to_owned()));
    }

    // Measure solo 1-agent UpdateCursor baseline RTT on the same Hub pipe for cross-check.
    let solo_ipc_us = {
        let mut c = MultiCursorClient::connect(&pipe, Duration::from_secs(2))
            .map_err(|e| format!("S4 solo connect: {e}"))?;
        let _ = c
            .register("s4-solo-probe", "SoloProbe", Some("#111827".to_owned()))
            .map_err(|e| e.to_string())?;
        let mut samples = Vec::with_capacity(20);
        for i in 0..20usize {
            let t0 = Instant::now();
            let _ = c
                .update_cursor(
                    "s4-solo-probe",
                    100.0 + i as f64,
                    120.0 + i as f64,
                    AgentCursorState::Moving,
                    Some(fleet.windows[0].hwnd_u64()),
                )
                .map_err(|e| e.to_string())?;
            samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
        }
        let _ = c.unregister("s4-solo-probe");
        summarize(&samples)
    };

    let total_rounds = config.warmup + config.iterations;
    let barrier = CancelableBarrier::new(n + 1);
    let headed_physical = config.headed_physical;
    let warmup = config.warmup;
    let iterations = config.iterations;
    let mid_round = warmup + (iterations / 2);

    let specs: Vec<(FixtureHandles, String, (String, String, String))> = fleet
        .windows
        .iter()
        .zip(expected_profiles.iter().cloned())
        .map(|(w, prof)| (w.handles, w.title.clone(), prof))
        .collect();

    let mut threads = Vec::with_capacity(n);
    for (handles, title, (aid, aname, acolor)) in specs {
        let b = BarrierGuard::new(Arc::clone(&barrier));
        let p = pipe.clone();
        let expected_all = expected_profiles.clone();
        threads.push(thread::spawn(move || -> Result<S4WorkerOut, String> {
            let mut client = MultiCursorClient::connect(&p, Duration::from_secs(3))
                .map_err(|e| format!("{aid} connect: {e}"))?;
            let reg = client
                .register(&aid, &aname, Some(acolor.clone()))
                .map_err(|e| format!("{aid} register: {e}"))?;
            if reg.agent_name != aname || !reg.cursor_color.eq_ignore_ascii_case(&acolor) {
                return Err(format!("{aid} initial profile mismatch: {reg:?}"));
            }

            let automation = automation_client().map_err(|e| e.to_string())?;
            let root_hwnd = handles.root as u64;
            let edit_el = UIAElement::from(
                automation
                    .element_from_handle((handles.edit as isize).into())
                    .map_err(|e| e.to_string())?,
            );
            let save_el = UIAElement::from(
                automation
                    .element_from_handle((handles.save_btn as isize).into())
                    .map_err(|e| e.to_string())?,
            );
            let status_el = UIAElement::from(
                automation
                    .element_from_handle((handles.status_label as isize).into())
                    .map_err(|e| e.to_string())?,
            );

            let mut exec = HybridExecutor::new(HybridExecutorConfig {
                fallback_policy: if headed_physical {
                    PhysicalFallbackPolicy::AllowWithGuard
                } else {
                    PhysicalFallbackPolicy::Deny
                },
                poll_config: AdaptivePollConfig {
                    initial_interval_ms: 2,
                    max_interval_ms: 16,
                    timeout_ms: 400,
                    ..AdaptivePollConfig::default()
                },
                ..HybridExecutorConfig::default()
            });
            let init_dl = Deadline::after(10_000).map_err(|e| e.to_string())?;
            let _ = exec.register_element("edit", &edit_el, Some(root_hwnd), init_dl);
            let _ = exec.register_element("save", &save_el, Some(root_hwnd), init_dl);

            let win_info = WindowInfo {
                id: format!("w-{root_hwnd}"),
                title,
                app: "phase3_parallel_benchmark".to_owned(),
                pid: ProcessId::new(std::process::id()),
                process_instance: None,
                bounds: None,
                state: WindowState::default(),
            };
            let root_source = ObservationRoot::Window(&win_info);
            let uia_root = root_from_hwnd(root_hwnd as isize, init_dl).map_err(|e| e.to_string())?;
            let mut diff_engine = IncrementalDiffEngine::new();
            let prime_walk = walk_uia_subtree_bulk(
                &uia_root,
                &root_source,
                SnapshotSurface::Window,
                WalkBudget::new(12, init_dl),
                BulkWalkOptions::default(),
            )
            .map_err(|e| e.to_string())?;
            let (prime_tree, prime_complete, _) = prime_walk
                .tree
                .into_accessibility_tree_partial()
                .map_err(|e| e.to_string())?;
            let prime_snap = extract_structured_snapshot(
                &win_info.id,
                &win_info.app,
                Some(format!("{aid}-prime")),
                &prime_tree,
                12,
                false,
                prime_complete,
            );
            let _ = diff_engine.diff_and_commit(prime_snap);

            let mut out = S4WorkerOut::default();

            for round in 0..total_rounds {
                b.wait()?;
                let record = round >= warmup;

                // 1. Acquire own window lease over Named Pipe
                let t_acq = Instant::now();
                let lease_resp = client.acquire_window_lease(&aid, root_hwnd, Some(30_000), Some(1_000));
                let acq_us = t_acq.elapsed().as_secs_f64() * 1_000_000.0;
                match lease_resp {
                    Ok(HubResponse::LeaseAcquired { .. }) => {
                        if record {
                            out.all_ipc_us.push(acq_us);
                        }
                    }
                    Ok(HubResponse::WindowBusy { .. }) => {
                        if record {
                            out.cross_blocking += 1;
                            out.all_ipc_us.push(acq_us);
                        }
                    }
                    Ok(_) | Err(_) => {
                        if record {
                            out.ipc_errors += 1;
                        }
                    }
                }

                // 2. Burst 3 UpdateCursor frames (Moving -> Typing)
                for step in 0..3usize {
                    let state = if step < 2 {
                        AgentCursorState::Moving
                    } else {
                        AgentCursorState::Typing
                    };
                    let t_c = Instant::now();
                    let res = client.update_cursor(
                        &aid,
                        120.0 + (round as f64) * 2.0 + (step as f64) * 8.0,
                        95.0 + (step as f64) * 4.0,
                        state,
                        Some(root_hwnd),
                    );
                    let rtt_us = t_c.elapsed().as_secs_f64() * 1_000_000.0;
                    if record {
                        match res {
                            Ok(info) => {
                                out.all_ipc_us.push(rtt_us);
                                out.cursor_ipc_us.push(rtt_us);
                                if info.agent_name != aname
                                    || !info.cursor_color.eq_ignore_ascii_case(&acolor)
                                {
                                    out.mid_profile_overwrites += 1;
                                }
                            }
                            Err(_) => out.ipc_errors += 1,
                        }
                    }
                }

                // 3. Layer 1 SetValue
                let dl = Deadline::after(10_000).map_err(|e| e.to_string())?;
                let r_set = exec
                    .execute(
                        "edit",
                        &edit_el,
                        &ControlAction::SetValue {
                            value: format!("{aid}-r{round}"),
                        },
                        None,
                        Some(root_hwnd),
                        dl,
                    )
                    .map_err(|e| format!("{aid} SetValue: {e}"))?;
                if record {
                    out.actions_total += 1;
                    if r_set.verdict == VerificationVerdict::DeliveredVerified {
                        out.actions_verified += 1;
                    }
                    out.layer1_total_ms.push(r_set.metrics.total_ms);
                }

                // 4. Burst 3 UpdateCursor frames (Moving -> Clicking)
                for step in 0..3usize {
                    let state = if step < 2 {
                        AgentCursorState::Moving
                    } else {
                        AgentCursorState::Clicking
                    };
                    let t_c = Instant::now();
                    let res = client.update_cursor(
                        &aid,
                        60.0 + (step as f64) * 6.0,
                        45.0,
                        state,
                        Some(root_hwnd),
                    );
                    let rtt_us = t_c.elapsed().as_secs_f64() * 1_000_000.0;
                    if record {
                        match res {
                            Ok(info) => {
                                out.all_ipc_us.push(rtt_us);
                                out.cursor_ipc_us.push(rtt_us);
                                if info.agent_name != aname
                                    || !info.cursor_color.eq_ignore_ascii_case(&acolor)
                                {
                                    out.mid_profile_overwrites += 1;
                                }
                            }
                            Err(_) => out.ipc_errors += 1,
                        }
                    }
                }

                // 5. Layer 1 Invoke with observer
                let r_inv = exec
                    .execute_with_observer(
                        "save",
                        &save_el,
                        &ControlAction::Invoke,
                        Some(ExpectedOutcome::AnyStateChanged),
                        Some(root_hwnd),
                        dl,
                        || Some(observe_state(&status_el)),
                    )
                    .map_err(|e| format!("{aid} Invoke: {e}"))?;
                if record {
                    out.actions_total += 1;
                    if r_inv.verdict == VerificationVerdict::DeliveredVerified {
                        out.actions_verified += 1;
                    }
                    out.layer1_total_ms.push(r_inv.metrics.total_ms);
                }

                // 6. Heartbeat + Incremental Delta observe + Idle cursor + Release lease
                let t_hb = Instant::now();
                let hb_res = client.heartbeat(&aid);
                let hb_us = t_hb.elapsed().as_secs_f64() * 1_000_000.0;
                if record {
                    match hb_res {
                        Ok(()) => out.all_ipc_us.push(hb_us),
                        Err(_) => out.ipc_errors += 1,
                    }
                }

                let walk = walk_uia_subtree_bulk(
                    &uia_root,
                    &root_source,
                    SnapshotSurface::Window,
                    WalkBudget::new(12, dl),
                    BulkWalkOptions::default(),
                )
                .map_err(|e| e.to_string())?;
                let (tree, complete, _) = walk
                    .tree
                    .into_accessibility_tree_partial()
                    .map_err(|e| e.to_string())?;
                let snap = extract_structured_snapshot(
                    &win_info.id,
                    &win_info.app,
                    Some(format!("{aid}-r{round}")),
                    &tree,
                    12,
                    false,
                    complete,
                );
                let upd = diff_engine.diff_and_commit(snap);
                if record && matches!(upd, SnapshotUpdate::Delta { .. }) {
                    out.delta_hits += 1;
                }

                let t_idle = Instant::now();
                let idle_res = client.update_cursor(
                    &aid,
                    60.0,
                    45.0,
                    AgentCursorState::Idle,
                    Some(root_hwnd),
                );
                let idle_us = t_idle.elapsed().as_secs_f64() * 1_000_000.0;
                if record {
                    match idle_res {
                        Ok(info) => {
                            out.all_ipc_us.push(idle_us);
                            out.cursor_ipc_us.push(idle_us);
                            if info.agent_name != aname
                                || !info.cursor_color.eq_ignore_ascii_case(&acolor)
                            {
                                out.mid_profile_overwrites += 1;
                            }
                        }
                        Err(_) => out.ipc_errors += 1,
                    }
                }

                let t_rel = Instant::now();
                let rel_res = client.release_window_lease(&aid, root_hwnd);
                let rel_us = t_rel.elapsed().as_secs_f64() * 1_000_000.0;
                if record {
                    match rel_res {
                        Ok(()) => out.all_ipc_us.push(rel_us),
                        Err(_) => out.ipc_errors += 1,
                    }
                }

                // Mid-run profile audit across all agents on round == mid_round.
                if round == mid_round {
                    if let Ok(list) = client.list_agents() {
                        for (exp_id, exp_name, exp_color) in &expected_all {
                            match list.iter().find(|a| a.agent_id == *exp_id) {
                                Some(found) => {
                                    if found.agent_name != *exp_name
                                        || !found.cursor_color.eq_ignore_ascii_case(exp_color)
                                    {
                                        out.mid_profile_overwrites += 1;
                                    }
                                }
                                None => out.mid_profile_overwrites += 1,
                            }
                        }
                    }
                }

                b.wait()?;
            }

            b.disarm();
            let _ = client.unregister(&aid);
            Ok(out)
        }));
    }

    let coord_barrier = BarrierGuard::new(Arc::clone(&barrier));
    let mut batch_wall_ms = Vec::with_capacity(iterations);
    let mut coord_err: Option<String> = None;
    for round in 0..total_rounds {
        if let Err(e) = coord_barrier.wait() {
            coord_err = Some(e);
            break;
        }
        let t0 = Instant::now();
        if let Err(e) = coord_barrier.wait() {
            coord_err = Some(e);
            break;
        }
        if round >= warmup {
            batch_wall_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    if coord_err.is_none() {
        coord_barrier.disarm();
    }

    let mut all_ipc_us = Vec::new();
    let mut cursor_ipc_us = Vec::new();
    let mut layer1_total_ms = Vec::new();
    let mut actions_total = 0usize;
    let mut actions_verified = 0usize;
    let mut delta_hits = 0usize;
    let mut ipc_errors = 0usize;
    let mut cross_blocking = 0usize;
    let mut profile_overwritten_count = 0usize;
    let mut first_err: Option<String> = None;

    for th in threads {
        match th.join() {
            Ok(Ok(part)) => {
                all_ipc_us.extend(part.all_ipc_us);
                cursor_ipc_us.extend(part.cursor_ipc_us);
                layer1_total_ms.extend(part.layer1_total_ms);
                actions_total += part.actions_total;
                actions_verified += part.actions_verified;
                delta_hits += part.delta_hits;
                ipc_errors += part.ipc_errors;
                cross_blocking += part.cross_blocking;
                profile_overwritten_count += part.mid_profile_overwrites;
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("S4 worker thread panicked".to_owned());
                }
            }
        }
    }

    hub.stop();
    if let Some(e) = first_err.or(coord_err) {
        return Err(e);
    }

    let total_wall_secs: f64 = batch_wall_ms.iter().sum::<f64>() / 1000.0;
    let total_ipc_messages = all_ipc_us.len();
    let ipc_msgs_per_sec = ops_per_sec(total_ipc_messages, total_wall_secs);
    let delivered_verified_pct = if actions_total > 0 {
        round2((actions_verified as f64 / actions_total as f64) * 100.0)
    } else {
        0.0
    };

    Ok(S4RunResult {
        n_agents: n,
        distinct_tids,
        iterations,
        warmup,
        total_ipc_messages,
        total_layer1_actions: actions_total,
        delivered_verified_pct,
        solo_baseline_ipc_rtt_us: solo_ipc_us,
        hub_ipc_rtt_us: summarize(&all_ipc_us),
        update_cursor_rtt_us: summarize(&cursor_ipc_us),
        ipc_msgs_per_sec,
        layer1_act_total_ms: summarize(&layer1_total_ms),
        batch_wall_ms: summarize(&batch_wall_ms),
        delta_hits,
        ipc_error_count: ipc_errors,
        cross_blocking_events: cross_blocking,
        cross_blocking_detected: cross_blocking > 0,
        profile_overwritten_count,
        profile_integrity_verified: profile_overwritten_count == 0 && ipc_errors == 0,
        cleanup_verified: true,
    })
}
