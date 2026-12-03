//! In-process MCP tools wiring Phase 1 `agent-desktop-core` and `agent-desktop-windows`
//! capabilities directly into `agent-desktop mcp`:
//!
//! - `cu_list_windows`: enumerate visible top-level windows (`hwnd`, `title`, `app`, `pid`, `bounds`)
//! - `cu_structured_snapshot`: UIA `CacheRequest` walk -> `StructuredSnapshot` (`regions` + `controls`)
//!   -> `thin_tree` diagnostics -> stateful per-`(agent_id, window_id)` `IncrementalDiffEngine`
//! - `cu_hybrid_act`: `HybridExecutor` (Layer 1 semantic / Layer 2 guarded physical) + `StaleRef`
//!   validation + Post-Action Verification + automatic `MultiCursorHub` cursor telemetry
//! - `cu_multicursor_hub`: manage the in-process `MultiCursorHub` + Win32 click-through overlay

use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::call::envelope_result;

#[cfg(target_os = "windows")]
use std::sync::Once;
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use agent_desktop_core::multi_agent::{AgentCursorState, LockManager, hub_pipe_name};
#[cfg(target_os = "windows")]
use agent_desktop_core::{
    AdapterError, ControlAction, Deadline, Direction, ElementFingerprint, ErrorCode,
    IncrementalDiffEngine, LocatorField, ObservationOps, ObservationRequest, ObservationRoot,
    PhysicalFallbackPolicy, ProcessId, Rect, SnapshotSurface, SnapshotUpdate, StructuredSnapshot,
    TreeOptions, UiControl, WindowFilter, WindowInfo, WindowState, extract_structured_snapshot,
};
#[cfg(target_os = "windows")]
use agent_desktop_windows::control::{
    HybridExecutor, HybridExecutorConfig, capture_live_snapshot, dpi_calibrated_center,
};
#[cfg(target_os = "windows")]
use agent_desktop_windows::multi_cursor::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig,
};
#[cfg(target_os = "windows")]
use agent_desktop_windows::tree::automation::root_from_hwnd;
#[cfg(target_os = "windows")]
use agent_desktop_windows::tree::chromium::diagnose_thin_tree as diagnose_walk_thin_tree;
#[cfg(target_os = "windows")]
use agent_desktop_windows::tree::element::UIAElement;
#[cfg(target_os = "windows")]
use agent_desktop_windows::tree::walk::walker::{TreeSource, WalkBudget};
#[cfg(target_os = "windows")]
use agent_desktop_windows::tree::walk::walker_source::{UiaTreeSource, walk_uia_subtree};
#[cfg(target_os = "windows")]
use agent_desktop_windows::{WindowsAdapter, ensure_hosted_library_mta_and_dpi};

const TOOL_LIST_WINDOWS: &str = "cu_list_windows";
const TOOL_STRUCTURED_SNAPSHOT: &str = "cu_structured_snapshot";
const TOOL_HYBRID_ACT: &str = "cu_hybrid_act";
const TOOL_MULTICURSOR_HUB: &str = "cu_multicursor_hub";
const TOOL_REGION_OCR: &str = "cu_region_ocr";

#[cfg(target_os = "windows")]
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
#[cfg(target_os = "windows")]
const DEFAULT_MAX_DEPTH: u8 = 12;
#[cfg(target_os = "windows")]
const MAX_CANDIDATE_WALK_NODES: usize = 2_000;

#[cfg(target_os = "windows")]
static WINDOWS_RUNTIME_INIT: Once = Once::new();

#[cfg(target_os = "windows")]
fn ensure_windows_runtime() {
    WINDOWS_RUNTIME_INIT.call_once(|| {
        let _ = ensure_hosted_library_mta_and_dpi();
    });
}

/// Returns `true` when `name` is one of the in-process Phase 1 MCP tools.
pub(crate) fn is_phase1_tool(name: &str) -> bool {
    matches!(
        name,
        TOOL_LIST_WINDOWS
            | TOOL_STRUCTURED_SNAPSHOT
            | TOOL_HYBRID_ACT
            | TOOL_MULTICURSOR_HUB
            | TOOL_REGION_OCR
    )
}

