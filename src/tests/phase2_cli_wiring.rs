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
use std::sync::{Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_desktop_core::Deadline;
use agent_desktop_core::multi_agent::AgentCursorState;
use agent_desktop_windows::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig, WindowActionMutex,
};
use serde_json::Value;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowTextW,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage, WM_CLOSE, WM_DESTROY, WNDCLASSW,
    WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const COINIT_APARTMENTTHREADED: u32 = 0x2;
static REGISTER_FIXTURE_CLASS: Once = Once::new();

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(pv_reserved: *const core::ffi::c_void, dw_co_init: u32) -> i32;
    fn CoUninitialize();
}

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
    match msg {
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

/// A real top-level window with standard child controls, pumped for as long as
/// the fixture lives.
struct Fixture {
    hwnd: usize,
    edit_hwnd: usize,
    pump: Option<JoinHandle<()>>,
}

impl Fixture {
    fn start() -> Self {
        Self::start_with(FIXTURE_TITLE, 120, 120)
    }

    fn start_with(window_title: &str, x: i32, y: i32) -> Self {
        let title_owned = window_title.to_owned();
        let (ready_tx, ready_rx) = mpsc::channel();
        let pump = thread::spawn(move || {
            // Initialize explicit STA on the Win32 pump thread so UIA does not
            // hit the 2,000 ms Implicit-MTA MSAA bridge timeout when MultiCursorHub
            // calls CoIncrementMTAUsage in the same test binary.
            let com_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED) };
            // SAFETY: every call below is a documented user32 call made on the
            // thread that owns the window; handles are live until drop.
            let (hwnd, edit_hwnd) = unsafe {
                let class_name = wide("AgentDesktopCuWiringFixture");
                REGISTER_FIXTURE_CLASS.call_once(|| {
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
                });

                let title = wide(&title_owned);
                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    x,
                    y,
                    460,
                    260,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                assert!(
                    !hwnd.is_null(),
                    "CreateWindowExW failed for the fixture window"
                );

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
                    assert!(
                        !button.is_null(),
                        "CreateWindowExW failed for button {label}"
                    );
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
                assert!(
                    !edit_hwnd.is_null(),
                    "CreateWindowExW failed for the edit control"
                );

                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                (hwnd, edit_hwnd)
            };

            let _ = ready_tx.send((hwnd as usize, edit_hwnd as usize));

            // Blocking GetMessageW wakes immediately inside win32k on QS_SENDMESSAGE,
            // unlike PeekMessageW + sleep(5ms) which stalls cross-process UIA RPCs.
            unsafe {
                let mut message: MSG = std::mem::zeroed();
                while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            if com_hr >= 0 {
                unsafe { CoUninitialize() };
            }
        });

        let (hwnd, edit_hwnd) = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fixture window must come up");
        Self {
            hwnd,
            edit_hwnd,
            pump: Some(pump),
        }
    }

    fn reposition_headless(&self, x: i32, y: i32, width: i32, height: i32) {
        // SAFETY: `self.hwnd` is live and pumped by the fixture thread;
        // `SWP_NOACTIVATE | SWP_NOZORDER` avoids touching focus or foreground.
        let ok = unsafe {
            SetWindowPos(
                self.hwnd as HWND,
                std::ptr::null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        assert_ne!(ok, 0, "SetWindowPos must succeed on the live fixture");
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
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
        }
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

fn find_control_in<'a>(list: &'a [Value], role: &str, name: Option<&str>) -> &'a Value {
    list.iter()
        .find(|control| {
            control["role"].as_str() == Some(role)
                && match name {
                    Some(name) => control["name"].as_str() == Some(name),
                    None => true,
                }
        })
        .unwrap_or_else(|| panic!("no {role} named {name:?} in {list:?}"))
}

fn find_control<'a>(snapshot: &'a Value, role: &str, name: Option<&str>) -> &'a Value {
    find_control_in(controls(snapshot), role, name)
}

fn ref_id(control: &Value) -> &str {
    control["ref_id"]
        .as_str()
        .unwrap_or_else(|| panic!("control must carry a qualified ref: {control}"))
}

