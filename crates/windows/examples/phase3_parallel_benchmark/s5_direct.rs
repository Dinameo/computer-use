use std::sync::Arc;
use std::thread;
use std::time::Instant;

use agent_desktop_core::multi_agent::LockManager;
use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, IncrementalDiffEngine, LocatorField,
    ObservationRoot, PhysicalFallbackPolicy, ProcessId, SnapshotSurface, SnapshotUpdate,
    VerificationVerdict, WindowInfo, WindowState, extract_structured_snapshot,
};
use agent_desktop_windows::{BulkWalkOptions, walk_uia_subtree_bulk};
use agent_desktop_windows::control::{HybridExecutor, HybridExecutorConfig};
use agent_desktop_windows::tree::automation::root_from_hwnd;
use agent_desktop_windows::tree::element::UIAElement;
use agent_desktop_windows::tree::walk::walker::{TreeSource, WalkBudget};
use agent_desktop_windows::tree::walk::walker_source::UiaTreeSource;
use serde::Serialize;

use crate::cli::BenchConfig;
use crate::fixture::{FixtureFleet, FixtureProfile, verify_all_destroyed};
use crate::stats::{
    BarrierGuard, CancelableBarrier, MetricSummary, ops_per_sec, round2, speedup_ratio, summarize,
};

