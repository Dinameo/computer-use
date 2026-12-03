//! `cu` command group: the Phase 1 core/windows pipeline wired into the CLI.
//!
//! - `cu windows` reads the top-level window inventory through `SystemOps`.
//! - `cu snapshot` runs the product snapshot path, projects the tree into the
//!   two-layer `StructuredSnapshot` (`regions`/`controls`, `thin_tree`), and
//!   optionally emits an `IncrementalDiffEngine` update against a temp-dir
//!   cache keyed by session and window.
//! - `cu act` resolves a persisted `@ref`, executes it through the Windows
//!   `HybridExecutor` (stale-ref validation + semantic pattern + verify), and
//!   optionally publishes a cursor update to a running `cu hub`.
//! - `cu hub` starts the Windows multi-cursor Named Pipe hub and overlay.

use std::time::Instant;

use agent_desktop_core::{
    AdapterError, AppError, Deadline, ErrorCode, IncrementalDiffEngine, PlatformAdapter,
    SnapshotSurface, StructuredSnapshot, TreeOptions, WindowFilter, WindowInfo,
    context::CommandContext,
};
use serde_json::{Value, json};

use crate::cli_args::cu::{CuAction, CuArgs, CuHubArgs, CuOcrArgs, CuSnapshotArgs, CuWindowsArgs};

pub(crate) fn dispatch(
    args: CuArgs,
    adapter: &dyn PlatformAdapter,
    context: &CommandContext,
) -> Result<Value, AppError> {
    match args.action {
        CuAction::Windows(args) => windows(args, adapter),
        CuAction::Snapshot(args) => snapshot(args, adapter, context),
        CuAction::Act(args) => act(args, adapter, context),
        CuAction::Hub(args) => hub(args, context),
        CuAction::Ocr(args) => ocr(args),
    }
}

fn ocr(args: CuOcrArgs) -> Result<Value, AppError> {
    #[cfg(target_os = "windows")]
    {
        use agent_desktop_core::{OcrRequest, Rect};
        use agent_desktop_windows::ocr::{capture_crop, recognize};
        let parts: Vec<f64> = args
            .bounds
            .split(',')
            .map(str::trim)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| {
                AppError::invalid_input(
                    "--bounds must be four comma-separated numbers: x,y,width,height",
                )
            })?;
        if parts.len() != 4 {
            return Err(AppError::invalid_input(
                "--bounds must be four comma-separated numbers: x,y,width,height",
            ));
        }
        let bounds = Rect {
            x: parts[0],
            y: parts[1],
            width: parts[2],
            height: parts[3],
        };
        let request = OcrRequest {
            bounds,
            upscale_factor: args.upscale,
            language: args.language.clone(),
        };
        let deadline = Deadline::after(args.timeout_ms)?;
        let frame = capture_crop(request.bounds, request.upscale_factor, deadline)?;
        let result = recognize(
            &frame,
            request.bounds,
            request.upscale_factor,
            request.language.as_deref(),
            deadline,
        )?;
        Ok(serde_json::to_value(result)?)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = args;
        Err(AppError::invalid_input(
            "cu ocr is supported only on Windows",
        ))
    }
}

fn windows(args: CuWindowsArgs, adapter: &dyn PlatformAdapter) -> Result<Value, AppError> {
    let deadline = Deadline::after(args.timeout_ms)?;
    let listed = adapter.list_windows(&WindowFilter::default(), deadline)?;
    let needle = args
        .title
        .as_deref()
        .map(|title| title.to_ascii_lowercase());
    let windows: Vec<Value> = listed
        .iter()
        .filter(|window| match needle.as_deref() {
            Some(needle) => window.title.to_ascii_lowercase().contains(needle),
            None => true,
        })
        .map(window_json)
        .collect();
    Ok(json!({
        "count": windows.len(),
        "windows": windows,
    }))
}