fn count_saved_snapshots(state_root: &Path) -> usize {
    let dir = state_root.join("snapshots");
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).count(),
        Err(_) => 0,
    }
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
    assert_eq!(
        primed["ok"], true,
        "cu snapshot --diff must succeed: {primed}"
    );
    assert_eq!(primed["data"]["mode"], "diff");
    assert_eq!(
        primed["data"]["update"]["mode"], "full",
        "an empty diff cache must answer with a full snapshot: {primed}"
    );

    let delta = scratch.run(&["cu", "snapshot", "--window", window_arg, "--diff"]);
    assert_eq!(
        delta["ok"], true,
        "the second cu snapshot --diff must succeed: {delta}"
    );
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
    assert!(
        invoke["data"]["layer"].is_string(),
        "the result must name its layer: {invoke}"
    );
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
        "cu",
        "act",
        "--window",
        window_arg,
        "--ref",
        &edit_ref,
        "--action",
        "set-value",
        "--value",
        EDITED_TEXT,
    ]);
    assert_eq!(
        set_value["ok"], true,
        "cu act set-value must succeed: {set_value}"
    );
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

/// Regression test for Defect S1 (Issue #6 item 1):
/// `cu act --hub-pipe` must preserve pre-registered `agent_name` + `cursor_color`
/// and always transition the cursor back to `state == "idle"` (both on success
/// and when `execute_with_snapshot` rejects an action).
#[test]
fn cu_act_hub_pipe_preserves_agent_profile_and_resets_cursor_to_idle() {
    let fixture = Fixture::start_with("Agent Desktop cu S1 fixture", 140, 140);
    let scratch = Scratch::create("defect-s1");
    let pipe = format!(
        r"\\.\pipe\agent-desktop-cu-s1-{}-{}",
        std::process::id(),
        fixture.hwnd
    );
    let hub = MultiCursorHub::start(MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    })
    .expect("start headless MultiCursorHub");

    let mut client =
        MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("connect hub client");
    client
        .register("cli-agent-1", "Custom CLI Worker", Some("#FF6B6B".to_owned()))
        .expect("register custom agent profile");
    drop(client);

    let hwnd_arg = fixture.hwnd.to_string();
    let snap = scratch.run(&["cu", "snapshot", "--window", &hwnd_arg]);
    assert_eq!(snap["ok"], true, "snapshot must succeed: {snap}");
    let edit_ref = ref_id(find_control(&snap, "textfield", None)).to_owned();
    let save_ref = ref_id(find_control(&snap, "button", Some("Save"))).to_owned();

    // 1. Successful `cu act`: preserves custom name & color and returns cursor to `idle`.
    let ok_act = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_arg,
        "--ref",
        &edit_ref,
        "--action",
        "set-value",
        "--value",
        "s1-preserved",
        "--agent",
        "cli-agent-1",
        "--hub-pipe",
        &pipe,
    ]);
    assert_eq!(ok_act["ok"], true, "cu act set-value must succeed: {ok_act}");
    assert_eq!(fixture.edit_text(), "s1-preserved");
    assert_eq!(ok_act["data"]["cursor"]["agent_name"], "Custom CLI Worker");
    assert_eq!(ok_act["data"]["cursor"]["cursor_color"], "#FF6B6B");
    assert_eq!(ok_act["data"]["cursor"]["state"], "idle");

    let agents = hub.active_agents();
    let agent = agents
        .iter()
        .find(|a| a.agent_id == "cli-agent-1")
        .expect("cli-agent-1 must remain active in hub");
    assert_eq!(agent.agent_name, "Custom CLI Worker");
    assert_eq!(agent.cursor_color, "#FF6B6B");
    assert_eq!(agent.state, AgentCursorState::Idle);

    // 2. Failing `cu act` (`BoundsShifted`): `Drop` of `CliActiveCursorGuard` must still
    //    restore cursor state to `idle` without clobbering profile metadata.
    fixture.reposition_headless(360, 360, 500, 290);
    let err_act = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_arg,
        "--ref",
        &save_ref,
        "--action",
        "invoke",
        "--agent",
        "cli-agent-1",
        "--hub-pipe",
        &pipe,
    ]);
    assert_eq!(err_act["ok"], false, "shifted window must reject cu act: {err_act}");
    assert_eq!(err_act["error"]["code"], "STALE_REF");

    let agents_after_err = hub.active_agents();
    let agent_after_err = agents_after_err
        .iter()
        .find(|a| a.agent_id == "cli-agent-1")
        .expect("cli-agent-1 must remain registered after failed cu act");
    assert_eq!(agent_after_err.agent_name, "Custom CLI Worker");
    assert_eq!(agent_after_err.cursor_color, "#FF6B6B");
    assert_eq!(
        agent_after_err.state,
        AgentCursorState::Idle,
        "RAII Drop must reset cursor to Idle even when cu act fails"
    );

    hub.stop();
}

