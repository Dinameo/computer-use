//! End-to-end integration test for Phase 2A MCP Server Wiring (`agent-desktop mcp`).
//!
//! Spawns the real `agent-desktop mcp` binary over stdio and verifies:
//! 1. `initialize` & `tools/list` expose all 4 `cu_*` tools with valid schemas.
//! 2. `cu_list_windows` enumerates live top-level windows.
//! 3. `cu_multicursor_hub` lifecycle (`start`, `register_agent`, `status`, `stop`).
//! 4. `cu_structured_snapshot` full snapshot + stateful in-memory incremental delta.
//! 5. `cu_hybrid_act` on a live Win32 window (`set_value` by `ref_id`, `invoke` by
//!    `control_name`/`role`) with `HybridExecutor` verification & MultiCursorHub updates.

#![cfg(target_os = "windows")]

use agent_desktop_core::Deadline;
use agent_desktop_windows::control::{InterprocessActionMutex, WindowActionMutex};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_POPUP,
    WS_VISIBLE,
};

const IDC_SAVE_BTN: usize = 2001;
const IDC_EDIT_BOX: usize = 2002;
const IDC_CHECK_BOX: usize = 2003;
const BS_AUTOCHECKBOX: u32 = 0x0003;

static SAVE_CLICK_COUNT: AtomicUsize = AtomicUsize::new(0);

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
            if (wparam & 0xFFFF) == IDC_SAVE_BTN {
                SAVE_CLICK_COUNT.fetch_add(1, Ordering::SeqCst);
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

struct LiveTestWindow {
    hwnd: usize,
    gui_thread: Option<JoinHandle<()>>,
}

impl LiveTestWindow {
    fn spawn() -> Self {
        SAVE_CLICK_COUNT.store(0, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel::<usize>();
        let gui_thread = thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide("ComputerUsePhase2McpTestWindow");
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

            let title = wide("ComputerUse Phase2A MCP Live Window");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                140,
                140,
                560,
                320,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!hwnd.is_null(), "CreateWindowExW root failed");

            let btn_cls = wide("BUTTON");
            let save_lbl = wide("Save");
            let save_btn = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                save_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                16,
                100,
                32,
                hwnd,
                IDC_SAVE_BTN as _,
                hinstance,
                ptr::null(),
            );
            assert!(!save_btn.is_null(), "CreateWindowExW Save button failed");

            let chk_lbl = wide("Enable Sync");
            let chk = CreateWindowExW(
                0,
                btn_cls.as_ptr(),
                chk_lbl.as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                130,
                16,
                140,
                32,
                hwnd,
                IDC_CHECK_BOX as _,
                hinstance,
                ptr::null(),
            );
            assert!(!chk.is_null(), "CreateWindowExW checkbox failed");

            let edit_cls = wide("EDIT");
            let edit_init = wide("initial-text");
            let edit = CreateWindowExW(
                0,
                edit_cls.as_ptr(),
                edit_init.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                16,
                64,
                480,
                120,
                hwnd,
                IDC_EDIT_BOX as _,
                hinstance,
                ptr::null(),
            );
            assert!(!edit.is_null(), "CreateWindowExW edit failed");

            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            tx.send(hwnd as usize).expect("send hwnd");

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        let hwnd = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("receive live window hwnd");
        thread::sleep(Duration::from_millis(80));
        Self {
            hwnd,
            gui_thread: Some(gui_thread),
        }
    }
}

impl Drop for LiveTestWindow {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(handle) = self.gui_thread.take() {
            let _ = handle.join();
        }
    }
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

#[test]
fn cli_action_mutex_client() {
    let Some(marker) = std::env::var_os("AGENT_DESKTOP_CLI_MUTEX_CLIENT_MARKER") else {
        return;
    };
    std::fs::write(marker, b"ready").expect("write CLI mutex client marker");
    let _lease = InterprocessActionMutex::acquire(Deadline::after(10_000).expect("deadline"))
        .expect("CLI action client acquires shared mutex");
}

