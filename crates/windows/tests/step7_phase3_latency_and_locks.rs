//! Headless Phase 3 integration & latency verification suite (`Opt-Windows`):
//! 1. Two-tier `WindowActionMutex` parallelism across 3 distinct HWNDs + strict
//!    same-HWND serialization + backward-compatible `InterprocessActionMutex` fence.
//! 2. `MultiCursorClient::try_connect_fast` sub-0.2ms fast-skip when hub is off +
//!    `MultiCursorHub::update_cursor_in_process` preserving custom agent profiles.
//! 3. `UiaVerifier` `[1, 3, 8] ms` micro-backoff latency on async state transitions.
//! 4. `TargetResolver` (`hwnd_runtime_id`, `find_runtime_id`, `find_automation_id`,
//!    `scope_path`, `find_name`, `bounded_walk_fallback`), `HybridExecutor::execute_with_snapshot`,
//!    and `StaleRef` / `AmbiguousTarget` detection on a headless `SW_SHOWNOACTIVATE` Win32 fixture.

#![cfg(target_os = "windows")]

use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_desktop_core::multi_agent::AgentCursorState;
use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, ElementFingerprint, ErrorCode, ExecutionLayer,
    ExpectedOutcome, ObservationRoot, SnapshotSurface, StateObservation, VerificationVerdict,
};
use agent_desktop_windows::control::{
    HybridExecutor, InterprocessActionMutex, TargetQuery, UiaVerifier, WindowActionMutex,
    resolve_hwnd_window_fast, resolve_target_element,
};
use agent_desktop_windows::multi_cursor::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig,
};
use agent_desktop_windows::tree::automation::root_from_hwnd;
use agent_desktop_windows::tree::walk::walker::WalkBudget;
use agent_desktop_windows::tree::walk::walker_source::{
    decode_uia_runtime_tag, encode_uia_runtime_tag, role_matches_uia_control_type, walk_uia_subtree,
};
use agent_desktop_windows::ensure_hosted_library_mta_and_dpi;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SendMessageW, ShowWindow,
    TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_CHILD,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const IDC_PRIMARY_BTN: usize = 3001;
const IDC_EDIT_INPUT: usize = 3002;
const IDC_CHECK_OPT: usize = 3003;
const IDC_LIST_BOX: usize = 3004;
const IDC_DUP_APPLY_1: usize = 3005;
const IDC_DUP_APPLY_2: usize = 3006;
const IDC_SHARED_AID: usize = 3099;
const IDC_UNNAMED_SLIDER: usize = 0;

const BS_AUTOCHECKBOX: u32 = 0x0003;
const LBS_NOTIFY: u32 = 0x0001;
const LB_ADDSTRING: u32 = 0x0180;
const WM_DESTROY_CHILD: u32 = WM_APP + 10;
const WM_MORPH_BTN_TO_EDIT: u32 = WM_APP + 11;

static PRIMARY_CLICKS: AtomicUsize = AtomicUsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn phase3_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            if (wparam & 0xFFFF) == IDC_PRIMARY_BTN {
                PRIMARY_CLICKS.fetch_add(1, Ordering::SeqCst);
            }
            0
        }
        WM_DESTROY_CHILD => {
            let child = wparam as HWND;
            if !child.is_null() {
                unsafe {
                    DestroyWindow(child);
                }
            }
            0
        }
        WM_MORPH_BTN_TO_EDIT => {
            let old_btn = wparam as HWND;
            if !old_btn.is_null() {
                unsafe {
                    DestroyWindow(old_btn);
                }
            }
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            let edit_cls = wide("EDIT");
            let edit_txt = wide("morphed-edit");
            let new_edit = unsafe {
                CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    edit_txt.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    16,
                    16,
                    110,
                    32,
                    hwnd,
                    IDC_PRIMARY_BTN as _,
                    hinstance,
                    ptr::null(),
                )
            };
            new_edit as isize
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