fn snapshot(
    args: CuSnapshotArgs,
    adapter: &dyn PlatformAdapter,
    context: &CommandContext,
) -> Result<Value, AppError> {
    let (window, _deadline) = resolve_target_window(adapter, &args.window, args.timeout_ms)?;
    let opts = TreeOptions {
        max_depth: args.max_depth,
        include_bounds: true,
        interactive_only: false,
        compact: false,
        surface: SnapshotSurface::Window,
        skeleton: false,
        force_renderer_accessibility: false,
    };
    let result = agent_desktop_core::snapshot::run_with_context(
        adapter,
        &opts,
        &agent_desktop_core::snapshot::SnapshotTarget {
            app_name: None,
            window_id: Some(&window.id),
        },
        context,
        args.timeout_ms,
    )?;

    let started = Instant::now();
    let chromium = agent_desktop_windows::tree::chromium::is_chromium_for_snapshot(
        &window.app,
        result.is_chromium_root,
    );
    let mut structured = result.to_structured_snapshot(args.max_depth, chromium);
    if chromium && structured.thin_tree {
        let origin = window
            .bounds
            .map_or((0.0, 0.0), |bounds| (bounds.x, bounds.y));
        agent_desktop_windows::tree::cdp::apply_cdp_fallback(
            &mut structured,
            &agent_desktop_windows::tree::cdp::CdpOptions {
                allow_cdp_fallback: args.allow_cdp_fallback,
                cdp_port: args.cdp_port,
                cdp_url: args.cdp_url.clone(),
            },
            &window.title,
            args.max_depth,
            std::time::Duration::from_millis(args.timeout_ms),
            1.0,
            origin,
        );
    }
    let mut truncated = false;
    if let Some(max_nodes) = args.max_nodes {
        truncated = cap_controls(&mut structured, max_nodes);
    }
    let extract_ms = started.elapsed().as_secs_f64() * 1000.0;
    let controls_total = structured.controls.len();

    if args.diff {
        normalize_region_hashes_for_diff(&mut structured);
        let cache = diff_cache_path(context.session_id(), &window.id);
        let previous = read_cached_snapshot(&cache);
        let mut engine = IncrementalDiffEngine::new();
        if let Some(previous) = previous {
            let _ = engine.diff_and_commit(previous);
        }
        let update = engine.diff_and_commit(structured.clone());
        write_cached_snapshot(&cache, &structured);
        let payload_bytes = serde_json::to_vec(&update)?.len();
        return Ok(json!({
            "mode": "diff",
            "window": window_json(&window),
            "app": structured.app,
            "snapshot_id": structured.snapshot_id,
            "ref_count": result.refmap.len(),
            "regions": structured.regions.len(),
            "controls": controls_total,
            "truncated": truncated,
            "extract_ms": extract_ms,
            "payload_bytes": payload_bytes,
            "update": update,
        }));
    }

    let payload_bytes = serde_json::to_vec(&structured)?.len();
    let mut body = serde_json::to_value(&structured)?;
    body["mode"] = json!("full");
    body["window"] = window_json(&window);
    body["hwnd"] = json!(hwnd_of(&window));
    body["ref_count"] = json!(result.refmap.len());
    body["truncated"] = json!(truncated);
    body["extract_ms"] = json!(extract_ms);
    body["payload_bytes"] = json!(payload_bytes);
    Ok(body)
}

fn resolve_target_window(
    adapter: &dyn PlatformAdapter,
    target: &str,
    timeout_ms: u64,
) -> Result<(WindowInfo, Deadline), AppError> {
    let deadline = Deadline::after(timeout_ms)?;
    let listed = adapter.list_windows(&WindowFilter::default(), deadline)?;
    let wanted_hwnd = parse_hwnd(target);
    let needle = target.to_ascii_lowercase();
    let matches: Vec<&WindowInfo> = listed
        .iter()
        .filter(|window| match wanted_hwnd {
            Some(hwnd) => hwnd_of(window) == Some(hwnd),
            None => window.id == target || window.title.to_ascii_lowercase().contains(&needle),
        })
        .collect();

    match matches.len() {
        0 => Err(AdapterError::new(
            ErrorCode::WindowNotFound,
            format!("No window matches '{target}'"),
        )
        .with_suggestion("Run `agent-desktop cu windows` to list available windows.")
        .into()),
        1 => Ok((matches[0].clone(), deadline)),
        _ => {
            let candidates: Vec<String> = matches
                .iter()
                .take(8)
                .map(|window| format!("{} ({})", window.title, window.id))
                .collect();
            Err(AdapterError::new(
                ErrorCode::InvalidArgs,
                format!("'{target}' matches more than one window"),
            )
            .with_suggestion("Pass a numeric hwnd or a more specific title substring.")
            .with_details(json!({ "kind": "ambiguous_window", "candidates": candidates }))
            .into())
        }
    }
}