impl McpClient {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-desktop"))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn agent-desktop mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send_notification(&mut self, method: &str) {
        let msg = json!({ "jsonrpc": "2.0", "method": method });
        writeln!(self.stdin, "{msg}").expect("write notification");
        self.stdin.flush().expect("flush notification");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{msg}").expect("write request");
        self.stdin.flush().expect("flush request");

        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read response");
        assert!(read > 0, "MCP server closed stdout unexpectedly");
        let response: Value = serde_json::from_str(&line).expect("valid JSON-RPC response");
        assert_eq!(response["id"], id, "response id mismatch: {response}");
        response
    }

    fn send_tool_call(&mut self, name: &str, arguments: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        writeln!(self.stdin, "{msg}").expect("write pipelined tool call");
        id
    }

    fn flush_stdin(&mut self) {
        self.stdin.flush().expect("flush stdin");
    }

    fn read_response(&mut self) -> Value {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read response");
        assert!(read > 0, "MCP server closed stdout unexpectedly");
        serde_json::from_str(&line).expect("valid JSON-RPC response")
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error for {name}: {resp}"
        );
        resp["result"].clone()
    }

    fn close(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait mcp exit");
        assert!(status.success(), "mcp server exited with {status}");
    }
}

#[test]
fn phase2_mcp_end_to_end_live_tools_snapshot_diff_hybrid_act_and_hub() {
    let win = LiveTestWindow::spawn();
    let mut mcp = McpClient::spawn();

    // 1. Initialize
    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "phase2-mcp-test", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    mcp.send_notification("notifications/initialized");

    // 2. tools/list confirms all 4 cu_* tools
    let list_resp = mcp.request("tools/list", json!({}));
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    for required in [
        "cu_list_windows",
        "cu_structured_snapshot",
        "cu_hybrid_act",
        "cu_multicursor_hub",
    ] {
        let found = tools.iter().find(|t| t["name"] == required);
        assert!(found.is_some(), "missing MCP tool '{required}' in tools/list");
        let schema = &found.unwrap()["inputSchema"];
        assert_eq!(schema["type"], "object", "invalid schema for {required}");
    }

    // 3. cu_list_windows
    let list_win = mcp.call_tool("cu_list_windows", json!({}));
    assert_eq!(list_win["isError"], false, "{list_win}");
    let windows = list_win["structuredContent"]["data"]["windows"]
        .as_array()
        .expect("windows array");
    assert!(!windows.is_empty(), "expected at least one visible window");

    // 4. cu_multicursor_hub: start -> register_agent -> status
    let hub_session = format!("phase2-mcp-test-{}", std::process::id());
    let hub_start = mcp.call_tool(
        "cu_multicursor_hub",
        json!({
            "action": "start",
            "session": hub_session,
            "enable_overlay": true
        }),
    );
    assert_eq!(hub_start["isError"], false, "{hub_start}");
    assert_eq!(hub_start["structuredContent"]["data"]["running"], true);
    assert!(
        hub_start["structuredContent"]["data"]["pipe_name"]
            .as_str()
            .is_some_and(|p| p.contains(&hub_session))
    );

    let reg = mcp.call_tool(
        "cu_multicursor_hub",
        json!({
            "action": "register_agent",
            "agent_id": "mcp-agent-1",
            "agent_name": "MCP Agent 1",
            "cursor_color": "#FF6B6B"
        }),
    );
    assert_eq!(reg["isError"], false, "{reg}");
    assert_eq!(
        reg["structuredContent"]["data"]["agent"]["agent_id"],
        "mcp-agent-1"
    );
    assert_eq!(
        reg["structuredContent"]["data"]["agent"]["agent_name"],
        "MCP Agent 1"
    );
    assert_eq!(
        reg["structuredContent"]["data"]["agent"]["cursor_color"],
        "#FF6B6B"
    );

    let status = mcp.call_tool("cu_multicursor_hub", json!({ "action": "status" }));
    assert_eq!(status["isError"], false, "{status}");
    assert_eq!(status["structuredContent"]["data"]["running"], true);
    assert_eq!(
        status["structuredContent"]["data"]["active_agents"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5. cu_structured_snapshot (1st call -> full)
    let hwnd_arg = format!("w-{}", win.hwnd);
    let snap1 = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": hwnd_arg,
            "incremental": true,
            "agent_id": "mcp-agent-1",
            "max_depth": 12
        }),
    );
    assert_eq!(snap1["isError"], false, "{snap1}");
    let snap1_data = &snap1["structuredContent"]["data"];
    assert_eq!(snap1_data["update"]["mode"], "full", "{snap1_data}");
    assert_eq!(snap1_data["thin_tree"], false, "{snap1_data}");

    let controls = snap1_data["update"]["snapshot"]["controls"]
        .as_array()
        .expect("controls array");
    assert!(
        controls.len() >= 3,
        "expected >= 3 controls (Save, Checkbox, Edit), got {}: {controls:?}",
        controls.len()
    );

    let edit_ref = controls
        .iter()
        .find(|c| {
            let role = c["role"].as_str().unwrap_or_default().to_ascii_lowercase();
            role.contains("text") || role.contains("edit")
        })
        .and_then(|c| c["ref_id"].as_str())
        .expect("edit control ref_id")
        .to_string();

    // 6. cu_structured_snapshot (2nd call -> incremental delta)
    let snap2 = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": hwnd_arg,
            "incremental": true,
            "agent_id": "mcp-agent-1",
            "max_depth": 12
        }),
    );
    assert_eq!(snap2["isError"], false, "{snap2}");
    let snap2_data = &snap2["structuredContent"]["data"];
    assert_eq!(snap2_data["update"]["mode"], "delta", "{snap2_data}");
    assert_eq!(
        snap2_data["update"]["stats"]["changed_regions"], 0,
        "unchanged window should have 0 changed regions: {snap2_data}"
    );

    // A test-held shared action lease makes both the MCP action and a separate
    // CLI client contend for the same mutex; the action must time out before
    // publishing an active cursor state.
    let cli_marker = std::env::temp_dir().join(format!(
        "phase2-mcp-cli-lock-{}-{}.ready",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos()
    ));
    let held_action_lease =
        InterprocessActionMutex::acquire(Deadline::after(5_000).expect("lease deadline"))
            .expect("test owns shared action lease");
    let mut cli_client = Command::new(std::env::current_exe().expect("test executable path"))
        .args(["--exact", "cli_action_mutex_client", "--nocapture"])
        .env("AGENT_DESKTOP_CLI_MUTEX_CLIENT_MARKER", &cli_marker)
        .spawn()
        .expect("spawn CLI mutex client");
    let cli_ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !cli_marker.exists() && std::time::Instant::now() < cli_ready_deadline {
        assert!(
            cli_client.try_wait().expect("poll CLI mutex client").is_none(),
            "CLI client exited before attempting the shared lease"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(cli_marker.exists(), "CLI client attempted the shared lease");

    let timed_out_act = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": hwnd_arg,
            "ref_id": edit_ref,
            "action": "set_value",
            "value": "must-not-run-while-lock-is-held",
            "allow_physical_fallback": false,
            "agent_id": "mcp-agent-1",
            "timeout_ms": 500
        }),
    );
    let status_after_timeout =
        mcp.call_tool("cu_multicursor_hub", json!({ "action": "status" }));

    drop(held_action_lease);
    let cli_status = cli_client.wait().expect("wait for CLI mutex client");
    let _ = std::fs::remove_file(cli_marker);
    assert!(cli_status.success(), "CLI client acquires released action lock");
    assert_eq!(
        timed_out_act["isError"], true,
        "MCP action must time out behind the shared inter-process lease: {timed_out_act}"
    );
    assert_eq!(
        timed_out_act["structuredContent"]["error"]["code"], "TIMEOUT",
        "MCP timeout error code must be SCREAMING_SNAKE_CASE: {timed_out_act}"
    );
    assert_eq!(
        timed_out_act["structuredContent"]["error"]["disposition"],
        json!({ "delivery": "not_delivered", "retry": "safe" }),
        "MCP mutex timeout must carry not_delivered disposition: {timed_out_act}"
    );
    let timed_out_message = timed_out_act["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        timed_out_message.contains("inter-process lock"),
        "MCP action reports lock timeout: {timed_out_act}"
    );
    let agents = status_after_timeout["structuredContent"]["data"]["active_agents"]
        .as_array()
        .expect("active_agents after lock timeout");
    let mcp_agent = agents
        .iter()
        .find(|agent| agent["agent_id"] == "mcp-agent-1")
        .expect("MCP agent remains registered");
    assert_eq!(
        mcp_agent["state"], "idle",
        "timed-out action must not leave the cursor active: {mcp_agent}"
    );

    // 7. cu_hybrid_act: set_value via ref_id from snapshot #1
    let act_edit = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": hwnd_arg,
            "ref_id": edit_ref,
            "action": "set_value",
            "value": "hello-from-mcp",
            "allow_physical_fallback": false,
            "agent_id": "mcp-agent-1"
        }),
    );
    assert_eq!(act_edit["isError"], false, "{act_edit}");
    let edit_data = &act_edit["structuredContent"]["data"];
    assert_eq!(edit_data["verdict"], "delivered_verified", "{edit_data}");
    assert_eq!(
        edit_data["layer_used"], "semantic_background",
        "{edit_data}"
    );
    assert_eq!(edit_data["cursor_updated"], true, "{edit_data}");
    assert!(edit_data["act_ms"].as_f64().is_some());
    assert!(edit_data["total_ms"].as_f64().is_some());

    // 8. cu_hybrid_act: invoke Save button via control_name + role
    let act_btn = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": hwnd_arg,
            "control_name": "Save",
            "role": "button",
            "action": "invoke",
            "allow_physical_fallback": false,
            "agent_id": "mcp-agent-1"
        }),
    );
    assert_eq!(act_btn["isError"], false, "{act_btn}");
    let btn_data = &act_btn["structuredContent"]["data"];
    assert_eq!(btn_data["layer_used"], "semantic_background", "{btn_data}");
    assert_eq!(btn_data["cursor_updated"], true, "{btn_data}");
    assert_eq!(
        SAVE_CLICK_COUNT.load(Ordering::SeqCst),
        1,
        "Save button WM_COMMAND must have fired once"
    );
    let invoke_verify_ms = btn_data["verify_ms"]
        .as_f64()
        .expect("invoke verify_ms must be present");
    println!(
        "[PHASE2 MCP INVOKE] act_ms={:.2}ms verify_ms={:.2}ms total_ms={:.2}ms verdict={}",
        btn_data["act_ms"].as_f64().unwrap_or_default(),
        invoke_verify_ms,
        btn_data["total_ms"].as_f64().unwrap_or_default(),
        btn_data["verdict"],
    );
    assert!(
        invoke_verify_ms < 250.0,
        "Invoke on a non-mutating button should not stall full poll timeout (got verify_ms={invoke_verify_ms:.2}ms)"
    );

    // 8b. Issue #1 regression check: cu_hybrid_act must NOT overwrite custom agent_name or cursor_color
    let status_after_act = mcp.call_tool("cu_multicursor_hub", json!({ "action": "status" }));
    assert_eq!(status_after_act["isError"], false, "{status_after_act}");
    let active_agents = status_after_act["structuredContent"]["data"]["active_agents"]
        .as_array()
        .expect("active_agents array");
    let agent_entry = active_agents
        .iter()
        .find(|a| a["agent_id"] == "mcp-agent-1")
        .expect("mcp-agent-1 must remain registered after cu_hybrid_act");
    assert_eq!(
        agent_entry["agent_name"], "MCP Agent 1",
        "cu_hybrid_act must preserve custom agent_name: {agent_entry}"
    );
    assert_eq!(
        agent_entry["cursor_color"], "#FF6B6B",
        "cu_hybrid_act must preserve custom cursor_color: {agent_entry}"
    );

    // 9. cu_multicursor_hub: stop -> status
    let hub_stop = mcp.call_tool("cu_multicursor_hub", json!({ "action": "stop" }));
    assert_eq!(hub_stop["isError"], false, "{hub_stop}");
    assert_eq!(hub_stop["structuredContent"]["data"]["running"], false);
    assert_eq!(hub_stop["structuredContent"]["data"]["stopped"], true);

    let status_after = mcp.call_tool("cu_multicursor_hub", json!({ "action": "status" }));
    assert_eq!(status_after["structuredContent"]["data"]["running"], false);

    mcp.close();
}