struct Phase3Handles {
    root: usize,
    primary_btn: usize,
    check_opt: usize,
}

struct HeadlessFixtureWindow {
    handles: Phase3Handles,
    gui_thread: Option<JoinHandle<()>>,
}

impl HeadlessFixtureWindow {
    fn spawn(include_duplicate_aid: bool, include_unnamed_scrollbar: bool) -> Self {
        PRIMARY_CLICKS.store(0, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel::<Phase3Handles>();

        let gui_thread = thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide("ComputerUsePhase3HeadlessFixture");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(phase3_wnd_proc),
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

            let title = wide("Phase3 OptWindows Headless Fixture");
            let root = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                640,
                440,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!root.is_null(), "CreateWindowExW root failed");

            let btn_cls = wide("BUTTON");
            let primary_lbl = wide("Run Optimization");
            let primary_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                primary_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                16,
                140,
                32,
                root,
                IDC_PRIMARY_BTN as _,
                hinstance,
                ptr::null(),
            );

            let edit_cls = wide("EDIT");
            let edit_init = wide("seed-value");
            let edit_input = CreateWindowExW(
                0,
                edit_cls.as_ptr(),
                edit_init.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                60,
                260,
                32,
                root,
                IDC_EDIT_INPUT as _,
                hinstance,
                ptr::null(),
            );

            let check_lbl = wide("Fast Path");
            let check_opt = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                check_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                300,
                60,
                140,
                32,
                root,
                IDC_CHECK_OPT as _,
                hinstance,
                ptr::null(),
            );

            let lb_cls = wide("LISTBOX");
            let empty_lbl = wide("");
            let list_box = CreateWindowExW(
                0,
                lb_cls.as_ptr(),
                empty_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE | LBS_NOTIFY,
                16,
                108,
                240,
                90,
                root,
                IDC_LIST_BOX as _,
                hinstance,
                ptr::null(),
            );
            for item in ["Alpha Item", "Beta Item"] {
                let w = wide(item);
                SendMessageW(list_box, LB_ADDSTRING, 0, w.as_ptr() as LPARAM);
            }

            let apply_lbl = wide("Apply");
            let dup_apply_1 = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                apply_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                280,
                108,
                100,
                32,
                root,
                IDC_DUP_APPLY_1 as _,
                hinstance,
                ptr::null(),
            );
            let dup_apply_2 = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                apply_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                400,
                108,
                100,
                32,
                root,
                IDC_DUP_APPLY_2 as _,
                hinstance,
                ptr::null(),
            );

            if include_duplicate_aid {
                let dup_a = wide("SharedAidOne");
                let dup_b = wide("SharedAidTwo");
                CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    dup_a.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    280,
                    156,
                    110,
                    30,
                    root,
                    IDC_SHARED_AID as _,
                    hinstance,
                    ptr::null(),
                );
                CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    dup_b.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    400,
                    156,
                    110,
                    30,
                    root,
                    IDC_SHARED_AID as _,
                    hinstance,
                    ptr::null(),
                );
            }

            if include_unnamed_scrollbar {
                let sb_cls = wide("SCROLLBAR");
                CreateWindowExW(
                    0,
                    sb_cls.as_ptr(),
                    empty_lbl.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    16,
                    220,
                    220,
                    20,
                    root,
                    IDC_UNNAMED_SLIDER as _,
                    hinstance,
                    ptr::null(),
                );
            }

            // Strictly headless: SW_SHOWNOACTIVATE never steals foreground or focus.
            ShowWindow(root, SW_SHOWNOACTIVATE);

            let _ = (edit_input, list_box, dup_apply_1, dup_apply_2);
            tx.send(Phase3Handles {
                root: root as usize,
                primary_btn: primary_btn as usize,
                check_opt: check_opt as usize,
            })
            .expect("send fixture handles");

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        let handles = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fixture handles ready");
        thread::sleep(Duration::from_millis(40));
        Self {
            handles,
            gui_thread: Some(gui_thread),
        }
    }

    fn destroy_child(&self, child_hwnd: usize) {
        unsafe {
            SendMessageW(
                self.handles.root as HWND,
                WM_DESTROY_CHILD,
                child_hwnd as WPARAM,
                0,
            );
        }
    }

    fn morph_primary_btn_to_edit(&self) -> usize {
        unsafe {
            SendMessageW(
                self.handles.root as HWND,
                WM_MORPH_BTN_TO_EDIT,
                self.handles.primary_btn as WPARAM,
                0,
            ) as usize
        }
    }
}