/// MCP tool definitions (`tools/list`) for the 4 Phase 1 tools.
pub(crate) fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": TOOL_LIST_WINDOWS,
            "description": "List visible top-level Windows windows with hwnd, title, app, pid, and bounds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": {
                        "type": "string",
                        "description": "Optional application name filter (exact case-insensitive match)."
                    },
                    "title_contains": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter on window title."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "default": 5000,
                        "description": "Operation timeout in milliseconds."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_STRUCTURED_SNAPSHOT,
            "description": "Capture a two-layer structured UIA snapshot (regions + controls) using Windows UIA CacheRequest, thin_tree diagnostics, and stateful per-(agent_id, window_id) incremental diffing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": {
                        "type": "string",
                        "description": "Target window: title substring, w-<hwnd>, hwnd:<hwnd>, decimal hwnd, or 0x<hex> hwnd."
                    },
                    "incremental": {
                        "type": "boolean",
                        "default": true,
                        "description": "When true (default), return a compact region-hashed delta on consecutive calls for the same (agent_id, window_id)."
                    },
                    "agent_id": {
                        "type": "string",
                        "default": "default",
                        "description": "Agent identifier used to isolate incremental diff baselines and stored control refs."
                    },
                    "max_depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 12,
                        "description": "Maximum logical UIA tree depth to walk."
                    },
                    "max_nodes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10000,
                        "description": "Optional maximum number of controls returned in the snapshot."
                    },
                    "reset_baseline": {
                        "type": "boolean",
                        "default": false,
                        "description": "Reset the incremental diff baseline for this (agent_id, window_id) before diffing."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "default": 10000,
                        "description": "Operation timeout in milliseconds."
                    }
                },
                "required": ["window"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_HYBRID_ACT,
            "description": "Execute a UI control action via Dual-Layer HybridExecutor (Layer 1 semantic UIA patterns, optional Layer 2 guarded physical fallback) with StaleRef validation, Post-Action Verification, and automatic MultiCursorHub cursor updates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": {
                        "type": "string",
                        "description": "Target window: title substring, w-<hwnd>, hwnd:<hwnd>, decimal hwnd, or 0x<hex> hwnd."
                    },
                    "ref_id": {
                        "type": "string",
                        "description": "Control ref_id from a prior cu_structured_snapshot in this MCP session."
                    },
                    "control_name": {
                        "type": "string",
                        "description": "Control accessible name (alternative to ref_id)."
                    },
                    "role": {
                        "type": "string",
                        "description": "Optional control role filter when using control_name (e.g. button, textfield, edit, checkbox)."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["invoke", "set_value", "toggle", "select", "expand", "collapse", "scroll"],
                        "description": "Action to perform on the target control."
                    },
                    "value": {
                        "type": "string",
                        "description": "Action value: text for set_value, optional 'true'/'false' for toggle, or direction ('up'/'down'/'left'/'right') for scroll."
                    },
                    "amount": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 1,
                        "description": "Scroll step count for action='scroll'."
                    },
                    "allow_physical_fallback": {
                        "type": "boolean",
                        "default": false,
                        "description": "Permit Layer 2 guarded physical SendInput fallback when semantic patterns are unavailable."
                    },
                    "agent_id": {
                        "type": "string",
                        "default": "default",
                        "description": "Agent identifier for ref lookup and MultiCursorHub cursor updates."
                    },
                    "hub_pipe": {
                        "type": "string",
                        "description": "Optional external MultiCursorHub Named Pipe path; defaults to the in-session hub if running."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "default": 10000,
                        "description": "Operation timeout in milliseconds."
                    }
                },
                "required": ["window", "action"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": TOOL_MULTICURSOR_HUB,
            "description": "Manage the in-process MultiCursorHub (Windows Named Pipe IPC + Win32 click-through multi-cursor overlay) inside this MCP server session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["start", "stop", "status", "register_agent"],
                        "description": "Hub lifecycle or agent registration action."
                    },
                    "enable_overlay": {
                        "type": "boolean",
                        "default": true,
                        "description": "Enable the live Win32 click-through multi-cursor overlay when action='start'."
                    },
                    "pipe_name": {
                        "type": "string",
                        "description": "Optional explicit Windows Named Pipe path (e.g. \\\\.\\pipe\\computer-use-hub-demo)."
                    },
                    "session": {
                        "type": "string",
                        "description": "Optional session suffix used to derive the hub pipe name."
                    },
                    "agent_id": {
                        "type": "string",
                        "description": "Agent identifier (required for action='register_agent')."
                    },
                    "agent_name": {
                        "type": "string",
                        "description": "Human-readable agent label shown on the cursor badge (for register_agent)."
                    },
                    "cursor_color": {
                        "type": "string",
                        "description": "Optional hex cursor color '#RRGGBB' (for register_agent)."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        }),
        json!({"name": TOOL_REGION_OCR, "description": "Run opt-in OCR over one physical screen crop.", "inputSchema": {"type":"object", "properties":{"bounds":{"type":"array","items":{"type":"number"},"minItems":4,"maxItems":4},"language":{"type":"string"},"upscale":{"type":"number","minimum":1.0,"default":1.0},"timeout_ms":{"type":"integer","minimum":100,"maximum":60000,"default":5000}},"required":["bounds"],"additionalProperties":false}}),
    ]
}

#[cfg(target_os = "windows")]
struct SessionSnapshotEntry {
    engine: IncrementalDiffEngine,
    hwnd: u64,
    controls: HashMap<String, UiControl>,
    snapshot_seq: u64,
}

#[cfg(target_os = "windows")]
struct ManagedHub {
    hub: MultiCursorHub,
    enable_overlay: bool,
}

/// Persistent in-memory state held by the MCP server across tool calls.
#[derive(Default)]
pub(crate) struct Phase1State {
    #[cfg(target_os = "windows")]
    snapshots: Mutex<HashMap<(String, String), SessionSnapshotEntry>>,
    #[cfg(target_os = "windows")]
    hub: Mutex<Option<ManagedHub>>,
    #[cfg(target_os = "windows")]
    locks: Arc<LockManager>,
    #[cfg(target_os = "windows")]
    agent_profiles: Mutex<HashMap<String, (String, Option<String>)>>,
    #[cfg(not(target_os = "windows"))]
    _phantom: Mutex<()>,
}