unsafe extern "system" fn headless_p3_wnd_proc(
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

struct HeadlessPhase3Window {
    hwnd: usize,
    gui_thread: Option<JoinHandle<()>>,
}

impl HeadlessPhase3Window {
    fn spawn_controls(title_text: &str) -> Self {
        Self::spawn_inner("ComputerUsePhase3McpWindow", title_text, true)
    }

    fn spawn_chromium_shell(title_text: &str) -> Self {
        Self::spawn_inner("Chrome_WidgetWin_1", title_text, false)
    }

    fn spawn_inner(class_text: &str, title_text: &str, with_controls: bool) -> Self {
        let class_owned = class_text.to_string();
        let title_owned = title_text.to_string();
        let (tx, rx) = mpsc::channel::<usize>();
        let gui_thread = thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide(&class_owned);
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(headless_p3_wnd_proc),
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

            let title = wide(&title_owned);
            let win_style = if with_controls {
                WS_OVERLAPPEDWINDOW
            } else {
                WS_POPUP
            };
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                win_style,
                160,
                160,
                520,
                300,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            assert!(!hwnd.is_null(), "CreateWindowExW Phase 3 root failed");

            if with_controls {
                let btn_cls = wide("BUTTON");
                let save_lbl = wide("Save");
                let save_btn = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    save_lbl.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    16,
                    16,
                    100,
                    32,
                    hwnd,
                    IDC_SAVE_BTN as _,
                    hinstance,
                    ptr::null(),
                );
                assert!(!save_btn.is_null(), "CreateWindowExW Save button failed");

                let chk_lbl = wide("Enable Sync");
                let chk = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    chk_lbl.as_ptr(),
                    WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                    130,
                    16,
                    140,
                    32,
                    hwnd,
                    IDC_CHECK_BOX as _,
                    hinstance,
                    ptr::null(),
                );
                assert!(!chk.is_null(), "CreateWindowExW checkbox failed");

                let edit_cls = wide("EDIT");
                let edit_init = wide("initial-text");
                let edit = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    edit_init.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    16,
                    64,
                    460,
                    120,
                    hwnd,
                    IDC_EDIT_BOX as _,
                    hinstance,
                    ptr::null(),
                );
                assert!(!edit.is_null(), "CreateWindowExW edit failed");
            } else {
                // > DEFAULT_GENERIC_THIN_NODE_CEILING (6) static labels, zero interactive controls.
                let static_cls = wide("STATIC");
                for i in 0..8 {
                    let lbl = wide(&format!("Chromium Canvas Layer {i}"));
                    let child = CreateWindowExW(
                        0,
                        static_cls.as_ptr(),
                        lbl.as_ptr(),
                        WS_CHILD | WS_VISIBLE,
                        16,
                        16 + i * 24,
                        240,
                        20,
                        hwnd,
                        (4000 + i) as _,
                        hinstance,
                        ptr::null(),
                    );
                    assert!(!child.is_null(), "CreateWindowExW static child failed");
                }
            }

            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            tx.send(hwnd as usize).expect("send phase 3 hwnd");

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        let hwnd = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("receive phase 3 window hwnd");
        thread::sleep(Duration::from_millis(60));
        Self {
            hwnd,
            gui_thread: Some(gui_thread),
        }
    }
}

