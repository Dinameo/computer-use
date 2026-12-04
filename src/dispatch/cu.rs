//! `cu` command group: the Phase 1 core/windows pipeline wired into the CLI.
//!
//! - `cu windows` reads the top-level window inventory through `SystemOps`.
//! - `cu snapshot` runs the product snapshot path, projects the tree into the
//!   two-layer `StructuredSnapshot` (`regions`/`controls`, `thin_tree`), and
//!   optionally emits a 0-disk-write `compute_update` delta when unchanged.
//! - `cu act` resolves a persisted `@ref` via the 6-tier `TargetResolver`
//!   under a per-HWND `WindowActionMutex`, validates capture-time geometry
//!   against `HybridExecutor`, and guards `MultiCursorHub` cursor state via RAII.
//! - `cu hub` starts the Windows multi-cursor Named Pipe hub and overlay.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::time::Instant;

use agent_desktop_core::{
    ActionOps, AdapterError, AppError, DEFAULT_FULL_FALLBACK_THRESHOLD, Deadline, ErrorCode,
    ImageBuffer, InputOps, InteractionLease, ObservationOps, ObservationRequest, ObservationRoot,
    ObservedTree, PlatformAdapter, ProcessIdentity, RefStore, ScreenshotTarget, SnapshotSurface,
    SnapshotUpdate, StructuredSnapshot, SystemOps, TreeOptions, WindowFilter, WindowInfo,
    context::CommandContext, snapshot::incremental_diff::compute_update,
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

/// Adapter wrapper that avoids a redundant `EnumWindows` call inside
/// `agent_desktop_core::snapshot` once `resolve_target_window_fast` has
/// already resolved the target `WindowInfo`.
struct SingleWindowSnapshotAdapter<'a> {
    inner: &'a dyn PlatformAdapter,
    window: &'a WindowInfo,
}

impl ObservationOps for SingleWindowSnapshotAdapter<'_> {
    fn is_application_surface(&self, surface: SnapshotSurface) -> bool {
        self.inner.is_application_surface(surface)
    }

    fn surface_window(
        &self,
        app: &agent_desktop_core::AppInfo,
        surface: SnapshotSurface,
        deadline: Deadline,
    ) -> Result<Option<WindowInfo>, AdapterError> {
        self.inner.surface_window(app, surface, deadline)
    }

    fn recorded_surface_window(
        &self,
        process: ProcessIdentity,
        window_id: &str,
        surface: SnapshotSurface,
        deadline: Deadline,
    ) -> Result<Option<WindowInfo>, AdapterError> {
        self.inner
            .recorded_surface_window(process, window_id, surface, deadline)
    }

    fn retains_element_tokens(&self) -> bool {
        self.inner.retains_element_tokens()
    }

    fn observe_tree(
        &self,
        root: ObservationRoot<'_>,
        request: &ObservationRequest,
    ) -> Result<ObservedTree, AdapterError> {
        self.inner.observe_tree(root, request)
    }

    fn list_windows(
        &self,
        filter: &WindowFilter,
        deadline: Deadline,
    ) -> Result<Vec<WindowInfo>, AdapterError> {
        if filter.app.is_none() && !filter.focused_only {
            return Ok(vec![self.window.clone()]);
        }
        self.inner.list_windows(filter, deadline)
    }

    fn query_app_inventory(
        &self,
        query: agent_desktop_core::AppInventoryQuery<'_>,
        deadline: Deadline,
    ) -> Result<agent_desktop_core::AppInventory, AdapterError> {
        self.inner.query_app_inventory(query, deadline)
    }
}

impl ActionOps for SingleWindowSnapshotAdapter<'_> {}
impl InputOps for SingleWindowSnapshotAdapter<'_> {}

impl SystemOps for SingleWindowSnapshotAdapter<'_> {
    fn acquire_interaction_lease(&self, deadline: Deadline) -> Result<InteractionLease, AdapterError> {
        self.inner.acquire_interaction_lease(deadline)
    }

    fn activate_renderer_accessibility(
        &self,
        process: ProcessIdentity,
        lease: &InteractionLease,
    ) -> Result<(), AdapterError> {
        self.inner.activate_renderer_accessibility(process, lease)
    }

    fn screenshot(
        &self,
        target: ScreenshotTarget,
        deadline: Deadline,
    ) -> Result<ImageBuffer, AdapterError> {
        self.inner.screenshot(target, deadline)
    }
}

