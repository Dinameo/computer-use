//! Live Windows Win32 integration test for Step 2 Hybrid Control:
//! - Layer 1 Semantic/Background execution (`Invoke`, `SetValue`, `Toggle`) with
//!   zero cursor/foreground hijack (`SW_SHOWNOACTIVATE` + `PhysicalFallbackPolicy::Deny`)
//! - Observe → Act → Verify adaptive readback (`DeliveredVerified`, `PostActionMismatch`)
//! - Stale-Ref multi-factor fingerprint rejection (`StaleRef`, `BoundsShifted`, `AmbiguousTarget`)
//! - Headless `PhysicalFallbackPolicy::Deny` guard blocking `SendInput` fallback
//!   (`RightClick`, `Hover`, `Drag`, and missing-pattern controls)
//! - Real `validate_ms` / `act_ms` / `verify_ms` / `total_ms` telemetry output

#![cfg(target_os = "windows")]

use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use agent_desktop_core::{
    AdaptivePollConfig, ControlAction, Deadline, ElementFingerprint, ErrorCode, ExecutionLayer,
    ExpectedOutcome, Point, SemanticPattern, VerificationVerdict,
};
use agent_desktop_windows::control::{
    HybridExecutor, HybridExecutorConfig, capture_fingerprint, observe_state,
};
use agent_desktop_windows::ensure_owned_process_mta_and_dpi;
use agent_desktop_windows::tree::automation::automation_client;
use agent_desktop_windows::tree::element::UIAElement;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, MoveWindow,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};

const IDC_SAVE_BTN: usize = 1001;
const IDC_MOVE_BTN: usize = 1002;
const IDC_CHECK_BOX: usize = 1003;
const IDC_EDIT_BOX: usize = 1004;
const IDC_STATIC_LBL: usize = 1005;
const IDC_DUP_BTN_1: usize = 1006;
const IDC_DUP_BTN_2: usize = 1007;

// BS_AUTOCHECKBOX = 0x0003
const BS_AUTOCHECKBOX: u32 = 0x0003;

