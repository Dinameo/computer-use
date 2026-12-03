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
use agent_desktop_windows::control::InterprocessActionMutex;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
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
