use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use agent_desktop_core::multi_agent::{HubResponse, LockManager, hub_pipe_name};
use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, ErrorCode, ExpectedOutcome,
    PhysicalFallbackPolicy, VerificationVerdict,
};
use agent_desktop_windows::control::{HybridExecutor, HybridExecutorConfig, observe_state};
use agent_desktop_windows::multi_cursor::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig,
};
use agent_desktop_windows::tree::automation::automation_client;
use agent_desktop_windows::tree::element::UIAElement;
use serde::Serialize;

use crate::cli::BenchConfig;
use crate::fixture::{FixtureProfile, FixtureWindow, verify_all_destroyed};
use crate::stats::{BarrierGuard, CancelableBarrier, MetricSummary, round2, summarize};

static S3_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub struct S3RunResult {
    pub n_agents: usize,
    pub distinct_tids: usize,
    pub iterations: usize,
    pub warmup: usize,
    pub total_contended_cycles: usize,
    pub queue_wait_ms: MetricSummary,
    pub contended_op_total_ms: MetricSummary,
    pub batch_wall_ms: MetricSummary,
    pub window_busy_probes: usize,
    pub window_busy_rejected: usize,
    pub panic_count: usize,
    pub data_corruption_count: usize,
    pub stale_ref_injected: usize,
    pub stale_ref_caught: usize,
    pub stale_ref_catch_rate_pct: f64,
    pub misfire_side_effects: usize,
    pub recovery_verified: bool,
    pub cleanup_verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct S3Report {
    pub scenario: &'static str,
    pub runs: Vec<S3RunResult>,
    pub all_cleanups_verified: bool,
}

#[derive(Default)]
struct ContentionWorkerOut {
    queue_wait_ms: Vec<f64>,
    op_total_ms: Vec<f64>,
    cycles: usize,
    corruptions: usize,
}

pub fn run(config: &BenchConfig) -> Result<S3Report, String> {
    let mut runs = Vec::new();
    let mut all_cleanups_verified = true;

    for n in config.s3_n_values() {
        let win = FixtureWindow::spawn(
            &format!("CU-P3-S3-Shared-N{n}"),
            60,
            60,
            FixtureProfile::Light,
            config.headed_physical,
        )?;
        thread::sleep(Duration::from_millis(80));
        let root_hwnd = win.handles.root;
        let res = run_n(&win, n, config)?;
        drop(win);
        let cleanup_ok = verify_all_destroyed(&[root_hwnd]);
        if !cleanup_ok {
            all_cleanups_verified = false;
        }
        let mut res = res;
        res.cleanup_verified = cleanup_ok;
        println!(
            "  S3 | N={:<2} | queue_wait P50={:.2} P95={:.2} P99={:.2}ms | WindowBusy={}/{} | panic={} | corrupt={} | StaleRef={}/{} ({:.1}%) | misfire={} | rec={} | clean={}",
            res.n_agents,
            res.queue_wait_ms.p50,
            res.queue_wait_ms.p95,
            res.queue_wait_ms.p99,
            res.window_busy_rejected,
            res.window_busy_probes,
            res.panic_count,
            res.data_corruption_count,
            res.stale_ref_caught,
            res.stale_ref_injected,
            res.stale_ref_catch_rate_pct,
            res.misfire_side_effects,
            res.recovery_verified,
            res.cleanup_verified
        );
        let _ = io::stdout().flush();
        runs.push(res);
    }

    Ok(S3Report {
        scenario: "S3_SameWindow_Contention_And_StaleRef_Safety",
        runs,
        all_cleanups_verified,
    })
}

fn run_n(win: &FixtureWindow, n: usize, config: &BenchConfig) -> Result<S3RunResult, String> {
    let shared_hwnd = win.hwnd_u64();
    let seq = S3_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe = hub_pipe_name(Some(&format!("p3-s3-n{n}-{}-{seq}", std::process::id())));
    let hub_cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: config.headed_physical,
        ..MultiCursorHubConfig::default()
    };
    let hub = MultiCursorHub::start(hub_cfg).map_err(|e| format!("S3 hub start: {e}"))?;

    // Explicit Hub WindowBusy probe: 1 holder vs N-1 concurrent contenders.
    let mut holder_client =
        MultiCursorClient::connect(&pipe, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let _ = holder_client
        .register("s3-holder", "S3-Holder", Some("#2563EB".to_owned()))
        .map_err(|e| e.to_string())?;
    let held = holder_client
        .acquire_window_lease("s3-holder", shared_hwnd, Some(3_000), Some(300))
        .map_err(|e| e.to_string())?;
    if !matches!(held, HubResponse::LeaseAcquired { .. }) {
        hub.stop();
        return Err(format!("S3 WindowBusy probe holder failed: {held:?}"));
    }

    let mut busy_rejected = 0usize;
    let busy_probes = n.saturating_sub(1);
    let busy_barrier = CancelableBarrier::new(busy_probes.max(1));
    let mut busy_threads = Vec::with_capacity(busy_probes);
    for idx in 1..n {
        let p = pipe.clone();
        let b = BarrierGuard::new(Arc::clone(&busy_barrier));
        busy_threads.push(thread::spawn(move || -> Result<bool, String> {
            let mut client =
                MultiCursorClient::connect(&p, Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let aid = format!("s3-contender-{idx}");
            let _ = client
                .register(&aid, &aid, None)
                .map_err(|e| e.to_string())?;
            b.wait()?;
            b.disarm();
            let resp = client
                .acquire_window_lease(&aid, shared_hwnd, Some(3_000), Some(30))
                .map_err(|e| e.to_string())?;
            let _ = client.unregister(&aid);
            Ok(matches!(resp, HubResponse::WindowBusy { .. }))
        }));
    }
    let mut busy_err: Option<String> = None;
    for th in busy_threads {
        match th.join() {
            Ok(Ok(true)) => busy_rejected += 1,
            Ok(Ok(false)) => {}
            Ok(Err(e)) => {
                if busy_err.is_none() {
                    busy_err = Some(e);
                }
            }
            Err(_) => {
                if busy_err.is_none() {
                    busy_err = Some("S3 busy probe panicked".to_owned());
                }
            }
        }
    }
    let _ = holder_client.release_window_lease("s3-holder", shared_hwnd);
    let _ = holder_client.unregister("s3-holder");
    hub.stop();
    if let Some(e) = busy_err {
        return Err(e);
    }

    // 3A: Same-window FIFO contention & data integrity across N agents.
    let locks = Arc::new(LockManager::default());
    let total_rounds = config.warmup + config.iterations;
    let barrier = CancelableBarrier::new(n + 1);
    let panic_count = Arc::new(AtomicUsize::new(0));
    let handles = win.handles;
    let headed_physical = config.headed_physical;
    let warmup = config.warmup;
    let win_ptr = (win as *const FixtureWindow) as usize;

    let mut workers = Vec::with_capacity(n);
    for idx in 0..n {
        let b = BarrierGuard::new(Arc::clone(&barrier));
        let locks_ref = Arc::clone(&locks);
        let panics = Arc::clone(&panic_count);
        workers.push(thread::spawn(move || -> Result<ContentionWorkerOut, String> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let automation = automation_client().map_err(|e| e.to_string())?;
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

                // Inner executor does not double-acquire the outer LockManager lease so the outer
                // guard keeps the edit + readback + invoke section atomic against sibling contenders.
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
                let reg_dl = Deadline::after(10_000).map_err(|e| e.to_string())?;
                let _ = exec.register_element("edit", &edit_el, Some(shared_hwnd), reg_dl);
                let _ = exec.register_element("save", &save_el, Some(shared_hwnd), reg_dl);

                let mut out = ContentionWorkerOut::default();
                let win_ref = unsafe { &*(win_ptr as *const FixtureWindow) };

                for round in 0..total_rounds {
                    b.wait()?;
                    let op_t0 = Instant::now();
                    let q_t0 = Instant::now();
                    let _lease = locks_ref
                        .acquire_window_lease_guard(
                            shared_hwnd,
                            &format!("s3-agent-{idx}"),
                            Some(Duration::from_secs(5)),
                            Some(Duration::from_secs(20)),
                        )
                        .map_err(|e| format!("S3 agent {idx} lease error: {e}"))?;
                    let wait_ms = q_t0.elapsed().as_secs_f64() * 1000.0;

                    let dl = Deadline::after(15_000).map_err(|e| e.to_string())?;
                    let expected_text = format!("s3-a{idx}-r{round}");
                    let r_set = exec
                        .execute(
                            "edit",
                            &edit_el,
                            &ControlAction::SetValue {
                                value: expected_text.clone(),
                            },
                            None,
                            Some(shared_hwnd),
                            dl,
                        )
                        .map_err(|e| format!("S3 agent {idx} SetValue: {e}"))?;

                    let observed_text = win_ref.read_edit_text();
                    let _r_save = exec
                        .execute_with_observer(
                            "save",
                            &save_el,
                            &ControlAction::Invoke,
                            Some(ExpectedOutcome::AnyStateChanged),
                            Some(shared_hwnd),
                            dl,
                            || Some(observe_state(&status_el)),
                        )
                        .map_err(|e| format!("S3 agent {idx} Invoke: {e}"))?;

                    drop(_lease);
                    let total_ms = op_t0.elapsed().as_secs_f64() * 1000.0;

                    if round >= warmup {
                        out.queue_wait_ms.push(wait_ms);
                        out.op_total_ms.push(total_ms);
                        out.cycles += 1;
                        if observed_text != expected_text
                            || r_set.verdict != VerificationVerdict::DeliveredVerified
                        {
                            out.corruptions += 1;
                        }
                    }

                    b.wait()?;
                }

                b.disarm();
                Ok(out)
            }));

            match res {
                Ok(inner) => inner,
                Err(_) => {
                    panics.fetch_add(1, Ordering::SeqCst);
                    Err("S3 worker panicked".to_owned())
                }
            }
        }));
    }

    let coord_barrier = BarrierGuard::new(Arc::clone(&barrier));
    let mut batch_wall_ms = Vec::with_capacity(config.iterations);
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

    let mut all_waits = Vec::with_capacity(n * config.iterations);
    let mut all_totals = Vec::with_capacity(n * config.iterations);
    let mut total_contended_cycles = 0usize;
    let mut data_corruption_count = 0usize;
    let mut first_err: Option<String> = None;

    for w in workers {
        match w.join() {
            Ok(Ok(out)) => {
                all_waits.extend(out.queue_wait_ms);
                all_totals.extend(out.op_total_ms);
                total_contended_cycles += out.cycles;
                data_corruption_count += out.corruptions;
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("S3 worker join panicked".to_owned());
                }
            }
        }
    }
    if let Some(e) = first_err.or(coord_err) {
        return Err(e);
    }

    // 3B: Structural Mutation & StaleRef Safety across all N agents concurrently.
    let (stale_injected, stale_caught, misfire_side_effects, recovery_verified) =
        run_stale_ref_suite(win, n, Arc::clone(&locks), Arc::clone(&panic_count), headed_physical)?;

    let stale_ref_catch_rate_pct = if stale_injected > 0 {
        round2((stale_caught as f64 / stale_injected as f64) * 100.0)
    } else {
        0.0
    };

    Ok(S3RunResult {
        n_agents: n,
        distinct_tids: if win.tid() != 0 { 1 } else { 0 },
        iterations: config.iterations,
        warmup: config.warmup,
        total_contended_cycles,
        queue_wait_ms: summarize(&all_waits),
        contended_op_total_ms: summarize(&all_totals),
        batch_wall_ms: summarize(&batch_wall_ms),
        window_busy_probes: busy_probes,
        window_busy_rejected: busy_rejected,
        panic_count: panic_count.load(Ordering::SeqCst),
        data_corruption_count,
        stale_ref_injected: stale_injected,
        stale_ref_caught: stale_caught,
        stale_ref_catch_rate_pct,
        misfire_side_effects,
        recovery_verified,
        cleanup_verified: true,
    })
}

