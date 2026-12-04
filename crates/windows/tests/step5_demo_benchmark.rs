//! Step 5 End-to-End Benchmark & Integration Test Suite (Phase 1 Finale).
//!
//! Measures 6 real-world metric groups on live Windows 10/11:
//! 1. Observe latency (P50 / P95 ms): Structured UIA (`CacheRequest`) vs local Screenshot capture/PNG encode
//! 2. Act + Verify latency (P50 / P95 ms): `Invoke`, `SetValue`, `Toggle` via Layer 1 UIA (`DeliveredVerified`)
//! 3. Parallel Speedup: 3 concurrent agents on 3 Win32 windows vs 1-thread sequential execution
//! 4. Payload / Token Footprint: Full JSON vs Incremental Diff JSON vs Screenshot PNG / Base64
//! 5. Hub IPC & Multi-Cursor Overlay Overhead: Named Pipe `UpdateCursor` RTT (us) & 3-cursor render time
//! 6. Safety & Reliability: `DeliveredVerified` rate (%), `StaleRef`, `PolicyDenied`, `WindowBusy` + FIFO handover
//!
//! Writes reproducible JSON measurements to `docs/phase1-benchmark-results.json`.

#![cfg(target_os = "windows")]

use std::fs;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_desktop_core::multi_agent::{AgentCursorState, HubResponse, hub_pipe_name};
use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, ErrorCode, ExpectedOutcome, IncrementalDiffEngine,
    ObservationRequest, ObservationRoot, Point, ProcessId, ScreenshotTarget, SnapshotSurface,
    SnapshotUpdate, SystemOps, TreeOptions, VerificationVerdict, WindowInfo, WindowState,
    extract_structured_snapshot,
};
use agent_desktop_windows::WindowsAdapter;
use agent_desktop_windows::control::{HybridExecutor, HybridExecutorConfig, observe_state};
use agent_desktop_windows::ensure_owned_process_mta_and_dpi;
use agent_desktop_windows::multi_cursor::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig, query_virtual_screen_bounds,
    render_multi_cursor_frame,
};
use agent_desktop_windows::tree::automation::automation_client;
use agent_desktop_windows::tree::chromium::diagnose_thin_tree;
use agent_desktop_windows::tree::element::UIAElement;
use agent_desktop_windows::tree::walk::walker::WalkBudget;
use agent_desktop_windows::tree::walk::walker_source::walk_uia_subtree;
use serde_json::json;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, GWLP_USERDATA, MSG, MoveWindow, PostMessageW, PostQuitMessage,
    RegisterClassW, SW_SHOWNOACTIVATE, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const IDC_SAVE_BTN: usize = 3001;
const IDC_BUILD_BTN: usize = 3002;
const IDC_RUN_BTN: usize = 3003;
const IDC_MOVE_BTN: usize = 3004;
const IDC_CHECK_BOX: usize = 3005;
const IDC_EDIT_BOX: usize = 3006;
const IDC_STATUS_LBL: usize = 3007;

const BS_AUTOCHECKBOX: u32 = 0x0003;

static BENCH_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn unique_pipe(label: &str) -> String {
    let seq = BENCH_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    hub_pipe_name(Some(&format!("s5-{label}-{}-{seq}", std::process::id())))
}

struct BenchWindowState {
    status_hwnd: AtomicUsize,
    save_clicks: AtomicUsize,
    move_clicks: AtomicUsize,
    total_clicks: AtomicUsize,
}