fn project_structured_snapshot(
    window: &WindowInfo,
    result: &agent_desktop_core::snapshot::SnapshotResult,
    args: &CuSnapshotArgs,
) -> (StructuredSnapshot, bool, f64) {
    let started = Instant::now();
    #[cfg(target_os = "windows")]
    let chromium = agent_desktop_windows::tree::chromium::is_chromium_for_snapshot(
        &window.app,
        result.is_chromium_root,
    );
    #[cfg(not(target_os = "windows"))]
    let chromium = result.is_chromium_root;

    let mut structured = result.to_structured_snapshot(args.max_depth, chromium);
    #[cfg(target_os = "windows")]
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
    (structured, truncated, extract_ms)
}

fn snapshot(
    args: CuSnapshotArgs,
    adapter: &dyn PlatformAdapter,
    context: &CommandContext,
) -> Result<Value, AppError> {
    let (window, deadline) = resolve_target_window_fast(adapter, &args.window, args.timeout_ms)?;
    let single_window_adapter = SingleWindowSnapshotAdapter {
        inner: adapter,
        window: &window,
    };
    let opts = TreeOptions {
        max_depth: args.max_depth,
        include_bounds: true,
        interactive_only: false,
        compact: false,
        surface: SnapshotSurface::Window,
        skeleton: false,
        force_renderer_accessibility: false,
    };

    if args.diff {
        let result = agent_desktop_core::snapshot::build(
            &single_window_adapter,
            &opts,
            None,
            Some(&window.id),
            deadline,
        )?;
        let (mut structured, truncated, extract_ms) =
            project_structured_snapshot(&window, &result, &args);
        let controls_total = structured.controls.len();

        normalize_region_hashes_for_diff(&mut structured);
        let cache = diff_cache_path(context.session_id(), &window.id);
        let previous = read_cached_snapshot(&cache);
        let mut update = compute_update(
            previous.as_ref(),
            &structured,
            DEFAULT_FULL_FALLBACK_THRESHOLD,
        );

        // Short-circuit 0-Disk-Write when the window is unchanged (`changed_regions == 0`):
        // preserves existing `@<base_snapshot_id>:eN` refs in RefStore and skips `%TEMP%` I/O.
        if let SnapshotUpdate::Delta {
            ref mut snapshot_id,
            ref base_snapshot_id,
            ref delta,
            ref stats,
            ..
        } = update
        {
            if stats.changed_regions == 0 && delta.is_empty() {
                let preserved_sid = base_snapshot_id.clone();
                *snapshot_id = preserved_sid.clone();
                let payload_bytes = serde_json::to_vec(&update)?.len();
                return Ok(json!({
                    "mode": "diff",
                    "window": window_json(&window),
                    "app": structured.app,
                    "snapshot_id": preserved_sid,
                    "ref_count": result.refmap.len(),
                    "regions": structured.regions.len(),
                    "controls": controls_total,
                    "truncated": truncated,
                    "extract_ms": extract_ms,
                    "payload_bytes": payload_bytes,
                    "update": update,
                }));
            }
        }

        let store = RefStore::for_session(context.session_id())?;
        let saved_sid = store.save_new_snapshot(&result.refmap)?;
        qualify_structured_snapshot_refs(&mut structured, &saved_sid);
        write_cached_snapshot(&cache, &structured);

        let app = structured.app.clone();
        let regions_len = structured.regions.len();
        let update = match update {
            SnapshotUpdate::Full { reason, .. } => SnapshotUpdate::Full {
                snapshot: structured,
                reason,
            },
            SnapshotUpdate::Delta { .. } => compute_update(
                previous.as_ref(),
                &structured,
                DEFAULT_FULL_FALLBACK_THRESHOLD,
            ),
        };
        let payload_bytes = serde_json::to_vec(&update)?.len();
        return Ok(json!({
            "mode": "diff",
            "window": window_json(&window),
            "app": app,
            "snapshot_id": saved_sid,
            "ref_count": result.refmap.len(),
            "regions": regions_len,
            "controls": controls_total,
            "truncated": truncated,
            "extract_ms": extract_ms,
            "payload_bytes": payload_bytes,
            "update": update,
        }));
    }

    let result = agent_desktop_core::snapshot::run_with_context(
        &single_window_adapter,
        &opts,
        &agent_desktop_core::snapshot::SnapshotTarget {
            app_name: None,
            window_id: Some(&window.id),
        },
        context,
        args.timeout_ms,
    )?;
    let (structured, truncated, extract_ms) =
        project_structured_snapshot(&window, &result, &args);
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

/// Fast HWND token resolution (`w-<hwnd>`, `hwnd:<hwnd>`, `0x<hex>`, decimal)
/// bypassing `EnumWindows`, while preserving `adapter.list_windows` and
/// `ambiguous_window` checks when matching by title substring.
fn resolve_target_window_fast(
    adapter: &dyn PlatformAdapter,
    target: &str,
    timeout_ms: u64,
) -> Result<(WindowInfo, Deadline), AppError> {
    let deadline = Deadline::after(timeout_ms)?;
    if let Some(hwnd) = parse_hwnd_token(target) {
        #[cfg(target_os = "windows")]
        {
            let window = agent_desktop_windows::resolve_hwnd_window_fast(hwnd, deadline)?;
            return Ok((window, deadline));
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = hwnd;
        }
    }

    let listed = adapter.list_windows(&WindowFilter::default(), deadline)?;
    let wanted_hwnd = parse_hwnd_token(target);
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
    parse_hwnd_token(&window.id)
}

fn parse_u64_dec_or_hex(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok().filter(|&v| v > 0);
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok().filter(|&v| v > 0);
    }
    None
}