impl Drop for HeadlessFixtureWindow {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.handles.root as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(h) = self.gui_thread.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn window_action_mutex_runs_distinct_hwnds_in_parallel_and_serializes_same_hwnd() {
    let base_hwnd = 0x7000_0000_u64 + u64::from(std::process::id()) * 16;
    let hwnds = [base_hwnd + 1, base_hwnd + 2, base_hwnd + 3];

    // 1. 3 distinct HWNDs held for 120ms simultaneously must complete in ~120ms (well under 280ms).
    let barrier = Arc::new(Barrier::new(3));
    let par_start = Instant::now();
    let workers: Vec<_> = hwnds
        .into_iter()
        .map(|hwnd| {
            let bar = Arc::clone(&barrier);
            thread::spawn(move || {
                bar.wait();
                let deadline = Deadline::after(2_000).expect("deadline");
                let guard = WindowActionMutex::acquire(hwnd, deadline)
                    .expect("acquire per-hwnd lock in parallel");
                assert_eq!(guard.hwnd(), hwnd);
                thread::sleep(Duration::from_millis(120));
            })
        })
        .collect();
    for w in workers {
        w.join().expect("parallel worker join");
    }
    let par_elapsed = par_start.elapsed();
    assert!(
        par_elapsed < Duration::from_millis(280),
        "3 distinct HWNDs should not serialize each other (elapsed={par_elapsed:?})"
    );

    // 2. Same HWND across 3 threads must strictly serialize with zero overlap.
    let shared_hwnd = base_hwnd + 9;
    let ready = Arc::new(Barrier::new(3));
    let active_in_cs = Arc::new(AtomicUsize::new(0));
    let max_overlap = Arc::new(AtomicUsize::new(0));