fn window_json(window: &WindowInfo) -> Value {
    json!({
        "id": window.id,
        "hwnd": hwnd_of(window),
        "title": window.title,
        "pid": window.pid.get(),
        "app": window.app,
        "bounds": window.bounds,
    })
}

fn hwnd_of(window: &WindowInfo) -> Option<u64> {
    window
        .id
        .strip_prefix("w-")
        .and_then(|raw| raw.parse::<u64>().ok())
}

fn parse_hwnd(target: &str) -> Option<u64> {
    let trimmed = target.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok();
    }
    trimmed.parse::<u64>().ok()
}

fn cap_controls(structured: &mut StructuredSnapshot, max_nodes: usize) -> bool {
    let total = structured.regions.len() + structured.controls.len();
    if total <= max_nodes {
        return false;
    }
    let allowed_controls = max_nodes.saturating_sub(structured.regions.len());
    if structured.controls.len() > allowed_controls {
        structured.controls.truncate(allowed_controls);
    }
    true
}

fn diff_cache_path(session: Option<&str>, window_id: &str) -> std::path::PathBuf {
    let session = sanitize_cache_component(session.unwrap_or("default"));
    let window = sanitize_cache_component(window_id);
    let base = std::env::var_os("AGENT_DESKTOP_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("agent-desktop-cu-diff")
        .join(format!("{session}-{window}.json"))
}

/// Recomputes each region's `content_hash` without the ephemeral `@<snapshot_id>:`
/// prefix on control refs so two consecutive CLI snapshots of an unchanged window
/// produce matching region hashes for `IncrementalDiffEngine`.
fn normalize_region_hashes_for_diff(structured: &mut StructuredSnapshot) {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn fnv_bytes(hash: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(FNV_PRIME);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(FNV_PRIME);
    }

    fn fnv_opt_str(hash: &mut u64, value: Option<&str>) {
        match value {
            Some(s) => {
                fnv_bytes(hash, &[1]);
                fnv_bytes(hash, s.as_bytes());
            }
            None => fnv_bytes(hash, &[0]),
        }
    }

    fn fnv_rect(hash: &mut u64, rect: Option<agent_desktop_core::Rect>) {
        match rect {
            Some(r) => {
                fnv_bytes(hash, &[1]);
                for v in [r.x, r.y, r.width, r.height] {
                    let quantized = (v * 100.0).round() as i64;
                    fnv_bytes(hash, &quantized.to_le_bytes());
                }
            }
            None => fnv_bytes(hash, &[0]),
        }
    }

    fn local_ref_key(ref_id: &str) -> &str {
        ref_id.rsplit_once(':').map_or(ref_id, |(_, local)| local)
    }

    for region in &mut structured.regions {
        let mut hash = FNV_OFFSET;
        fnv_bytes(&mut hash, region.region_id.as_bytes());
        fnv_bytes(&mut hash, region.role.as_bytes());
        fnv_opt_str(&mut hash, region.name.as_deref());
        fnv_rect(&mut hash, region.bounds);

        for ctrl in structured
            .controls
            .iter()
            .filter(|c| c.region_id == region.region_id)
        {
            fnv_bytes(&mut hash, local_ref_key(&ctrl.ref_id).as_bytes());
            fnv_bytes(&mut hash, ctrl.role.as_bytes());
            fnv_opt_str(&mut hash, ctrl.name.as_deref());
            fnv_opt_str(&mut hash, ctrl.value.as_deref());
            for state in &ctrl.states {
                fnv_bytes(&mut hash, state.as_bytes());
            }
            fnv_bytes(&mut hash, &[0xfe]);
            for action in &ctrl.available_actions {
                fnv_bytes(&mut hash, action.as_bytes());
            }
            fnv_bytes(&mut hash, &[0xfd]);
            fnv_rect(&mut hash, ctrl.bounds);
        }

        region.content_hash = hash;
    }
}

fn sanitize_cache_component(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect()
}

fn read_cached_snapshot(path: &std::path::Path) -> Option<StructuredSnapshot> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_cached_snapshot(path: &std::path::Path, snapshot: &StructuredSnapshot) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    if let Ok(bytes) = serde_json::to_vec(snapshot) {
        let _ = std::fs::write(path, bytes);
    }
}