static SAVE_CLICK_COUNT: AtomicUsize = AtomicUsize::new(0);
static MOVE_CLICK_COUNT: AtomicUsize = AtomicUsize::new(0);
static STATUS_HWND: AtomicUsize = AtomicUsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let control_id = wparam & 0xFFFF;
            if control_id == IDC_SAVE_BTN {
                let count = SAVE_CLICK_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                let status_ptr = STATUS_HWND.load(Ordering::SeqCst) as HWND;
                if !status_ptr.is_null() {
                    let txt = wide(&format!("Clicked:{count}"));
                    unsafe {
                        SetWindowTextW(status_ptr, txt.as_ptr());
                    }
                }
            } else if control_id == IDC_MOVE_BTN {
                MOVE_CLICK_COUNT.fetch_add(1, Ordering::SeqCst);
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

struct LiveHandles {
    root: usize,
    save_btn: usize,
    move_btn: usize,
    checkbox: usize,
    edit: usize,
    status_label: usize,
    dup_btn_1: usize,
    dup_btn_2: usize,
}

struct LiveTestWindow {
    handles: LiveHandles,
    gui_thread: Option<JoinHandle<()>>,
}

impl LiveTestWindow {
    fn spawn() -> Self {
        SAVE_CLICK_COUNT.store(0, Ordering::SeqCst);
        MOVE_CLICK_COUNT.store(0, Ordering::SeqCst);
        STATUS_HWND.store(0, Ordering::SeqCst);

        let (tx, rx) = mpsc::channel::<LiveHandles>();
        let gui_thread = thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide("ComputerUseStep2HybridWindow");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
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

            let title = wide("ComputerUse Step 2 Hybrid Control Live Test");
            let root = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                680,
                420,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!root.is_null(), "CreateWindowExW failed for root");

            let btn_cls = wide("BUTTON");
            let save_text = wide("Save");
            let save_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                save_text.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                16,
                100,
                32,
                root,
                IDC_SAVE_BTN as _,
                hinstance,
                ptr::null(),
            );
            assert!(!save_btn.is_null(), "CreateWindowExW failed for save_btn");

            let move_text = wide("Movable");
            let move_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                move_text.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                130,
                16,
                100,
                32,
                root,
                IDC_MOVE_BTN as _,
                hinstance,
                ptr::null(),
            );
            assert!(!move_btn.is_null(), "CreateWindowExW failed for move_btn");

            let check_text = wide("Enable Hybrid");
            let checkbox = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                check_text.as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                250,
                16,
                140,
                32,
                root,
                IDC_CHECK_BOX as _,
                hinstance,
                ptr::null(),
            );
            assert!(!checkbox.is_null(), "CreateWindowExW failed for checkbox");

            let dup_text = wide("Duplicate");
            let dup_btn_1 = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                dup_text.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                410,
                16,
                90,
                32,
                root,
                IDC_DUP_BTN_1 as _,
                hinstance,
                ptr::null(),
            );
            let dup_btn_2 = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                dup_text.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                510,
                16,
                90,
                32,
                root,
                IDC_DUP_BTN_2 as _,
                hinstance,
                ptr::null(),
            );
            assert!(!dup_btn_1.is_null() && !dup_btn_2.is_null());

            let edit_cls = wide("EDIT");
            let edit_init = wide("initial-text");
            let edit = CreateWindowExW(
                0,
                edit_cls.as_ptr(),
                edit_init.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                70,
                580,
                40,
                root,
                IDC_EDIT_BOX as _,
                hinstance,
                ptr::null(),
            );
            assert!(!edit.is_null(), "CreateWindowExW failed for edit");

            let static_cls = wide("STATIC");
            let static_init = wide("Idle");
            let status_label = CreateWindowExW(
                0,
                static_cls.as_ptr(),
                static_init.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                130,
                300,
                30,
                root,
                IDC_STATIC_LBL as _,
                hinstance,
                ptr::null(),
            );
            assert!(!status_label.is_null(), "CreateWindowExW failed for static");
            STATUS_HWND.store(status_label as usize, Ordering::SeqCst);

            ShowWindow(root, SW_SHOWNOACTIVATE);

            let _ = tx.send(LiveHandles {
                root: root as usize,
                save_btn: save_btn as usize,
                move_btn: move_btn as usize,
                checkbox: checkbox as usize,
                edit: edit as usize,
                status_label: status_label as usize,
                dup_btn_1: dup_btn_1 as usize,
                dup_btn_2: dup_btn_2 as usize,
            });

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        let handles = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("GUI thread did not initialize test window");
        Self {
            handles,
            gui_thread: Some(gui_thread),
        }
    }

    fn uia_element(&self, automation: &uiautomation::UIAutomation, hwnd: usize) -> UIAElement {
        let raw = automation
            .element_from_handle((hwnd as isize).into())
            .expect("element_from_handle");
        UIAElement::from(raw)
    }
}

impl Drop for LiveTestWindow {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.handles.root as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(handle) = self.gui_thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn live_win32_hybrid_control_router_stale_ref_verify_and_policy_guard() {
    ensure_owned_process_mta_and_dpi().expect("bootstrap MTA + Per-Monitor DPI v2");
    let win = LiveTestWindow::spawn();
    let automation = automation_client().expect("CUIAutomation8 client with AutoSetFocus=false");
    let root_hwnd = Some(win.handles.root as u64);

    let save_el = win.uia_element(&automation, win.handles.save_btn);
    let move_el = win.uia_element(&automation, win.handles.move_btn);
    let check_el = win.uia_element(&automation, win.handles.checkbox);
    let edit_el = win.uia_element(&automation, win.handles.edit);
    let label_el = win.uia_element(&automation, win.handles.status_label);
    let dup1_el = win.uia_element(&automation, win.handles.dup_btn_1);
    let dup2_el = win.uia_element(&automation, win.handles.dup_btn_2);

    // Headless background-safe default executor (PhysicalFallbackPolicy::Deny).
    let mut executor = HybridExecutor::new(HybridExecutorConfig {
        poll_config: AdaptivePollConfig {
            initial_interval_ms: 4,
            max_interval_ms: 32,
            timeout_ms: 400,
            ..AdaptivePollConfig::default()
        },
        ..HybridExecutorConfig::default()
    });

    let deadline = Deadline::after(10_000).expect("deadline");
    let save_fp = executor.register_element("save_btn", &save_el, root_hwnd, deadline);
    let _move_fp = executor.register_element("move_btn", &move_el, root_hwnd, deadline);
    let _check_fp = executor.register_element("check_box", &check_el, root_hwnd, deadline);
    let _edit_fp = executor.register_element("edit_box", &edit_el, root_hwnd, deadline);
    let _label_fp = executor.register_element("status_lbl", &label_el, root_hwnd, deadline);