    let serial_workers: Vec<_> = (0..3)
        .map(|_| {
            let bar = Arc::clone(&ready);
            let active = Arc::clone(&active_in_cs);
            let max_ov = Arc::clone(&max_overlap);
            thread::spawn(move || {
                bar.wait();
                let deadline = Deadline::after(5_000).expect("deadline");
                let _guard = WindowActionMutex::acquire(shared_hwnd, deadline)
                    .expect("acquire shared hwnd lock");
                let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_ov.fetch_max(now_active, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(45));
                active.fetch_sub(1, Ordering::SeqCst);
            })
        })
        .collect();
    for w in serial_workers {
        w.join().expect("serial worker join");
    }
    assert_eq!(
        max_overlap.load(Ordering::SeqCst),
        1,
        "same HWND must never allow >1 concurrent holder"
    );
}

#[test]
fn legacy_interprocess_action_mutex_blocks_window_action_mutex_until_released() {
    let test_hwnd = 0x7100_0000_u64 + u64::from(std::process::id());
    let (locked_tx, locked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let holder = thread::spawn(move || {
        let guard = InterprocessActionMutex::acquire(Deadline::after(5_000).expect("deadline"))
            .expect("holder acquires legacy global mutex");
        locked_tx.send(()).expect("notify locked");
        release_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wait release signal");
        drop(guard);
    });

    locked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("legacy mutex held");

    let err = match WindowActionMutex::acquire(
        test_hwnd,
        Deadline::after(120).expect("short timeout"),
    ) {
        Ok(_) => panic!("WindowActionMutex must block and time out while legacy global mutex is held"),
        Err(err) => err,
    };
    assert_eq!(err.code, ErrorCode::Timeout);
    assert!(
        err.message.contains("inter-process lock"),
        "expected 'inter-process lock' in timeout message, got: {}",
        err.message
    );

    release_tx.send(()).expect("signal release");
    holder.join().expect("join legacy holder");

    let acquired = WindowActionMutex::acquire(test_hwnd, Deadline::after(2_000).expect("deadline"))
        .expect("WindowActionMutex succeeds immediately once legacy fence is released");
    assert_eq!(acquired.hwnd(), test_hwnd);
}

#[test]
fn multicursor_try_connect_fast_skips_in_sub_200us_and_in_process_hub_preserves_profile() {
    let missing_pipe = format!(
        r"\\.\pipe\computer-use-hub-nonexistent-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    );

    // Warm up once, then measure median of 5 calls.
    let _ = MultiCursorClient::try_connect_fast(&missing_pipe, Duration::from_millis(50))
        .expect("warm-up fast skip");

    let mut samples_us = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let res = MultiCursorClient::try_connect_fast(&missing_pipe, Duration::from_millis(200))
            .expect("try_connect_fast must return Ok(None) when hub is off");
        let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        assert!(res.is_none(), "offline hub must return None");
        samples_us.push(us);
    }
    samples_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median_us = samples_us[samples_us.len() / 2];
    assert!(
        median_us < 200.0,
        "expected try_connect_fast median < 200 µs (0.2 ms), got {median_us:.1} µs (samples={samples_us:?})"
    );

    // Headless in-process hub (`enable_overlay: false`) auto-register & profile preservation.
    let pipe = format!(r"\\.\pipe\computer-use-hub-p3-inproc-{}", std::process::id());
    let hub = MultiCursorHub::start(MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    })
    .expect("start headless hub");

    let mut client = MultiCursorClient::connect(&pipe, Duration::from_secs(2))
        .expect("connect to live headless hub");
    let reg = client
        .register("agent-alpha", "Custom Alpha Name", Some("#FF6B6B".to_string()))
        .expect("register custom agent");
    assert_eq!(reg.agent_name, "Custom Alpha Name");
    assert_eq!(reg.cursor_color, "#FF6B6B");

    // In-process update for already-registered agent must preserve custom name & color!
    let updated = hub
        .update_cursor_in_process(
            "agent-alpha",
            "fallback-ignored",
            Some("#00FF00"),
            320.0,
            240.0,
            AgentCursorState::Clicking,
            Some(0x1234),
        )
        .expect("in-process update on registered agent");
    assert_eq!(updated.agent_name, "Custom Alpha Name");
    assert_eq!(updated.cursor_color, "#FF6B6B");
    assert_eq!(updated.x, 320.0);
    assert_eq!(updated.y, 240.0);
    assert_eq!(updated.state, AgentCursorState::Clicking);
    assert_eq!(updated.target_hwnd, Some(0x1234));

    // In-process update for a brand-new agent auto-registers fallback profile.
    let auto_reg = hub
        .update_cursor_in_process(
            "agent-beta",
            "Auto Beta",
            Some("#12AB34"),
            64.0,
            128.0,
            AgentCursorState::Typing,
            Some(0x5678),
        )
        .expect("in-process auto-register");
    assert_eq!(auto_reg.agent_name, "Auto Beta");
    assert_eq!(auto_reg.cursor_color, "#12AB34");
    assert_eq!(hub.active_agents().len(), 2);

    // try_connect_fast against a running hub returns Ok(Some(client)).
    let mut fast_client = MultiCursorClient::try_connect_fast(&pipe, Duration::from_millis(200))
        .expect("try_connect_fast ok")
        .expect("running hub returns Some(client)");
    assert_eq!(fast_client.ping().expect("ping"), 2);

    hub.stop();
}

#[test]
fn uia_verifier_micro_backoff_catches_short_async_updates_rapidly() {
    let ready = Arc::new(AtomicBool::new(false));
    let ready_bg = Arc::clone(&ready);

    let verifier = UiaVerifier::new(AdaptivePollConfig::default());
    let before = StateObservation {
        value: Some("old".to_string()),
        ..StateObservation::default()
    };
    let expected = ExpectedOutcome::ValueEquals {
        expected: "new".to_string(),
    };
    let deadline = Deadline::after(2_000).expect("deadline");

    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(3));
        ready_bg.store(true, Ordering::Release);
    });

    let report = verifier.verify_with_observer(&expected, before, true, deadline, || {
        let val = if ready.load(Ordering::Acquire) {
            "new"
        } else {
            "old"
        };
        Some(StateObservation {
            value: Some(val.to_string()),
            ..StateObservation::default()
        })
    });
    writer.join().expect("join async writer");

    assert_eq!(report.verdict, VerificationVerdict::DeliveredVerified);
    assert!(report.probes >= 2, "must require async poll after probe #1");
    assert!(
        report.verify_ms < 25.0,
        "micro-backoff [1, 3, 8]ms should catch 3ms async transition well under 25ms, got {:.2}ms",
        report.verify_ms
    );
}