fn parse_hwnd_token(target: &str) -> Option<u64> {
    let trimmed = target.trim();
    if let Some(rest) = trimmed
        .strip_prefix("w-")
        .or_else(|| trimmed.strip_prefix("W-"))
    {
        return parse_u64_dec_or_hex(rest);
    }
    if trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"hwnd:"))
    {
        return parse_u64_dec_or_hex(&trimmed[5..]);
    }
    parse_u64_dec_or_hex(trimmed)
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

fn qualify_local_ref_in_place(ref_id: &mut String, snapshot_id: &str) {
    if let Some(rest) = ref_id.strip_prefix('@') {
        if !rest.contains(':') {
            *ref_id = format!("@{snapshot_id}:{rest}");
        }
    }
}

fn qualify_structured_snapshot_refs(structured: &mut StructuredSnapshot, snapshot_id: &str) {
    structured.snapshot_id = Some(snapshot_id.to_owned());
    for region in &mut structured.regions {
        for ctrl_ref in &mut region.control_refs {
            qualify_local_ref_in_place(ctrl_ref, snapshot_id);
        }
    }
    for ctrl in &mut structured.controls {
        qualify_local_ref_in_place(&mut ctrl.ref_id, snapshot_id);
    }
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

/// Fast non-cryptographic FxHasher64 for linear $O(R + C)$ region grouping.
#[derive(Default)]
struct LinearFxHasher(u64);

impl Hasher for LinearFxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_le_bytes(chunk);
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &byte in remainder {
            h = (h.rotate_left(5) ^ u64::from(byte)).wrapping_mul(K);
        }
        self.0 = h;
    }
}