#[derive(Debug, Clone, Serialize)]
pub struct S5InterfaceRun {
    pub n_agents: usize,
    pub distinct_tids: usize,
    pub iterations: usize,
    pub warmup: usize,
    pub cycles_completed: usize,
    pub observe_full_ms: MetricSummary,
    pub act_set_value_ms: MetricSummary,
    pub act_invoke_ms: MetricSummary,
    pub act_toggle_ms: MetricSummary,
    pub observe_delta_ms: MetricSummary,
    pub cycle_total_ms: MetricSummary,
    pub batch_wall_ms: MetricSummary,
    pub cycles_per_sec: f64,
    pub ops_per_sec: f64,
    pub speedup_s_n: f64,
    pub delta_hit_rate_pct: f64,
    pub set_toggle_verified_pct: f64,
    pub error_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct S5DirectOutput {
    pub interface: &'static str,
    pub headless_default: bool,
    pub runs: Vec<S5InterfaceRun>,
    pub cleanup_verified: bool,
}

#[derive(Default)]
struct S5WorkerOut {
    obs_full: Vec<f64>,
    set_val: Vec<f64>,
    invoke: Vec<f64>,
    toggle: Vec<f64>,
    obs_delta: Vec<f64>,
    cycle_total: Vec<f64>,
    delta_hits: usize,
    verified_ops: usize,
    verifiable_ops: usize,
    errors: usize,
}

pub fn run(config: &BenchConfig) -> Result<S5DirectOutput, String> {
    let max_n = config.n_values.iter().copied().max().unwrap_or(1);

    let (owned_fleet, hwnds): (Option<FixtureFleet>, Vec<u64>) = if config.hwnds.is_empty() {
        let fleet = FixtureFleet::spawn(
            max_n,
            FixtureProfile::Light,
            "S5Direct",
            config.headed_physical,
        )?;
        let list = fleet.windows.iter().map(|w| w.hwnd_u64()).collect();
        (Some(fleet), list)
    } else {
        if config.hwnds.len() < max_n {
            return Err(format!(
                "--s5-direct received {} hwnds, expected at least {max_n}",
                config.hwnds.len()
            ));
        }
        (None, config.hwnds.clone())
    };

    let mut runs = Vec::new();
    let mut baseline_tput: Option<f64> = None;

    for &n in &config.n_values {
        let run_res = run_n(&hwnds[..n], config, baseline_tput)?;
        if baseline_tput.is_none() {
            baseline_tput = Some(run_res.cycles_per_sec);
        }
        runs.push(run_res);
    }

    let cleanup_verified = if let Some(fleet) = owned_fleet {
        let tracked = fleet.hwnds();
        drop(fleet);
        verify_all_destroyed(&tracked)
    } else {
        true
    };

    Ok(S5DirectOutput {
        interface: "direct_rust_executor",
        headless_default: !config.headed_physical,
        runs,
        cleanup_verified,
    })
}

fn run_n(
    hwnds: &[u64],
    config: &BenchConfig,
    baseline_tput: Option<f64>,
) -> Result<S5InterfaceRun, String> {
    let n = hwnds.len();
    let usize_hwnds: Vec<usize> = hwnds.iter().map(|&h| h as usize).collect();
    let distinct_tids = crate::fixture::count_distinct_window_tids(&usize_hwnds);
    if distinct_tids != n {
        return Err(format!(
            "S5 Direct expected {n} distinct STA window TIDs, got {distinct_tids}"
        ));
    }
    let total_rounds = config.warmup + config.iterations;
    let barrier = CancelableBarrier::new(n + 1);
    let locks = Arc::new(LockManager::default());
    let warmup = config.warmup;
    let headed_physical = config.headed_physical;

    let mut threads = Vec::with_capacity(n);
    for (idx, &hwnd) in hwnds.iter().enumerate() {
        let b = BarrierGuard::new(Arc::clone(&barrier));
        let locks_ref = Arc::clone(&locks);
        threads.push(thread::spawn(move || -> Result<S5WorkerOut, String> {
            let init_dl = Deadline::after(10_000).map_err(|e| e.to_string())?;
            let hwnd_isize = isize::try_from(hwnd).map_err(|_| format!("hwnd {hwnd} out of range"))?;
            let uia_root = root_from_hwnd(hwnd_isize, init_dl).map_err(|e| e.to_string())?;
            let (edit_el, save_el, check_el) = find_core_elements(&uia_root, init_dl)?;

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
            exec.set_lock_manager(locks_ref, format!("s5-direct-{idx}"));
            let _ = exec.register_element("edit", &edit_el, Some(hwnd), init_dl);
            let _ = exec.register_element("save", &save_el, Some(hwnd), init_dl);
            let _ = exec.register_element("check", &check_el, Some(hwnd), init_dl);

            let win_info = WindowInfo {
                id: format!("w-{hwnd}"),
                title: format!("S5-Window-{hwnd}"),
                app: "phase3_parallel_benchmark".to_owned(),
                pid: ProcessId::new(std::process::id()),
                process_instance: None,
                bounds: None,
                state: WindowState::default(),
            };
            let root_source = ObservationRoot::Window(&win_info);
            let mut delta_engine = IncrementalDiffEngine::new();
            let mut out = S5WorkerOut::default();

            for round in 0..total_rounds {
                b.wait()?;
                let cycle_t0 = Instant::now();
                let dl = Deadline::after(15_000).map_err(|e| e.to_string())?;

                // 1. Observe Full (one-shot full snapshot)
                let t_full = Instant::now();
                let snap1 = observe_once(
                    hwnd_isize,
                    &win_info,
                    &root_source,
                    &format!("s5d-full-a{idx}-r{round}"),
                    dl,
                )?;
                let mut oneshot = IncrementalDiffEngine::new();
                let _ = oneshot.diff_and_commit(snap1.clone());
                let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

                if round == 0 {
                    // Seed persistent baseline once so step 5 always measures incremental delta.
                    let _ = delta_engine.diff_and_commit(snap1);
                }

                // 2. Act SetValue
                let t_set = Instant::now();
                let r_set = exec.execute(
                    "edit",
                    &edit_el,
                    &ControlAction::SetValue {
                        value: format!("s5-direct-a{idx}-r{round}"),
                    },
                    None,
                    Some(hwnd),
                    dl,
                );
                let set_ms = t_set.elapsed().as_secs_f64() * 1000.0;

                // 3. Act Invoke (expected=None, symmetric with MCP cu_hybrid_act / CLI cu act)
                let t_inv = Instant::now();
                let r_inv = exec.execute(
                    "save",
                    &save_el,
                    &ControlAction::Invoke,
                    None,
                    Some(hwnd),
                    dl,
                );
                let inv_ms = t_inv.elapsed().as_secs_f64() * 1000.0;

                // 4. Act Toggle
                let t_tog = Instant::now();
                let r_tog = exec.execute(
                    "check",
                    &check_el,
                    &ControlAction::Toggle {
                        target: Some(round % 2 == 0),
                    },
                    None,
                    Some(hwnd),
                    dl,
                );
                let tog_ms = t_tog.elapsed().as_secs_f64() * 1000.0;

                // 5. Observe Delta
                let t_delta = Instant::now();
                let snap2 = observe_once(
                    hwnd_isize,
                    &win_info,
                    &root_source,
                    &format!("s5d-delta-a{idx}-r{round}"),
                    dl,
                )?;
                let upd2 = delta_engine.diff_and_commit(snap2);
                let delta_ms = t_delta.elapsed().as_secs_f64() * 1000.0;

                let cycle_ms = cycle_t0.elapsed().as_secs_f64() * 1000.0;

                if round >= warmup {
                    out.obs_full.push(full_ms);
                    out.set_val.push(set_ms);
                    out.invoke.push(inv_ms);
                    out.toggle.push(tog_ms);
                    out.obs_delta.push(delta_ms);
                    out.cycle_total.push(cycle_ms);

                    if matches!(upd2, SnapshotUpdate::Delta { .. }) {
                        out.delta_hits += 1;
                    }
                    out.verifiable_ops += 2;
                    match r_set {
                        Ok(res) if res.verdict == VerificationVerdict::DeliveredVerified => {
                            out.verified_ops += 1;
                        }
                        Ok(_) => {}
                        Err(_) => out.errors += 1,
                    }
                    if r_inv.is_err() {
                        out.errors += 1;
                    }
                    match r_tog {
                        Ok(res) if res.verdict == VerificationVerdict::DeliveredVerified => {
                            out.verified_ops += 1;
                        }
                        Ok(_) => {}
                        Err(_) => out.errors += 1,
                    }
                }

                b.wait()?;
            }

            b.disarm();
            Ok(out)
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

    let mut obs_full = Vec::new();
    let mut set_val = Vec::new();
    let mut invoke = Vec::new();
    let mut toggle = Vec::new();
    let mut obs_delta = Vec::new();
    let mut cycle_total = Vec::new();
    let mut delta_hits = 0usize;
    let mut verified_ops = 0usize;
    let mut verifiable_ops = 0usize;
    let mut errors = 0usize;
    let mut first_err: Option<String> = None;

    for th in threads {
        match th.join() {
            Ok(Ok(part)) => {
                obs_full.extend(part.obs_full);
                set_val.extend(part.set_val);
                invoke.extend(part.invoke);
                toggle.extend(part.toggle);
                obs_delta.extend(part.obs_delta);
                cycle_total.extend(part.cycle_total);
                delta_hits += part.delta_hits;
                verified_ops += part.verified_ops;
                verifiable_ops += part.verifiable_ops;
                errors += part.errors;
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("S5 direct worker panicked".to_owned());
                }
            }
        }
    }
    if let Some(e) = first_err.or(coord_err) {
        return Err(e);
    }

    let cycles_completed = cycle_total.len();
    let total_wall_secs: f64 = batch_wall_ms.iter().sum::<f64>() / 1000.0;
    let cycles_per_sec = ops_per_sec(cycles_completed, total_wall_secs);
    let ops_per_sec_val = ops_per_sec(cycles_completed * 5, total_wall_secs);
    let speedup_s_n = speedup_ratio(cycles_per_sec, baseline_tput);
    let delta_hit_rate_pct = if cycles_completed > 0 {
        round2((delta_hits as f64 / cycles_completed as f64) * 100.0)
    } else {
        0.0
    };
    let set_toggle_verified_pct = if verifiable_ops > 0 {
        round2((verified_ops as f64 / verifiable_ops as f64) * 100.0)
    } else {
        0.0
    };

    Ok(S5InterfaceRun {
        n_agents: n,
        distinct_tids,
        iterations: config.iterations,
        warmup: config.warmup,
        cycles_completed,
        observe_full_ms: summarize(&obs_full),
        act_set_value_ms: summarize(&set_val),
        act_invoke_ms: summarize(&invoke),
        act_toggle_ms: summarize(&toggle),
        observe_delta_ms: summarize(&obs_delta),
        cycle_total_ms: summarize(&cycle_total),
        batch_wall_ms: summarize(&batch_wall_ms),
        cycles_per_sec,
        ops_per_sec: ops_per_sec_val,
        speedup_s_n,
        delta_hit_rate_pct,
        set_toggle_verified_pct,
        error_count: errors,
    })
}

fn observe_once(
    hwnd_isize: isize,
    win_info: &WindowInfo,
    root_source: &ObservationRoot<'_>,
    snapshot_id: &str,
    deadline: Deadline,
) -> Result<agent_desktop_core::StructuredSnapshot, String> {
    let uia_root = root_from_hwnd(hwnd_isize, deadline).map_err(|e| e.to_string())?;
    let walk = walk_uia_subtree_bulk(
        &uia_root,
        root_source,
        SnapshotSurface::Window,
        WalkBudget::new(12, deadline),
        BulkWalkOptions::default(),
    )
    .map_err(|e| e.to_string())?;
    let (tree, complete, _) = walk
        .tree
        .into_accessibility_tree_partial()
        .map_err(|e| e.to_string())?;
    Ok(extract_structured_snapshot(
        &win_info.id,
        &win_info.app,
        Some(snapshot_id.to_owned()),
        &tree,
        12,
        false,
        complete,
    ))
}

fn find_core_elements(
    root: &UIAElement,
    deadline: Deadline,
) -> Result<(UIAElement, UIAElement, UIAElement), String> {
    let source = UiaTreeSource::for_root(root).map_err(|e| e.to_string())?;
    let prepared = source.prepare_root(root).map_err(|e| e.to_string())?;
    let mut stack = vec![(prepared, 0u8)];
    let mut edit_el = None;
    let mut save_el = None;
    let mut check_el = None;

    while let Some((node, depth)) = stack.pop() {
        if deadline.is_expired() {
            break;
        }
        let (_, evidence, _) = source.evidence(&node);
        let role = match &evidence.role {
            LocatorField::Known(r) => r.trim().to_ascii_lowercase(),
            _ => String::new(),
        };
        let name = match &evidence.name {
            LocatorField::Known(n) => Some(n.clone()),
            _ => None,
        };

        if edit_el.is_none() && matches!(role.as_str(), "edit" | "textfield" | "textbox") {
            edit_el = Some(node.clone());
        } else if save_el.is_none()
            && matches!(role.as_str(), "button" | "pushbutton")
            && name.as_deref() == Some("Save")
        {
            save_el = Some(node.clone());
        } else if check_el.is_none()
            && role == "checkbox"
            && name.as_deref() == Some("Auto-Verify")
        {
            check_el = Some(node.clone());
        }

        if edit_el.is_some() && save_el.is_some() && check_el.is_some() {
            break;
        }

        if depth < 8 {
            let mut children = Vec::new();
            if let Ok(mut child) = source.first_child(&node) {
                children.push(child.clone());
                while let Ok(next) = source.next_sibling(&child) {
                    children.push(next.clone());
                    child = next;
                    if children.len() >= 256 {
                        break;
                    }
                }
            }
            for child in children.into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }

    Ok((
        edit_el.ok_or_else(|| "S5 direct could not find Edit control".to_owned())?,
        save_el.ok_or_else(|| "S5 direct could not find Save button".to_owned())?,
        check_el.ok_or_else(|| "S5 direct could not find Auto-Verify checkbox".to_owned())?,
    ))
}