#[cfg(target_os = "windows")]
fn act(
    args: crate::cli_args::cu::CuActArgs,
    adapter: &dyn PlatformAdapter,
    context: &CommandContext,
) -> Result<Value, AppError> {
    use agent_desktop_windows::control::HybridExecutor;
    use agent_desktop_windows::tree::element::uia_element;

    let (window, deadline) = resolve_target_window(adapter, &args.window, args.timeout_ms)?;
    let _interprocess_lease =
        agent_desktop_windows::control::InterprocessActionMutex::acquire(deadline)?;
    let store = agent_desktop_core::RefStore::for_session(context.session_id())?;
    let entry = store.load_ref(&args.ref_id)?;
    let handle = agent_desktop_core::refs::resolve_saved_ref::resolve_saved_ref(
        adapter, &entry, deadline, None,
    )?;
    let element = uia_element(&handle)?;
    let hwnd = hwnd_of(&window);

    let control = control_action(&args)?;
    let mut executor = if args.allow_physical_fallback {
        HybridExecutor::allow_physical_with_guard()
    } else {
        HybridExecutor::headless()
    };
    let _ = executor.register_element(&args.ref_id, element, hwnd, deadline);
    let result = executor.execute(&args.ref_id, element, &control, None, hwnd, deadline)?;

    let mut body = serde_json::to_value(&result)?;
    body["action"] = json!(action_label(args.action));
    body["window"] = window_json(&window);
    body["engine"] = json!("hybrid_executor");
    body["validate_ms"] = json!(result.metrics.validate_ms);
    body["act_ms"] = json!(result.metrics.act_ms);
    body["verify_ms"] = json!(result.metrics.verify_ms);
    body["total_ms"] = json!(result.metrics.total_ms);
    attach_cursor(&mut body, &args, context, &entry, hwnd);
    attach_payload_bytes(&mut body)?;
    Ok(body)
}

/// Adds the serialized size of the complete `cu act` data object, including
/// the `payload_bytes` field itself. Iteration accounts for the decimal digits
/// in the value while excluding the outer `{ "ok", "data" }` response envelope.
#[cfg(target_os = "windows")]
fn attach_payload_bytes(body: &mut Value) -> Result<(), AppError> {
    let mut payload_bytes = 0usize;
    loop {
        body["payload_bytes"] = json!(payload_bytes);
        let measured = serde_json::to_vec(body)?.len();
        if measured == payload_bytes {
            return Ok(());
        }
        payload_bytes = measured;
    }
}

#[cfg(target_os = "windows")]
fn control_action(
    args: &crate::cli_args::cu::CuActArgs,
) -> Result<agent_desktop_core::ControlAction, AppError> {
    use agent_desktop_core::ControlAction;

    use crate::cli_args::cu::CuActionKind;

    Ok(match args.action {
        CuActionKind::Invoke => ControlAction::Invoke,
        CuActionKind::Expand => ControlAction::Expand,
        CuActionKind::Collapse => ControlAction::Collapse,
        CuActionKind::SetValue => {
            let value = args.value.clone().ok_or_else(|| {
                AppError::invalid_input_with_suggestion(
                    "--action set-value requires --value",
                    "Pass the text to write with --value.",
                )
            })?;
            ControlAction::SetValue { value }
        }
        CuActionKind::Toggle => ControlAction::Toggle {
            target: match args.value.as_deref() {
                None => None,
                Some("true") | Some("1") => Some(true),
                Some("false") | Some("0") => Some(false),
                Some(_) => {
                    return Err(AppError::invalid_input_with_suggestion(
                        "--value for --action toggle must be true or false",
                        "Omit --value to flip the current state.",
                    ));
                }
            },
        },
        CuActionKind::Select => ControlAction::SelectItem,
        CuActionKind::Scroll => ControlAction::Scroll {
            direction: args.direction.to_core(),
            amount: args.amount,
        },
    })
}

