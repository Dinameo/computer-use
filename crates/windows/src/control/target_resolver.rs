//! Tiered O(1) / O(depth) UIA target element and window resolution.
//!
//! Replaces full-window `collect_matching_elements` walks during action
//! dispatch with a strict fallback ladder that prefetches `ACT_PREFETCH_SET`
//! in the same COM round-trip:
//! - Tier 1a (`"hwnd_runtime_id"`): direct `ElementFromHandleBuildCache` when
//!   `runtime_id == [42, sub_hwnd]` belongs to `hwnd`.
//! - Tier 1b (`"find_runtime_id"`): `FindFirstBuildCache` on `UIA_RuntimeIdPropertyId`.
//! - Tier 2  (`"find_automation_id"`): `FindAllBuildCache` on `AutomationId`
//!   (preserving `AmbiguousTarget` detection).
//! - Tier 3a (`"scope_path"`): `O(depth)` raw-view child-index descent +
//!   `BuildUpdatedCache`, corroborated against `role` / `name` / `bounds`.
//! - Tier 3b (`"find_name"`): `FindAllBuildCache` on `Name`, filtered by role
//!   and disambiguated by `expected_bounds`.
//! - Tier 4  (`"bounded_walk_fallback"`): bounded early-exit walk used only
//!   when no `RuntimeId`, `AutomationId`, or `Name` was supplied.

use agent_desktop_core::{
    AdapterError, Deadline, LiveElementSnapshot, Rect, WindowInfo,
};

use crate::tree::element::UIAElement;

/// Multi-factor lookup query for [`resolve_target_element`].
#[derive(Debug, Clone, Default)]
pub struct TargetQuery {
    pub hwnd: u64,
    pub runtime_id: Option<Vec<i32>>,
    pub expected_control_type: Option<String>,
    pub automation_id: Option<String>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub expected_bounds: Option<Rect>,
    pub scope_path: Option<Vec<u32>>,
}

/// Resolved live UIA element paired with its prefetched [`LiveElementSnapshot`]
/// and the resolution tier name.
#[derive(Clone)]
pub struct ResolvedTarget {
    pub element: UIAElement,
    pub live_snapshot: LiveElementSnapshot,
    pub resolved_tier: &'static str,
}

impl std::fmt::Debug for ResolvedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedTarget")
            .field("element", &"UIAElement")
            .field("live_snapshot", &self.live_snapshot)
            .field("resolved_tier", &self.resolved_tier)
            .finish()
    }
}

/// Resolves a live target element inside `query.hwnd` using the 6-tier
/// prefetched lookup ladder.
pub fn resolve_target_element(
    query: &TargetQuery,
    deadline: Deadline,
) -> Result<ResolvedTarget, AdapterError> {
    imp::resolve_target_element(query, deadline)
}

/// Resolves a single `hwnd` into [`WindowInfo`] directly without enumerating
/// all top-level desktop windows (`EnumWindows`).
pub fn resolve_hwnd_window_fast(
    hwnd: u64,
    deadline: Deadline,
) -> Result<WindowInfo, AdapterError> {
    imp::resolve_hwnd_window_fast(hwnd, deadline)
}