fn run_stale_ref_suite(
    win: &FixtureWindow,
    n: usize,
    locks: Arc<LockManager>,
    panic_count: Arc<AtomicUsize>,
    headed_physical: bool,
) -> Result<(usize, usize, usize, bool), String> {
    let shared_hwnd = win.hwnd_u64();
    let handles = win.handles;

    let temp_hwnd = win.spawn_temp_button("Ephemeral Action")?;
    let move_clicks_before = win.state.move_clicks.load(Ordering::SeqCst);
    let build_clicks_before = win.state.build_clicks.load(Ordering::SeqCst);
    let temp_clicks_before = win.state.temp_clicks.load(Ordering::SeqCst);

    let barrier = CancelableBarrier::new(n + 1);
    let mut threads = Vec::with_capacity(n);

    for idx in 0..n {
        let b = BarrierGuard::new(Arc::clone(&barrier));
        let locks_ref = Arc::clone(&locks);
        let panics = Arc::clone(&panic_count);
        threads.push(thread::spawn(move || -> Result<usize, String> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let automation = automation_client().map_err(|e| e.to_string())?;
                let movable_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.movable_btn as isize).into())
                        .map_err(|e| e.to_string())?,
                );
                let build_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.build_btn as isize).into())
                        .map_err(|e| e.to_string())?,
                );
                let temp_el = UIAElement::from(
                    automation
                        .element_from_handle((temp_hwnd as isize).into())
                        .map_err(|e| e.to_string())?,
                );

                let mut exec = HybridExecutor::new(HybridExecutorConfig {
                    fallback_policy: if headed_physical {
                        PhysicalFallbackPolicy::AllowWithGuard
                    } else {
                        PhysicalFallbackPolicy::Deny
                    },
                    ..HybridExecutorConfig::default()
                });
                exec.set_lock_manager(locks_ref, format!("s3-stale-agent-{idx}"));

                let dl = Deadline::after(10_000).map_err(|e| e.to_string())?;
                let _ = exec.register_element("movable", &movable_el, Some(shared_hwnd), dl);
                let _ = exec.register_element("build", &build_el, Some(shared_hwnd), dl);
                let _ = exec.register_element("temp", &temp_el, Some(shared_hwnd), dl);

                // Signal coordinator that baseline fingerprints are registered BEFORE mutation 1.
                b.wait()?;

                let mut caught = 0usize;

                // 1. BoundsShifted
                b.wait()?;
                if let Err(err) = exec.execute(
                    "movable",
                    &movable_el,
                    &ControlAction::Invoke,
                    None,
                    Some(shared_hwnd),
                    dl,
                ) {
                    if err.code == ErrorCode::StaleRef {
                        caught += 1;
                    }
                }
                b.wait()?;

                // 2. NameChanged
                b.wait()?;
                if let Err(err) = exec.execute(
                    "build",
                    &build_el,
                    &ControlAction::Invoke,
                    None,
                    Some(shared_hwnd),
                    dl,
                ) {
                    if err.code == ErrorCode::StaleRef {
                        caught += 1;
                    }
                }
                b.wait()?;

                // 3. DestroyedControl
                b.wait()?;
                if let Err(err) = exec.execute(
                    "temp",
                    &temp_el,
                    &ControlAction::Invoke,
                    None,
                    Some(shared_hwnd),
                    dl,
                ) {
                    if matches!(err.code, ErrorCode::StaleRef | ErrorCode::ElementNotFound) {
                        caught += 1;
                    }
                }
                b.wait()?;

                b.disarm();
                Ok(caught)
            }));

            match res {
                Ok(inner) => inner,
                Err(_) => {
                    panics.fetch_add(1, Ordering::SeqCst);
                    Err("S3 stale_ref worker panicked".to_owned())
                }
            }
        }));
    }

    let coord_barrier = BarrierGuard::new(Arc::clone(&barrier));
    let mut coord_err: Option<String> = None;
    let run_coord = || -> Result<(), String> {
        // Wait for all workers to finish registering original baseline fingerprints.
        coord_barrier.wait()?;

        // Mutation 1: Shift Movable button > 12px tolerance
        win.shift_movable(340, 22);
        coord_barrier.wait()?;
        coord_barrier.wait()?;

        // Mutation 2: Rename Build button
        win.rename_build("Mutated Danger Action");
        coord_barrier.wait()?;
        coord_barrier.wait()?;

        // Mutation 3: Destroy ephemeral button on GUI thread
        let _ = win.destroy_child_control(temp_hwnd);
        coord_barrier.wait()?;
        coord_barrier.wait()?;
        Ok(())
    };
    if let Err(e) = run_coord() {
        coord_err = Some(e);
    } else {
        coord_barrier.disarm();
    }

    let mut total_caught = 0usize;
    let mut first_err: Option<String> = None;
    for th in threads {
        match th.join() {
            Ok(Ok(c)) => total_caught += c,
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("S3 stale join panicked".to_owned());
                }
            }
        }
    }
    if let Some(e) = first_err.or(coord_err) {
        return Err(e);
    }

    let misfire_side_effects = (win.state.move_clicks.load(Ordering::SeqCst) - move_clicks_before)
        + (win.state.build_clicks.load(Ordering::SeqCst) - build_clicks_before)
        + (win.state.temp_clicks.load(Ordering::SeqCst) - temp_clicks_before);

    // Verify recovery after re-registering a fresh element.
    let recovery_hwnd = win.spawn_temp_button("Recovered Action")?;
    let automation = automation_client().map_err(|e| e.to_string())?;
    let rec_el = UIAElement::from(
        automation
            .element_from_handle((recovery_hwnd as isize).into())
            .map_err(|e| e.to_string())?,
    );
    let status_el = UIAElement::from(
        automation
            .element_from_handle((handles.status_label as isize).into())
            .map_err(|e| e.to_string())?,
    );
    let mut rec_exec = HybridExecutor::headless();
    let dl = Deadline::after(5_000).map_err(|e| e.to_string())?;
    let _ = rec_exec.register_element("rec", &rec_el, Some(shared_hwnd), dl);
    let rec_res = rec_exec
        .execute_with_observer(
            "rec",
            &rec_el,
            &ControlAction::Invoke,
            Some(ExpectedOutcome::AnyStateChanged),
            Some(shared_hwnd),
            dl,
            || Some(observe_state(&status_el)),
        )
        .map_err(|e| format!("recovery invoke: {e}"))?;
    let recovery_verified = rec_res.verdict == VerificationVerdict::DeliveredVerified;
    let _ = win.destroy_child_control(recovery_hwnd);

    Ok((n * 3, total_caught, misfire_side_effects, recovery_verified))
}