#[cfg(target_os = "windows")]
fn attach_cursor(
    body: &mut Value,
    args: &crate::cli_args::cu::CuActArgs,
    context: &CommandContext,
    entry: &agent_desktop_core::RefEntry,
    hwnd: Option<u64>,
) {
    use std::time::Duration;

    use agent_desktop_core::multi_agent::{AgentCursorState, hub_pipe_name};
    use agent_desktop_windows::multi_cursor::MultiCursorClient;

    if args.hub_pipe.is_none() && args.agent.is_none() {
        return;
    }
    let agent = args
        .agent
        .clone()
        .or_else(|| context.agent_id().map(str::to_owned));
    let Some(agent) = agent else {
        body["cursor_error"] = json!("--agent or --agent-id is required for hub updates");
        return;
    };
    let pipe = args
        .hub_pipe
        .clone()
        .unwrap_or_else(|| hub_pipe_name(context.session_id()));
    let (x, y) = entry
        .geometry
        .bounds
        .map(|bounds| {
            (
                bounds.x + bounds.width / 2.0,
                bounds.y + bounds.height / 2.0,
            )
        })
        .unwrap_or((0.0, 0.0));

    match MultiCursorClient::connect(&pipe, Duration::from_millis(500)) {
        Ok(mut client) => {
            let _ = client.register(agent.clone(), agent.clone(), None);
            match client.update_cursor(agent, x, y, AgentCursorState::Clicking, hwnd) {
                Ok(info) => {
                    body["cursor"] = serde_json::to_value(&info).unwrap_or(Value::Null);
                }
                Err(error) => body["cursor_error"] = json!(error.to_string()),
            }
        }
        Err(error) => body["cursor_error"] = json!(error.to_string()),
    }
}

#[cfg(not(target_os = "windows"))]
fn act(
    _args: crate::cli_args::cu::CuActArgs,
    _adapter: &dyn PlatformAdapter,
    _context: &CommandContext,
) -> Result<Value, AppError> {
    Err(AdapterError::not_supported("cu act").into())
}

#[cfg(target_os = "windows")]
fn hub(args: CuHubArgs, context: &CommandContext) -> Result<Value, AppError> {
    use std::time::Duration;

    use agent_desktop_core::multi_agent::hub_pipe_name;
    use agent_desktop_windows::multi_cursor::{MultiCursorHub, MultiCursorHubConfig};

    let pipe = args
        .pipe
        .clone()
        .unwrap_or_else(|| hub_pipe_name(context.session_id()));
    let config = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        agent_ttl: Duration::from_millis(args.ttl_ms),
        enable_overlay: !args.no_overlay,
        ..MultiCursorHubConfig::default()
    };
    let hub = MultiCursorHub::start(config)?;
    let started_agents = hub.active_agents().len();
    if args.duration_ms > 0 {
        std::thread::sleep(Duration::from_millis(args.duration_ms));
    }
    let pipe_name = hub.pipe_name().to_owned();
    let stopped_agents = hub.active_agents().len();
    let physical_holder = hub.current_physical_holder();
    hub.stop();
    Ok(json!({
        "status": "stopped",
        "pipe": pipe_name,
        "overlay": !args.no_overlay,
        "ttl_ms": args.ttl_ms,
        "duration_ms": args.duration_ms,
        "agents_at_start": started_agents,
        "agents_at_stop": stopped_agents,
        "physical_holder": physical_holder,
        "note": "Increase --duration-ms to keep the hub alive; 0 starts and stops it immediately.",
    }))
}

#[cfg(not(target_os = "windows"))]
fn hub(_args: CuHubArgs, _context: &CommandContext) -> Result<Value, AppError> {
    Err(AdapterError::not_supported("cu hub").into())
}

#[cfg(target_os = "windows")]
fn action_label(action: crate::cli_args::cu::CuActionKind) -> &'static str {
    use crate::cli_args::cu::CuActionKind;
    match action {
        CuActionKind::Invoke => "invoke",
        CuActionKind::SetValue => "set-value",
        CuActionKind::Toggle => "toggle",
        CuActionKind::Select => "select",
        CuActionKind::Expand => "expand",
        CuActionKind::Collapse => "collapse",
        CuActionKind::Scroll => "scroll",
    }
}
