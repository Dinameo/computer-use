//! Step 5 Visual Multi-Cursor Parallel Demo (Phase 1 Finale).
//!
//! Run directly on Windows 10/11:
//! ```powershell
//! cargo run -p agent-desktop-windows --example step5_multicursor_demo
//! ```
//! Optional flags:
//! - `--duration-ms <N>` : Target visual pacing duration in milliseconds (default: 4000).
//! - `--fast`            : Shortcut for `--duration-ms 250` (for quick automated verification).
//! - `--no-overlay`      : Run Hub & pipeline without creating the live Win32 overlay window.
//!
//! Demonstrates:
//! - **Phase 1 (True Parallelism on 3 Win32 Windows):**
//!   `Agent-Alpha` (#2563EB), `Agent-Beta` (#EA580C), and `Agent-Gamma` (#7C3AED)
//!   simultaneously execute the full Step 1 (UIA `CacheRequest` walk -> `StructuredSnapshot`
//!   -> `IncrementalDiffEngine` -> `diagnose_thin_tree`) + Step 2 (`HybridExecutor` Layer 1
//!   UIA Patterns + `StaleRef` validation + adaptive `verify` + Multi-Cursor Hub & Win32
//!   Click-Through Overlay) pipeline without hijacking the owner's physical mouse or focus.
//! - **Phase 2 (Same-Window Coordination — Per-Window Write Lease):**
//!   `Agent-Alpha` and `Agent-Beta` contend on Window 1 to demonstrate `WindowBusy` rejection,
//!   visual `WaitingLease` indicator, and safe FIFO lease handover.

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("step5_multicursor_demo requires Windows (target_os = \"windows\").");
}

#[cfg(target_os = "windows")]
mod win_demo {
    use std::error::Error;
    use std::ptr;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use agent_desktop_core::multi_agent::{AgentCursorState, HubResponse, LeaseConfig, hub_pipe_name};
    use agent_desktop_core::{
        AdaptivePollConfig, ControlAction, Deadline, ExpectedOutcome, IncrementalDiffEngine,
        ObservationRequest, ObservationRoot, ProcessId, SnapshotSurface, SnapshotUpdate,
        TreeOptions, VerificationVerdict, WindowInfo, WindowState, extract_structured_snapshot,
    };
    use agent_desktop_windows::control::{HybridExecutor, HybridExecutorConfig, observe_state};
    use agent_desktop_windows::ensure_owned_process_mta_and_dpi;
    use agent_desktop_windows::multi_cursor::{
        MultiCursorClient, MultiCursorHub, MultiCursorHubConfig,
    };
    use agent_desktop_windows::tree::automation::automation_client;
    use agent_desktop_windows::tree::chromium::diagnose_thin_tree;
    use agent_desktop_windows::tree::element::UIAElement;
    use agent_desktop_windows::tree::walk::walker::WalkBudget;
    use agent_desktop_windows::tree::walk::walker_source::walk_uia_subtree;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowLongPtrW, GetWindowRect, GWLP_USERDATA, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, SW_SHOWNOACTIVATE, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
        TranslateMessage, WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const IDC_SAVE_BTN: usize = 2001;
    const IDC_BUILD_BTN: usize = 2002;
    const IDC_RUN_BTN: usize = 2003;
    const IDC_CHECK_BOX: usize = 2004;
    const IDC_EDIT_BOX: usize = 2005;
    const IDC_STATUS_LBL: usize = 2006;

    const BS_AUTOCHECKBOX: u32 = 0x0003;

    static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

    struct DemoArgs {
        duration_ms: u64,
        enable_overlay: bool,
    }