impl Phase1State {
    /// Dispatches one Phase 1 tool call and returns an MCP `CallToolResult`.
    pub(crate) fn call(&self, name: &str, arguments: &Map<String, Value>) -> Value {
        #[cfg(target_os = "windows")]
        {
            ensure_windows_runtime();
            let envelope = match name {
                TOOL_LIST_WINDOWS => self.handle_list_windows(arguments),
                TOOL_STRUCTURED_SNAPSHOT => self.handle_structured_snapshot(arguments),
                TOOL_HYBRID_ACT => self.handle_hybrid_act(arguments),
                TOOL_MULTICURSOR_HUB => self.handle_multicursor_hub(arguments),
                TOOL_REGION_OCR => self.handle_region_ocr(arguments),
                other => err_envelope(
                    other,
                    "INVALID_ARGS",
                    format!("Unknown Phase 1 tool: {other}"),
                ),
            };
            envelope_result(envelope)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = arguments;
            envelope_result(err_envelope(
                name,
                "NOT_SUPPORTED",
                "Phase 1 cu_* MCP tools require Windows UI Automation and Win32.",
            ))
        }
    }
}

fn ok_envelope(command: &str, data: Value) -> Value {
    json!({
        "ok": true,
        "command": command,
        "data": data,
    })
}