#[test]
fn runtime_tag_roundtrip_and_target_resolver_all_tiers_plus_stale_ref_headless() {
    ensure_hosted_library_mta_and_dpi().expect("MTA + Per-Monitor DPI v2");

    // 1. Runtime tag encoding/decoding & role matching invariants.
    let tag = encode_uia_runtime_tag(&[42, 198_204, -7], Some("Edit"));
    assert!(
        !tag.starts_with("token:"),
        "runtime tag must never start with 'token:': {tag}"
    );
    assert_eq!(tag, "uia-rid:42,198204,-7;ct=Edit");
    assert_eq!(
        decode_uia_runtime_tag(&tag),
        Some((vec![42, 198_204, -7], Some("Edit".to_string())))
    );
    assert_eq!(
        decode_uia_runtime_tag("uia-rid:42,99"),
        Some((vec![42, 99], None))
    );
    assert_eq!(decode_uia_runtime_tag("token:opaque"), None);
    assert!(role_matches_uia_control_type("textfield", "Edit"));
    assert!(role_matches_uia_control_type("button", "Button"));
    assert!(!role_matches_uia_control_type("button", "Edit"));

    // 2. Spawn headless fixture window (SW_SHOWNOACTIVATE).
    let fixture = HeadlessFixtureWindow::spawn(true, true);
    let root_hwnd = fixture.handles.root as u64;
    let deadline = Deadline::after(10_000).expect("deadline");

    // Fast HWND -> WindowInfo resolution without EnumWindows.
    let win_info =
        resolve_hwnd_window_fast(root_hwnd, deadline).expect("resolve_hwnd_window_fast");
    assert_eq!(win_info.id, format!("w-{root_hwnd}"));
    assert!(win_info.title.contains("Phase3 OptWindows Headless Fixture"));

    // Confirm walk_uia_subtree populates `retained_object` with `"uia-rid:..."`.
    let uia_root = root_from_hwnd(fixture.handles.root as isize, deadline).expect("root_from_hwnd");
    let walk = walk_uia_subtree(
        &uia_root,
        &ObservationRoot::Window(&win_info),
        SnapshotSurface::Window,
        WalkBudget::new(8, deadline),
        false,
    )
    .expect("walk_uia_subtree");
    let (a11y_tree, _, _) = walk
        .tree
        .into_accessibility_tree_partial()
        .expect("project tree");
    let edit_node = a11y_tree
        .children
        .iter()
        .find(|n| n.role == "textfield")
        .expect("textfield node in snapshot");
    let retained_tag = edit_node
        .identity
        .retained_object
        .as_deref()
        .expect("walker_source must attach retained_object runtime tag");
    let (decoded_edit_rid, decoded_edit_ct) =
        decode_uia_runtime_tag(retained_tag).expect("decode attached tag");
    assert_eq!(decoded_edit_ct.as_deref(), Some("Edit"));

    // Tier 1a: `hwnd_runtime_id` ([42, edit_hwnd]).
    let t1a = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            runtime_id: Some(decoded_edit_rid.clone()),
            expected_control_type: decoded_edit_ct.clone(),
            role: Some("textfield".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 1a hwnd_runtime_id");
    assert_eq!(t1a.resolved_tier, "hwnd_runtime_id");
    assert_eq!(t1a.live_snapshot.control_type, "Edit");

    // Tier 1b: `find_runtime_id` on a ListBox child item (4-part MSAA RuntimeId `[42, lb_hwnd, 4, 1]`).
    let listbox_node = a11y_tree
        .children
        .iter()
        .find(|n| n.role == "listbox" || n.role == "list")
        .expect("listbox node");
    let alpha_item = listbox_node
        .children
        .iter()
        .find(|c| c.identity.name.as_deref() == Some("Alpha Item"))
        .expect("Alpha Item child");
    let (alpha_rid, alpha_ct) = decode_uia_runtime_tag(
        alpha_item
            .identity
            .retained_object
            .as_deref()
            .expect("Alpha Item runtime tag"),
    )
    .expect("decode Alpha Item tag");
    assert!(
        alpha_rid.len() > 2,
        "ListItem RuntimeId should be multi-part (non-HWND), got {alpha_rid:?}"
    );
    let t1b = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            runtime_id: Some(alpha_rid),
            expected_control_type: alpha_ct,
            name: Some("Alpha Item".to_string()),
            role: Some("option".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 1b or safe fallback for ListItem");
    assert!(
        matches!(t1b.resolved_tier, "find_runtime_id" | "find_name"),
        "unexpected tier for ListItem: {}",
        t1b.resolved_tier
    );

    // Tier 2: `find_automation_id` ("3003" -> Fast Path checkbox) + AmbiguousTarget on "3099".
    let t2 = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            automation_id: Some(IDC_CHECK_OPT.to_string()),
            role: Some("checkbox".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 2 find_automation_id");
    assert_eq!(t2.resolved_tier, "find_automation_id");
    assert_eq!(t2.live_snapshot.name.as_deref(), Some("Fast Path"));

    let ambig_aid = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            automation_id: Some(IDC_SHARED_AID.to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect_err("duplicate AutomationId must report AmbiguousTarget");
    assert_eq!(ambig_aid.code, ErrorCode::AmbiguousTarget);

    // Tier 3a: `scope_path` ([0] -> first child control "Run Optimization").
    let t3a = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            scope_path: Some(vec![0]),
            name: Some("Run Optimization".to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 3a scope_path");
    assert_eq!(t3a.resolved_tier, "scope_path");
    assert_eq!(t3a.live_snapshot.name.as_deref(), Some("Run Optimization"));

    // Tier 3b: `find_name` unique match + bounds disambiguation on duplicate "Apply" buttons.
    let t3b_unique = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            name: Some("Run Optimization".to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 3b find_name");
    assert_eq!(t3b_unique.resolved_tier, "find_name");

    let ambig_name = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            name: Some("Apply".to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect_err("duplicate 'Apply' buttons without bounds must return AmbiguousTarget");
    assert_eq!(ambig_name.code, ErrorCode::AmbiguousTarget);

    let apply2_by_aid = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            automation_id: Some(IDC_DUP_APPLY_2.to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("resolve Apply #2 bounds");
    let t3b_disambig = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            name: Some("Apply".to_string()),
            role: Some("button".to_string()),
            expected_bounds: apply2_by_aid.live_snapshot.bounds,
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 3b disambiguated by expected_bounds");
    assert_eq!(t3b_disambig.resolved_tier, "find_name");
    assert_eq!(
        t3b_disambig.live_snapshot.automation_id.as_deref(),
        Some("3006")
    );

    // Tier 4: `bounded_walk_fallback` on unnamed ScrollBar control (only role provided).
    let sb_node = a11y_tree
        .children
        .iter()
        .find(|n| n.role == "scrollbar")
        .expect("unnamed scrollbar node");
    let t4 = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            role: Some("scrollbar".to_string()),
            expected_bounds: sb_node.presentation.bounds,
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect("Tier 4 bounded_walk_fallback");
    assert_eq!(t4.resolved_tier, "bounded_walk_fallback");

    // Execute via `HybridExecutor::execute_with_snapshot` (headless Layer 1 semantic + live Verify).
    let mut executor = HybridExecutor::headless();
    executor.register_fingerprint(ElementFingerprint {
        ref_id: "edit_ref".to_string(),
        hwnd: t1a.live_snapshot.hwnd,
        runtime_id: t1a.live_snapshot.runtime_id.clone(),
        control_type: t1a.live_snapshot.control_type.clone(),
        automation_id: t1a.live_snapshot.automation_id.clone(),
        name: t1a.live_snapshot.name.clone(),
        bounds: t1a.live_snapshot.bounds,
    });
    let set_res = executor
        .execute_with_snapshot(
            "edit_ref",
            &t1a.element,
            t1a.live_snapshot.clone(),
            &ControlAction::SetValue {
                value: "phase3-fast-verified".to_string(),
            },
            None,
            Some(root_hwnd),
            deadline,
        )
        .expect("execute_with_snapshot SetValue");
    assert_eq!(set_res.layer, ExecutionLayer::SemanticBackground);
    assert_eq!(set_res.verdict, VerificationVerdict::DeliveredVerified);
    assert_eq!(
        set_res
            .verification
            .after
            .as_ref()
            .and_then(|s| s.value.as_deref()),
        Some("phase3-fast-verified")
    );

    // StaleRef #1: ControlType mutated (stored expected_control_type="Button" on live Edit RuntimeId,
    // AND morphing primary Button -> Edit at the same AutomationId "3001").
    let wrong_ct_err = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            runtime_id: Some(decoded_edit_rid),
            expected_control_type: Some("Button".to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect_err("mismatched ControlType on RuntimeId must return StaleRef");
    assert_eq!(wrong_ct_err.code, ErrorCode::StaleRef);

    let saved_btn_rid = t3a.live_snapshot.runtime_id.clone();
    let _morphed_hwnd = fixture.morph_primary_btn_to_edit();
    let morphed_err = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            runtime_id: saved_btn_rid,
            expected_control_type: Some("Button".to_string()),
            automation_id: Some(IDC_PRIMARY_BTN.to_string()),
            role: Some("button".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect_err("morphed Button->Edit at same AutomationId must return StaleRef");
    assert_eq!(morphed_err.code, ErrorCode::StaleRef);

    // StaleRef #2: Destroying a live child control ("Fast Path" checkbox).
    let saved_chk_rid = t2.live_snapshot.runtime_id.clone();
    fixture.destroy_child(fixture.handles.check_opt);
    let closed_ctrl_err = resolve_target_element(
        &TargetQuery {
            hwnd: root_hwnd,
            runtime_id: saved_chk_rid,
            expected_control_type: Some("CheckBox".to_string()),
            automation_id: Some(IDC_CHECK_OPT.to_string()),
            name: Some("Fast Path".to_string()),
            role: Some("checkbox".to_string()),
            ..TargetQuery::default()
        },
        deadline,
    )
    .expect_err("destroyed child control must return StaleRef");
    assert_eq!(closed_ctrl_err.code, ErrorCode::StaleRef);
}