unsafe extern "system" fn bench_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let control_id = wparam & 0xFFFF;
            let ptr_data =
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const BenchWindowState;
            if !ptr_data.is_null() {
                let state = unsafe { &*ptr_data };
                match control_id {
                    IDC_SAVE_BTN => {
                        state.save_clicks.fetch_add(1, Ordering::SeqCst);
                        let n = state.total_clicks.fetch_add(1, Ordering::SeqCst) + 1;
                        let st = state.status_hwnd.load(Ordering::SeqCst) as HWND;
                        if !st.is_null() {
                            let txt = wide(&format!("Clicked:Save#{n}"));
                            unsafe { SetWindowTextW(st, txt.as_ptr()) };
                        }
                    }
                    IDC_BUILD_BTN => {
                        let n = state.total_clicks.fetch_add(1, Ordering::SeqCst) + 1;
                        let st = state.status_hwnd.load(Ordering::SeqCst) as HWND;
                        if !st.is_null() {
                            let txt = wide(&format!("Clicked:Build#{n}"));
                            unsafe { SetWindowTextW(st, txt.as_ptr()) };
                        }
                    }
                    IDC_RUN_BTN => {
                        let n = state.total_clicks.fetch_add(1, Ordering::SeqCst) + 1;
                        let st = state.status_hwnd.load(Ordering::SeqCst) as HWND;
                        if !st.is_null() {
                            let txt = wide(&format!("Clicked:Run#{n}"));
                            unsafe { SetWindowTextW(st, txt.as_ptr()) };
                        }
                    }
                    IDC_MOVE_BTN => {
                        state.move_clicks.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
            0
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy)]
struct BenchHandles {
    root: usize,
    save_btn: usize,
    build_btn: usize,
    run_btn: usize,
    move_btn: usize,
    checkbox: usize,
    edit: usize,
    status_label: usize,
}

struct BenchWindow {
    handles: BenchHandles,
    title: String,
    state: Box<BenchWindowState>,
    gui_thread: Option<JoinHandle<()>>,
}

impl BenchWindow {
    fn spawn(title: &str, x: i32, y: i32) -> Self {
        let state = Box::new(BenchWindowState {
            status_hwnd: AtomicUsize::new(0),
            save_clicks: AtomicUsize::new(0),
            move_clicks: AtomicUsize::new(0),
            total_clicks: AtomicUsize::new(0),
        });
        let state_addr = (&*state as *const BenchWindowState) as usize;
        let title_owned = title.to_string();
        let title_thread = title_owned.clone();
        let (tx, rx) = mpsc::channel::<BenchHandles>();

        let gui_thread = thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide("ComputerUseStep5BenchWindow");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(bench_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let wtitle = wide(&title_thread);
            let root = CreateWindowExW(
                0,
                class_name.as_ptr(),
                wtitle.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                460,
                280,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!root.is_null(), "CreateWindowExW root failed");
            SetWindowLongPtrW(root, GWLP_USERDATA, state_addr as isize);

            let btn_cls = wide("BUTTON");
            let save_txt = wide("Save");
            let save_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                save_txt.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                16,
                92,
                32,
                root,
                IDC_SAVE_BTN as _,
                hinstance,
                ptr::null(),
            );
            let build_txt = wide("Build");
            let build_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                build_txt.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                118,
                16,
                92,
                32,
                root,
                IDC_BUILD_BTN as _,
                hinstance,
                ptr::null(),
            );
            let run_txt = wide("Run");
            let run_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                run_txt.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                220,
                16,
                92,
                32,
                root,
                IDC_RUN_BTN as _,
                hinstance,
                ptr::null(),
            );
            let move_txt = wide("Movable");
            let move_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                move_txt.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                322,
                16,
                96,
                32,
                root,
                IDC_MOVE_BTN as _,
                hinstance,
                ptr::null(),
            );
            let chk_txt = wide("Enable Fast Mode");
            let checkbox = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                chk_txt.as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                16,
                64,
                200,
                28,
                root,
                IDC_CHECK_BOX as _,
                hinstance,
                ptr::null(),
            );
            let edit_cls = wide("EDIT");
            let edit_init = wide("initial-bench-value");
            let edit = CreateWindowExW(
                0,
                edit_cls.as_ptr(),
                edit_init.as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_BORDER,
                16,
                104,
                400,
                34,
                root,
                IDC_EDIT_BOX as _,
                hinstance,
                ptr::null(),
            );
            let static_cls = wide("STATIC");
            let status_init = wide("Idle");
            let status_label = CreateWindowExW(
                0,
                static_cls.as_ptr(),
                status_init.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                154,
                400,
                30,
                root,
                IDC_STATUS_LBL as _,
                hinstance,
                ptr::null(),
            );
            assert!(
                !save_btn.is_null()
                    && !build_btn.is_null()
                    && !run_btn.is_null()
                    && !move_btn.is_null()
                    && !checkbox.is_null()
                    && !edit.is_null()
                    && !status_label.is_null()
            );

            let state_ref = &*(state_addr as *const BenchWindowState);
            state_ref
                .status_hwnd
                .store(status_label as usize, Ordering::SeqCst);

            ShowWindow(root, SW_SHOWNOACTIVATE);

            let _ = tx.send(BenchHandles {
                root: root as usize,
                save_btn: save_btn as usize,
                build_btn: build_btn as usize,
                run_btn: run_btn as usize,
                move_btn: move_btn as usize,
                checkbox: checkbox as usize,
                edit: edit as usize,
                status_label: status_label as usize,
            });

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        let handles = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("bench GUI thread timed out");
        Self {
            handles,
            title: title_owned,
            state,
            gui_thread: Some(gui_thread),
        }
    }
}

impl Drop for BenchWindow {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.handles.root as HWND, WM_CLOSE, 0, 0) };
        if let Some(h) = self.gui_thread.take() {
            let _ = h.join();
        }
    }
}

struct LatencyStats {
    min: f64,
    p50: f64,
    p95: f64,
    avg: f64,
    max: f64,
}