/// Regression test for Defect S2 (Issue #6 item 2):
/// Moving or resizing a window after `cu snapshot` must cause `cu act` to reject
/// with `STALE_REF` (`details.kind == "bounds_shifted"`) without mutating the target.
#[test]
fn cu_act_rejects_shifted_window_bounds_with_stale_ref() {
    let fixture = Fixture::start_with("Agent Desktop cu S2 fixture", 150, 150);
    let scratch = Scratch::create("defect-s2");
    let w_token = format!("w-{}", fixture.hwnd);
    let hwnd_colon_token = format!("hwnd:{}", fixture.hwnd);

    let snap = scratch.run(&["cu", "snapshot", "--window", &w_token]);
    assert_eq!(snap["ok"], true, "cu snapshot with w-<hwnd> must succeed: {snap}");
    let edit_ref = ref_id(find_control(&snap, "textfield", None)).to_owned();

    // Shift and resize the window beyond the 12px stale-ref tolerance.
    fixture.reposition_headless(390, 350, 540, 310);

    let rejected = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_colon_token,
        "--ref",
        &edit_ref,
        "--action",
        "set-value",
        "--value",
        "must-not-be-delivered",
    ]);
    assert_eq!(
        rejected["ok"], false,
        "cu act must refuse a moved window with StaleRef: {rejected}"
    );
    assert_eq!(rejected["error"]["code"], "STALE_REF", "{rejected}");
    assert_eq!(
        rejected["error"]["details"]["kind"], "bounds_shifted",
        "StaleRef details must report bounds_shifted: {rejected}"
    );
    assert_eq!(
        fixture.edit_text(),
        "initial text",
        "rejected StaleRef action must not mutate the live control"
    );
}

/// Regression test for Issue #7:
/// Holding `WindowActionMutex` on `HWND_1` must NOT block `cu act` on `HWND_2`,
/// while concurrent access to `HWND_1` properly respects the per-window mutex.
#[test]
fn window_action_mutex_on_hwnd1_does_not_block_cu_act_on_hwnd2() {
    let fixture_1 = Fixture::start_with("Agent Desktop cu mutex win1", 100, 100);
    let fixture_2 = Fixture::start_with("Agent Desktop cu mutex win2", 190, 190);
    let scratch = Scratch::create("issue7-mutex");

    let hwnd_1 = fixture_1.hwnd.to_string();
    let hwnd_2 = fixture_2.hwnd.to_string();

    let snap_1 = scratch.run(&["cu", "snapshot", "--window", &hwnd_1]);
    assert_eq!(snap_1["ok"], true, "snapshot 1 must succeed: {snap_1}");
    let save_ref_1 = ref_id(find_control(&snap_1, "button", Some("Save"))).to_owned();

    let snap_2 = scratch.run(&["cu", "snapshot", "--window", &hwnd_2]);
    assert_eq!(snap_2["ok"], true, "snapshot 2 must succeed: {snap_2}");
    let edit_ref_2 = ref_id(find_control(&snap_2, "textfield", None)).to_owned();

    let held_lock_1 = WindowActionMutex::acquire(
        fixture_1.hwnd as u64,
        Deadline::after(5_000).expect("deadline"),
    )
    .expect("acquire WindowActionMutex on HWND_1");

    // `HWND_2` executes unimpeded while `HWND_1` is locked by this process.
    let started_hwnd2 = Instant::now();
    let act_hwnd2 = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_2,
        "--ref",
        &edit_ref_2,
        "--action",
        "set-value",
        "--value",
        "parallel-window-ok",
        "--timeout-ms",
        "1500",
    ]);
    assert_eq!(
        act_hwnd2["ok"], true,
        "cu act on HWND_2 must succeed while HWND_1 mutex is held: {act_hwnd2}"
    );
    assert_eq!(fixture_2.edit_text(), "parallel-window-ok");
    assert!(
        started_hwnd2.elapsed() < Duration::from_millis(1500),
        "HWND_2 must not wait on HWND_1"
    );

    // Meanwhile `HWND_1` respects its per-window mutex and times out quickly.
    let blocked_hwnd1 = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_1,
        "--ref",
        &save_ref_1,
        "--action",
        "invoke",
        "--timeout-ms",
        "200",
    ]);
    assert_eq!(blocked_hwnd1["ok"], false, "{blocked_hwnd1}");
    assert_eq!(blocked_hwnd1["error"]["code"], "TIMEOUT", "{blocked_hwnd1}");
    assert_eq!(
        blocked_hwnd1["error"]["disposition"],
        serde_json::json!({ "delivery": "not_delivered", "retry": "safe" }),
        "CLI WindowActionMutex timeout must carry not_delivered disposition: {blocked_hwnd1}"
    );

    drop(held_lock_1);

    let unblocked_hwnd1 = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_1,
        "--ref",
        &save_ref_1,
        "--action",
        "invoke",
        "--timeout-ms",
        "2000",
    ]);
    assert_eq!(
        unblocked_hwnd1["ok"], true,
        "HWND_1 must proceed once its WindowActionMutex is released: {unblocked_hwnd1}"
    );
}