    assert!(save_fp.hwnd.is_some());
    assert!(save_fp.runtime_id.is_some());
    assert_eq!(save_fp.name.as_deref(), Some("Save"));

    // 1. Layer 1 Semantic Invoke on Button + Verify status label update via observer
    let invoke_res = executor
        .execute_with_observer(
            "save_btn",
            &save_el,
            &ControlAction::Invoke,
            Some(ExpectedOutcome::AnyStateChanged),
            root_hwnd,
            deadline,
            || Some(observe_state(&label_el)),
        )
        .expect("semantic Invoke on live Win32 button must succeed");
    assert_eq!(invoke_res.layer, ExecutionLayer::SemanticBackground);
    assert_eq!(invoke_res.pattern, Some(SemanticPattern::Invoke));
    assert_eq!(invoke_res.verdict, VerificationVerdict::DeliveredVerified);
    assert_eq!(SAVE_CLICK_COUNT.load(Ordering::SeqCst), 1);

    // 2. Layer 1 Semantic SetValue on Edit + Verify readback
    let target_text = "step2-hybrid-semantic-value";
    let set_val_res = executor
        .execute(
            "edit_box",
            &edit_el,
            &ControlAction::SetValue {
                value: target_text.to_string(),
            },
            None,
            root_hwnd,
            deadline,
        )
        .expect("semantic SetValue on live Win32 edit must succeed");
    assert_eq!(set_val_res.layer, ExecutionLayer::SemanticBackground);
    assert_eq!(set_val_res.pattern, Some(SemanticPattern::Value));
    assert_eq!(set_val_res.verdict, VerificationVerdict::DeliveredVerified);
    assert_eq!(
        set_val_res
            .verification
            .after
            .as_ref()
            .and_then(|s| s.value.as_deref()),
        Some(target_text)
    );

    // 3. Layer 1 Semantic Toggle on CheckBox + Verify readback
    let toggle_on_res = executor
        .execute(
            "check_box",
            &check_el,
            &ControlAction::Toggle { target: Some(true) },
            None,
            root_hwnd,
            deadline,
        )
        .expect("semantic Toggle(true) on live Win32 checkbox must succeed");
    assert_eq!(toggle_on_res.layer, ExecutionLayer::SemanticBackground);
    assert_eq!(toggle_on_res.pattern, Some(SemanticPattern::Toggle));
    assert_eq!(toggle_on_res.verdict, VerificationVerdict::DeliveredVerified);
    assert_eq!(
        toggle_on_res
            .verification
            .after
            .as_ref()
            .and_then(|s| s.toggle_state),
        Some(true)
    );

    // 4. Observe -> Act -> Verify PostActionMismatch detection
    let mismatch_executor = HybridExecutor::new(HybridExecutorConfig {
        poll_config: AdaptivePollConfig {
            initial_interval_ms: 4,
            max_interval_ms: 16,
            timeout_ms: 40,
            ..AdaptivePollConfig::default()
        },
        ..HybridExecutorConfig::default()
    });
    let mut mismatch_exec = mismatch_executor;
    mismatch_exec.register_element("edit_mismatch", &edit_el, root_hwnd, deadline);
    let mismatch_res = mismatch_exec
        .execute(
            "edit_mismatch",
            &edit_el,
            &ControlAction::SetValue {
                value: "actual-written-text".to_string(),
            },
            Some(ExpectedOutcome::ValueEquals {
                expected: "different-expected-text".to_string(),
            }),
            root_hwnd,
            deadline,
        )
        .expect("execution itself succeeds while verdict reports PostActionMismatch");
    assert_eq!(mismatch_res.verdict, VerificationVerdict::PostActionMismatch);

    // 5. Headless PhysicalFallbackPolicy::Deny guard blocks SendInput fallback
    for phys_action in [
        ControlAction::RightClick,
        ControlAction::Hover,
        ControlAction::Drag {
            to: Point { x: 300.0, y: 200.0 },
            duration_ms: Some(100),
        },
    ] {
        let err = executor
            .execute("save_btn", &save_el, &phys_action, None, root_hwnd, deadline)
            .expect_err("headless policy must deny physical action");
        assert_eq!(err.code, ErrorCode::PolicyDenied);
    }