fn summarize_f64(samples: &mut [f64]) -> LatencyStats {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let min = samples[0];
    let max = samples[n - 1];
    let p50 = samples[n / 2];
    let p95 = samples[((n * 95) / 100).min(n - 1)];
    let avg = samples.iter().sum::<f64>() / (n as f64);
    LatencyStats {
        min,
        p50,
        p95,
        avg,
        max,
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn run_window_workflow(handles: BenchHandles, title: &str, tag: &str) -> (usize, usize) {
    let automation = automation_client().expect("automation_client");
    let root_hwnd = handles.root as u64;
    let uia_root = UIAElement::from(
        automation
            .element_from_handle((handles.root as isize).into())
            .expect("root el"),
    );
    let save_el = UIAElement::from(
        automation
            .element_from_handle((handles.save_btn as isize).into())
            .expect("save el"),
    );
    let build_el = UIAElement::from(
        automation
            .element_from_handle((handles.build_btn as isize).into())
            .expect("build el"),
    );
    let run_el = UIAElement::from(
        automation
            .element_from_handle((handles.run_btn as isize).into())
            .expect("run el"),
    );
    let check_el = UIAElement::from(
        automation
            .element_from_handle((handles.checkbox as isize).into())
            .expect("check el"),
    );
    let edit_el = UIAElement::from(
        automation
            .element_from_handle((handles.edit as isize).into())
            .expect("edit el"),
    );
    let status_el = UIAElement::from(
        automation
            .element_from_handle((handles.status_label as isize).into())
            .expect("status el"),
    );

    let window_info = WindowInfo {
        id: format!("hwnd:{root_hwnd}"),
        title: title.to_string(),
        app: "step5_benchmark".into(),
        pid: ProcessId::new(std::process::id()),
        process_instance: None,
        bounds: None,
        state: WindowState::default(),
    };
    let root_source = ObservationRoot::Window(&window_info);
    let deadline = Deadline::after(10_000).expect("deadline");

    // 1. Observe (Step 1)
    let walk = walk_uia_subtree(
        &uia_root,
        &root_source,
        SnapshotSurface::Window,
        WalkBudget::new(12, deadline),
        false,
    )
    .expect("walk");
    let (tree, complete, _) = walk
        .tree
        .into_accessibility_tree_partial()
        .expect("project tree");
    let snap1 = extract_structured_snapshot(
        &window_info.id,
        &window_info.app,
        Some(format!("{tag}-1")),
        &tree,
        12,
        false,
        complete,
    );
    let mut diff_engine = IncrementalDiffEngine::new();
    let _ = diff_engine.diff_and_commit(snap1);

    // 2. Execute 5 Layer-1 UIA actions + adaptive verify (Step 2)
    let mut exec = HybridExecutor::new(HybridExecutorConfig {
        poll_config: AdaptivePollConfig {
            initial_interval_ms: 4,
            max_interval_ms: 24,
            timeout_ms: 400,
            ..AdaptivePollConfig::default()
        },
        ..HybridExecutorConfig::default()
    });
    let _ = exec.register_element("edit", &edit_el, Some(root_hwnd), deadline);
    let _ = exec.register_element("check", &check_el, Some(root_hwnd), deadline);
    let _ = exec.register_element("save", &save_el, Some(root_hwnd), deadline);
    let _ = exec.register_element("build", &build_el, Some(root_hwnd), deadline);
    let _ = exec.register_element("run", &run_el, Some(root_hwnd), deadline);

    let mut verified = 0usize;
    let total = 5usize;

    let r1 = exec
        .execute(
            "edit",
            &edit_el,
            &ControlAction::SetValue {
                value: format!("workflow-{tag}"),
            },
            None,
            Some(root_hwnd),
            deadline,
        )
        .expect("set_value");
    if r1.verdict == VerificationVerdict::DeliveredVerified {
        verified += 1;
    }

    let r2 = exec
        .execute(
            "check",
            &check_el,
            &ControlAction::Toggle { target: None },
            None,
            Some(root_hwnd),
            deadline,
        )
        .expect("toggle");
    if r2.verdict == VerificationVerdict::DeliveredVerified {
        verified += 1;
    }

    for (id, el) in [("save", &save_el), ("build", &build_el), ("run", &run_el)] {
        let r = exec
            .execute_with_observer(
                id,
                el,
                &ControlAction::Invoke,
                Some(ExpectedOutcome::AnyStateChanged),
                Some(root_hwnd),
                deadline,
                || Some(observe_state(&status_el)),
            )
            .expect("invoke");
        if r.verdict == VerificationVerdict::DeliveredVerified {
            verified += 1;
        }
    }

    // 3. Re-observe with IncrementalDiffEngine
    let walk2 = walk_uia_subtree(
        &uia_root,
        &root_source,
        SnapshotSurface::Window,
        WalkBudget::new(12, deadline),
        false,
    )
    .expect("walk2");
    let (tree2, complete2, _) = walk2
        .tree
        .into_accessibility_tree_partial()
        .expect("project tree2");
    let snap2 = extract_structured_snapshot(
        &window_info.id,
        &window_info.app,
        Some(format!("{tag}-2")),
        &tree2,
        12,
        false,
        complete2,
    );
    let _ = diff_engine.diff_and_commit(snap2);

    (verified, total)
}

#[test]
fn step5_phase1_end_to_end_benchmark_and_safety_suite() {
    ensure_owned_process_mta_and_dpi().expect("bootstrap MTA + DPI");

    let win1 = BenchWindow::spawn("Bench Window 1 (Alpha)", 50, 120);
    let win2 = BenchWindow::spawn("Bench Window 2 (Beta)", 530, 120);
    let win3 = BenchWindow::spawn("Bench Window 3 (Gamma)", 1010, 120);
    thread::sleep(Duration::from_millis(80));

    let automation = automation_client().expect("CUIAutomation8 client");
    let adapter = WindowsAdapter::new();

    // =========================================================================
    // 1. OBSERVE LATENCY: Structured UIA (CacheRequest) vs Local Screenshot PNG
    // =========================================================================
    let root1_hwnd = win1.handles.root as u64;
    let uia_root1 = UIAElement::from(
        automation
            .element_from_handle((win1.handles.root as isize).into())
            .expect("root1 el"),
    );
    let win1_info = WindowInfo {
        id: format!("hwnd:{root1_hwnd}"),
        title: win1.title.clone(),
        app: "step5_benchmark".into(),
        pid: ProcessId::new(std::process::id()),
        process_instance: None,
        bounds: None,
        state: WindowState::default(),
    };
    let root1_source = ObservationRoot::Window(&win1_info);

    const UIA_ITERS: usize = 20;
    let mut uia_observe_ms = Vec::with_capacity(UIA_ITERS);
    let mut last_snap = None;
    for i in 0..UIA_ITERS {
        let t0 = Instant::now();
        let deadline = Deadline::after(5_000).expect("deadline");
        let outcome = walk_uia_subtree(
            &uia_root1,
            &root1_source,
            SnapshotSurface::Window,
            WalkBudget::new(12, deadline),
            false,
        )
        .expect("walk_uia_subtree");
        let walk_stats = outcome.stats.clone();
        let (tree, complete, _) = outcome
            .tree
            .into_accessibility_tree_partial()
            .expect("project tree");
        let snap = extract_structured_snapshot(
            &win1_info.id,
            &win1_info.app,
            Some(format!("obs-{i}")),
            &tree,
            12,
            false,
            complete,
        );
        let req = ObservationRequest::snapshot(
            &TreeOptions {
                max_depth: 12,
                ..TreeOptions::default()
            },
            deadline,
        );
        let diag = diagnose_thin_tree(&walk_stats, &req, false, snap.controls.len(), complete);
        assert!(!diag.thin_tree, "live Win32 window must not be thin_tree");
        uia_observe_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_snap = Some(snap);
    }
    let uia_stats = summarize_f64(&mut uia_observe_ms);
    let base_snap = last_snap.expect("at least one snapshot");

    // Local Screenshot capture + BGRA->PNG encode benchmark (Screen 0)
    const SCREENSHOT_ITERS: usize = 10;
    let mut screenshot_ms = Vec::with_capacity(SCREENSHOT_ITERS);
    let mut shot_width = 0u32;
    let mut shot_height = 0u32;
    let mut shot_png_bytes = 0usize;
    for _ in 0..SCREENSHOT_ITERS {
        let t0 = Instant::now();
        let deadline = Deadline::after(10_000).expect("deadline");
        let img = adapter
            .screenshot(ScreenshotTarget::Screen(0), deadline)
            .expect("WindowsAdapter screenshot Screen(0)");
        screenshot_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        shot_width = img.width;
        shot_height = img.height;
        shot_png_bytes = img.data.len();
    }
    let shot_stats = summarize_f64(&mut screenshot_ms);
    let observe_local_speedup = shot_stats.p50 / uia_stats.p50.max(0.01);

    // =========================================================================
    // 2. ACT + VERIFY LATENCY (Layer 1 UIA Patterns)
    // =========================================================================
    let save1_el = UIAElement::from(
        automation
            .element_from_handle((win1.handles.save_btn as isize).into())
            .expect("save1"),
    );
    let move1_el = UIAElement::from(
        automation
            .element_from_handle((win1.handles.move_btn as isize).into())
            .expect("move1"),
    );
    let check1_el = UIAElement::from(
        automation
            .element_from_handle((win1.handles.checkbox as isize).into())
            .expect("check1"),
    );
    let edit1_el = UIAElement::from(
        automation
            .element_from_handle((win1.handles.edit as isize).into())
            .expect("edit1"),
    );
    let status1_el = UIAElement::from(
        automation
            .element_from_handle((win1.handles.status_label as isize).into())
            .expect("status1"),
    );

    let mut executor = HybridExecutor::new(HybridExecutorConfig {
        poll_config: AdaptivePollConfig {
            initial_interval_ms: 4,
            max_interval_ms: 24,
            timeout_ms: 400,
            ..AdaptivePollConfig::default()
        },
        ..HybridExecutorConfig::default()
    });
    let deadline = Deadline::after(15_000).expect("deadline");
    let _ = executor.register_element("save", &save1_el, Some(root1_hwnd), deadline);
    let _ = executor.register_element("move", &move1_el, Some(root1_hwnd), deadline);
    let _ = executor.register_element("check", &check1_el, Some(root1_hwnd), deadline);
    let _ = executor.register_element("edit", &edit1_el, Some(root1_hwnd), deadline);

    const ACT_ITERS: usize = 15;
    let mut invoke_act_ms = Vec::with_capacity(ACT_ITERS);
    let mut invoke_total_ms = Vec::with_capacity(ACT_ITERS);
    let mut setval_act_ms = Vec::with_capacity(ACT_ITERS);
    let mut setval_total_ms = Vec::with_capacity(ACT_ITERS);
    let mut toggle_act_ms = Vec::with_capacity(ACT_ITERS);
    let mut toggle_total_ms = Vec::with_capacity(ACT_ITERS);
    let mut verified_actions = 0usize;
    let mut total_valid_actions = 0usize;

    for i in 0..ACT_ITERS {
        let r_inv = executor
            .execute_with_observer(
                "save",
                &save1_el,
                &ControlAction::Invoke,
                Some(ExpectedOutcome::AnyStateChanged),
                Some(root1_hwnd),
                deadline,
                || Some(observe_state(&status1_el)),
            )
            .expect("invoke");
        total_valid_actions += 1;
        if r_inv.verdict == VerificationVerdict::DeliveredVerified {
            verified_actions += 1;
        }
        invoke_act_ms.push(r_inv.metrics.act_ms);
        invoke_total_ms.push(r_inv.metrics.total_ms);

        let r_val = executor
            .execute(
                "edit",
                &edit1_el,
                &ControlAction::SetValue {
                    value: format!("bench-iter-{i}"),
                },
                None,
                Some(root1_hwnd),
                deadline,
            )
            .expect("set_value");
        total_valid_actions += 1;
        if r_val.verdict == VerificationVerdict::DeliveredVerified {
            verified_actions += 1;
        }
        setval_act_ms.push(r_val.metrics.act_ms);
        setval_total_ms.push(r_val.metrics.total_ms);

        let target_checked = i % 2 == 0;
        let r_tog = executor
            .execute(
                "check",
                &check1_el,
                &ControlAction::Toggle {
                    target: Some(target_checked),
                },
                None,
                Some(root1_hwnd),
                deadline,
            )
            .expect("toggle");
        total_valid_actions += 1;
        if r_tog.verdict == VerificationVerdict::DeliveredVerified {
            verified_actions += 1;
        }
        toggle_act_ms.push(r_tog.metrics.act_ms);
        toggle_total_ms.push(r_tog.metrics.total_ms);
    }

    let invoke_act_stats = summarize_f64(&mut invoke_act_ms);
    let invoke_tot_stats = summarize_f64(&mut invoke_total_ms);
    let setval_act_stats = summarize_f64(&mut setval_act_ms);
    let setval_tot_stats = summarize_f64(&mut setval_total_ms);
    let toggle_act_stats = summarize_f64(&mut toggle_act_ms);
    let toggle_tot_stats = summarize_f64(&mut toggle_total_ms);

    // =========================================================================
    // 3. PARALLEL SPEEDUP: 3 Concurrent Windows vs 1-Thread Sequential
    // =========================================================================
    let pipe_par = unique_pipe("parallel");
    let par_hub_cfg = MultiCursorHubConfig {
        pipe_name: pipe_par.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    };
    let par_hub = MultiCursorHub::start(par_hub_cfg).expect("par hub");

    let window_specs = [
        (win1.handles, win1.title.clone(), "alpha", "#2563EB"),
        (win2.handles, win2.title.clone(), "beta", "#EA580C"),
        (win3.handles, win3.title.clone(), "gamma", "#7C3AED"),
    ];

    // Sequential baseline (3 windows run back-to-back on 1 thread, 3 rounds)
    const PAR_ROUNDS: usize = 3;
    let mut seq_times_ms = Vec::with_capacity(PAR_ROUNDS);
    let mut par_times_ms = Vec::with_capacity(PAR_ROUNDS);

    for round in 0..PAR_ROUNDS {
        let t_seq = Instant::now();
        for (handles, title, name, _) in &window_specs {
            let (v, t) = run_window_workflow(*handles, title, &format!("seq-{round}-{name}"));
            verified_actions += v;
            total_valid_actions += t;
        }
        seq_times_ms.push(t_seq.elapsed().as_secs_f64() * 1000.0);

        let barrier = Arc::new(Barrier::new(3));
        let mut threads = Vec::with_capacity(3);
        let t_par = Instant::now();
        for (handles, title, name, color) in window_specs.clone() {
            let b = Arc::clone(&barrier);
            let p = pipe_par.clone();
            threads.push(thread::spawn(move || {
                let mut client =
                    MultiCursorClient::connect(&p, Duration::from_secs(2)).expect("connect");
                let aid = format!("par-{name}-{round}");
                let _ = client
                    .register(&aid, name, Some(color.to_string()))
                    .expect("reg");
                let hwnd = handles.root as u64;
                let lr = client
                    .acquire_window_lease(&aid, hwnd, Some(4_000), Some(1_000))
                    .expect("lease");
                assert!(matches!(lr, HubResponse::LeaseAcquired { .. }));

                b.wait();
                let res = run_window_workflow(handles, &title, &format!("par-{round}-{name}"));

                let _ = client.release_window_lease(&aid, hwnd);
                let _ = client.unregister(&aid);
                res
            }));
        }
        for th in threads {
            let (v, t) = th.join().expect("par worker ok");
            verified_actions += v;
            total_valid_actions += t;
        }
        par_times_ms.push(t_par.elapsed().as_secs_f64() * 1000.0);
    }
    par_hub.stop();

    let seq_stats = summarize_f64(&mut seq_times_ms);
    let par_stats = summarize_f64(&mut par_times_ms);
    let parallel_speedup = seq_stats.p50 / par_stats.p50.max(0.01);

    // =========================================================================
    // 4. PAYLOAD / TOKEN FOOTPRINT
    // =========================================================================
    let mut diff_engine = IncrementalDiffEngine::new();
    let full_update = diff_engine.diff_and_commit(base_snap.clone());
    assert!(matches!(full_update, SnapshotUpdate::Full { .. }));

    let unchanged_update = diff_engine.diff_and_commit(base_snap.clone());
    assert!(matches!(unchanged_update, SnapshotUpdate::Delta { .. }));

    // Mutate edit text and take a fresh live snapshot for single-change delta
    let updated_txt = wide("payload-diff-single-change");
    unsafe { SetWindowTextW(win1.handles.edit as HWND, updated_txt.as_ptr()) };
    let walk_mut = walk_uia_subtree(
        &uia_root1,
        &root1_source,
        SnapshotSurface::Window,
        WalkBudget::new(12, deadline),
        false,
    )
    .expect("walk_mut");
    let (tree_mut, complete_mut, _) = walk_mut
        .tree
        .into_accessibility_tree_partial()
        .expect("project mut");
    let snap_mut = extract_structured_snapshot(
        &win1_info.id,
        &win1_info.app,
        Some("obs-mut".into()),
        &tree_mut,
        12,
        false,
        complete_mut,
    );
    let changed_update = diff_engine.diff_and_commit(snap_mut);

    let full_json_bytes = serde_json::to_vec(&base_snap).expect("json").len();
    let unchanged_delta_bytes = serde_json::to_vec(&unchanged_update).expect("json").len();
    let changed_delta_bytes = serde_json::to_vec(&changed_update).expect("json").len();
    let screenshot_base64_bytes = shot_png_bytes.div_ceil(3) * 4;

    let unchanged_vs_full_reduction_pct =
        (1.0 - (unchanged_delta_bytes as f64 / full_json_bytes as f64)) * 100.0;
    let full_vs_png_reduction_pct =
        (1.0 - (full_json_bytes as f64 / shot_png_bytes as f64)) * 100.0;
    let delta_vs_png_reduction_pct =
        (1.0 - (unchanged_delta_bytes as f64 / shot_png_bytes as f64)) * 100.0;
    let delta_vs_base64_reduction_pct =
        (1.0 - (unchanged_delta_bytes as f64 / screenshot_base64_bytes as f64)) * 100.0;

    // =========================================================================
    // 5. HUB IPC & MULTI-CURSOR OVERLAY OVERHEAD
    // =========================================================================
    let pipe_ipc = unique_pipe("ipc");
    let ipc_cfg = MultiCursorHubConfig {
        pipe_name: pipe_ipc.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    };
    let ipc_hub = MultiCursorHub::start(ipc_cfg).expect("ipc hub");

    let mut ipc_client =
        MultiCursorClient::connect(&pipe_ipc, Duration::from_secs(2)).expect("ipc client");
    ipc_client
        .register("agent-alpha", "Agent-Alpha", Some("#2563EB".into()))
        .expect("reg alpha");
    ipc_client
        .register("agent-beta", "Agent-Beta", Some("#EA580C".into()))
        .expect("reg beta");
    ipc_client
        .register("agent-gamma", "Agent-Gamma", Some("#7C3AED".into()))
        .expect("reg gamma");

    const IPC_ITERS: usize = 200;
    let mut ipc_rtt_us = Vec::with_capacity(IPC_ITERS);
    for i in 0..IPC_ITERS {
        let t0 = Instant::now();
        let _ = ipc_client
            .update_cursor(
                "agent-alpha",
                120.0 + (i as f64),
                180.0 + (i as f64) * 0.5,
                AgentCursorState::Moving,
                Some(root1_hwnd),
            )
            .expect("update_cursor");
        ipc_rtt_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let ipc_stats = summarize_f64(&mut ipc_rtt_us);

    let _ = ipc_client.update_cursor(
        "agent-beta",
        560.0,
        220.0,
        AgentCursorState::Clicking,
        Some(win2.handles.root as u64),
    );
    let _ = ipc_client.update_cursor(
        "agent-gamma",
        1040.0,
        210.0,
        AgentCursorState::Typing,
        Some(win3.handles.root as u64),
    );
    let active_agents = ipc_client.list_agents().expect("list_agents");
    assert_eq!(active_agents.len(), 3);

    let vbounds = query_virtual_screen_bounds();
    const RENDER_ITERS: usize = 30;
    let mut render_ms = Vec::with_capacity(RENDER_ITERS);
    let mut render_w = 0i32;
    let mut render_h = 0i32;
    let mut render_opaque = 0usize;
    for i in 0..RENDER_ITERS {
        let t0 = Instant::now();
        let frame = render_multi_cursor_frame(&active_agents, vbounds, (i as u64) * 16);
        render_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        render_w = frame.width;
        render_h = frame.height;
        render_opaque = frame.pixels.iter().filter(|&&p| (p >> 24) > 0).count();
    }
    let render_stats = summarize_f64(&mut render_ms);

    // =========================================================================
    // 6. SAFETY & RELIABILITY GUARDS
    // =========================================================================
    let mut stale_ref_blocked = 0usize;
    let mut policy_denied_blocked = 0usize;
    let mut window_busy_blocked = 0usize;

    // 6a. PolicyDenied: 3 physical-only actions + 1 static control without InvokePattern
    for phys in [
        ControlAction::RightClick,
        ControlAction::Hover,
        ControlAction::Drag {
            to: Point { x: 240.0, y: 180.0 },
            duration_ms: Some(80),
        },
    ] {
        let err = executor
            .execute("save", &save1_el, &phys, None, Some(root1_hwnd), deadline)
            .expect_err("physical action must be denied in headless mode");
        assert_eq!(err.code, ErrorCode::PolicyDenied);
        policy_denied_blocked += 1;
    }
    let _ = executor.register_element("status_lbl", &status1_el, Some(root1_hwnd), deadline);
    let static_err = executor
        .execute(
            "status_lbl",
            &status1_el,
            &ControlAction::Invoke,
            None,
            Some(root1_hwnd),
            deadline,
        )
        .expect_err("static label without InvokePattern must be PolicyDenied");
    assert_eq!(static_err.code, ErrorCode::PolicyDenied);
    policy_denied_blocked += 1;

    // 6b. StaleRef: BoundsShifted + Name Drift
    let move_clicks_before = win1.state.move_clicks.load(Ordering::SeqCst);
    unsafe { MoveWindow(win1.handles.move_btn as HWND, 200, 180, 96, 32, 1) };
    let shift_err = executor
        .execute(
            "move",
            &move1_el,
            &ControlAction::Invoke,
            None,
            Some(root1_hwnd),
            deadline,
        )
        .expect_err("moved button must reject as StaleRef");
    assert_eq!(shift_err.code, ErrorCode::StaleRef);
    assert_eq!(
        win1.state.move_clicks.load(Ordering::SeqCst),
        move_clicks_before
    );
    stale_ref_blocked += 1;

    let save_clicks_before = win1.state.save_clicks.load(Ordering::SeqCst);
    let renamed = wide("Delete All");
    unsafe { SetWindowTextW(win1.handles.save_btn as HWND, renamed.as_ptr()) };
    let drift_err = executor
        .execute(
            "save",
            &save1_el,
            &ControlAction::Invoke,
            None,
            Some(root1_hwnd),
            deadline,
        )
        .expect_err("renamed button must reject as StaleRef");
    assert_eq!(drift_err.code, ErrorCode::StaleRef);
    assert_eq!(
        win1.state.save_clicks.load(Ordering::SeqCst),
        save_clicks_before
    );
    stale_ref_blocked += 1;

    // 6c. WindowBusy + FIFO handover
    let lease_a = ipc_client
        .acquire_window_lease("agent-alpha", root1_hwnd, Some(3_000), Some(300))
        .expect("alpha lease");
    assert!(matches!(lease_a, HubResponse::LeaseAcquired { .. }));

    let mut beta_client =
        MultiCursorClient::connect(&pipe_ipc, Duration::from_secs(2)).expect("beta client");
    let busy = beta_client
        .acquire_window_lease("agent-beta", root1_hwnd, Some(3_000), Some(60))
        .expect("beta busy");
    assert!(matches!(
        busy,
        HubResponse::WindowBusy {
            ref holder_agent_id,
            ..
        } if holder_agent_id == "agent-alpha"
    ));
    window_busy_blocked += 1;

    let pipe_fifo = pipe_ipc.clone();
    let fifo_handle = thread::spawn(move || {
        let mut c = MultiCursorClient::connect(&pipe_fifo, Duration::from_secs(2)).expect("c");
        let resp = c
            .acquire_window_lease("agent-beta", root1_hwnd, Some(3_000), Some(1_000))
            .expect("fifo acquire");
        let ok = matches!(
            resp,
            HubResponse::LeaseAcquired { ref agent_id, .. } if agent_id == "agent-beta"
        );
        let _ = c.release_window_lease("agent-beta", root1_hwnd);
        ok
    });
    thread::sleep(Duration::from_millis(50));
    ipc_client
        .release_window_lease("agent-alpha", root1_hwnd)
        .expect("alpha release");
    let fifo_handover_verified = fifo_handle.join().expect("fifo join");
    assert!(fifo_handover_verified);

    ipc_hub.stop();

    let delivered_verified_pct =
        (verified_actions as f64 / total_valid_actions.max(1) as f64) * 100.0;
    assert_eq!(
        verified_actions, total_valid_actions,
        "all valid Layer 1 actions must be DeliveredVerified"
    );

    // =========================================================================
    // Write Benchmark JSON artifact to docs/phase1-benchmark-results.json
    // =========================================================================
    let results_json = json!({
        "benchmark": "phase1_step5_end_to_end",
        "platform": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "virtual_screen": {
                "width": vbounds.width,
                "height": vbounds.height
            }
        },
        "observe_latency_ms": {
            "structured_uia_cache_request": {
                "iterations": UIA_ITERS,
                "regions": base_snap.regions.len(),
                "controls": base_snap.controls.len(),
                "min_ms": round2(uia_stats.min),
                "p50_ms": round2(uia_stats.p50),
                "p95_ms": round2(uia_stats.p95),
                "avg_ms": round2(uia_stats.avg),
                "max_ms": round2(uia_stats.max)
            },
            "local_screenshot_capture_and_png_encode": {
                "iterations": SCREENSHOT_ITERS,
                "resolution": format!("{shot_width}x{shot_height}"),
                "min_ms": round2(shot_stats.min),
                "p50_ms": round2(shot_stats.p50),
                "p95_ms": round2(shot_stats.p95),
                "avg_ms": round2(shot_stats.avg),
                "max_ms": round2(shot_stats.max)
            },
            "local_uia_vs_screenshot_p50_speedup": round2(observe_local_speedup),
            "vlm_vision_network_and_inference_reference_ms": {
                "min_ms": 500,
                "max_ms": 3000,
                "note": "Industry reference range for cloud VLM vision round-trip (network + image tokenization + inference), excluding local screenshot capture."
            }
        },
        "act_and_verify_latency_ms": {
            "iterations_per_action": ACT_ITERS,
            "invoke": {
                "act_p50_ms": round2(invoke_act_stats.p50),
                "act_p95_ms": round2(invoke_act_stats.p95),
                "total_p50_ms": round2(invoke_tot_stats.p50),
                "total_p95_ms": round2(invoke_tot_stats.p95)
            },
            "set_value": {
                "act_p50_ms": round2(setval_act_stats.p50),
                "act_p95_ms": round2(setval_act_stats.p95),
                "total_p50_ms": round2(setval_tot_stats.p50),
                "total_p95_ms": round2(setval_tot_stats.p95)
            },
            "toggle": {
                "act_p50_ms": round2(toggle_act_stats.p50),
                "act_p95_ms": round2(toggle_act_stats.p95),
                "total_p50_ms": round2(toggle_tot_stats.p50),
                "total_p95_ms": round2(toggle_tot_stats.p95)
            }
        },
        "parallel_speedup": {
            "windows": 3,
            "rounds": PAR_ROUNDS,
            "sequential_1_thread_p50_ms": round2(seq_stats.p50),
            "parallel_3_agents_p50_ms": round2(par_stats.p50),
            "speedup_factor": round2(parallel_speedup)
        },
        "payload_footprint": {
            "full_structured_json_bytes": full_json_bytes,
            "unchanged_delta_json_bytes": unchanged_delta_bytes,
            "single_change_delta_json_bytes": changed_delta_bytes,
            "screenshot_png_bytes": shot_png_bytes,
            "screenshot_base64_bytes": screenshot_base64_bytes,
            "unchanged_delta_vs_full_json_reduction_pct": round2(unchanged_vs_full_reduction_pct),
            "full_json_vs_screenshot_png_reduction_pct": round2(full_vs_png_reduction_pct),
            "unchanged_delta_vs_screenshot_png_reduction_pct": round2(delta_vs_png_reduction_pct),
            "unchanged_delta_vs_screenshot_base64_reduction_pct": round2(delta_vs_base64_reduction_pct),
            "estimated_tokens": {
                "full_structured_json_approx": full_json_bytes.div_ceil(4),
                "unchanged_delta_json_approx": unchanged_delta_bytes.div_ceil(4),
                "vlm_screenshot_tiles_reference_range": "1100-1600"
            }
        },
        "hub_ipc_and_overlay_overhead": {
            "named_pipe_update_cursor_rtt_us": {
                "iterations": IPC_ITERS,
                "min_us": round2(ipc_stats.min),
                "p50_us": round2(ipc_stats.p50),
                "p95_us": round2(ipc_stats.p95),
                "avg_us": round2(ipc_stats.avg),
                "max_us": round2(ipc_stats.max)
            },
            "overlay_render_3_cursors_ms": {
                "iterations": RENDER_ITERS,
                "p50_ms": round2(render_stats.p50),
                "p95_ms": round2(render_stats.p95),
                "avg_ms": round2(render_stats.avg),
                "surface_width": render_w,
                "surface_height": render_h,
                "non_transparent_pixels": render_opaque
            }
        },
        "safety_and_reliability": {
            "delivered_verified_count": verified_actions,
            "total_valid_actions": total_valid_actions,
            "delivered_verified_pct": round2(delivered_verified_pct),
            "stale_ref_blocked": stale_ref_blocked,
            "policy_denied_blocked": policy_denied_blocked,
            "window_busy_blocked": window_busy_blocked,
            "fifo_handover_verified": fifo_handover_verified
        }
    });

    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let out_path = workspace_root
        .join("docs")
        .join("phase1-benchmark-results.json");
    let pretty = serde_json::to_string_pretty(&results_json).expect("serialize benchmark json");
    fs::write(&out_path, format!("{pretty}\n")).expect("write docs/phase1-benchmark-results.json");

    println!("\n========== STEP 5 PHASE 1 BENCHMARK SUMMARY ==========");
    println!(
        "1. Observe Latency   | UIA P50={:.2}ms P95={:.2}ms vs Local Screenshot({}x{}) P50={:.2}ms P95={:.2}ms ({:.1}x faster locally; VLM ref 500-3000ms)",
        uia_stats.p50,
        uia_stats.p95,
        shot_width,
        shot_height,
        shot_stats.p50,
        shot_stats.p95,
        observe_local_speedup
    );
    println!(
        "2. Act+Verify (L1)   | Invoke act={:.2}ms/tot={:.2}ms | SetValue act={:.2}ms/tot={:.2}ms | Toggle act={:.2}ms/tot={:.2}ms (P50)",
        invoke_act_stats.p50,
        invoke_tot_stats.p50,
        setval_act_stats.p50,
        setval_tot_stats.p50,
        toggle_act_stats.p50,
        toggle_tot_stats.p50
    );
    println!(
        "3. Parallel Speedup  | 3 windows seq P50={:.2}ms vs parallel P50={:.2}ms => {:.2}x speedup",
        seq_stats.p50, par_stats.p50, parallel_speedup
    );
    println!(
        "4. Payload Footprint | Full JSON={}B | Unchanged Delta={}B (-{:.1}% vs Full) | Single-Change Delta={}B | Screenshot PNG={}B / Base64={}B (Delta -{:.2}% vs PNG)",
        full_json_bytes,
        unchanged_delta_bytes,
        unchanged_vs_full_reduction_pct,
        changed_delta_bytes,
        shot_png_bytes,
        screenshot_base64_bytes,
        delta_vs_png_reduction_pct
    );
    println!(
        "5. Hub IPC & Overlay | Pipe UpdateCursor RTT P50={:.1}us P95={:.1}us | Render 3 cursors P50={:.2}ms P95={:.2}ms ({}x{}, {}px)",
        ipc_stats.p50,
        ipc_stats.p95,
        render_stats.p50,
        render_stats.p95,
        render_w,
        render_h,
        render_opaque
    );
    println!(
        "6. Safety Guards     | DeliveredVerified={}/{} ({:.1}%) | StaleRef blocked={} | PolicyDenied blocked={} | WindowBusy blocked={} | FIFO handover={}",
        verified_actions,
        total_valid_actions,
        delivered_verified_pct,
        stale_ref_blocked,
        policy_denied_blocked,
        window_busy_blocked,
        fifo_handover_verified
    );
    println!("Saved JSON results to docs/phase1-benchmark-results.json");
}