impl Drop for HeadlessPhase3Window {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(handle) = self.gui_thread.take() {
            let _ = handle.join();
        }
    }
}

fn initialize_mcp(mcp: &mut McpClient) {
    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "phase3-mcp-test", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    mcp.send_notification("notifications/initialized");
}

fn find_edit_ref(snap_result: &Value) -> String {
    snap_result["structuredContent"]["data"]["update"]["snapshot"]["controls"]
        .as_array()
        .expect("controls array")
        .iter()
        .find(|c| {
            let role = c["role"].as_str().unwrap_or_default().to_ascii_lowercase();
            role.contains("text") || role.contains("edit")
        })
        .and_then(|c| c["ref_id"].as_str())
        .expect("edit control ref_id")
        .to_string()
}

#[test]
fn phase3_per_window_mutex_blocks_same_hwnd_while_second_hwnd_succeeds_in_parallel() {
    let suffix = std::process::id();
    let title1 = format!("ComputerUse Phase3 Window One {suffix}");
    let title2 = format!("ComputerUse Phase3 Window Two {suffix}");
    let win1 = HeadlessPhase3Window::spawn_controls(&title1);
    let win2 = HeadlessPhase3Window::spawn_controls(&title2);
    let mut mcp = McpClient::spawn();
    initialize_mcp(&mut mcp);

    let hub_session = format!("phase3-mcp-parallel-{suffix}");
    let hub_start = mcp.call_tool(
        "cu_multicursor_hub",
        json!({
            "action": "start",
            "session": hub_session,
            "enable_overlay": false
        }),
    );
    assert_eq!(hub_start["isError"], false, "{hub_start}");
    let reg = mcp.call_tool(
        "cu_multicursor_hub",
        json!({
            "action": "register_agent",
            "agent_id": "mcp-agent-p3",
            "agent_name": "MCP Agent P3",
            "cursor_color": "#2EC4B6"
        }),
    );
    assert_eq!(reg["isError"], false, "{reg}");

    // Snapshot both windows under the same agent_id; both produce c1/c2/c3 refs that must stay isolated per window.
    let snap1 = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": format!("w-{}", win1.hwnd),
            "incremental": false,
            "agent_id": "mcp-agent-p3"
        }),
    );
    assert_eq!(snap1["isError"], false, "{snap1}");
    let edit_ref_1 = find_edit_ref(&snap1);

    let snap2 = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": format!("w-{}", win2.hwnd),
            "incremental": false,
            "agent_id": "mcp-agent-p3"
        }),
    );
    assert_eq!(snap2["isError"], false, "{snap2}");
    let edit_ref_2 = find_edit_ref(&snap2);

    // Hold WindowActionMutex on HWND_1 while pipelining concurrent actions on HWND_1 and HWND_2.
    let held_hwnd1_lock = WindowActionMutex::acquire(
        win1.hwnd as u64,
        Deadline::after(5_000).expect("lock deadline"),
    )
    .expect("acquire HWND_1 lock");

    let id_hwnd1 = mcp.send_tool_call(
        "cu_hybrid_act",
        json!({
            "window": format!("w-{}", win1.hwnd),
            "ref_id": edit_ref_1,
            "action": "set_value",
            "value": "blocked-on-hwnd1",
            "allow_physical_fallback": false,
            "agent_id": "mcp-agent-p3",
            "timeout_ms": 600
        }),
    );
    let id_hwnd2 = mcp.send_tool_call(
        "cu_hybrid_act",
        json!({
            "window": format!("w-{}", win2.hwnd),
            "ref_id": edit_ref_2,
            "action": "set_value",
            "value": "parallel-on-hwnd2",
            "allow_physical_fallback": false,
            "agent_id": "mcp-agent-p3",
            "timeout_ms": 5000
        }),
    );
    mcp.flush_stdin();

    let mut responses = HashMap::new();
    for _ in 0..2 {
        let resp = mcp.read_response();
        let id = resp["id"].as_i64().expect("response id");
        responses.insert(id, resp);
    }

    // Both responses completed BEFORE held_hwnd1_lock is dropped: HWND_2 succeeded while HWND_1 was locked.
    let resp2 = &responses[&id_hwnd2]["result"];
    assert_eq!(resp2["isError"], false, "HWND_2 must not be blocked by HWND_1 lock: {resp2}");
    assert_eq!(
        resp2["structuredContent"]["data"]["verdict"],
        "delivered_verified",
        "{resp2}"
    );
    assert_eq!(resp2["structuredContent"]["data"]["cursor_updated"], true, "{resp2}");

    let resp1 = &responses[&id_hwnd1]["result"];
    assert_eq!(resp1["isError"], true, "HWND_1 must fail on lock timeout: {resp1}");
    assert_eq!(
        resp1["structuredContent"]["error"]["code"], "TIMEOUT",
        "HWND_1 lock timeout error code must be SCREAMING_SNAKE_CASE: {resp1}"
    );
    let err_msg = resp1["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        err_msg.contains("inter-process lock"),
        "HWND_1 timeout must report inter-process lock: {resp1}"
    );

    let status_while_locked = mcp.call_tool("cu_multicursor_hub", json!({ "action": "status" }));
    let p3_agent = status_while_locked["structuredContent"]["data"]["active_agents"]
        .as_array()
        .expect("active_agents")
        .iter()
        .find(|a| a["agent_id"] == "mcp-agent-p3")
        .expect("mcp-agent-p3 registered");
    assert_eq!(
        p3_agent["state"], "idle",
        "timed-out HWND_1 + completed HWND_2 must leave cursor idle: {p3_agent}"
    );

    drop(held_hwnd1_lock);

    // Verify Trap 4A + Trap 5: HWND_1's edit_ref_1 was not clobbered by HWND_2's snapshot and works via title query.
    let act_after_release = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": title1,
            "ref_id": edit_ref_1,
            "action": "set_value",
            "value": "unlocked-hwnd1",
            "allow_physical_fallback": false,
            "agent_id": "mcp-agent-p3"
        }),
    );
    assert_eq!(act_after_release["isError"], false, "{act_after_release}");
    assert_eq!(
        act_after_release["structuredContent"]["data"]["verdict"],
        "delivered_verified",
        "{act_after_release}"
    );

    let _ = mcp.call_tool("cu_multicursor_hub", json!({ "action": "stop" }));
    mcp.close();
}

