//! What the `cu` command group must do end to end: list a live Win32 window,
//! project it into the structured snapshot, diff two consecutive captures, and
//! act on a persisted `@ref` through the hybrid executor.
//!
//! The fixture window is created and pumped on its own thread, because the
//! child process observes it while this thread is blocked in `output()`: a
//! window whose owner never services its queue is exactly the "unresponsive
//! window" the observation path refuses.

#![cfg(target_os = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowTextW, MSG,
    PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage,
    WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const FIXTURE_TITLE: &str = "Agent Desktop cu wiring fixture";
const EDITED_TEXT: &str = "wired through cu act";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// A real top-level window with standard child controls, pumped for as long as
/// the fixture lives.
struct Fixture {
    hwnd: usize,
    edit_hwnd: usize,
    stop: Arc<AtomicBool>,
    pump: Option<JoinHandle<()>>,
}

impl Fixture {
    fn start() -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_pump = Arc::clone(&stop);
        let pump = thread::spawn(move || {
            // SAFETY: every call below is a documented user32 call made on the
            // thread that owns the window; handles are live until drop.
            let (hwnd, edit_hwnd) = unsafe {
                let class_name = wide("AgentDesktopCuWiringFixture");
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: std::ptr::null_mut(),
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                };
                RegisterClassW(&wc);

                let title = wide(FIXTURE_TITLE);
                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    120,
                    120,
                    460,
                    260,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                assert!(!hwnd.is_null(), "CreateWindowExW failed for the fixture window");

                let button_class = wide("BUTTON");
                for (index, label) in ["Save", "Build", "Run"].iter().enumerate() {
                    let text = wide(label);
                    let button = CreateWindowExW(
                        0,
                        button_class.as_ptr(),
                        text.as_ptr(),
                        WS_CHILD | WS_VISIBLE,
                        10 + (index as i32 * 96),
                        10,
                        88,
                        30,
                        hwnd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    );
                    assert!(!button.is_null(), "CreateWindowExW failed for button {label}");
                }

                let edit_class = wide("EDIT");
                let initial = wide("initial text");
                let edit_hwnd = CreateWindowExW(
                    0,
                    edit_class.as_ptr(),
                    initial.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    10,
                    60,
                    420,
                    140,
                    hwnd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                assert!(!edit_hwnd.is_null(), "CreateWindowExW failed for the edit control");

                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                (hwnd, edit_hwnd)
            };

            let _ = ready_tx.send((hwnd as usize, edit_hwnd as usize));

            while !stop_pump.load(Ordering::SeqCst) {
                // SAFETY: the message struct is zeroed and only read by
                // PeekMessage/TranslateMessage/DispatchMessage on this thread.
                unsafe {
                    let mut message: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }

            // SAFETY: the window is live and owned by this thread.
            unsafe {
                DestroyWindow(hwnd);
            }
        });

        let (hwnd, edit_hwnd) = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fixture window must come up");
        Self {
            hwnd,
            edit_hwnd,
            stop,
            pump: Some(pump),
        }
    }