    fn parse_args() -> DemoArgs {
        let mut duration_ms = 4_000u64;
        let mut enable_overlay = true;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--fast" => duration_ms = 250,
                "--no-overlay" => enable_overlay = false,
                "--duration-ms" => {
                    if let Some(val) = args.next()
                        && let Ok(parsed) = val.parse::<u64>()
                    {
                        duration_ms = parsed.max(50);
                    }
                }
                other => {
                    if let Some(val) = other.strip_prefix("--duration-ms=")
                        && let Ok(parsed) = val.parse::<u64>()
                    {
                        duration_ms = parsed.max(50);
                    }
                }
            }
        }
        DemoArgs {
            duration_ms,
            enable_overlay,
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WindowStateData {
        status_hwnd: AtomicUsize,
        clicks: AtomicUsize,
    }

    unsafe extern "system" fn demo_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_COMMAND => {
                let control_id = wparam & 0xFFFF;
                let ptr_data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowStateData;
                if !ptr_data.is_null() {
                    let state = unsafe { &*ptr_data };
                    let action_name = match control_id {
                        IDC_SAVE_BTN => Some("Save"),
                        IDC_BUILD_BTN => Some("Build"),
                        IDC_RUN_BTN => Some("Run"),
                        _ => None,
                    };
                    if let Some(label) = action_name {
                        let count = state.clicks.fetch_add(1, Ordering::SeqCst) + 1;
                        let status_hwnd = state.status_hwnd.load(Ordering::SeqCst) as HWND;
                        if !status_hwnd.is_null() {
                            let txt = wide(&format!("Status: {label} OK (clicks={count})"));
                            unsafe {
                                SetWindowTextW(status_hwnd, txt.as_ptr());
                            }
                        }
                    }
                }
                0
            }
            WM_CLOSE => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    #[derive(Clone, Copy)]
    struct DemoWindowHandles {
        root: usize,
        save_btn: usize,
        build_btn: usize,
        run_btn: usize,
        checkbox: usize,
        edit: usize,
        status_label: usize,
    }

    struct DemoWindow {
        handles: DemoWindowHandles,
        title: String,
        gui_thread: Option<JoinHandle<()>>,
        _state: Box<WindowStateData>,
    }

    impl DemoWindow {
        fn spawn(title: &str, x: i32, y: i32, width: i32, height: i32) -> Result<Self, String> {
            let state = Box::new(WindowStateData {
                status_hwnd: AtomicUsize::new(0),
                clicks: AtomicUsize::new(0),
            });
            let state_addr = (&*state as *const WindowStateData) as usize;
            let title_owned = title.to_string();
            let title_for_thread = title_owned.clone();
            let (tx, rx) = mpsc::channel::<Result<DemoWindowHandles, String>>();

            let gui_thread = thread::spawn(move || unsafe {
                let hinstance = GetModuleHandleW(ptr::null());
                let class_name = wide("ComputerUseStep5DemoWindow");
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(demo_wnd_proc),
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

                let wtitle = wide(&title_for_thread);
                let root = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    wtitle.as_ptr(),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    x,
                    y,
                    width,
                    height,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if root.is_null() {
                    let _ = tx.send(Err("CreateWindowExW failed for demo root window".into()));
                    return;
                }
                SetWindowLongPtrW(root, GWLP_USERDATA, state_addr as isize);

                let btn_cls = wide("BUTTON");
                let save_txt = wide("Save");
                let save_btn = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    save_txt.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    16,
                    18,
                    100,
                    34,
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
                    130,
                    18,
                    100,
                    34,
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
                    244,
                    18,
                    100,
                    34,
                    root,
                    IDC_RUN_BTN as _,
                    hinstance,
                    ptr::null(),
                );
                let chk_txt = wide("Auto-Verify UIA");
                let checkbox = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    chk_txt.as_ptr(),
                    WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                    16,
                    68,
                    220,
                    28,
                    root,
                    IDC_CHECK_BOX as _,
                    hinstance,
                    ptr::null(),
                );
                let edit_cls = wide("EDIT");
                let edit_init = wide("Ready for parallel agent...");
                let edit = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    edit_init.as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_BORDER,
                    16,
                    110,
                    width - 52,
                    36,
                    root,
                    IDC_EDIT_BOX as _,
                    hinstance,
                    ptr::null(),
                );
                let static_cls = wide("STATIC");
                let status_init = wide("Status: Idle");
                let status_label = CreateWindowExW(
                    0,
                    static_cls.as_ptr(),
                    status_init.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    16,
                    164,
                    width - 52,
                    32,
                    root,
                    IDC_STATUS_LBL as _,
                    hinstance,
                    ptr::null(),
                );

                if save_btn.is_null()
                    || build_btn.is_null()
                    || run_btn.is_null()
                    || checkbox.is_null()
                    || edit.is_null()
                    || status_label.is_null()
                {
                    DestroyWindow(root);
                    let _ = tx.send(Err("CreateWindowExW failed for child controls".into()));
                    return;
                }

                let state_ref = &*(state_addr as *const WindowStateData);
                state_ref
                    .status_hwnd
                    .store(status_label as usize, Ordering::SeqCst);

                ShowWindow(root, SW_SHOWNOACTIVATE);

                let _ = tx.send(Ok(DemoWindowHandles {
                    root: root as usize,
                    save_btn: save_btn as usize,
                    build_btn: build_btn as usize,
                    run_btn: run_btn as usize,
                    checkbox: checkbox as usize,
                    edit: edit as usize,
                    status_label: status_label as usize,
                }));

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });

            let handles = rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| "GUI thread timed out creating demo window".to_string())??;

            Ok(Self {
                handles,
                title: title_owned,
                gui_thread: Some(gui_thread),
                _state: state,
            })
        }
    }

    impl Drop for DemoWindow {
        fn drop(&mut self) {
            unsafe {
                PostMessageW(self.handles.root as HWND, WM_CLOSE, 0, 0);
            }
            if let Some(handle) = self.gui_thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn hwnd_center(hwnd: usize) -> (f64, f64) {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let ok = unsafe { GetWindowRect(hwnd as HWND, &mut rect) };
        if ok != 0 {
            let cx = f64::from(rect.left + rect.right) * 0.5;
            let cy = f64::from(rect.top + rect.bottom) * 0.5;
            (cx, cy)
        } else {
            (200.0, 200.0)
        }
    }

    fn smooth_move(
        client: &mut MultiCursorClient,
        agent_id: &str,
        from: (f64, f64),
        to: (f64, f64),
        hwnd: u64,
        travel_ms: u64,
    ) -> Result<(f64, f64), String> {
        let steps = if travel_ms < 40 { 2 } else { 12 };
        let sleep_per_step = Duration::from_millis((travel_ms / steps as u64).max(1));
        for i in 1..=steps {
            let t = f64::from(i) / f64::from(steps);
            // Ease-out cubic interpolation for smooth visual motion.
            let ease = 1.0 - (1.0 - t).powi(3);
            let x = from.0 + (to.0 - from.0) * ease;
            let y = from.1 + (to.1 - from.1) * ease;
            let _ = client
                .update_cursor(agent_id, x, y, AgentCursorState::Moving, Some(hwnd))
                .map_err(|e| format!("update_cursor failed: {e}"))?;
            if travel_ms >= 20 {
                thread::sleep(sleep_per_step);
            }
        }
        Ok(to)
    }

    struct AgentRunReport {
        agent_name: String,
        color: String,
        observe_ms: f64,
        regions: usize,
        controls: usize,
        thin_tree: bool,
        delta_mode: bool,
        actions_verified: usize,
        total_ms: f64,
    }

    struct AgentSpec {
        id: &'static str,
        name: &'static str,
        color: &'static str,
        text_payload: &'static str,
    }

    pub fn run() -> Result<(), Box<dyn Error>> {
        let args = parse_args();
        ensure_owned_process_mta_and_dpi()?;

        println!("==================================================================");
        println!("  computer-use — Step 5 Multi-Cursor Parallel Demo (Windows 11)");
        println!(
            "  Mode: duration_ms={} | overlay={}",
            args.duration_ms, args.enable_overlay
        );
        println!("==================================================================");

        // Spawn 3 real Win32 windows placed side-by-side without stealing focus.
        let win_alpha = DemoWindow::spawn("Workspace Alpha — Agent-Alpha", 40, 140, 390, 260)?;
        let win_beta = DemoWindow::spawn("Workspace Beta — Agent-Beta", 450, 140, 390, 260)?;
        let win_gamma = DemoWindow::spawn("Workspace Gamma — Agent-Gamma", 860, 140, 390, 260)?;

        // Give Windows a brief moment to realize window rects & UIA trees.
        thread::sleep(Duration::from_millis(80));

        let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pipe = hub_pipe_name(Some(&format!("step5-demo-{}-{seq}", std::process::id())));
        let hub_cfg = MultiCursorHubConfig {
            pipe_name: pipe.clone(),
            enable_overlay: args.enable_overlay,
            lease_config: LeaseConfig {
                default_window_ttl: Duration::from_secs(5),
                default_window_wait_timeout: Duration::from_secs(3),
                default_physical_ttl: Duration::from_millis(500),
                default_physical_wait_timeout: Duration::from_millis(500),
            },
            ..MultiCursorHubConfig::default()
        };
        let hub = MultiCursorHub::start(hub_cfg)?;

        let specs = [
            AgentSpec {
                id: "agent-alpha",
                name: "Agent-Alpha",
                color: "#2563EB",
                text_payload: "Alpha: UIA Layer 1 SetValue OK",
            },
            AgentSpec {
                id: "agent-beta",
                name: "Agent-Beta",
                color: "#EA580C",
                text_payload: "Beta: Parallel headless execution OK",
            },
            AgentSpec {
                id: "agent-gamma",
                name: "Agent-Gamma",
                color: "#7C3AED",
                text_payload: "Gamma: Zero cursor hijack verified",
            },
        ];

        let handles_list = [
            (win_alpha.handles, win_alpha.title.clone()),
            (win_beta.handles, win_beta.title.clone()),
            (win_gamma.handles, win_gamma.title.clone()),
        ];

        // Visual pacing budget split across Phase 1 (70%) and Phase 2 (30%).
        let step_travel_ms = (args.duration_ms * 70 / 100) / 5;
        let step_dwell_ms = (step_travel_ms / 2).min(280);

        println!("\n[Phase 1] Launching 3 parallel agents across 3 independent Win32 windows...");
        let phase1_start = Instant::now();
        let barrier = Arc::new(Barrier::new(3));
        let mut workers = Vec::with_capacity(3);

        for (spec, (handles, win_title)) in specs.into_iter().zip(handles_list) {
            let pipe_ref = pipe.clone();
            let barrier_ref = Arc::clone(&barrier);
            workers.push(thread::spawn(move || -> Result<AgentRunReport, String> {
                let agent_start = Instant::now();
                let mut client = MultiCursorClient::connect(&pipe_ref, Duration::from_secs(3))
                    .map_err(|e| format!("{} connect failed: {e}", spec.name))?;
                let info = client
                    .register(spec.id, spec.name, Some(spec.color.to_string()))
                    .map_err(|e| format!("{} register failed: {e}", spec.name))?;

                let automation =
                    automation_client().map_err(|e| format!("automation_client failed: {e}"))?;
                let root_hwnd = handles.root as u64;

                let uia_root = UIAElement::from(
                    automation
                        .element_from_handle((handles.root as isize).into())
                        .map_err(|e| format!("element_from_handle(root): {e}"))?,
                );
                let save_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.save_btn as isize).into())
                        .map_err(|e| format!("element_from_handle(save): {e}"))?,
                );
                let build_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.build_btn as isize).into())
                        .map_err(|e| format!("element_from_handle(build): {e}"))?,
                );
                let run_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.run_btn as isize).into())
                        .map_err(|e| format!("element_from_handle(run): {e}"))?,
                );
                let check_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.checkbox as isize).into())
                        .map_err(|e| format!("element_from_handle(checkbox): {e}"))?,
                );
                let edit_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.edit as isize).into())
                        .map_err(|e| format!("element_from_handle(edit): {e}"))?,
                );
                let status_el = UIAElement::from(
                    automation
                        .element_from_handle((handles.status_label as isize).into())
                        .map_err(|e| format!("element_from_handle(status): {e}"))?,
                );

                // Synchronize all 3 agents so Phase 1 runs truly in parallel.
                barrier_ref.wait();

                // ── Step 1 Pipeline: Observe via UIA CacheRequest + Regions/Controls + Diff + thin_tree ──
                let obs_t0 = Instant::now();
                let window_info = WindowInfo {
                    id: format!("hwnd:{root_hwnd}"),
                    title: win_title,
                    app: "step5_multicursor_demo".into(),
                    pid: ProcessId::new(std::process::id()),
                    process_instance: None,
                    bounds: None,
                    state: WindowState::default(),
                };
                let root_source = ObservationRoot::Window(&window_info);
                let deadline = Deadline::after(10_000).map_err(|e| format!("deadline: {e}"))?;
                let walk = walk_uia_subtree(
                    &uia_root,
                    &root_source,
                    SnapshotSurface::Window,
                    WalkBudget::new(12, deadline),
                    false,
                )
                .map_err(|e| format!("walk_uia_subtree: {e}"))?;
                let walk_stats = walk.stats.clone();
                let (tree, complete, _) = walk
                    .tree
                    .into_accessibility_tree_partial()
                    .map_err(|e| format!("project tree: {e}"))?;
                let snap1 = extract_structured_snapshot(
                    &window_info.id,
                    &window_info.app,
                    Some(format!("{}-s1", spec.id)),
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
                let thin_diag = diagnose_thin_tree(
                    &walk_stats,
                    &obs_req,
                    false,
                    snap1.controls.len(),
                    complete,
                );
                let mut diff_engine = IncrementalDiffEngine::new();
                let _ = diff_engine.diff_and_commit(snap1.clone());
                let observe_ms = obs_t0.elapsed().as_secs_f64() * 1000.0;

                // ── Step 2 Pipeline: Per-Window Lease + Hybrid Layer 1 UIA + Overlay Cursor ──
                let lease_resp = client
                    .acquire_window_lease(spec.id, root_hwnd, Some(5_000), Some(1_000))
                    .map_err(|e| format!("acquire_window_lease: {e}"))?;
                if !matches!(lease_resp, HubResponse::LeaseAcquired { .. }) {
                    return Err(format!(
                        "{} expected LeaseAcquired, got {lease_resp:?}",
                        spec.name
                    ));
                }

                let mut executor = HybridExecutor::new(HybridExecutorConfig {
                    poll_config: AdaptivePollConfig {
                        initial_interval_ms: 4,
                        max_interval_ms: 24,
                        timeout_ms: 400,
                        ..AdaptivePollConfig::default()
                    },
                    ..HybridExecutorConfig::default()
                });
                let _ = executor.register_element("edit", &edit_el, Some(root_hwnd), deadline);
                let _ = executor.register_element("checkbox", &check_el, Some(root_hwnd), deadline);
                let _ = executor.register_element("save", &save_el, Some(root_hwnd), deadline);
                let _ = executor.register_element("build", &build_el, Some(root_hwnd), deadline);
                let _ = executor.register_element("run", &run_el, Some(root_hwnd), deadline);

                let mut pos = hwnd_center(handles.root);
                let mut actions_verified = 0usize;

                // Action 1: SetValue on Edit control
                let edit_pt = hwnd_center(handles.edit);
                pos = smooth_move(&mut client, spec.id, pos, edit_pt, root_hwnd, step_travel_ms)?;
                let _ = client.update_cursor(
                    spec.id,
                    pos.0,
                    pos.1,
                    AgentCursorState::Typing,
                    Some(root_hwnd),
                );
                let r_edit = executor
                    .execute(
                        "edit",
                        &edit_el,
                        &ControlAction::SetValue {
                            value: spec.text_payload.to_string(),
                        },
                        None,
                        Some(root_hwnd),
                        deadline,
                    )
                    .map_err(|e| format!("{} SetValue failed: {e}", spec.name))?;
                if r_edit.verdict == VerificationVerdict::DeliveredVerified {
                    actions_verified += 1;
                }
                if step_dwell_ms > 0 {
                    thread::sleep(Duration::from_millis(step_dwell_ms));
                }

                // Action 2: Toggle checkbox ON
                let chk_pt = hwnd_center(handles.checkbox);
                pos = smooth_move(&mut client, spec.id, pos, chk_pt, root_hwnd, step_travel_ms)?;
                let _ = client.update_cursor(
                    spec.id,
                    pos.0,
                    pos.1,
                    AgentCursorState::Clicking,
                    Some(root_hwnd),
                );
                let r_chk = executor
                    .execute(
                        "checkbox",
                        &check_el,
                        &ControlAction::Toggle { target: Some(true) },
                        None,
                        Some(root_hwnd),
                        deadline,
                    )
                    .map_err(|e| format!("{} Toggle failed: {e}", spec.name))?;
                if r_chk.verdict == VerificationVerdict::DeliveredVerified {
                    actions_verified += 1;
                }
                if step_dwell_ms > 0 {
                    thread::sleep(Duration::from_millis(step_dwell_ms));
                }

                // Action 3..5: Invoke Save, Build, Run buttons sequentially on this agent's window
                for (ref_id, el, btn_hwnd) in [
                    ("save", &save_el, handles.save_btn),
                    ("build", &build_el, handles.build_btn),
                    ("run", &run_el, handles.run_btn),
                ] {
                    let pt = hwnd_center(btn_hwnd);
                    pos = smooth_move(&mut client, spec.id, pos, pt, root_hwnd, step_travel_ms)?;
                    let _ = client.update_cursor(
                        spec.id,
                        pos.0,
                        pos.1,
                        AgentCursorState::Clicking,
                        Some(root_hwnd),
                    );
                    let r_btn = executor
                        .execute_with_observer(
                            ref_id,
                            el,
                            &ControlAction::Invoke,
                            Some(ExpectedOutcome::AnyStateChanged),
                            Some(root_hwnd),
                            deadline,
                            || Some(observe_state(&status_el)),
                        )
                        .map_err(|e| format!("{} Invoke({ref_id}) failed: {e}", spec.name))?;
                    if r_btn.verdict == VerificationVerdict::DeliveredVerified {
                        actions_verified += 1;
                    }
                    if step_dwell_ms > 0 {
                        thread::sleep(Duration::from_millis(step_dwell_ms));
                    }
                }

                // Re-observe via IncrementalDiffEngine to confirm delta update mode.
                let walk2 = walk_uia_subtree(
                    &uia_root,
                    &root_source,
                    SnapshotSurface::Window,
                    WalkBudget::new(12, deadline),
                    false,
                )
                .map_err(|e| format!("walk2: {e}"))?;
                let (tree2, complete2, _) = walk2
                    .tree
                    .into_accessibility_tree_partial()
                    .map_err(|e| format!("project tree2: {e}"))?;
                let snap2 = extract_structured_snapshot(
                    &window_info.id,
                    &window_info.app,
                    Some(format!("{}-s2", spec.id)),
                    &tree2,
                    12,
                    false,
                    complete2,
                );
                let update2 = diff_engine.diff_and_commit(snap2);
                let delta_mode = matches!(update2, SnapshotUpdate::Delta { .. });

                let _ = client.update_cursor(
                    spec.id,
                    pos.0,
                    pos.1,
                    AgentCursorState::Idle,
                    Some(root_hwnd),
                );
                let _ = client.release_window_lease(spec.id, root_hwnd);

                Ok(AgentRunReport {
                    agent_name: info.agent_name,
                    color: info.cursor_color,
                    observe_ms,
                    regions: snap1.regions.len(),
                    controls: snap1.controls.len(),
                    thin_tree: thin_diag.thin_tree,
                    delta_mode,
                    actions_verified,
                    total_ms: agent_start.elapsed().as_secs_f64() * 1000.0,
                })
            }));
        }

        let mut reports = Vec::with_capacity(3);
        for w in workers {
            let rep = w
                .join()
                .map_err(|_| "worker thread panicked".to_string())??;
            reports.push(rep);
        }
        let phase1_ms = phase1_start.elapsed().as_secs_f64() * 1000.0;

        for r in &reports {
            println!(
                "  - {:<12} ({}) | observe={:.2}ms (regions={}, controls={}, thin_tree={}) | actions_verified={}/5 | delta={} | total={:.1}ms",
                r.agent_name,
                r.color,
                r.observe_ms,
                r.regions,
                r.controls,
                r.thin_tree,
                r.actions_verified,
                r.delta_mode,
                r.total_ms
            );
        }
        println!("  => Phase 1 wall-clock time (3 windows in parallel): {phase1_ms:.1}ms");

        // ── Phase 2: Same-Window Coordination (Per-Window Write Lease + FIFO Handover) ──
        println!("\n[Phase 2] Same-Window Lease Contention on Workspace Alpha (Agent-Alpha vs Agent-Beta)...");
        let shared_hwnd = win_alpha.handles.root as u64;
        let shared_edit_hwnd = win_alpha.handles.edit;
        let shared_save_hwnd = win_alpha.handles.save_btn;
        let hold_ms = (args.duration_ms * 25 / 100).clamp(80, 900);

        let mut c_alpha = MultiCursorClient::connect(&pipe, Duration::from_secs(2))?;
        let mut c_beta = MultiCursorClient::connect(&pipe, Duration::from_secs(2))?;

        let r_a = c_alpha.acquire_window_lease("agent-alpha", shared_hwnd, Some(4_000), Some(500))?;
        if !matches!(r_a, HubResponse::LeaseAcquired { .. }) {
            return Err(format!("Phase 2: Agent-Alpha failed to acquire lease: {r_a:?}").into());
        }
        let edit_pt = hwnd_center(shared_edit_hwnd);
        let save_pt = hwnd_center(shared_save_hwnd);
        let _ = c_alpha.update_cursor(
            "agent-alpha",
            edit_pt.0,
            edit_pt.1,
            AgentCursorState::Typing,
            Some(shared_hwnd),
        );

        // Agent-Beta attempts to acquire the same window with short timeout -> WindowBusy.
        let busy_resp =
            c_beta.acquire_window_lease("agent-beta", shared_hwnd, Some(4_000), Some(60))?;
        match &busy_resp {
            HubResponse::WindowBusy {
                holder_agent_id,
                remaining_ms,
                ..
            } => {
                println!(
                    "  - Agent-Beta blocked safely: WindowBusy {{ holder={holder_agent_id}, remaining_ms={remaining_ms} }}"
                );
            }
            other => {
                return Err(format!("Phase 2: expected WindowBusy, got {other:?}").into());
            }
        }

        // Agent-Beta shows WaitingLease state next to Window 1 and waits in FIFO queue.
        let _ = c_beta.update_cursor(
            "agent-beta",
            save_pt.0 + 36.0,
            save_pt.1 + 18.0,
            AgentCursorState::WaitingLease,
            Some(shared_hwnd),
        );

        let pipe_beta = pipe.clone();
        let fifo_waiter = thread::spawn(move || -> Result<(Duration, VerificationVerdict), String> {
            let mut cb = MultiCursorClient::connect(&pipe_beta, Duration::from_secs(2))
                .map_err(|e| format!("beta fifo connect: {e}"))?;
            let t0 = Instant::now();
            let resp = cb
                .acquire_window_lease("agent-beta", shared_hwnd, Some(4_000), Some(3_000))
                .map_err(|e| format!("beta fifo acquire: {e}"))?;
            if !matches!(resp, HubResponse::LeaseAcquired { .. }) {
                return Err(format!("expected FIFO LeaseAcquired, got {resp:?}"));
            }
            let waited = t0.elapsed();

            let _ = cb.update_cursor(
                "agent-beta",
                edit_pt.0,
                edit_pt.1,
                AgentCursorState::Typing,
                Some(shared_hwnd),
            );

            let automation =
                automation_client().map_err(|e| format!("automation_client: {e}"))?;
            let edit_el = UIAElement::from(
                automation
                    .element_from_handle((shared_edit_hwnd as isize).into())
                    .map_err(|e| format!("element_from_handle(shared_edit): {e}"))?,
            );
            let deadline = Deadline::after(5_000).map_err(|e| format!("deadline: {e}"))?;
            let mut exec = HybridExecutor::new(HybridExecutorConfig::default());
            let _ = exec.register_element("shared_edit", &edit_el, Some(shared_hwnd), deadline);
            let res = exec
                .execute(
                    "shared_edit",
                    &edit_el,
                    &ControlAction::SetValue {
                        value: "Phase 2 FIFO Handover -> Agent-Beta OK".to_string(),
                    },
                    None,
                    Some(shared_hwnd),
                    deadline,
                )
                .map_err(|e| format!("beta SetValue: {e}"))?;

            let _ = cb.release_window_lease("agent-beta", shared_hwnd);
            Ok((waited, res.verdict))
        });

        thread::sleep(Duration::from_millis(hold_ms));
        let _ = c_alpha.release_window_lease("agent-alpha", shared_hwnd);

        let (waited, beta_verdict) = fifo_waiter
            .join()
            .map_err(|_| "fifo_waiter panicked".to_string())??;
        println!(
            "  - Agent-Alpha released lease after {hold_ms}ms -> Agent-Beta acquired via FIFO in {:.1}ms (verdict={beta_verdict:?})",
            waited.as_secs_f64() * 1000.0
        );

        // Brief final pause so human viewers can see the completed state before cleanup.
        let tail_ms = (args.duration_ms / 10).clamp(30, 400);
        thread::sleep(Duration::from_millis(tail_ms));

        let _ = c_alpha.unregister("agent-alpha");
        let _ = c_beta.unregister("agent-beta");
        if let Ok(mut c_gamma) = MultiCursorClient::connect(&pipe, Duration::from_secs(1)) {
            let _ = c_gamma.unregister("agent-gamma");
        }
        hub.stop();

        println!("\n[DONE] Step 5 Multi-Cursor Demo completed cleanly.");
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    win_demo::run()
}
