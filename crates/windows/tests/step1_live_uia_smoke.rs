//! Live Windows UIA smoke test & benchmark for Step 1 extensions:
//! - Real Win32 HWND + child controls walked via `walk_uia_subtree` (`CacheRequest` + pruning)
//! - Two-layer `regions` vs `controls` extraction (`extract_structured_snapshot`)
//! - `IncrementalDiffEngine` delta mode + JSON payload reduction measurement
//! - `thin_tree` diagnostic (`agent_desktop_windows::tree::chromium::diagnose_thin_tree`)

#![cfg(target_os = "windows")]

use std::ptr;
use std::time::Instant;

use agent_desktop_core::{
    Deadline, IncrementalDiffEngine, ObservationRequest, ObservationRoot, ProcessId,
    SnapshotSurface, SnapshotUpdate, TreeOptions, WindowInfo, WindowState,
    extract_structured_snapshot, payload_reduction_ratio,
};
use agent_desktop_windows::tree::chromium::diagnose_thin_tree;
use agent_desktop_windows::tree::element::UIAElement;
use agent_desktop_windows::tree::walk::walker::WalkBudget;
use agent_desktop_windows::tree::walk::walker_source::walk_uia_subtree;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SW_SHOWNOACTIVATE,
    SetWindowTextW, ShowWindow, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct TestWindow {
    hwnd: HWND,
    edit_hwnd: HWND,
}

impl TestWindow {
    fn create() -> Self {
        unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide("ComputerUseStep1SmokeWindow");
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

            let title = wide("ComputerUse Step 1 Live UIA Smoke");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                640,
                400,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!hwnd.is_null(), "CreateWindowExW failed for root window");

            let btn_cls = wide("BUTTON");
            for (idx, label) in ["Save", "Build", "Test", "Run", "Format", "Inspect"]
                .iter()
                .enumerate()
            {
                let text = wide(label);
                let child = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    text.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    10 + (idx as i32 * 95),
                    10,
                    85,
                    30,
                    hwnd,
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                assert!(!child.is_null(), "CreateWindowExW failed for button {label}");
            }

            let edit_cls = wide("EDIT");
            let initial_text = wide("fn main() {}");
            let edit_hwnd = CreateWindowExW(
                0,
                edit_cls.as_ptr(),
                initial_text.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                10,
                60,
                580,
                260,
                hwnd,
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!edit_hwnd.is_null(), "CreateWindowExW failed for edit");

            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Self { hwnd, edit_hwnd }
        }
    }

    fn set_edit_text(&self, text: &str) {
        let w = wide(text);
        unsafe {
            SetWindowTextW(self.edit_hwnd, w.as_ptr());
        }
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[test]
fn live_windows_uia_extraction_structured_diff_and_thin_tree() {
    let win = TestWindow::create();
    let hwnd_usize = win.hwnd as usize;
    let window_info = WindowInfo {
        id: format!("hwnd:{hwnd_usize}"),
        title: "ComputerUse Step 1 Live UIA Smoke".into(),
        app: "step1_smoke".into(),
        pid: ProcessId::new(std::process::id()),
        process_instance: None,
        bounds: None,
        state: WindowState::default(),
    };
    let root_source = ObservationRoot::Window(&window_info);

    let automation = uiautomation::UIAutomation::new().expect("UIAutomation::new");
    let raw_el = automation
        .element_from_handle((win.hwnd as isize).into())
        .expect("element_from_handle");
    let uia_root = UIAElement::from(raw_el);

    let mut timings_ms = Vec::new();
    let mut snapshots = Vec::new();

    for run in 1..=5 {
        let started = Instant::now();
        let deadline = Deadline::after(5_000).expect("deadline");
        let budget = WalkBudget::new(12, deadline);
        let outcome = walk_uia_subtree(&uia_root, &root_source, SnapshotSurface::Window, budget, false)
            .expect("walk_uia_subtree");
        let walk_stats = outcome.stats.clone();
        let (tree, complete, _nodes_observed) = outcome
            .tree
            .into_accessibility_tree_partial()
            .expect("project partial tree");
        let structured = extract_structured_snapshot(
            &window_info.id,
            &window_info.app,
            Some(format!("live{run}")),
            &tree,
            12,
            false,
            complete,
        );
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        timings_ms.push(elapsed_ms);

        let req = ObservationRequest::snapshot(
            &TreeOptions {
                max_depth: 12,
                ..TreeOptions::default()
            },
            Deadline::after(5_000).expect("deadline"),
        );
        let diag = diagnose_thin_tree(
            &walk_stats,
            &req,
            false,
            structured.controls.len(),
            complete,
        );
        assert!(!diag.thin_tree, "live Win32 window with controls must not be thin_tree");
        assert!(!structured.regions.is_empty());
        assert!(
            structured.controls.len() >= 6,
            "expected >= 6 controls, got {}",
            structured.controls.len()
        );
        snapshots.push(structured);
    }

    // Verify IncrementalDiffEngine on unchanged consecutive live snapshots.
    let mut engine = IncrementalDiffEngine::new();
    let first = engine.diff_and_commit(snapshots[0].clone());
    assert!(matches!(first, SnapshotUpdate::Full { .. }));

    let second = engine.diff_and_commit(snapshots[1].clone());
    assert!(
        matches!(second, SnapshotUpdate::Delta { .. }),
        "unchanged consecutive live snapshot must produce Delta"
    );
    let unchanged_reduction =
        payload_reduction_ratio(&snapshots[1], &second).expect("json serialize");
    assert!(
        unchanged_reduction > 0.70,
        "expected >70% payload reduction on unchanged live window, got {:.1}%",
        unchanged_reduction * 100.0
    );

    // Mutate edit control text and verify a fresh live walk succeeds.
    win.set_edit_text("fn main() { println!(\"updated\"); }");
    let deadline = Deadline::after(5_000).expect("deadline");
    let outcome_mut = walk_uia_subtree(
        &uia_root,
        &root_source,
        SnapshotSurface::Window,
        WalkBudget::new(12, deadline),
        false,
    )
    .expect("walk_uia_subtree after mutation");
    let (tree_mut, complete_mut, _) = outcome_mut
        .tree
        .into_accessibility_tree_partial()
        .expect("project mutated tree");
    let snap_mut = extract_structured_snapshot(
        &window_info.id,
        &window_info.app,
        Some("live_mut".into()),
        &tree_mut,
        12,
        false,
        complete_mut,
    );
    assert!(snap_mut.controls.len() >= 6);

    timings_ms.sort_by(|a, b| a.total_cmp(b));
    let full_bytes = serde_json::to_vec(&snapshots[1]).expect("json").len();
    let delta_bytes = serde_json::to_vec(&second).expect("json").len();
    println!(
        "[LIVE RUST UIA BENCHMARK] regions={} controls={} | extract_ms(5 runs): min={:.2}ms median={:.2}ms max={:.2}ms | unchanged delta: {}B -> {}B ({:.1}% reduction)",
        snapshots[0].regions.len(),
        snapshots[0].controls.len(),
        timings_ms[0],
        timings_ms[2],
        timings_ms[4],
        full_bytes,
        delta_bytes,
        unchanged_reduction * 100.0
    );
}