    // Static label lacks InvokePattern -> headless policy must block Layer 2 fallback
    // Re-register after Step 1 intentionally updated its text from "Idle" to "Clicked:1".
    let _label_fp = executor.register_element("status_lbl", &label_el, root_hwnd, deadline);
    let label_err = executor
        .execute(
            "status_lbl",
            &label_el,
            &ControlAction::Invoke,
            None,
            root_hwnd,
            deadline,
        )
        .expect_err("static control without InvokePattern must be denied in headless mode");
    assert_eq!(label_err.code, ErrorCode::PolicyDenied);

    // 6. Stale-Ref Rejection: BoundsShifted after moving control by +150px
    unsafe {
        MoveWindow(win.handles.move_btn as HWND, 280, 160, 100, 32, 1);
    }
    let shifted_err = executor
        .execute(
            "move_btn",
            &move_el,
            &ControlAction::Invoke,
            None,
            root_hwnd,
            deadline,
        )
        .expect_err("moved control must reject with BoundsShifted");
    assert_eq!(shifted_err.code, ErrorCode::StaleRef);
    assert_eq!(
        shifted_err
            .details
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(|v| v.as_str()),
        Some("bounds_shifted")
    );
    assert_eq!(
        MOVE_CLICK_COUNT.load(Ordering::SeqCst),
        0,
        "stale/shifted button must NEVER be invoked"
    );

    // 7. Stale-Ref Rejection: Name drift ("Save" -> "Delete")
    let renamed = wide("Delete");
    unsafe {
        SetWindowTextW(win.handles.save_btn as HWND, renamed.as_ptr());
    }
    let stale_err = executor
        .execute(
            "save_btn",
            &save_el,
            &ControlAction::Invoke,
            None,
            root_hwnd,
            deadline,
        )
        .expect_err("renamed control must reject with StaleRef");
    assert_eq!(stale_err.code, ErrorCode::StaleRef);
    assert_eq!(
        SAVE_CLICK_COUNT.load(Ordering::SeqCst),
        1,
        "renamed button must NOT receive a second click"
    );

    // 8. AmbiguousTarget Rejection: Two identical live buttons without runtime_id/automation_id
    let dup_fp = capture_fingerprint("dup_btn", &dup1_el, root_hwnd, deadline);
    executor.register_fingerprint(ElementFingerprint {
        ref_id: "dup_btn".to_string(),
        hwnd: None,
        runtime_id: None,
        control_type: dup_fp.control_type,
        automation_id: None,
        name: Some("Duplicate".to_string()),
        bounds: None,
    });
    let ambig_err = executor
        .execute_from_candidates(
            "dup_btn",
            &[dup1_el, dup2_el],
            &ControlAction::Invoke,
            None,
            None,
            deadline,
        )
        .expect_err("duplicate matching buttons must reject as AmbiguousTarget");
    assert_eq!(ambig_err.code, ErrorCode::AmbiguousTarget);

    println!(
        "[LIVE STEP2 HYBRID CONTROL] invoke: validate={:.2}ms act={:.2}ms verify={:.2}ms total={:.2}ms (probes={}, verdict={:?}) | set_value: validate={:.2}ms act={:.2}ms verify={:.2}ms total={:.2}ms (probes={}, verdict={:?}) | toggle: validate={:.2}ms act={:.2}ms verify={:.2}ms total={:.2}ms (probes={}, verdict={:?})",
        invoke_res.metrics.validate_ms,
        invoke_res.metrics.act_ms,
        invoke_res.metrics.verify_ms,
        invoke_res.metrics.total_ms,
        invoke_res.verification.probes,
        invoke_res.verdict,
        set_val_res.metrics.validate_ms,
        set_val_res.metrics.act_ms,
        set_val_res.metrics.verify_ms,
        set_val_res.metrics.total_ms,
        set_val_res.verification.probes,
        set_val_res.verdict,
        toggle_on_res.metrics.validate_ms,
        toggle_on_res.metrics.act_ms,
        toggle_on_res.metrics.verify_ms,
        toggle_on_res.metrics.total_ms,
        toggle_on_res.verification.probes,
        toggle_on_res.verdict,
    );
}