    fn edit_text(&self) -> String {
        let mut buffer = [0u16; 256];
        // SAFETY: the buffer is owned and sized for the read; the handle is
        // live for the fixture's lifetime.
        let written = unsafe {
            GetWindowTextW(
                self.edit_hwnd as HWND,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        };
        String::from_utf16_lossy(&buffer[..written.max(0) as usize])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}

/// An isolated `AGENT_DESKTOP_HOME` so the refs this test persists cannot be
/// read by, or leak into, anything else on the machine.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn create(label: &str) -> Self {
        #[cfg(windows)]
        let parent = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .expect("Windows test profile is available");
        #[cfg(not(windows))]
        let parent = std::env::temp_dir();
        let root = parent.join(format!(
            "agent-desktop-cu-wiring-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the scratch state root must be creatable");
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-desktop"))
            .args(args)
            .env("AGENT_DESKTOP_HOME", &self.root)
            .output()
            .expect("the binary starts");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "`{}` did not answer one JSON envelope ({error}): {}\nstderr: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn controls(snapshot: &Value) -> &[Value] {
    snapshot["data"]["controls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("snapshot must carry controls: {snapshot}"))
}

fn find_control<'a>(snapshot: &'a Value, role: &str, name: Option<&str>) -> &'a Value {
    controls(snapshot)
        .iter()
        .find(|control| {
            control["role"].as_str() == Some(role)
                && match name {
                    Some(name) => control["name"].as_str() == Some(name),
                    None => true,
                }
        })
        .unwrap_or_else(|| panic!("no {role} named {name:?} in {}", snapshot["data"]["controls"]))
}

fn ref_id(control: &Value) -> &str {
    control["ref_id"]
        .as_str()
        .unwrap_or_else(|| panic!("control must carry a qualified ref: {control}"))
}

#[test]
fn cu_windows_snapshot_diff_and_act_against_a_live_window() {
    let fixture = Fixture::start();
    let scratch = Scratch::create("live");
    let hwnd = fixture.hwnd.to_string();
    let window_arg = hwnd.as_str();

    // 1. `cu windows` reports the live window with its hwnd, pid, and bounds.
    let listed = scratch.run(&["cu", "windows"]);
    assert_eq!(listed["ok"], true, "cu windows must succeed: {listed}");
    let windows = listed["data"]["windows"]
        .as_array()
        .unwrap_or_else(|| panic!("cu windows must carry a window list: {listed}"));
    let listed_window = windows
        .iter()
        .find(|window| window["hwnd"].as_u64() == Some(fixture.hwnd as u64))
        .unwrap_or_else(|| {
            panic!(
                "the fixture window {} must be listed; got {windows:?}",
                fixture.hwnd
            )
        });
    assert_eq!(listed_window["title"].as_str(), Some(FIXTURE_TITLE));
    assert_eq!(
        listed_window["pid"].as_u64(),
        Some(u64::from(std::process::id())),
        "the listed pid must be this test process"
    );
    assert!(
        listed_window["bounds"].is_object() || listed_window["bounds"].is_null(),
        "bounds must be an object or null: {listed_window}"
    );

    // 2. `cu snapshot` projects the window into regions and controls and
    //    persists qualified refs.
    let started = Instant::now();
    let full = scratch.run(&["cu", "snapshot", "--window", window_arg]);
    assert_eq!(full["ok"], true, "cu snapshot must succeed: {full}");
    assert_eq!(full["data"]["mode"], "full");
    assert!(
        full["data"]["snapshot_id"].is_string(),
        "the snapshot must report its id: {full}"
    );
    assert!(
        full["data"]["ref_count"].as_u64().unwrap_or(0) > 0,
        "the snapshot must persist refs: {full}"
    );
    assert!(
        !full["data"]["regions"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "a live Win32 window must project at least one region: {full}"
    );
    assert!(
        full["data"]["payload_bytes"].as_u64().unwrap_or(0) > 0,
        "the snapshot must measure its payload: {full}"
    );
    assert!(
        full["data"]["extract_ms"].as_f64().unwrap_or(-1.0) >= 0.0,
        "the snapshot must report extract_ms: {full}"
    );
    let full_bytes = full["data"]["payload_bytes"].as_u64().unwrap_or(u64::MAX);

    let save_ref = ref_id(find_control(&full, "button", Some("Save"))).to_owned();
    let edit_ref = ref_id(find_control(&full, "textfield", None)).to_owned();
    assert!(
        save_ref.starts_with('@') && save_ref.contains(":e"),
        "refs must be snapshot-qualified: {save_ref}"
    );

    // 3. `cu snapshot --diff` diffs consecutive captures: the first capture of
    //    an empty cache is full, the second is a delta against it.
    let primed = scratch.run(&["cu", "snapshot", "--window", window_arg, "--diff"]);
    assert_eq!(primed["ok"], true, "cu snapshot --diff must succeed: {primed}");
    assert_eq!(primed["data"]["mode"], "diff");
    assert_eq!(
        primed["data"]["update"]["mode"],
        "full",
        "an empty diff cache must answer with a full snapshot: {primed}"
    );

    let delta = scratch.run(&["cu", "snapshot", "--window", window_arg, "--diff"]);
    assert_eq!(delta["ok"], true, "the second cu snapshot --diff must succeed: {delta}");
    assert_eq!(
        delta["data"]["update"]["mode"], "delta",
        "an unchanged window must answer with a delta: {delta}"
    );
    let delta_bytes = delta["data"]["payload_bytes"].as_u64().unwrap_or(u64::MAX);
    assert!(
        delta_bytes < full_bytes,
        "a delta ({delta_bytes}B) must be smaller than the full payload ({full_bytes}B)"
    );
    assert!(
        delta["data"]["update"]["stats"].is_object(),
        "a delta must carry its stats: {delta}"
    );

    // 4. `cu act` executes the persisted ref through the hybrid executor.
    let invoke = scratch.run(&[
        "cu", "act", "--window", window_arg, "--ref", &save_ref, "--action", "invoke",
    ]);
    assert_eq!(invoke["ok"], true, "cu act invoke must succeed: {invoke}");
    assert_eq!(invoke["data"]["engine"], "hybrid_executor");
    assert_eq!(invoke["data"]["ref_id"].as_str(), Some(save_ref.as_str()));
    assert!(invoke["data"]["layer"].is_string(), "the result must name its layer: {invoke}");
    assert!(
        invoke["data"]["verdict"].is_string(),
        "the result must carry a verification verdict: {invoke}"
    );
    for field in ["validate_ms", "act_ms", "verify_ms", "total_ms"] {
        assert!(
            invoke["data"][field].as_f64().unwrap_or(-1.0) >= 0.0,
            "cu act invoke must report non-negative {field}: {invoke}"
        );
    }

    // 5. `cu act --action set-value` writes through the semantic path and the
    //    window really holds the new text.
    let set_value = scratch.run(&[
        "cu", "act", "--window", window_arg, "--ref", &edit_ref, "--action", "set-value",
        "--value", EDITED_TEXT,
    ]);
    assert_eq!(set_value["ok"], true, "cu act set-value must succeed: {set_value}");
    for field in ["validate_ms", "act_ms", "verify_ms", "total_ms"] {
        assert!(
            set_value["data"][field].as_f64().unwrap_or(-1.0) >= 0.0,
            "cu act set-value must report non-negative {field}: {set_value}"
        );
    }
    let text = fixture.edit_text();
    assert_eq!(
        text, EDITED_TEXT,
        "the live edit control must hold the value written through {edit_ref}"
    );

    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the whole wiring check must stay inside a minute"
    );
    assert!(
        scratch.path().exists(),
        "the scratch state root stays readable for the whole run"
    );
}

#[test]
fn cu_hub_starts_and_stops_cleanly() {
    let scratch = Scratch::create("hub");
    let pipe = format!(r"\\.\pipe\agent-desktop-cu-wiring-hub-{}", std::process::id());
    let result = scratch.run(&[
        "cu",
        "hub",
        "--pipe",
        &pipe,
        "--no-overlay",
        "--duration-ms",
        "50",
    ]);
    assert_eq!(result["ok"], true, "cu hub must succeed: {result}");
    assert_eq!(result["data"]["status"], "stopped");
    assert_eq!(result["data"]["pipe"].as_str(), Some(pipe.as_str()));
    assert_eq!(result["data"]["overlay"], false);
    assert_eq!(result["data"]["duration_ms"], 50);
}