/// Recomputes each region's `content_hash` in a single linear $O(R + C)$ pass
/// without the ephemeral `@<snapshot_id>:` prefix on control refs so consecutive
/// CLI snapshots of an unchanged window produce matching region hashes.
fn normalize_region_hashes_for_diff(structured: &mut StructuredSnapshot) {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    fn fnv_bytes(hash: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(FNV_PRIME);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(FNV_PRIME);
    }

    #[inline]
    fn fnv_opt_str(hash: &mut u64, value: Option<&str>) {
        match value {
            Some(s) => {
                fnv_bytes(hash, &[1]);
                fnv_bytes(hash, s.as_bytes());
            }
            None => fnv_bytes(hash, &[0]),
        }
    }

    #[inline]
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

    #[inline]
    fn local_ref_key(ref_id: &str) -> &str {
        ref_id
            .rsplit_once(':')
            .map_or_else(|| ref_id.strip_prefix('@').unwrap_or(ref_id), |(_, local)| local)
    }

    let region_len = structured.regions.len();
    let mut hashes: Vec<u64> = Vec::with_capacity(region_len);
    let mut region_index: HashMap<&str, usize, BuildHasherDefault<LinearFxHasher>> =
        HashMap::with_capacity_and_hasher(region_len, BuildHasherDefault::default());

    for (idx, region) in structured.regions.iter().enumerate() {
        let mut hash = FNV_OFFSET;
        fnv_bytes(&mut hash, region.region_id.as_bytes());
        fnv_bytes(&mut hash, region.role.as_bytes());
        fnv_opt_str(&mut hash, region.name.as_deref());
        fnv_rect(&mut hash, region.bounds);
        hashes.push(hash);
        region_index.entry(region.region_id.as_str()).or_insert(idx);
    }

    for ctrl in &structured.controls {
        if let Some(&idx) = region_index.get(ctrl.region_id.as_str()) {
            let hash = &mut hashes[idx];
            fnv_bytes(hash, local_ref_key(&ctrl.ref_id).as_bytes());
            fnv_bytes(hash, ctrl.role.as_bytes());
            fnv_opt_str(hash, ctrl.name.as_deref());
            fnv_opt_str(hash, ctrl.value.as_deref());
            for state in &ctrl.states {
                fnv_bytes(hash, state.as_bytes());
            }
            fnv_bytes(hash, &[0xfe]);
            for action in &ctrl.available_actions {
                fnv_bytes(hash, action.as_bytes());
            }
            fnv_bytes(hash, &[0xfd]);
            fnv_rect(hash, ctrl.bounds);
        }
    }

    for (region, hash) in structured.regions.iter_mut().zip(hashes) {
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
fn pre_delivery_adapter_err(err: AdapterError) -> AdapterError {
    if err.disposition == agent_desktop_core::DeliverySemantics::unknown() {
        err.with_disposition(agent_desktop_core::DeliverySemantics::not_delivered())
    } else {
        err
    }
}

#[cfg(target_os = "windows")]
fn act(
    args: crate::cli_args::cu::CuActArgs,
    adapter: &dyn PlatformAdapter,
    context: &CommandContext,
) -> Result<Value, AppError> {
    use agent_desktop_core::{ElementFingerprint, IdentifierKind};
    use agent_desktop_windows::{
        HybridExecutor, TargetQuery, WindowActionMutex, capture_live_snapshot,
        decode_uia_runtime_tag, resolve_target_element, role_matches_uia_control_type,
        tree::element::uia_element,
    };

    let control = control_action(&args)?;

    // Read persisted @ref OUTSIDE the per-window mutex so file I/O never blocks other callers.
    let store = RefStore::for_session(context.session_id())?;
    let entry = store.load_ref(&args.ref_id)?;

    let (window, deadline) = resolve_target_window_fast(adapter, &args.window, args.timeout_ms)
        .map_err(|err| match err {
            AppError::Adapter(adapter_err) => AppError::Adapter(pre_delivery_adapter_err(adapter_err)),
            other => other,
        })?;
    let hwnd = hwnd_of(&window);

    // Per-HWND cross-process lock (`Local\computer-use-hwnd-<hwnd>`) instead of global mutex.
    let _window_mutex = match hwnd {
        Some(hwnd_u64) => Some(WindowActionMutex::acquire(hwnd_u64, deadline)?),
        None => None,
    };

    let (runtime_id, expected_control_type) = entry
        .identity
        .retained_object
        .as_deref()
        .and_then(decode_uia_runtime_tag)
        .map_or((None, None), |(rid, ct)| (Some(rid), ct));

    let automation_id = entry
        .identity
        .native_id
        .as_ref()
        .filter(|id| id.kind == IdentifierKind::AutomationId)
        .map(|id| id.value.clone())
        .filter(|v| !v.trim().is_empty());

    let scope_path = if (entry.scope.root_ref.is_none() || entry.scope.path_is_absolute)
        && !entry.scope.path.is_empty()
    {
        entry
            .scope
            .path
            .iter()
            .copied()
            .map(u32::try_from)
            .collect::<Result<Vec<u32>, _>>()
            .ok()
    } else {
        None
    };

    let name = entry
        .identity
        .name
        .clone()
        .filter(|n| !n.trim().is_empty());
    let expected_bounds = entry.geometry.bounds;
    let role = Some(entry.identity.role.clone()).filter(|r| !r.trim().is_empty());

    let carries_opaque_token =
        agent_desktop_core::refs::ref_identity::element_token(&entry).is_some();
    let has_fast_identity = runtime_id.is_some()
        || automation_id.is_some()
        || name.is_some()
        || (scope_path.is_some() && expected_bounds.is_some());

    let (element, live_snapshot, resolved_tier) =
        if let (Some(hwnd_u64), true, false, true) = (
            hwnd,
            entry.scope.chain.is_empty(),
            carries_opaque_token,
            has_fast_identity,
        ) {
            let query = TargetQuery {
                hwnd: hwnd_u64,
                runtime_id: runtime_id.clone(),
                expected_control_type: expected_control_type.clone(),
                automation_id: automation_id.clone(),
                role,
                name: name.clone(),
                expected_bounds,
                scope_path,
            };
            let resolved =
                resolve_target_element(&query, deadline).map_err(pre_delivery_adapter_err)?;
            (
                resolved.element,
                resolved.live_snapshot,
                resolved.resolved_tier,
            )
        } else {
            let handle = agent_desktop_core::refs::resolve_saved_ref::resolve_saved_ref(
                adapter, &entry, deadline, None,
            )
            .map_err(pre_delivery_adapter_err)?;
            let el = uia_element(&handle)?.clone();
            let snap = capture_live_snapshot(&el, hwnd, deadline);
            (el, snap, "resolve_saved_ref")
        };

    // Defect S2 + Trap 1C: build `ElementFingerprint` from the original `cu snapshot`
    // entry rather than re-registering live geometry (`register_element`), so shifted
    // bounds, swapped ControlType, or mismatched host HWNDs reject with `StaleRef`.
    let captured_window_hwnd = entry
        .source
        .source_window_id
        .as_deref()
        .and_then(parse_hwnd_token);
    let fp_hwnd = match (captured_window_hwnd, hwnd) {
        (Some(cap_hwnd), Some(target_hwnd)) if cap_hwnd != target_hwnd => Some(cap_hwnd),
        _ => live_snapshot.hwnd.or(hwnd),
    };
    let fp_control_type = match expected_control_type {
        Some(ct) => ct,
        None if role_matches_uia_control_type(&entry.identity.role, &live_snapshot.control_type) => {
            live_snapshot.control_type.clone()
        }
        None => entry.identity.role.clone(),
    };
    let fp_runtime_id = if resolved_tier.contains("runtime_id") {
        runtime_id
    } else {
        live_snapshot.runtime_id.clone()
    };
    let fingerprint = ElementFingerprint {
        ref_id: args.ref_id.clone(),
        hwnd: fp_hwnd,
        runtime_id: fp_runtime_id,
        control_type: fp_control_type,
        automation_id,
        name: entry.identity.name.clone(),
        bounds: entry.geometry.bounds,
    };

    let mut executor = if args.allow_physical_fallback {
        HybridExecutor::allow_physical_with_guard()
    } else {
        HybridExecutor::headless()
    };
    executor.register_fingerprint(fingerprint);

    // Defect S1: RAII cursor guard entered strictly AFTER acquiring `WindowActionMutex`.
    let cursor_bounds = entry.geometry.bounds.or(live_snapshot.bounds);
    let mut cursor_guard = CliActiveCursorGuard::enter(&args, context, cursor_bounds, hwnd);

    let result = executor.execute_with_snapshot(
        &args.ref_id,
        &element,
        live_snapshot,
        &control,
        None,
        hwnd,
        deadline,
    )?;

    let mut body = serde_json::to_value(&result)?;
    body["action"] = json!(action_label(args.action));
    body["window"] = window_json(&window);
    body["engine"] = json!("hybrid_executor");
    body["resolved_tier"] = json!(resolved_tier);
    body["validate_ms"] = json!(result.metrics.validate_ms);
    body["act_ms"] = json!(result.metrics.act_ms);
    body["verify_ms"] = json!(result.metrics.verify_ms);
    body["total_ms"] = json!(result.metrics.total_ms);
    cursor_guard.finish(&mut body);
    attach_payload_bytes(&mut body)?;
    Ok(body)
}

/// RAII guard for CLI `MultiCursorHub` telemetry:
/// - Fast-skips (`< 0.2 ms`) via `try_connect_fast` when no hub is running.
/// - Sends `update_cursor` BEFORE auto-registering so custom `agent_name` and
///   `cursor_color` profiles registered on the hub are never overwritten.
/// - Always transitions the agent cursor back to `AgentCursorState::Idle` on
///   `finish` or `Drop` (even when `execute_with_snapshot` returns an error).
#[cfg(target_os = "windows")]
struct CliActiveCursorGuard {
    pipe: String,
    client: Option<agent_desktop_windows::MultiCursorClient>,
    agent: String,
    x: f64,
    y: f64,
    hwnd: Option<u64>,
    active_sent: bool,
    last_info: Option<agent_desktop_core::multi_agent::AgentInfo>,
    cursor_error: Option<String>,
}

#[cfg(target_os = "windows")]
impl CliActiveCursorGuard {
    fn noop() -> Self {
        Self {
            pipe: String::new(),
            client: None,
            agent: String::new(),
            x: 0.0,
            y: 0.0,
            hwnd: None,
            active_sent: false,
            last_info: None,
            cursor_error: None,
        }
    }

    fn with_error(message: impl Into<String>) -> Self {
        let mut guard = Self::noop();
        guard.cursor_error = Some(message.into());
        guard
    }

    fn enter(
        args: &crate::cli_args::cu::CuActArgs,
        context: &CommandContext,
        bounds: Option<agent_desktop_core::Rect>,
        hwnd: Option<u64>,
    ) -> Self {
        use std::time::Duration;

        use agent_desktop_core::multi_agent::{AgentCursorState, hub_pipe_name};
        use agent_desktop_windows::{MultiCursorClient, dpi_calibrated_center};

        use crate::cli_args::cu::CuActionKind;

        let explicit_hub = args.hub_pipe.is_some() || args.agent.is_some();
        if !explicit_hub && context.agent_id().is_none() {
            return Self::noop();
        }
        let agent = args
            .agent
            .clone()
            .or_else(|| context.agent_id().map(str::to_owned));
        let Some(agent) = agent else {
            return Self::with_error("--agent or --agent-id is required for hub updates");
        };

        let pipe = args
            .hub_pipe
            .clone()
            .unwrap_or_else(|| hub_pipe_name(context.session_id()));
        let (x, y) = bounds
            .as_ref()
            .and_then(dpi_calibrated_center)
            .map_or((0.0, 0.0), |pt| (pt.x, pt.y));
        let active_state = match args.action {
            CuActionKind::SetValue => AgentCursorState::Typing,
            _ => AgentCursorState::Clicking,
        };

        let mut client = match MultiCursorClient::try_connect_fast(&pipe, Duration::from_millis(20))
        {
            Ok(Some(client)) => client,
            Ok(None) => {
                return if explicit_hub {
                    Self::with_error(format!("MultiCursorHub pipe '{pipe}' is not running"))
                } else {
                    Self::noop()
                };
            }
            Err(error) => {
                return if explicit_hub {
                    Self::with_error(error.to_string())
                } else {
                    Self::noop()
                };
            }
        };

        // Never call `register` unconditionally: try `update_cursor` first so any
        // pre-registered custom `agent_name` and `cursor_color` remain intact.
        let update_outcome = match client.update_cursor(agent.clone(), x, y, active_state, hwnd) {
            Ok(info) => Ok(info),
            Err(first_err) if first_err.message.contains("is not registered") => client
                .register(agent.clone(), agent.clone(), None)
                .and_then(|_| client.update_cursor(agent.clone(), x, y, active_state, hwnd)),
            Err(other_err) => Err(other_err),
        };

        match update_outcome {
            Ok(info) => Self {
                pipe,
                client: Some(client),
                agent,
                x,
                y,
                hwnd,
                active_sent: true,
                last_info: Some(info),
                cursor_error: None,
            },
            Err(error) => Self::with_error(error.to_string()),
        }
    }

    fn send_idle(&mut self) {
        use std::time::Duration;

        use agent_desktop_core::multi_agent::AgentCursorState;
        use agent_desktop_windows::MultiCursorClient;

        if !self.active_sent {
            return;
        }
        self.active_sent = false;

        if let Some(client) = self.client.as_mut() {
            if let Ok(info) = client.update_cursor(
                self.agent.clone(),
                self.x,
                self.y,
                AgentCursorState::Idle,
                self.hwnd,
            ) {
                self.last_info = Some(info);
                return;
            }
        }

        if !self.pipe.is_empty() {
            if let Ok(Some(mut fallback_client)) =
                MultiCursorClient::try_connect_fast(&self.pipe, Duration::from_millis(20))
            {
                if let Ok(info) = fallback_client.update_cursor(
                    self.agent.clone(),
                    self.x,
                    self.y,
                    AgentCursorState::Idle,
                    self.hwnd,
                ) {
                    self.last_info = Some(info);
                }
            }
        }
    }

    fn finish(&mut self, body: &mut Value) {
        self.send_idle();
        if let Some(info) = &self.last_info {
            body["cursor"] = serde_json::to_value(info).unwrap_or(Value::Null);
        } else if let Some(error) = &self.cursor_error {
            body["cursor_error"] = json!(error);
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for CliActiveCursorGuard {
    fn drop(&mut self) {
        self.send_idle();
    }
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