#[test]
fn phase3_worker_pool_completes_burst_of_12_concurrent_calls() {
    let title = format!("ComputerUse Phase3 Burst Window {}", std::process::id());
    let win = HeadlessPhase3Window::spawn_controls(&title);
    let hwnd_arg = format!("w-{}", win.hwnd);

    let mut mcp = McpClient::spawn();
    initialize_mcp(&mut mcp);

    // Warm snapshot to seed ref cache and warm worker threads.
    let warm_snap = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": hwnd_arg,
            "incremental": true,
            "agent_id": "burst-actor"
        }),
    );
    assert_eq!(warm_snap["isError"], false, "{warm_snap}");
    let edit_ref = find_edit_ref(&warm_snap);
    let warm_snap_ms = warm_snap["structuredContent"]["data"]["elapsed_ms"]
        .as_f64()
        .unwrap_or_default();

    let warm_act = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": hwnd_arg,
            "ref_id": edit_ref,
            "action": "set_value",
            "value": "warm-seed",
            "allow_physical_fallback": false,
            "agent_id": "burst-actor"
        }),
    );
    assert_eq!(warm_act["isError"], false, "{warm_act}");
    let warm_act_data = &warm_act["structuredContent"]["data"];
    println!(
        "[PHASE3 MCP WARM] snap_ms={warm_snap_ms:.2}ms | act validate_ms={:.2}ms act_ms={:.2}ms verify_ms={:.2}ms total_ms={:.2}ms",
        warm_act_data["validate_ms"].as_f64().unwrap_or_default(),
        warm_act_data["act_ms"].as_f64().unwrap_or_default(),
        warm_act_data["verify_ms"].as_f64().unwrap_or_default(),
        warm_act_data["total_ms"].as_f64().unwrap_or_default(),
    );

    // Pipeline 12 concurrent tools/call requests (> 8 workers) without waiting between writes.
    let burst_start = Instant::now();
    let mut ids = Vec::with_capacity(12);
    for i in 0..8 {
        ids.push(mcp.send_tool_call(
            "cu_structured_snapshot",
            json!({
                "window": hwnd_arg,
                "incremental": true,
                "agent_id": format!("burst-snap-{i}")
            }),
        ));
    }
    for i in 0..4 {
        ids.push(mcp.send_tool_call(
            "cu_hybrid_act",
            json!({
                "window": hwnd_arg,
                "ref_id": edit_ref,
                "action": "set_value",
                "value": format!("burst-val-{i}"),
                "allow_physical_fallback": false,
                "agent_id": "burst-actor",
                "timeout_ms": 15000
            }),
        ));
    }
    mcp.flush_stdin();

    let mut responses = HashMap::with_capacity(12);
    for _ in 0..12 {
        let resp = mcp.read_response();
        let id = resp["id"].as_i64().expect("burst response id");
        responses.insert(id, resp);
    }
    let burst_elapsed_ms = burst_start.elapsed().as_secs_f64() * 1000.0;

    for id in &ids {
        let resp = &responses[id];
        assert!(resp.get("error").is_none(), "unexpected RPC error: {resp}");
        assert_eq!(
            resp["result"]["isError"], false,
            "burst call id={id} must succeed via McpWorkerPool queue: {resp}"
        );
    }
    println!("[PHASE3 MCP BURST 12] all 12/12 calls completed in {burst_elapsed_ms:.2}ms");
    mcp.close();
}