fn err_envelope(command: &str, code: &str, message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "command": command,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

#[cfg(target_os = "windows")]
fn adapter_err_envelope(command: &str, err: &AdapterError) -> Value {
    let mut error_obj = json!({
        "code": format!("{:?}", err.code),
        "message": err.message,
    });
    if let Some(suggestion) = &err.suggestion {
        error_obj["suggestion"] = Value::from(suggestion.clone());
    }
    if let Some(details) = &err.details {
        error_obj["details"] = details.clone();
    }
    json!({
        "ok": false,
        "command": command,
        "error": error_obj,
    })
}

#[cfg(target_os = "windows")]
fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "windows")]
fn opt_bool(args: &Map<String, Value>, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

#[cfg(target_os = "windows")]
fn opt_u64(args: &Map<String, Value>, key: &str, default: u64) -> u64 {
    args.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn opt_f64(args: &Map<String, Value>, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

#[cfg(target_os = "windows")]
fn parse_hwnd_token(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("w-") {
        return rest.parse::<u64>().ok().filter(|v| *v > 0);
    }
    if let Some(rest) = trimmed.strip_prefix("hwnd:") {
        if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            return u64::from_str_radix(hex, 16).ok().filter(|v| *v > 0);
        }
        return rest.parse::<u64>().ok().filter(|v| *v > 0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok().filter(|v| *v > 0);
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) && !trimmed.is_empty() {
        return trimmed.parse::<u64>().ok().filter(|v| *v > 0);
    }
    None
}

#[cfg(target_os = "windows")]
fn resolve_target_window(
    window_query: &str,
    deadline: Deadline,
) -> Result<(WindowInfo, u64), AdapterError> {
    let adapter = WindowsAdapter::new();
    let windows = adapter
        .list_windows(&WindowFilter::default(), deadline)
        .unwrap_or_default();

    if let Some(hwnd) = parse_hwnd_token(window_query) {
        if let Some(found) = windows
            .iter()
            .find(|w| parse_hwnd_token(&w.id) == Some(hwnd))
        {
            return Ok((found.clone(), hwnd));
        }
        // Synthesize WindowInfo for direct HWND targeting (e.g. non-activated or test windows).
        let synth = WindowInfo {
            id: format!("w-{hwnd}"),
            title: format!("HWND 0x{hwnd:x}"),
            app: "windows".to_string(),
            pid: ProcessId::new(0),
            process_instance: None,
            bounds: None,
            state: WindowState::default(),
        };
        return Ok((synth, hwnd));
    }

    let needle = window_query.to_lowercase();
    if let Some(found) = windows
        .iter()
        .find(|w| w.title.to_lowercase().contains(&needle))
        .or_else(|| {
            windows
                .iter()
                .find(|w| w.app.to_lowercase().contains(&needle))
        })
    {
        let hwnd = parse_hwnd_token(&found.id).ok_or_else(|| {
            AdapterError::new(
                ErrorCode::InvalidArgs,
                format!(
                    "Window '{}' has unparseable handle id '{}'",
                    found.title, found.id
                ),
            )
        })?;
        return Ok((found.clone(), hwnd));
    }

    Err(AdapterError::new(
        ErrorCode::WindowNotFound,
        format!("No visible window matched '{window_query}'"),
    )
    .with_suggestion("Call cu_list_windows first to inspect available window titles and hwnds."))
}

#[cfg(target_os = "windows")]
fn normalize_role(role: &str) -> String {
    let lower = role
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '-', ' '], "");
    match lower.as_str() {
        "edit" | "textbox" | "textfield" | "textinput" => "textfield".to_string(),
        "pushbutton" | "button" => "button".to_string(),
        "checkbox" => "checkbox".to_string(),
        "radiobutton" | "radio" => "radiobutton".to_string(),
        "combobox" => "combobox".to_string(),
        "menuitem" => "menuitem".to_string(),
        "tabitem" => "tabitem".to_string(),
        "listitem" => "listitem".to_string(),
        "treeitem" => "treeitem".to_string(),
        "hyperlink" | "link" => "link".to_string(),
        other => other.to_string(),
    }
}

#[cfg(target_os = "windows")]
fn collect_matching_elements(
    root: &UIAElement,
    target_name: Option<&str>,
    target_role: Option<&str>,
    deadline: Deadline,
) -> Result<Vec<UIAElement>, AdapterError> {
    let source = UiaTreeSource::for_root(root)?;
    let prepared_root = source.prepare_root(root)?;
    let wanted_role = target_role.map(normalize_role);
    let wanted_name_lower = target_name.map(|s| s.to_ascii_lowercase());

    let mut exact_matches = Vec::new();
    let mut substring_matches = Vec::new();
    let mut stack = vec![(prepared_root, 0u8)];
    let mut visited = 0usize;

    while let Some((node, depth)) = stack.pop() {
        if deadline.is_expired() || visited >= MAX_CANDIDATE_WALK_NODES {
            break;
        }
        visited += 1;

        let (_, evidence, _) = source.evidence(&node);
        let node_role = match &evidence.role {
            LocatorField::Known(r) => Some(normalize_role(r)),
            _ => None,
        };
        let node_name = match &evidence.name {
            LocatorField::Known(n) => Some(n.clone()),
            _ => None,
        };

        let role_ok = match (&wanted_role, &node_role) {
            (None, _) => true,
            (Some(want), Some(have)) => want == have,
            (Some(_), None) => false,
        };

        if role_ok {
            match (&wanted_name_lower, &node_name) {
                (None, _) => {
                    if wanted_role.is_some() {
                        exact_matches.push(node.clone());
                    }
                }
                (Some(want), Some(have)) => {
                    let have_lower = have.to_ascii_lowercase();
                    if have_lower == *want {
                        exact_matches.push(node.clone());
                    } else if have_lower.contains(want.as_str()) {
                        substring_matches.push(node.clone());
                    }
                }
                (Some(_), None) => {}
            }
        }

        if depth < DEFAULT_MAX_DEPTH {
            let mut children = Vec::new();
            if let Ok(mut child) = source.first_child(&node) {
                children.push(child.clone());
                while let Ok(next) = source.next_sibling(&child) {
                    children.push(next.clone());
                    child = next;
                    if children.len() >= 512 || deadline.is_expired() {
                        break;
                    }
                }
            }
            for child in children.into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }

    if !exact_matches.is_empty() {
        Ok(exact_matches)
    } else {
        Ok(substring_matches)
    }
}

#[cfg(target_os = "windows")]
fn parse_direction(raw: Option<&str>) -> Direction {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("up") => Direction::Up,
        Some("left") => Direction::Left,
        Some("right") => Direction::Right,
        _ => Direction::Down,
    }
}

#[cfg(target_os = "windows")]
impl Phase1State {
    #[cfg(target_os = "windows")]
    fn handle_region_ocr(&self, args: &Map<String, Value>) -> Value {
        use agent_desktop_windows::ocr::{capture_crop, recognize};
        let Some(bounds) = args
            .get("bounds")
            .and_then(Value::as_array)
            .filter(|v| v.len() == 4)
            .and_then(|v| {
                Some(agent_desktop_core::Rect {
                    x: v[0].as_f64()?,
                    y: v[1].as_f64()?,
                    width: v[2].as_f64()?,
                    height: v[3].as_f64()?,
                })
            })
        else {
            return err_envelope(
                TOOL_REGION_OCR,
                "INVALID_ARGS",
                "bounds must contain x,y,width,height numbers",
            );
        };
        let upscale = opt_f64(args, "upscale").unwrap_or(1.0);
        let timeout = opt_u64(args, "timeout_ms", 5000).clamp(100, 60000);
        let deadline = match Deadline::after(timeout) {
            Ok(d) => d,
            Err(e) => return adapter_err_envelope(TOOL_REGION_OCR, &e),
        };
        let frame = match capture_crop(bounds, upscale, deadline) {
            Ok(frame) => frame,
            Err(e) => return adapter_err_envelope(TOOL_REGION_OCR, &e),
        };
        match recognize(&frame, bounds, upscale, opt_str(args, "language"), deadline) {
            Ok(result) => ok_envelope(TOOL_REGION_OCR, json!(result)),
            Err(e) => adapter_err_envelope(TOOL_REGION_OCR, &e),
        }
    }
    fn handle_list_windows(&self, args: &Map<String, Value>) -> Value {
        let timeout_ms = opt_u64(args, "timeout_ms", 5_000).clamp(100, 60_000);
        let deadline = match Deadline::after(timeout_ms) {
            Ok(d) => d,
            Err(e) => return adapter_err_envelope(TOOL_LIST_WINDOWS, &e),
        };
        let filter = WindowFilter {
            app: opt_str(args, "app").map(str::to_string),
            ..WindowFilter::default()
        };
        let title_filter = opt_str(args, "title_contains").map(|s| s.to_ascii_lowercase());

        let adapter = WindowsAdapter::new();
        let windows = match adapter.list_windows(&filter, deadline) {
            Ok(list) => list,
            Err(e) => return adapter_err_envelope(TOOL_LIST_WINDOWS, &e),
        };

        let items: Vec<Value> = windows
            .into_iter()
            .filter(|w| {
                title_filter
                    .as_ref()
                    .is_none_or(|needle| w.title.to_ascii_lowercase().contains(needle))
            })
            .map(|w| {
                let hwnd = parse_hwnd_token(&w.id).unwrap_or(0);
                json!({
                    "window_id": w.id,
                    "hwnd": hwnd,
                    "hwnd_hex": format!("0x{hwnd:x}"),
                    "title": w.title,
                    "app": w.app,
                    "pid": w.pid,
                    "bounds": w.bounds,
                    "focused": w.state.is_focused,
                    "minimized": w.state.minimized,
                })
            })
            .collect();

        let count = items.len();
        ok_envelope(
            TOOL_LIST_WINDOWS,
            json!({
                "count": count,
                "windows": items,
            }),
        )
    }

    fn handle_structured_snapshot(&self, args: &Map<String, Value>) -> Value {
        let Some(window_query) = opt_str(args, "window") else {
            return err_envelope(
                TOOL_STRUCTURED_SNAPSHOT,
                "INVALID_ARGS",
                "Missing required argument 'window'",
            );
        };
        let incremental = opt_bool(args, "incremental", true);
        let reset_baseline = opt_bool(args, "reset_baseline", false);
        let agent_id = opt_str(args, "agent_id").unwrap_or("default").to_string();
        let max_depth =
            u8::try_from(opt_u64(args, "max_depth", u64::from(DEFAULT_MAX_DEPTH)).clamp(1, 50))
                .unwrap_or(DEFAULT_MAX_DEPTH);
        let max_nodes = args
            .get("max_nodes")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());
        let timeout_ms = opt_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS).clamp(100, 60_000);

        let started = Instant::now();
        let deadline = match Deadline::after(timeout_ms) {
            Ok(d) => d,
            Err(e) => return adapter_err_envelope(TOOL_STRUCTURED_SNAPSHOT, &e),
        };

        let (window_info, hwnd) = match resolve_target_window(window_query, deadline) {
            Ok(found) => found,
            Err(e) => return adapter_err_envelope(TOOL_STRUCTURED_SNAPSHOT, &e),
        };

        let hwnd_isize = match isize::try_from(hwnd) {
            Ok(v) => v,
            Err(_) => {
                return err_envelope(
                    TOOL_STRUCTURED_SNAPSHOT,
                    "INVALID_ARGS",
                    format!("Window handle {hwnd} out of range"),
                );
            }
        };

        let uia_root = match root_from_hwnd(hwnd_isize, deadline) {
            Ok(el) => el,
            Err(e) => return adapter_err_envelope(TOOL_STRUCTURED_SNAPSHOT, &e),
        };

        let root_source = ObservationRoot::Window(&window_info);
        let budget = WalkBudget::new(max_depth, deadline);
        let outcome = match walk_uia_subtree(
            &uia_root,
            &root_source,
            SnapshotSurface::Window,
            budget,
            false,
        ) {
            Ok(o) => o,
            Err(e) => return adapter_err_envelope(TOOL_STRUCTURED_SNAPSHOT, &e),
        };

        let walk_stats = outcome.stats.clone();
        let (tree, complete, nodes_observed) = match outcome.tree.into_accessibility_tree_partial()
        {
            Ok(projected) => projected,
            Err(e) => return adapter_err_envelope(TOOL_STRUCTURED_SNAPSHOT, &e),
        };

        let app_lower = window_info.app.to_ascii_lowercase();
        let is_chromium = matches!(
            app_lower.as_str(),
            "chrome"
                | "chrome.exe"
                | "msedge"
                | "msedge.exe"
                | "brave"
                | "brave.exe"
                | "chromium"
                | "electron"
                | "code"
                | "code.exe"
        );
        let obs_req = ObservationRequest::snapshot(
            &TreeOptions {
                max_depth,
                ..TreeOptions::default()
            },
            deadline,
        );

        let mut snapshots = self
            .snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (agent_id.clone(), window_info.id.clone());
        let entry = snapshots
            .entry(key)
            .or_insert_with(|| SessionSnapshotEntry {
                engine: IncrementalDiffEngine::new(),
                hwnd,
                controls: HashMap::new(),
                snapshot_seq: 0,
            });
        entry.hwnd = hwnd;
        entry.snapshot_seq = entry.snapshot_seq.saturating_add(1);
        let snapshot_id = format!("s{}-{}", entry.snapshot_seq, hwnd);

        let mut structured: StructuredSnapshot = extract_structured_snapshot(
            &window_info.id,
            &window_info.app,
            Some(snapshot_id),
            &tree,
            max_depth,
            is_chromium,
            complete,
        );

        let walk_diag = diagnose_walk_thin_tree(
            &walk_stats,
            &obs_req,
            is_chromium,
            structured.controls.len(),
            complete,
        );
        if walk_diag.thin_tree && !structured.thin_tree {
            structured.thin_tree = true;
            structured.thin_tree_reason = walk_diag.reason.clone();
            structured.diagnostics = walk_diag;
        }

        let mut truncated_controls = false;
        if let Some(limit) = max_nodes {
            if structured.controls.len() > limit {
                structured.controls.truncate(limit);
                truncated_controls = true;
            }
        }

        // Persist latest control catalog for cu_hybrid_act ref_id resolution.
        entry.controls = structured
            .controls
            .iter()
            .map(|c| (c.ref_id.clone(), c.clone()))
            .collect();

        if reset_baseline || !incremental {
            entry.engine.reset();
        }
        let region_count = structured.regions.len();
        let control_count = structured.controls.len();
        let thin_tree = structured.thin_tree;
        let thin_tree_reason = structured.thin_tree_reason.clone();
        let diagnostics = structured.diagnostics.clone();

        let update: SnapshotUpdate = entry.engine.diff_and_commit(structured);
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

        ok_envelope(
            TOOL_STRUCTURED_SNAPSHOT,
            json!({
                "window_id": window_info.id,
                "hwnd": hwnd,
                "hwnd_hex": format!("0x{hwnd:x}"),
                "title": window_info.title,
                "app": window_info.app,
                "agent_id": agent_id,
                "incremental": incremental,
                "complete": complete,
                "nodes_observed": nodes_observed,
                "region_count": region_count,
                "control_count": control_count,
                "truncated_controls": truncated_controls,
                "thin_tree": thin_tree,
                "thin_tree_reason": thin_tree_reason,
                "diagnostics": diagnostics,
                "elapsed_ms": elapsed_ms,
                "update": update,
            }),
        )
    }

    fn handle_hybrid_act(&self, args: &Map<String, Value>) -> Value {
        let Some(window_query) = opt_str(args, "window") else {
            return err_envelope(
                TOOL_HYBRID_ACT,
                "INVALID_ARGS",
                "Missing required argument 'window'",
            );
        };
        let Some(action_str) = opt_str(args, "action") else {
            return err_envelope(
                TOOL_HYBRID_ACT,
                "INVALID_ARGS",
                "Missing required argument 'action'",
            );
        };

        let ref_id = opt_str(args, "ref_id").map(str::to_string);
        let control_name = opt_str(args, "control_name").map(str::to_string);
        let role = opt_str(args, "role").map(str::to_string);
        if ref_id.is_none() && control_name.is_none() {
            return err_envelope(
                TOOL_HYBRID_ACT,
                "INVALID_ARGS",
                "Provide either 'ref_id' (from cu_structured_snapshot) or 'control_name'.",
            );
        }

        let value = opt_str(args, "value").map(str::to_string);
        let amount = u32::try_from(opt_u64(args, "amount", 1).clamp(1, 100)).unwrap_or(1);
        let allow_physical_fallback = opt_bool(args, "allow_physical_fallback", false);
        let agent_id = opt_str(args, "agent_id").unwrap_or("default").to_string();
        let hub_pipe_override = opt_str(args, "hub_pipe").map(str::to_string);
        let timeout_ms = opt_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS).clamp(100, 60_000);

        let deadline = match Deadline::after(timeout_ms) {
            Ok(d) => d,
            Err(e) => return adapter_err_envelope(TOOL_HYBRID_ACT, &e),
        };

        let (window_info, hwnd) = match resolve_target_window(window_query, deadline) {
            Ok(found) => found,
            Err(e) => return adapter_err_envelope(TOOL_HYBRID_ACT, &e),
        };

        // Lookup stored control metadata when ref_id is provided.
        let stored_control: Option<UiControl> = if let Some(ref wanted_ref) = ref_id {
            let snapshots = self
                .snapshots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let found = snapshots
                .get(&(agent_id.clone(), window_info.id.clone()))
                .and_then(|entry| entry.controls.get(wanted_ref).cloned())
                .or_else(|| {
                    snapshots
                        .iter()
                        .find(|((aid, _), entry)| aid == &agent_id && entry.hwnd == hwnd)
                        .and_then(|(_, entry)| entry.controls.get(wanted_ref).cloned())
                });
            match found {
                Some(ctrl) => Some(ctrl),
                None => {
                    return err_envelope(
                        TOOL_HYBRID_ACT,
                        "STALE_REF",
                        format!(
                            "Ref '{wanted_ref}' not found in session for agent '{agent_id}' and window '{}'. Run cu_structured_snapshot first.",
                            window_info.id
                        ),
                    );
                }
            }
        } else {
            None
        };

        let hwnd_isize = match isize::try_from(hwnd) {
            Ok(v) => v,
            Err(_) => {
                return err_envelope(
                    TOOL_HYBRID_ACT,
                    "INVALID_ARGS",
                    format!("Window handle {hwnd} out of range"),
                );
            }
        };

        let uia_root = match root_from_hwnd(hwnd_isize, deadline) {
            Ok(el) => el,
            Err(e) => return adapter_err_envelope(TOOL_HYBRID_ACT, &e),
        };

        let search_name = stored_control
            .as_ref()
            .and_then(|c| c.name.as_deref())
            .or(control_name.as_deref());
        let search_role = stored_control
            .as_ref()
            .map(|c| c.role.as_str())
            .or(role.as_deref());

        let candidates =
            match collect_matching_elements(&uia_root, search_name, search_role, deadline) {
                Ok(list) => list,
                Err(e) => return adapter_err_envelope(TOOL_HYBRID_ACT, &e),
            };

        if candidates.is_empty() {
            return err_envelope(
                TOOL_HYBRID_ACT,
                "STALE_REF",
                format!(
                    "No live UIA control matched target (ref_id={ref_id:?}, name={search_name:?}, role={search_role:?}) in window '{}'.",
                    window_info.id
                ),
            );
        }

        // Narrow to the best matching candidate if stored bounds exist and multiple controls share a name/role.
        let target_element = select_best_candidate(
            &candidates,
            stored_control.as_ref().and_then(|c| c.bounds),
            hwnd,
            deadline,
        );
        let live_snap = capture_live_snapshot(&target_element, Some(hwnd), deadline);

        let effective_ref_id = ref_id.unwrap_or_else(|| {
            format!(
                "direct:{}:{}",
                search_role.unwrap_or("control"),
                search_name.unwrap_or("unnamed")
            )
        });

        let control_action = match action_str {
            "invoke" => ControlAction::Invoke,
            "expand" => ControlAction::Expand,
            "collapse" => ControlAction::Collapse,
            "set_value" => {
                let Some(text) = value else {
                    return err_envelope(
                        TOOL_HYBRID_ACT,
                        "INVALID_ARGS",
                        "action='set_value' requires 'value' string",
                    );
                };
                ControlAction::SetValue { value: text }
            }
            "toggle" => {
                let target = match value
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("true" | "1" | "on" | "checked") => Some(true),
                    Some("false" | "0" | "off" | "unchecked") => Some(false),
                    _ => None,
                };
                ControlAction::Toggle { target }
            }
            "select" => ControlAction::SelectItem,
            "scroll" => ControlAction::Scroll {
                direction: parse_direction(value.as_deref()),
                amount,
            },
            other => {
                return err_envelope(
                    TOOL_HYBRID_ACT,
                    "INVALID_ARGS",
                    format!("Unsupported action '{other}'"),
                );
            }
        };

        let config = HybridExecutorConfig {
            fallback_policy: if allow_physical_fallback {
                PhysicalFallbackPolicy::AllowWithGuard
            } else {
                PhysicalFallbackPolicy::Deny
            },
            ..HybridExecutorConfig::default()
        };
        let mut executor = HybridExecutor::new(config);
        executor.set_lock_manager(Arc::clone(&self.locks), agent_id.clone());

        if let Some(ctrl) = &stored_control {
            // Preserve the snapshot's observed name & bounds so HybridExecutor's StaleRef
            // validator catches moved/mutated controls since cu_structured_snapshot.
            let fp = ElementFingerprint {
                ref_id: effective_ref_id.clone(),
                hwnd: live_snap.hwnd.or(Some(hwnd)),
                runtime_id: live_snap.runtime_id.clone(),
                control_type: live_snap.control_type.clone(),
                automation_id: live_snap.automation_id.clone(),
                name: ctrl.name.clone().or_else(|| live_snap.name.clone()),
                bounds: ctrl.bounds.or(live_snap.bounds),
            };
            executor.register_fingerprint(fp);
        } else {
            executor.register_element(&effective_ref_id, &target_element, Some(hwnd), deadline);
        }

        let _cross_interface_lease =
            match agent_desktop_windows::control::InterprocessActionMutex::acquire(deadline) {
                Ok(lease) => lease,
                Err(error) => return adapter_err_envelope(TOOL_HYBRID_ACT, &error),
            };

        // Publish activity only after the shared action lock has been acquired,
        // so a lock timeout cannot leave a cursor stuck in an active state.
        let cursor_state = match action_str {
            "set_value" => AgentCursorState::Typing,
            _ => AgentCursorState::Clicking,
        };
        let cursor_updated = self.try_update_hub_cursor(
            hub_pipe_override.as_deref(),
            &agent_id,
            live_snap.bounds.as_ref(),
            cursor_state,
            Some(hwnd),
        );

        let exec_result = executor.execute(
            &effective_ref_id,
            &target_element,
            &control_action,
            None,
            Some(hwnd),
            deadline,
        );

        if cursor_updated {
            let _ = self.try_update_hub_cursor(
                hub_pipe_override.as_deref(),
                &agent_id,
                live_snap.bounds.as_ref(),
                AgentCursorState::Idle,
                Some(hwnd),
            );
        }

        match exec_result {
            Ok(res) => ok_envelope(
                TOOL_HYBRID_ACT,
                json!({
                    "window_id": window_info.id,
                    "hwnd": hwnd,
                    "agent_id": agent_id,
                    "ref_id": res.ref_id,
                    "action": action_str,
                    "verdict": res.verdict,
                    "layer_used": res.layer,
                    "pattern_used": res.pattern,
                    "validate_ms": res.metrics.validate_ms,
                    "act_ms": res.metrics.act_ms,
                    "verify_ms": res.metrics.verify_ms,
                    "total_ms": res.metrics.total_ms,
                    "cursor_updated": cursor_updated,
                    "verification": res.verification,
                }),
            ),
            Err(e) => adapter_err_envelope(TOOL_HYBRID_ACT, &e),
        }
    }

    fn handle_multicursor_hub(&self, args: &Map<String, Value>) -> Value {
        let Some(action) = opt_str(args, "action") else {
            return err_envelope(
                TOOL_MULTICURSOR_HUB,
                "INVALID_ARGS",
                "Missing required argument 'action'",
            );
        };

        match action {
            "start" => {
                let enable_overlay = opt_bool(args, "enable_overlay", true);
                let pipe_name = opt_str(args, "pipe_name")
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let session = opt_str(args, "session")
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("mcp-{}", std::process::id()));
                        hub_pipe_name(Some(&session))
                    });

                let mut guard = self
                    .hub
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(existing) = guard.as_ref() {
                    let agents = existing.hub.active_agents();
                    return ok_envelope(
                        TOOL_MULTICURSOR_HUB,
                        json!({
                            "running": true,
                            "already_running": true,
                            "pipe_name": existing.hub.pipe_name(),
                            "enable_overlay": existing.enable_overlay,
                            "active_agents": agents,
                        }),
                    );
                }

                let cfg = MultiCursorHubConfig {
                    pipe_name,
                    enable_overlay,
                    ..MultiCursorHubConfig::default()
                };
                match MultiCursorHub::start(cfg) {
                    Ok(hub) => {
                        let actual_pipe = hub.pipe_name().to_string();
                        let agents = hub.active_agents();
                        *guard = Some(ManagedHub {
                            hub,
                            enable_overlay,
                        });
                        ok_envelope(
                            TOOL_MULTICURSOR_HUB,
                            json!({
                                "running": true,
                                "already_running": false,
                                "pipe_name": actual_pipe,
                                "enable_overlay": enable_overlay,
                                "active_agents": agents,
                            }),
                        )
                    }
                    Err(e) => adapter_err_envelope(TOOL_MULTICURSOR_HUB, &e),
                }
            }
            "stop" => {
                let mut guard = self
                    .hub
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let stopped = guard.take().is_some();
                ok_envelope(
                    TOOL_MULTICURSOR_HUB,
                    json!({
                        "running": false,
                        "stopped": stopped,
                    }),
                )
            }
            "status" => {
                let guard = self
                    .hub
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match guard.as_ref() {
                    Some(managed) => ok_envelope(
                        TOOL_MULTICURSOR_HUB,
                        json!({
                            "running": true,
                            "pipe_name": managed.hub.pipe_name(),
                            "enable_overlay": managed.enable_overlay,
                            "active_agents": managed.hub.active_agents(),
                        }),
                    ),
                    None => ok_envelope(
                        TOOL_MULTICURSOR_HUB,
                        json!({
                            "running": false,
                            "pipe_name": Value::Null,
                            "enable_overlay": false,
                            "active_agents": [],
                        }),
                    ),
                }
            }
            "register_agent" => {
                let Some(agent_id) = opt_str(args, "agent_id") else {
                    return err_envelope(
                        TOOL_MULTICURSOR_HUB,
                        "INVALID_ARGS",
                        "action='register_agent' requires 'agent_id'",
                    );
                };
                let agent_name = opt_str(args, "agent_name").unwrap_or(agent_id);
                let cursor_color = opt_str(args, "cursor_color").map(str::to_string);

                let pipe_name = opt_str(args, "pipe_name").map(str::to_string).or_else(|| {
                    let guard = self
                        .hub
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.as_ref().map(|m| m.hub.pipe_name().to_string())
                });

                let Some(pipe) = pipe_name else {
                    return err_envelope(
                        TOOL_MULTICURSOR_HUB,
                        "HUB_NOT_RUNNING",
                        "No MultiCursorHub is running in this MCP session. Call cu_multicursor_hub with action='start' first or pass 'pipe_name'.",
                    );
                };

                let mut client = match MultiCursorClient::connect(&pipe, Duration::from_secs(2)) {
                    Ok(c) => c,
                    Err(e) => return adapter_err_envelope(TOOL_MULTICURSOR_HUB, &e),
                };
                match client.register(agent_id, agent_name, cursor_color) {
                    Ok(agent) => {
                        let mut profiles = self
                            .agent_profiles
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        profiles.insert(
                            agent.agent_id.clone(),
                            (agent.agent_name.clone(), Some(agent.cursor_color.clone())),
                        );
                        ok_envelope(
                            TOOL_MULTICURSOR_HUB,
                            json!({
                                "pipe_name": pipe,
                                "agent": agent,
                            }),
                        )
                    }
                    Err(e) => adapter_err_envelope(TOOL_MULTICURSOR_HUB, &e),
                }
            }
            other => err_envelope(
                TOOL_MULTICURSOR_HUB,
                "INVALID_ARGS",
                format!("Unsupported cu_multicursor_hub action '{other}'"),
            ),
        }
    }

    fn try_update_hub_cursor(
        &self,
        hub_pipe_override: Option<&str>,
        agent_id: &str,
        bounds: Option<&Rect>,
        state: AgentCursorState,
        target_hwnd: Option<u64>,
    ) -> bool {
        let pipe_name = hub_pipe_override.map(str::to_string).or_else(|| {
            let guard = self
                .hub
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_ref().map(|m| m.hub.pipe_name().to_string())
        });
        let Some(pipe) = pipe_name else {
            return false;
        };
        let (x, y) = bounds
            .and_then(dpi_calibrated_center)
            .map_or((0.0, 0.0), |pt| (pt.x, pt.y));

        let Ok(mut client) = MultiCursorClient::connect(&pipe, Duration::from_millis(500)) else {
            return false;
        };
        if client
            .update_cursor(agent_id, x, y, state, target_hwnd)
            .is_ok()
        {
            return true;
        }
        // Only auto-register when the hub does not yet know this agent, preserving
        // any custom agent_name and cursor_color cached from cu_multicursor_hub.
        let (cached_name, cached_color) = {
            let profiles = self
                .agent_profiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            profiles
                .get(agent_id)
                .cloned()
                .unwrap_or_else(|| (agent_id.to_string(), None))
        };
        let _ = client.register(agent_id, cached_name, cached_color);
        client
            .update_cursor(agent_id, x, y, state, target_hwnd)
            .is_ok()
    }
}

#[cfg(target_os = "windows")]
fn select_best_candidate(
    candidates: &[UIAElement],
    expected_bounds: Option<Rect>,
    hwnd: u64,
    deadline: Deadline,
) -> UIAElement {
    if candidates.len() <= 1 {
        return candidates[0].clone();
    }
    let Some(exp) = expected_bounds else {
        return candidates[0].clone();
    };
    let exp_cx = exp.x + exp.width / 2.0;
    let exp_cy = exp.y + exp.height / 2.0;

    let mut best_idx = 0usize;
    let mut best_dist = f64::INFINITY;
    for (idx, el) in candidates.iter().enumerate() {
        let snap = capture_live_snapshot(el, Some(hwnd), deadline);
        if let Some(b) = snap.bounds {
            let cx = b.x + b.width / 2.0;
            let cy = b.y + b.height / 2.0;
            let dist = (cx - exp_cx).hypot(cy - exp_cy);
            if dist < best_dist {
                best_dist = dist;
                best_idx = idx;
            }
        }
    }
    candidates[best_idx].clone()
}
