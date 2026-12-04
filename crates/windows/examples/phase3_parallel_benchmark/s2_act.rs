use std::io::{self, Write};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use agent_desktop_core::multi_agent::LockManager;
use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, ExecutionLayer, ExpectedOutcome,
    PhysicalFallbackPolicy, VerificationVerdict,
};
use agent_desktop_windows::control::{HybridExecutor, HybridExecutorConfig, observe_state};
use agent_desktop_windows::tree::automation::automation_client;
use agent_desktop_windows::tree::element::UIAElement;
use serde::Serialize;

use crate::cli::BenchConfig;
use crate::fixture::{
    FixtureFleet, FixtureHandles, FixtureProfile, HeadlessSafetyProbe, verify_all_destroyed,
};
use crate::stats::{
    BarrierGuard, CancelableBarrier, MetricSummary, ops_per_sec, round2, speedup_ratio, summarize,
};

#[derive(Debug, Clone, Serialize)]
pub struct ActionStageBreakdown {
    pub validate_ms: MetricSummary,
    pub act_ms: MetricSummary,
    pub verify_ms: MetricSummary,
    pub total_ms: MetricSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct S2RunResult {
    pub n_agents: usize,
    pub distinct_tids: usize,
    pub iterations: usize,
    pub warmup: usize,
    pub total_actions: usize,
    pub delivered_verified: usize,
    pub delivered_verified_pct: f64,
    pub semantic_layer_pct: f64,
    pub validate_ms: MetricSummary,
    pub act_ms: MetricSummary,
    pub verify_ms: MetricSummary,
    pub total_ms: MetricSummary,
    pub set_value: ActionStageBreakdown,
    pub invoke: ActionStageBreakdown,
    pub toggle: ActionStageBreakdown,
    pub batch_wall_ms: MetricSummary,
    pub throughput_ops_per_sec: f64,
    pub speedup_s_n: f64,
    pub mouse_moved: bool,
    pub focus_stolen: bool,
    pub cleanup_verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct S2Report {
    pub scenario: &'static str,
    pub headless_default: bool,
    pub runs: Vec<S2RunResult>,
    pub all_cleanups_verified: bool,
}

#[derive(Default)]
struct StageBuffers {
    validate: Vec<f64>,
    act: Vec<f64>,
    verify: Vec<f64>,
    total: Vec<f64>,
}

impl StageBuffers {
    fn push(&mut self, r: &agent_desktop_core::HybridExecutionResult) {
        self.validate.push(r.metrics.validate_ms);
        self.act.push(r.metrics.act_ms);
        self.verify.push(r.metrics.verify_ms);
        self.total.push(r.metrics.total_ms);
    }

    fn extend(&mut self, other: Self) {
        self.validate.extend(other.validate);
        self.act.extend(other.act);
        self.verify.extend(other.verify);
        self.total.extend(other.total);
    }

    fn summarize(&self) -> ActionStageBreakdown {
        ActionStageBreakdown {
            validate_ms: summarize(&self.validate),
            act_ms: summarize(&self.act),
            verify_ms: summarize(&self.verify),
            total_ms: summarize(&self.total),
        }
    }
}

#[derive(Default)]
struct AgentActOutput {
    all: StageBuffers,
    set_value: StageBuffers,
    invoke: StageBuffers,
    toggle: StageBuffers,
    total_actions: usize,
    delivered_verified: usize,
    semantic_layer_actions: usize,
}

pub fn run(config: &BenchConfig) -> Result<S2Report, String> {
    let mut runs = Vec::new();
    let mut all_cleanups_verified = true;
    let mut baseline_tput: Option<f64> = None;

    for &n in &config.n_values {
        let fleet = FixtureFleet::spawn(n, FixtureProfile::Light, "S2", config.headed_physical)?;
        let hwnds = fleet.hwnds();
        let res = run_n(&fleet, config, baseline_tput)?;
        if baseline_tput.is_none() {
            baseline_tput = Some(res.throughput_ops_per_sec);
        }
        drop(fleet);
        let cleanup_ok = verify_all_destroyed(&hwnds);
        if !cleanup_ok {
            all_cleanups_verified = false;
        }
        let mut res = res;
        res.cleanup_verified = cleanup_ok;
        println!(
            "  S2 | N={:<2} tid={} | val={:.2}ms act={:.2}ms ver={:.2}ms tot P50={:.2} P95={:.2} P99={:.2}ms | batch={:.2}ms | {:.1} ops/s ({:.2}x) | verified={:.1}% | mouse_moved={} | clean={}",
            res.n_agents,
            res.distinct_tids,
            res.validate_ms.p50,
            res.act_ms.p50,
            res.verify_ms.p50,
            res.total_ms.p50,
            res.total_ms.p95,
            res.total_ms.p99,
            res.batch_wall_ms.p50,
            res.throughput_ops_per_sec,
            res.speedup_s_n,
            res.delivered_verified_pct,
            res.mouse_moved,
            res.cleanup_verified
        );
        let _ = io::stdout().flush();
        runs.push(res);
    }

    Ok(S2Report {
        scenario: "S2_True_Parallel_Layer1_Headless_Act",
        headless_default: !config.headed_physical,
        runs,
        all_cleanups_verified,
    })
}

fn run_n(
    fleet: &FixtureFleet,
    config: &BenchConfig,
    baseline_tput: Option<f64>,
) -> Result<S2RunResult, String> {
    let n = fleet.windows.len();
    let distinct_tids = fleet.distinct_tids();
    let total_rounds = config.warmup + config.iterations;
    let round_barrier = CancelableBarrier::new(n + 1);
    let locks = Arc::new(LockManager::default());
    let headed_physical = config.headed_physical;
    let warmup = config.warmup;
    let tracked_hwnds = fleet.hwnds();

    let window_handles: Vec<FixtureHandles> = fleet.windows.iter().map(|w| w.handles).collect();
    let mut threads = Vec::with_capacity(n);

    for (idx, handles) in window_handles.into_iter().enumerate() {
        let barrier = BarrierGuard::new(Arc::clone(&round_barrier));
        let locks_ref = Arc::clone(&locks);
        threads.push(thread::spawn(move || -> Result<AgentActOutput, String> {
            let automation = automation_client().map_err(|e| e.to_string())?;
            let root_hwnd = handles.root as u64;
            let edit_el = UIAElement::from(
                automation
                    .element_from_handle((handles.edit as isize).into())
                    .map_err(|e| format!("edit handle: {e}"))?,
            );
            let save_el = UIAElement::from(
                automation
                    .element_from_handle((handles.save_btn as isize).into())
                    .map_err(|e| format!("save handle: {e}"))?,
            );
            let check_el = UIAElement::from(
                automation
                    .element_from_handle((handles.checkbox as isize).into())
                    .map_err(|e| format!("checkbox handle: {e}"))?,
            );
            let status_el = UIAElement::from(
                automation
                    .element_from_handle((handles.status_label as isize).into())
                    .map_err(|e| format!("status handle: {e}"))?,
            );

            let exec_cfg = HybridExecutorConfig {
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
            };
            let mut executor = HybridExecutor::new(exec_cfg);
            executor.set_lock_manager(locks_ref, format!("s2-agent-{idx}"));

            let reg_dl = Deadline::after(10_000).map_err(|e| e.to_string())?;
            let _ = executor.register_element("edit", &edit_el, Some(root_hwnd), reg_dl);
            let _ = executor.register_element("save", &save_el, Some(root_hwnd), reg_dl);
            let _ = executor.register_element("check", &check_el, Some(root_hwnd), reg_dl);

            let mut out = AgentActOutput::default();
            for round in 0..total_rounds {
                barrier.wait()?;
                let dl = Deadline::after(10_000).map_err(|e| e.to_string())?;

                let r_val = executor
                    .execute(
                        "edit",
                        &edit_el,
                        &ControlAction::SetValue {
                            value: format!("s2-a{idx}-r{round}"),
                        },
                        None,
                        Some(root_hwnd),
                        dl,
                    )
                    .map_err(|e| format!("agent {idx} SetValue: {e}"))?;

                let r_inv = executor
                    .execute_with_observer(
                        "save",
                        &save_el,
                        &ControlAction::Invoke,
                        Some(ExpectedOutcome::AnyStateChanged),
                        Some(root_hwnd),
                        dl,
                        || Some(observe_state(&status_el)),
                    )
                    .map_err(|e| format!("agent {idx} Invoke: {e}"))?;

                let r_tog = executor
                    .execute(
                        "check",
                        &check_el,
                        &ControlAction::Toggle {
                            target: Some(round % 2 == 0),
                        },
                        None,
                        Some(root_hwnd),
                        dl,
                    )
                    .map_err(|e| format!("agent {idx} Toggle: {e}"))?;

                if round >= warmup {
                    for r in [&r_val, &r_inv, &r_tog] {
                        out.total_actions += 1;
                        if r.verdict == VerificationVerdict::DeliveredVerified {
                            out.delivered_verified += 1;
                        }
                        if r.layer == ExecutionLayer::SemanticBackground {
                            out.semantic_layer_actions += 1;
                        }
                        out.all.push(r);
                    }
                    out.set_value.push(&r_val);
                    out.invoke.push(&r_inv);
                    out.toggle.push(&r_tog);
                }

                barrier.wait()?;
            }

            barrier.disarm();
            Ok(out)
        }));
    }

    let coord_barrier = BarrierGuard::new(Arc::clone(&round_barrier));
    let mut batch_wall_ms = Vec::with_capacity(config.iterations);
    let mut mouse_moved = false;
    let mut focus_stolen = false;
    let mut coord_err: Option<String> = None;

    for round in 0..total_rounds {
        let probe = HeadlessSafetyProbe::capture();
        if let Err(e) = coord_barrier.wait() {
            coord_err = Some(e);
            break;
        }
        let t0 = Instant::now();
        if let Err(e) = coord_barrier.wait() {
            coord_err = Some(e);
            break;
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (moved, stolen) = probe.check_against(&tracked_hwnds);
        if round >= warmup {
            batch_wall_ms.push(elapsed_ms);
            if moved {
                mouse_moved = true;
            }
            if stolen {
                focus_stolen = true;
            }
        }
    }
    if coord_err.is_none() {
        coord_barrier.disarm();
    }

    let mut combined = AgentActOutput::default();
    let mut first_err: Option<String> = None;
    for th in threads {
        match th.join() {
            Ok(Ok(part)) => {
                combined.total_actions += part.total_actions;
                combined.delivered_verified += part.delivered_verified;
                combined.semantic_layer_actions += part.semantic_layer_actions;
                combined.all.extend(part.all);
                combined.set_value.extend(part.set_value);
                combined.invoke.extend(part.invoke);
                combined.toggle.extend(part.toggle);
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("S2 worker thread panicked".to_owned());
                }
            }
        }
    }
    if let Some(e) = first_err.or(coord_err) {
        return Err(e);
    }

    let total_wall_secs: f64 = batch_wall_ms.iter().sum::<f64>() / 1000.0;
    let throughput_ops_per_sec = ops_per_sec(combined.total_actions, total_wall_secs);
    let speedup_s_n = speedup_ratio(throughput_ops_per_sec, baseline_tput);
    let delivered_verified_pct = if combined.total_actions > 0 {
        round2((combined.delivered_verified as f64 / combined.total_actions as f64) * 100.0)
    } else {
        0.0
    };
    let semantic_layer_pct = if combined.total_actions > 0 {
        round2((combined.semantic_layer_actions as f64 / combined.total_actions as f64) * 100.0)
    } else {
        0.0
    };

    Ok(S2RunResult {
        n_agents: n,
        distinct_tids,
        iterations: config.iterations,
        warmup: config.warmup,
        total_actions: combined.total_actions,
        delivered_verified: combined.delivered_verified,
        delivered_verified_pct,
        semantic_layer_pct,
        validate_ms: summarize(&combined.all.validate),
        act_ms: summarize(&combined.all.act),
        verify_ms: summarize(&combined.all.verify),
        total_ms: summarize(&combined.all.total),
        set_value: combined.set_value.summarize(),
        invoke: combined.invoke.summarize(),
        toggle: combined.toggle.summarize(),
        batch_wall_ms: summarize(&batch_wall_ms),
        throughput_ops_per_sec,
        speedup_s_n,
        mouse_moved,
        focus_stolen,
        cleanup_verified: true,
    })
}