#[test]
fn phase3_defect_s3_custom_exe_chromium_window_with_zero_controls_flags_thin_tree() {
    let title = format!("Custom Electron App {}", std::process::id());
    let win = HeadlessPhase3Window::spawn_chromium_shell(&title);
    let mut mcp = McpClient::spawn();
    initialize_mcp(&mut mcp);

    let snap = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": format!("w-{}", win.hwnd),
            "incremental": false,
            "max_depth": 12
        }),
    );
    assert_eq!(snap["isError"], false, "{snap}");
    let data = &snap["structuredContent"]["data"];
    assert_eq!(data["control_count"], 0, "expected 0 interactive controls: {data}");
    assert!(
        data["nodes_observed"].as_u64().unwrap_or(0) >= 9,
        "expected > 6 generic threshold nodes (root + 8 statics): {data}"
    );
    assert_eq!(
        data["thin_tree"], true,
        "Defect S3: custom-exe Chrome_WidgetWin_1 window with 0 controls must flag thin_tree=true: {data}"
    );
    let reason = data["thin_tree_reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("chromium"),
        "expected chromium thin_tree_reason, got '{reason}': {data}"
    );

    mcp.close();
}

#[test]
fn phase3_mcp_error_codes_use_screaming_snake_case() {
    let title = format!("ComputerUse Phase3 ErrCode Window {}", std::process::id());
    let win = HeadlessPhase3Window::spawn_controls(&title);
    let mut mcp = McpClient::spawn();
    initialize_mcp(&mut mcp);

    let missing_win = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": "w-999999999",
            "incremental": false
        }),
    );
    assert_eq!(missing_win["isError"], true, "{missing_win}");
    assert_eq!(
        missing_win["structuredContent"]["error"]["code"], "WINDOW_NOT_FOUND",
        "expected SCREAMING_SNAKE_CASE WINDOW_NOT_FOUND: {missing_win}"
    );
    assert_eq!(
        missing_win["structuredContent"]["error"]["disposition"],
        json!({ "delivery": "not_delivered", "retry": "safe" }),
        "expected not_delivered disposition on WINDOW_NOT_FOUND: {missing_win}"
    );

    let bogus_ref = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": format!("w-{}", win.hwnd),
            "ref_id": "@s999999:e999",
            "action": "set_value",
            "value": "never-written",
            "allow_physical_fallback": false,
            "agent_id": "errcode-agent"
        }),
    );
    assert_eq!(bogus_ref["isError"], true, "{bogus_ref}");
    assert_eq!(
        bogus_ref["structuredContent"]["error"]["code"], "STALE_REF",
        "expected SCREAMING_SNAKE_CASE STALE_REF for unknown ref: {bogus_ref}"
    );
    assert_eq!(
        bogus_ref["structuredContent"]["error"]["disposition"],
        json!({ "delivery": "not_delivered", "retry": "safe" }),
        "expected not_delivered disposition on unknown ref STALE_REF: {bogus_ref}"
    );

    let missing_control = mcp.call_tool(
        "cu_hybrid_act",
        json!({
            "window": format!("w-{}", win.hwnd),
            "control_name": "ControlThatDoesNotExistAnywhere",
            "role": "button",
            "action": "invoke",
            "allow_physical_fallback": false,
            "agent_id": "errcode-agent"
        }),
    );
    assert_eq!(missing_control["isError"], true, "{missing_control}");
    assert_eq!(
        missing_control["structuredContent"]["error"]["code"], "STALE_REF",
        "expected SCREAMING_SNAKE_CASE STALE_REF from adapter_err_envelope: {missing_control}"
    );
    assert_eq!(
        missing_control["structuredContent"]["error"]["disposition"],
        json!({ "delivery": "not_delivered", "retry": "safe" }),
        "expected not_delivered disposition on adapter_err_envelope STALE_REF: {missing_control}"
    );

    mcp.close();
}