#[cfg(target_os = "windows")]
mod imp {
    use agent_desktop_core::control::{
        DEFAULT_MAX_CENTER_SHIFT_PX, DEFAULT_MAX_SIZE_DELTA_PX,
    };
    use agent_desktop_core::{
        AdapterError, BoundsTolerance, Deadline, DeliverySemantics, ErrorCode,
        LiveElementSnapshot, ProcessId, Rect, StaleRefError, WindowInfo, bounds_drift,
    };
    use uiautomation::core::UITreeWalker;
    use uiautomation::types::{Handle, PropertyConditionFlags, TreeScope, UIProperty};
    use uiautomation::variants::{Value, Variant};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowTextW, IsChild, IsWindow,
    };

    use super::{ResolvedTarget, TargetQuery};
    use crate::control::uia_verifier::capture_live_snapshot_from_prefetched;
    use crate::system::process_identity;
    use crate::system::window::frame_identity;
    use crate::system::window::window_enum::{WindowHandle, describe};
    use crate::system::window::window_ops::{is_foreground_window, window_state};
    use crate::tree::automation::{
        ERR_NOTFOUND, ThreadUiaContext, UiaFailure, failure_of, root_resolution_error,
        unresponsive_window_error, window_exists, window_is_pumping, with_thread_uia,
    };
    use crate::tree::element::UIAElement;
    use crate::tree::walk::walker::DEFAULT_MAX_SIBLINGS;
    use crate::tree::walk::walker_source::{
        MAX_RUNTIME_ID_LEN, role_matches_uia_control_type,
    };

    const FAST_WINDOW_PROBE_MS: u64 = 500;
    const FALLBACK_MAX_DEPTH: u8 = 12;
    const FALLBACK_MAX_VISITED: usize = 256;

    fn non_empty(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|v| !v.is_empty())
    }

    fn normalize_ct(s: &str) -> String {
        s.trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    }

    fn matches_type_and_role(snap: &LiveElementSnapshot, query: &TargetQuery) -> bool {
        if let Some(exp_ct) = non_empty(query.expected_control_type.as_deref()) {
            if normalize_ct(exp_ct) != normalize_ct(&snap.control_type) {
                return false;
            }
        }
        if let Some(exp_role) = non_empty(query.role.as_deref()) {
            if !role_matches_uia_control_type(exp_role, &snap.control_type) {
                return false;
            }
        }
        true
    }

    fn within_expected_bounds(expected: &Rect, actual: Option<&Rect>) -> bool {
        let Some(act) = actual else {
            return false;
        };
        if !act.x.is_finite()
            || !act.y.is_finite()
            || !act.width.is_finite()
            || !act.height.is_finite()
            || act.width <= 0.0
            || act.height <= 0.0
        {
            return false;
        }
        let (shift, size_delta) = bounds_drift(expected, act);
        shift <= DEFAULT_MAX_CENTER_SHIFT_PX && size_delta <= DEFAULT_MAX_SIZE_DELTA_PX
    }

    fn stale_mismatch_error(reason: impl Into<String>) -> AdapterError {
        StaleRefError::StaleRef {
            ref_id: "target".to_string(),
            reason: reason.into(),
        }
        .to_adapter_error()
    }

    fn ambiguous_error(count: usize, reason: impl Into<String>) -> AdapterError {
        StaleRefError::AmbiguousTarget {
            ref_id: "target".to_string(),
            candidate_count: count,
            reason: reason.into(),
        }
        .to_adapter_error()
    }

    pub(super) fn resolve_hwnd_window_fast(
        hwnd: u64,
        deadline: Deadline,
    ) -> Result<WindowInfo, AdapterError> {
        deadline.ensure_remaining()?;
        let hwnd_isize = isize::try_from(hwnd)
            .ok()
            .filter(|&v| v != 0)
            .ok_or_else(|| {
                AdapterError::new(
                    ErrorCode::InvalidArgs,
                    format!("Invalid window handle: {hwnd}"),
                )
                .with_disposition(DeliverySemantics::not_delivered())
            })?;

        if !window_exists(hwnd_isize) {
            return Err(root_resolution_error(UiaFailure::Sentinel(ERR_NOTFOUND)));
        }
        let probe_ms = deadline.remaining_ms().min(FAST_WINDOW_PROBE_MS);
        if !window_is_pumping(hwnd_isize, probe_ms) {
            return Err(unresponsive_window_error());
        }

        let handle = (hwnd as usize) as WindowHandle;
        let enum_win = describe(handle);
        let pid = frame_identity::application_pid(handle).unwrap_or_else(|| ProcessId::new(0));
        let process_instance = if pid.get() != 0 {
            process_identity::token_for_pid(pid).ok().flatten()
        } else {
            None
        };
        let app = if pid.get() != 0 {
            process_identity::process_image_name(pid).unwrap_or_default()
        } else {
            String::new()
        };

        let mut title_buf = [0u16; 512];
        let title_len =
            unsafe { GetWindowTextW(handle, title_buf.as_mut_ptr(), title_buf.len() as i32) };
        let title = if title_len > 0 {
            String::from_utf16_lossy(&title_buf[..title_len as usize])
        } else {
            String::new()
        };
        let focused = is_foreground_window(handle);

        if !window_exists(hwnd_isize) {
            return Err(root_resolution_error(UiaFailure::Sentinel(ERR_NOTFOUND)));
        }

        Ok(WindowInfo {
            id: format!("w-{hwnd}"),
            title,
            app,
            pid,
            process_instance,
            bounds: Some(enum_win.rect),
            state: window_state(focused, enum_win.iconic, enum_win.visible),
        })
    }

    pub(super) fn resolve_target_element(
        query: &TargetQuery,
        deadline: Deadline,
    ) -> Result<ResolvedTarget, AdapterError> {
        deadline.ensure_remaining()?;
        let hwnd_isize = isize::try_from(query.hwnd)
            .ok()
            .filter(|&v| v != 0)
            .ok_or_else(|| {
                AdapterError::new(
                    ErrorCode::InvalidArgs,
                    format!("Invalid window handle: {}", query.hwnd),
                )
                .with_disposition(DeliverySemantics::not_delivered())
            })?;

        if !window_exists(hwnd_isize) {
            return Err(root_resolution_error(UiaFailure::Sentinel(ERR_NOTFOUND)));
        }
        let probe_ms = deadline.remaining_ms().min(FAST_WINDOW_PROBE_MS);
        if !window_is_pumping(hwnd_isize, probe_ms) {
            return Err(unresponsive_window_error());
        }

        with_thread_uia(|ctx| {
            // Tier 1a: Direct child HWND fast-path (exact 2-element `[42, raw_hwnd]`).
            if let Some([42, raw_hwnd]) = query.runtime_id.as_deref() {
                let sub_hwnd = (*raw_hwnd as u32) as usize as isize;
                let root_hwnd = hwnd_isize;
                let belongs_to_window = sub_hwnd != 0
                    && unsafe { IsWindow(sub_hwnd as HWND) != 0 }
                    && (sub_hwnd == root_hwnd
                        || unsafe { IsChild(root_hwnd as HWND, sub_hwnd as HWND) != 0 })
                    && window_is_pumping(
                        sub_hwnd,
                        deadline.remaining_ms().min(FAST_WINDOW_PROBE_MS),
                    );
                if belongs_to_window {
                    if let Ok(raw_el) = ctx.with_fast_hwnd_connection(deadline, || {
                        ctx.client.element_from_handle_build_cache(
                            Handle::from(sub_hwnd),
                            &ctx.act_prefetch_cache,
                        )
                    }) {
                        let element = UIAElement::from(raw_el);
                        let live_snapshot = capture_live_snapshot_from_prefetched(
                            &element,
                            Some(query.hwnd),
                            deadline,
                        );
                        let aid_ok = match non_empty(query.automation_id.as_deref()) {
                            Some(exp_aid) => {
                                non_empty(live_snapshot.automation_id.as_deref()) == Some(exp_aid)
                            }
                            None => true,
                        };
                        if matches_type_and_role(&live_snapshot, query) && aid_ok {
                            return Ok(ResolvedTarget {
                                element,
                                live_snapshot,
                                resolved_tier: "hwnd_runtime_id",
                            });
                        }
                    }
                }
            }

            deadline.ensure_remaining()?;
            let uia_root = UIAElement::from(
                ctx.with_fast_hwnd_connection(deadline, || {
                    ctx.client.element_from_handle(Handle::from(hwnd_isize))
                })
                .map_err(|err| root_resolution_error(failure_of(&err)))?,
            );

            // Tier 1b: `FindFirstBuildCache` by `UIA_RuntimeIdPropertyId` (`SAFEARRAY(VT_I4)`).
            if let Some(rid) = query
                .runtime_id
                .as_ref()
                .filter(|r| !r.is_empty() && r.len() <= MAX_RUNTIME_ID_LEN)
            {
                let rid_variant = Variant::from(Value::ArrayI4(rid.clone()));
                if let Ok(cond) =
                    ctx.client
                        .create_property_condition(UIProperty::RuntimeId, rid_variant, None)
                {
                    if let Ok(found_raw) = uia_root.0.find_first_build_cache(
                        TreeScope::Subtree,
                        &cond,
                        &ctx.act_prefetch_cache,
                    ) {
                        let element = UIAElement::from(found_raw);
                        let live_snapshot = capture_live_snapshot_from_prefetched(
                            &element,
                            Some(query.hwnd),
                            deadline,
                        );
                        if live_snapshot.runtime_id.as_deref() == Some(rid.as_slice())
                            && matches_type_and_role(&live_snapshot, query)
                        {
                            return Ok(ResolvedTarget {
                                element,
                                live_snapshot,
                                resolved_tier: "find_runtime_id",
                            });
                        }
                    }
                }
            }

            // Tier 2: `FindAllBuildCache` by `AutomationId` (preserving `AmbiguousTarget`).
            if let Some(aid) = non_empty(query.automation_id.as_deref()) {
                deadline.ensure_remaining()?;
                if let Ok(cond) = ctx.client.create_property_condition(
                    UIProperty::AutomationId,
                    Variant::from(aid),
                    None,
                ) {
                    if let Ok(found_list) = uia_root.0.find_all_build_cache(
                        TreeScope::Subtree,
                        &cond,
                        &ctx.act_prefetch_cache,
                    ) {
                        let mut matched: Vec<(UIAElement, LiveElementSnapshot)> = Vec::new();
                        let mut saw_type_mismatch = false;
                        for raw_el in found_list {
                            let el = UIAElement::from(raw_el);
                            let snap = capture_live_snapshot_from_prefetched(
                                &el,
                                Some(query.hwnd),
                                deadline,
                            );
                            if matches_type_and_role(&snap, query) {
                                matched.push((el, snap));
                            } else {
                                saw_type_mismatch = true;
                            }
                        }

                        if matched.len() > 1 {
                            if let Some(exp_name) = non_empty(query.name.as_deref()) {
                                let name_filtered: Vec<_> = matched
                                    .iter()
                                    .filter(|(_, s)| {
                                        s.name
                                            .as_deref()
                                            .is_some_and(|n| n.trim().eq_ignore_ascii_case(exp_name))
                                    })
                                    .cloned()
                                    .collect();
                                if name_filtered.len() == 1 {
                                    matched = name_filtered;
                                } else if name_filtered.len() > 1 {
                                    return Err(ambiguous_error(
                                        name_filtered.len(),
                                        format!(
                                            "{} live controls share AutomationId '{aid}' and Name '{exp_name}'",
                                            name_filtered.len()
                                        ),
                                    ));
                                }
                            }
                        }

                        match matched.len() {
                            1 => {
                                let (element, live_snapshot) = matched.remove(0);
                                return Ok(ResolvedTarget {
                                    element,
                                    live_snapshot,
                                    resolved_tier: "find_automation_id",
                                });
                            }
                            n if n > 1 => {
                                return Err(ambiguous_error(
                                    n,
                                    format!("{n} live controls share AutomationId '{aid}'"),
                                ));
                            }
                            _ => {
                                if saw_type_mismatch && non_empty(query.name.as_deref()).is_none() {
                                    return Err(stale_mismatch_error(format!(
                                        "AutomationId '{aid}' exists in window 0x{:x} but its ControlType changed",
                                        query.hwnd
                                    )));
                                }
                            }
                        }
                    }
                }
            }

            // Tier 3a: `O(depth)` descent along `scope_path` + `BuildUpdatedCache`.
            if let Some(ref scope_path) = query.scope_path {
                deadline.ensure_remaining()?;
                if let Some(landed) =
                    descend_raw_path(&ctx.raw_walker, &uia_root, scope_path, deadline)?
                {
                    if let Ok(cached_raw) = landed.0.build_updated_cache(&ctx.act_prefetch_cache) {
                        let element = UIAElement::from(cached_raw);
                        let live_snapshot = capture_live_snapshot_from_prefetched(
                            &element,
                            Some(query.hwnd),
                            deadline,
                        );
                        if candidate_matches_scope_landing(&live_snapshot, query) {
                            return Ok(ResolvedTarget {
                                element,
                                live_snapshot,
                                resolved_tier: "scope_path",
                            });
                        }
                    }
                }
            }

            // Tier 3b: `FindAllBuildCache` by `Name`, filtered by role & disambiguated by bounds.
            if let Some(target_name) = non_empty(query.name.as_deref()) {
                deadline.ensure_remaining()?;
                if let Some(resolved) =
                    find_by_name_tier(ctx, &uia_root, target_name, query, deadline)?
                {
                    return Ok(resolved);
                }
            }

            // Tier 4: Bounded early-exit walk fallback (only when higher-tier identifiers are absent).
            let lacks_identifiers = query.runtime_id.as_ref().is_none_or(Vec::is_empty)
                && non_empty(query.automation_id.as_deref()).is_none()
                && non_empty(query.name.as_deref()).is_none();
            if lacks_identifiers {
                deadline.ensure_remaining()?;
                if let Some(resolved) =
                    bounded_walk_fallback(ctx, &uia_root, query, deadline)?
                {
                    return Ok(resolved);
                }
            }

            let _ = BoundsTolerance::default();
            Err(stale_mismatch_error(format!(
                "no live UIA control matched TargetQuery in window 0x{:x}",
                query.hwnd
            )))
        })
    }

    fn candidate_matches_scope_landing(snap: &LiveElementSnapshot, query: &TargetQuery) -> bool {
        if !matches_type_and_role(snap, query) {
            return false;
        }
        if let Some(exp_rid) = query.runtime_id.as_ref().filter(|r| !r.is_empty()) {
            if snap.runtime_id.as_deref() != Some(exp_rid.as_slice()) {
                return false;
            }
        }
        if let Some(exp_aid) = non_empty(query.automation_id.as_deref()) {
            if non_empty(snap.automation_id.as_deref()) != Some(exp_aid) {
                return false;
            }
        }
        if let Some(exp_name) = non_empty(query.name.as_deref()) {
            let name_ok = snap
                .name
                .as_deref()
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(exp_name));
            if !name_ok {
                return false;
            }
        }
        if let Some(ref exp_bounds) = query.expected_bounds {
            if !within_expected_bounds(exp_bounds, snap.bounds.as_ref()) {
                return false;
            }
        }
        true
    }

    fn descend_raw_path(
        walker: &UITreeWalker,
        root: &UIAElement,
        path: &[u32],
        deadline: Deadline,
    ) -> Result<Option<UIAElement>, AdapterError> {
        let mut current = root.clone();
        for &raw_idx in path {
            deadline.ensure_remaining()?;
            let target_idx = raw_idx as usize;
            if target_idx >= DEFAULT_MAX_SIBLINGS {
                return Ok(None);
            }
            let mut child = match walker.get_first_child(&current.0) {
                Ok(c) => UIAElement::from(c),
                Err(err) if failure_of(&err).is_exhaustion() => return Ok(None),
                Err(_) => return Ok(None),
            };
            for _ in 0..target_idx {
                deadline.ensure_remaining()?;
                match walker.get_next_sibling(&child.0) {
                    Ok(next) => child = UIAElement::from(next),
                    Err(err) if failure_of(&err).is_exhaustion() => return Ok(None),
                    Err(_) => return Ok(None),
                }
            }
            current = child;
        }
        Ok(Some(current))
    }

    fn find_by_name_tier(
        ctx: &ThreadUiaContext,
        uia_root: &UIAElement,
        target_name: &str,
        query: &TargetQuery,
        deadline: Deadline,
    ) -> Result<Option<ResolvedTarget>, AdapterError> {
        let mut candidates = query_name_candidates(
            ctx,
            uia_root,
            target_name,
            PropertyConditionFlags::IgnoreCase,
            query,
            deadline,
        );
        if candidates.is_empty() {
            deadline.ensure_remaining()?;
            candidates = query_name_candidates(
                ctx,
                uia_root,
                target_name,
                PropertyConditionFlags::All,
                query,
                deadline,
            );
        }

        if candidates.is_empty() {
            return Ok(None);
        }
        if candidates.len() == 1 {
            let (element, live_snapshot) = candidates.remove(0);
            return Ok(Some(ResolvedTarget {
                element,
                live_snapshot,
                resolved_tier: "find_name",
            }));
        }

        if let Some(ref exp_bounds) = query.expected_bounds {
            let near: Vec<_> = candidates
                .into_iter()
                .filter(|(_, snap)| within_expected_bounds(exp_bounds, snap.bounds.as_ref()))
                .collect();
            if near.len() == 1 {
                let mut near = near;
                let (element, live_snapshot) = near.remove(0);
                return Ok(Some(ResolvedTarget {
                    element,
                    live_snapshot,
                    resolved_tier: "find_name",
                }));
            }
            let ambig_count = if near.is_empty() { 2 } else { near.len() };
            return Err(ambiguous_error(
                ambig_count,
                format!(
                    "multiple live controls match Name '{target_name}' and bounds could not isolate a unique target"
                ),
            ));
        }

        Err(ambiguous_error(
            candidates.len(),
            format!(
                "{} live controls share Name '{target_name}'",
                candidates.len()
            ),
        ))
    }

    fn query_name_candidates(
        ctx: &ThreadUiaContext,
        uia_root: &UIAElement,
        target_name: &str,
        flags: PropertyConditionFlags,
        query: &TargetQuery,
        deadline: Deadline,
    ) -> Vec<(UIAElement, LiveElementSnapshot)> {
        let Ok(cond) = ctx.client.create_property_condition(
            UIProperty::Name,
            Variant::from(target_name),
            Some(flags),
        ) else {
            return Vec::new();
        };
        let Ok(found) = uia_root.0.find_all_build_cache(
            TreeScope::Subtree,
            &cond,
            &ctx.act_prefetch_cache,
        ) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for raw_el in found {
            if deadline.is_expired() {
                break;
            }
            let el = UIAElement::from(raw_el);
            let snap = capture_live_snapshot_from_prefetched(&el, Some(query.hwnd), deadline);
            if matches_type_and_role(&snap, query) {
                out.push((el, snap));
            }
        }
        out
    }

    fn bounded_walk_fallback(
        ctx: &ThreadUiaContext,
        uia_root: &UIAElement,
        query: &TargetQuery,
        deadline: Deadline,
    ) -> Result<Option<ResolvedTarget>, AdapterError> {
        if non_empty(query.role.as_deref()).is_none()
            && non_empty(query.expected_control_type.as_deref()).is_none()
            && query.expected_bounds.is_none()
        {
            return Ok(None);
        }

        let prepared_root = match uia_root.0.build_updated_cache(&ctx.act_prefetch_cache) {
            Ok(el) => UIAElement::from(el),
            Err(_) => uia_root.clone(),
        };

        let mut stack: Vec<(UIAElement, u8)> = vec![(prepared_root, 0)];
        let mut visited: usize = 0;
        let mut matched: Vec<(UIAElement, LiveElementSnapshot)> = Vec::new();
        let mut bounds_matched: Vec<(UIAElement, LiveElementSnapshot)> = Vec::new();

        while let Some((node, depth)) = stack.pop() {
            if deadline.is_expired() || visited >= FALLBACK_MAX_VISITED {
                break;
            }
            visited += 1;

            if depth > 0 {
                let snap = capture_live_snapshot_from_prefetched(&node, Some(query.hwnd), deadline);
                if matches_type_and_role(&snap, query) {
                    if let Some(ref exp_bounds) = query.expected_bounds {
                        if within_expected_bounds(exp_bounds, snap.bounds.as_ref()) {
                            bounds_matched.push((node.clone(), snap.clone()));
                            if bounds_matched.len() >= 2 {
                                return Err(ambiguous_error(
                                    bounds_matched.len(),
                                    "multiple unnamed live controls match role and expected_bounds",
                                ));
                            }
                        }
                    }
                    matched.push((node.clone(), snap));
                    if query.expected_bounds.is_none() && matched.len() >= 2 {
                        return Err(ambiguous_error(
                            matched.len(),
                            "multiple unnamed live controls match role in bounded walk",
                        ));
                    }
                }
            }

            if depth < FALLBACK_MAX_DEPTH {
                let mut children = Vec::new();
                if let Ok(first) = ctx
                    .raw_walker
                    .get_first_child_build_cache(&node.0, &ctx.act_prefetch_cache)
                {
                    let mut cur = UIAElement::from(first);
                    children.push(cur.clone());
                    while children.len() < 128 && !deadline.is_expired() {
                        match ctx
                            .raw_walker
                            .get_next_sibling_build_cache(&cur.0, &ctx.act_prefetch_cache)
                        {
                            Ok(next) => {
                                cur = UIAElement::from(next);
                                children.push(cur.clone());
                            }
                            Err(_) => break,
                        }
                    }
                }
                for child in children.into_iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
        }

        if bounds_matched.len() == 1 {
            let (element, live_snapshot) = bounds_matched.remove(0);
            return Ok(Some(ResolvedTarget {
                element,
                live_snapshot,
                resolved_tier: "bounded_walk_fallback",
            }));
        }
        if matched.len() == 1 {
            let (element, live_snapshot) = matched.remove(0);
            return Ok(Some(ResolvedTarget {
                element,
                live_snapshot,
                resolved_tier: "bounded_walk_fallback",
            }));
        }
        if matched.len() > 1 {
            return Err(ambiguous_error(
                matched.len(),
                "multiple live controls matched fallback walk without unique bounds",
            ));
        }

        Ok(None)
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use agent_desktop_core::{AdapterError, Deadline, WindowInfo};

    use super::{ResolvedTarget, TargetQuery};

    pub(super) fn resolve_target_element(
        _query: &TargetQuery,
        _deadline: Deadline,
    ) -> Result<ResolvedTarget, AdapterError> {
        Err(AdapterError::not_supported("resolve_target_element"))
    }

    pub(super) fn resolve_hwnd_window_fast(
        _hwnd: u64,
        _deadline: Deadline,
    ) -> Result<WindowInfo, AdapterError> {
        Err(AdapterError::not_supported("resolve_hwnd_window_fast"))
    }
}