/// Regression test for `B5` CLI (`cu snapshot --diff` 0-Disk-Write short-circuit):
/// An unchanged `cu snapshot --diff` returns `changed_regions == 0`, skips writing
/// a new snapshot to `RefStore`, and keeps `@ref`s from the baseline snapshot live
/// for `cu act`.
#[test]
fn cu_snapshot_diff_zero_disk_write_preserves_prior_refs_for_cu_act() {
    let fixture = Fixture::start_with("Agent Desktop cu diff0 fixture", 160, 160);
    let scratch = Scratch::create("diff-zero-write");
    let hwnd_hex = format!("0x{:x}", fixture.hwnd);

    // 1. Initial `--diff` capture populates RefStore + diff cache (`mode == "full"`).
    let primed = scratch.run(&["cu", "snapshot", "--window", &hwnd_hex, "--diff"]);
    assert_eq!(primed["ok"], true, "initial diff snapshot must succeed: {primed}");
    assert_eq!(primed["data"]["update"]["mode"], "full", "{primed}");
    let base_sid = primed["data"]["snapshot_id"]
        .as_str()
        .expect("primed snapshot_id")
        .to_owned();
    let primed_controls = primed["data"]["update"]["snapshot"]["controls"]
        .as_array()
        .expect("primed snapshot controls");
    let edit_ref = ref_id(find_control_in(primed_controls, "textfield", None)).to_owned();
    assert!(
        edit_ref.starts_with(&format!("@{base_sid}:e")),
        "primed diff controls must carry snapshot-qualified refs: {edit_ref}"
    );
    assert_eq!(
        count_saved_snapshots(scratch.path()),
        1,
        "initial diff capture must persist exactly 1 snapshot in RefStore"
    );

    // 2. Second `--diff` capture on unchanged window: `changed_regions == 0` and 0 disk writes.
    let unchanged = scratch.run(&["cu", "snapshot", "--window", &hwnd_hex, "--diff"]);
    assert_eq!(unchanged["ok"], true, "unchanged diff must succeed: {unchanged}");
    assert_eq!(unchanged["data"]["update"]["mode"], "delta", "{unchanged}");
    assert_eq!(
        unchanged["data"]["update"]["stats"]["changed_regions"], 0,
        "unchanged window must report changed_regions == 0: {unchanged}"
    );
    assert_eq!(
        unchanged["data"]["update"]["base_snapshot_id"].as_str(),
        Some(base_sid.as_str())
    );
    assert_eq!(
        unchanged["data"]["snapshot_id"].as_str(),
        Some(base_sid.as_str())
    );
    assert_eq!(
        count_saved_snapshots(scratch.path()),
        1,
        "0-Disk-Write short-circuit must not write a new snapshot to RefStore"
    );

    // 3. `@ref` from the prior snapshot still executes `cu act` cleanly.
    let act = scratch.run(&[
        "cu",
        "act",
        "--window",
        &hwnd_hex,
        "--ref",
        &edit_ref,
        "--action",
        "set-value",
        "--value",
        "diff-zero-write-verified",
    ]);
    assert_eq!(
        act["ok"], true,
        "ref from prior snapshot must still execute cu act after 0-write diff: {act}"
    );
    assert_eq!(fixture.edit_text(), "diff-zero-write-verified");

    // 4. Subsequent `--diff` after mutation detects the changed region and persists a new snapshot.
    let mutated_diff = scratch.run(&["cu", "snapshot", "--window", &hwnd_hex, "--diff"]);
    assert_eq!(mutated_diff["ok"], true, "{mutated_diff}");
    assert_eq!(mutated_diff["data"]["update"]["mode"], "delta", "{mutated_diff}");
    assert!(
        mutated_diff["data"]["update"]["stats"]["changed_regions"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "mutated window must report changed_regions >= 1: {mutated_diff}"
    );
    assert_eq!(
        count_saved_snapshots(scratch.path()),
        2,
        "non-empty diff must persist the updated snapshot to RefStore"
    );
}