#[test]
fn phase3_mcp_window_busy_returns_timeout_and_not_delivered_disposition() {
    let title = format!("ComputerUse Phase3 WindowBusy {}", std::process::id());
    let win = HeadlessPhase3Window::spawn_controls(&title);
    let hwnd_arg = format!("w-{}", win.hwnd);

    let mut mcp = McpClient::spawn();
    initialize_mcp(&mut mcp);

    let snap = mcp.call_tool(
        "cu_structured_snapshot",
        json!({
            "window": hwnd_arg,
            "incremental": false,
            "agent_id": "agent-holder"
        }),
    );
    assert_eq!(snap["isError"], false, "{snap}");
    let edit_ref = find_edit_ref(&snap);

    // Hold WindowActionMutex so agent-holder acquires the in-process LockManager
    // window_lease first, then blocks at Level 2 until we release held_mutex.
    let held_mutex =
        WindowActionMutex::acquire(win.hwnd as u64, Deadline::after(5_000).expect("deadline"))
            .expect("test owns WindowActionMutex");

    let holder_id = mcp.send_tool_call(
        "cu_hybrid_act",
        json!({
            "window": hwnd_arg,
            "ref_id": edit_ref,
            "action": "set_value",
            "value": "holder-after-release",
            "allow_physical_fallback": false,
            "agent_id": "agent-holder",
            "timeout_ms": 2000
        }),
    );
    mcp.flush_stdin();

    // Let MCP worker thread acquire the Level 1 in-process window_lease and block on Level 2.
    thread::sleep(Duration::from_millis(80));

    let contender_id = mcp.send_tool_call(
        "cu_hybrid_act",
        json!({
            "window": hwnd_arg,
            "control_name": "Save",
            "role": "button",
            "action": "invoke",
            "allow_physical_fallback": false,
            "agent_id": "agent-contender",
            "timeout_ms": 150
        }),
    );
    mcp.flush_stdin();

    let contender_resp = mcp.read_response();
    assert_eq!(
        contender_resp["id"], contender_id,
        "contender must time out before holder releases: {contender_resp}"
    );
    let contender_result = &contender_resp["result"];
    assert_eq!(contender_result["isError"], true, "{contender_resp}");
    let err = &contender_result["structuredContent"]["error"];
    assert_eq!(
        err["code"], "TIMEOUT",
        "WindowBusy must map to TIMEOUT: {contender_resp}"
    );
    assert_eq!(err["details"]["kind"], "window_busy", "{contender_resp}");
    assert_eq!(
        err["details"]["holder_agent_id"], "agent-holder",
        "{contender_resp}"
    );
    assert_eq!(
        err["disposition"],
        json!({ "delivery": "not_delivered", "retry": "safe" }),
        "WindowBusy TIMEOUT must carry not_delivered disposition: {contender_resp}"
    );

    drop(held_mutex);

    let holder_resp = mcp.read_response();
    assert_eq!(holder_resp["id"], holder_id, "{holder_resp}");
    assert_eq!(holder_resp["result"]["isError"], false, "{holder_resp}");
    assert_eq!(
        holder_resp["result"]["structuredContent"]["data"]["verdict"], "delivered_verified",
        "{holder_resp}"
    );

    mcp.close();
}
