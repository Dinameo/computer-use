//! Windows Dual-Layer Hybrid Executor.
//!
//! Orchestrates the full **Observe → Validate → Route → Act → Verify** pipeline:
//! 1. **Stale-Ref Validation:** Re-reads live `(hwnd, runtime_id, control_type,
//!    automation_id, name, bounds)` and validates against the registered
//!    [`ElementFingerprint`] before any side effect occurs.
//! 2. **Dual-Layer Routing:**
//!    - **Layer 1 (Semantic / Background — Priority):** UIA Control Patterns
//!      (`Invoke`, `Value`, `Toggle`, `SelectionItem`, `Scroll`) executing in
//!      the background without touching cursor or foreground.
//!    - **Layer 2 (Physical Fallback — Guarded):** Per-Monitor DPI v2 calibrated
//!      `BoundingRectangle` center via `SendInput`, strictly gated by
//!      [`PhysicalFallbackPolicy`] (`Deny` by default in headless mode;
//!      `AllowWithGuard` with elevation + foreground + bounds checks).
//! 3. **Observe → Act → Verify:** Adaptive bounded polling readback producing
//!    [`VerificationVerdict`] and `validate_ms` / `act_ms` / `verify_ms` metrics.

use std::sync::Arc;
use std::time::Instant;

use agent_desktop_core::multi_agent::LeaseError;
use agent_desktop_core::{
    ActionRouter, AdapterError, AdaptivePollConfig, BoundsTolerance, ControlAction, Deadline,
    DeliverySemantics, ElementFingerprint, ErrorCode, ExecutionLayer, ExpectedOutcome,
    FingerprintStore, HybridActionMetrics, HybridExecutionResult, LiveElementSnapshot,
    PhysicalFallbackPolicy, Point, Rect, StateObservation, VerifyMode,
};

/// Maps an in-process [`LeaseError`] onto a structured [`AdapterError`].
/// Contention timeouts (`WindowBusy`, `PhysicalInputBusy`) return
/// [`ErrorCode::Timeout`] with structured holder metadata and explicit
/// `not_delivered` semantics so callers know no input was delivered.
pub fn lease_error_to_adapter_error(err: &LeaseError) -> AdapterError {
    match err {
        LeaseError::WindowBusy {
            hwnd,
            holder_agent_id,
            remaining_ms,
        } => AdapterError::new(ErrorCode::Timeout, err.to_string())
            .with_details(serde_json::json!({
                "kind": "window_busy",
                "holder_agent_id": holder_agent_id,
                "hwnd": hwnd,
                "remaining_ms": remaining_ms,
            }))
            .with_disposition(DeliverySemantics::not_delivered()),
        LeaseError::PhysicalInputBusy {
            holder_agent_id,
            remaining_ms,
        } => AdapterError::new(ErrorCode::Timeout, err.to_string())
            .with_details(serde_json::json!({
                "kind": "physical_input_busy",
                "holder_agent_id": holder_agent_id,
                "remaining_ms": remaining_ms,
            }))
            .with_disposition(DeliverySemantics::not_delivered()),
        LeaseError::InvalidAgentId
        | LeaseError::LeaseNotHeld { .. }
        | LeaseError::PhysicalInputNotHeld { .. } => {
            AdapterError::new(ErrorCode::InvalidArgs, err.to_string())
                .with_disposition(DeliverySemantics::not_delivered())
        }
    }
}

use crate::control::interprocess_lock::{PhysicalInputMutex, WindowActionMutex};
use crate::control::uia_verifier::{
    UiaVerifier, capture_fingerprint, capture_live_snapshot, inspect_capabilities,
    inspect_capabilities_from_prefetched, observe_state, observe_state_targeted,
    observe_state_targeted_from_prefetched,
};
use crate::tree::element::UIAElement;

/// Configuration for [`HybridExecutor`].
#[derive(Debug, Clone)]
pub struct HybridExecutorConfig {
    pub fallback_policy: PhysicalFallbackPolicy,
    pub bounds_tolerance: BoundsTolerance,
    pub poll_config: AdaptivePollConfig,
    /// When `true` (default), enforces bounds drift checks before acting so
    /// moved elements reject with `BoundsShifted`.
    pub check_bounds_on_validate: bool,
}

impl Default for HybridExecutorConfig {
    fn default() -> Self {
        Self {
            fallback_policy: PhysicalFallbackPolicy::Deny,
            bounds_tolerance: BoundsTolerance::default(),
            poll_config: AdaptivePollConfig::default(),
            check_bounds_on_validate: true,
        }
    }
}

/// Windows Hybrid Control Executor combining Stale-Ref validation, Dual-Layer
/// Action Routing, and adaptive UIA post-action verification.
#[derive(Debug, Clone)]
pub struct HybridExecutor {
    config: HybridExecutorConfig,
    router: ActionRouter,
    fingerprints: FingerprintStore,
    locks: Option<Arc<agent_desktop_core::multi_agent::LockManager>>,
    agent_id: String,
}

impl HybridExecutor {
    pub fn new(config: HybridExecutorConfig) -> Self {
        let router = ActionRouter::new(config.fallback_policy);
        Self {
            config,
            router,
            fingerprints: FingerprintStore::new(),
            locks: None,
            agent_id: "default".to_string(),
        }
    }

    /// Headless background-safe default: Layer 1 semantic patterns only; Layer 2
    /// physical fallback is strictly denied.
    pub fn headless() -> Self {
        Self::new(HybridExecutorConfig::default())
    }

    /// Headed configuration allowing guarded Layer 2 physical fallback.
    pub fn allow_physical_with_guard() -> Self {
        Self::new(HybridExecutorConfig {
            fallback_policy: PhysicalFallbackPolicy::AllowWithGuard,
            ..HybridExecutorConfig::default()
        })
    }

    pub fn config(&self) -> &HybridExecutorConfig {
        &self.config
    }

    pub fn set_lock_manager(
        &mut self,
        locks: Arc<agent_desktop_core::multi_agent::LockManager>,
        agent_id: impl Into<String>,
    ) {
        self.locks = Some(locks);
        self.agent_id = agent_id.into();
    }

    pub fn fingerprints(&self) -> &FingerprintStore {
        &self.fingerprints
    }

    pub fn fingerprints_mut(&mut self) -> &mut FingerprintStore {
        &mut self.fingerprints
    }

    /// Captures and stores a multi-factor fingerprint for `element` under `ref_id`.
    pub fn register_element(
        &mut self,
        ref_id: impl Into<String>,
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> ElementFingerprint {
        let fp = capture_fingerprint(ref_id, element, fallback_hwnd, deadline);
        self.fingerprints.register(fp.clone());
        fp
    }

    /// Registers a pre-built fingerprint directly into the store.
    pub fn register_fingerprint(&mut self, fingerprint: ElementFingerprint) {
        self.fingerprints.register(fingerprint);
    }

    /// Executes an action on a single live `element` bound to `ref_id`.
    pub fn execute(
        &self,
        ref_id: &str,
        element: &UIAElement,
        action: &ControlAction,
        expected: Option<ExpectedOutcome>,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> Result<HybridExecutionResult, AdapterError> {
        let observation_expected = expected
            .clone()
            .unwrap_or_else(|| default_expected_outcome(action));
        self.execute_with_observer(
            ref_id,
            element,
            action,
            expected,
            fallback_hwnd,
            deadline,
            || Some(observe_state_targeted(element, &observation_expected)),
        )
    }

    /// Executes an action on a prefetched `element` using an already-captured
    /// [`LiveElementSnapshot`] (eliminating duplicate pre-Act COM property reads),
    /// while strictly performing LIVE post-action readback during `Verify`.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_snapshot(
        &self,
        ref_id: &str,
        element: &UIAElement,
        mut live_snapshot: LiveElementSnapshot,
        action: &ControlAction,
        expected: Option<ExpectedOutcome>,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> Result<HybridExecutionResult, AdapterError> {
        let total_started = Instant::now();
        deadline
            .ensure_remaining()
            .map_err(|err| err.with_disposition(DeliverySemantics::not_delivered()))?;

        let lock_hwnd = fallback_hwnd.or(live_snapshot.hwnd);

        // Level 1: In-process per-HWND lease (`LockManager`).
        let _window_lease = if let (Some(locks), Some(hwnd)) = (&self.locks, lock_hwnd) {
            Some(
                locks
                    .acquire_window_lease_guard(
                        hwnd,
                        &self.agent_id,
                        None,
                        Some(deadline.remaining()),
                    )
                    .map_err(|err| lease_error_to_adapter_error(&err))?,
            )
        } else {
            None
        };

        // Level 2: Cross-process per-HWND mutex (`Local\computer-use-hwnd-<hwnd>`).
        let _window_mutex = match lock_hwnd {
            Some(hwnd) => Some(WindowActionMutex::acquire(hwnd, deadline).map_err(|err| {
                err.with_disposition(agent_desktop_core::DeliverySemantics::not_delivered())
            })?),
            None => None,
        };

        // 1. Validate pre-captured / prefetched snapshot against stored fingerprint.
        let validate_started = Instant::now();
        #[cfg(target_os = "windows")]
        if let Some(expected_fp) = self.fingerprints.get(ref_id) {
            if expected_fp.hwnd.is_some()
                && expected_fp.hwnd != live_snapshot.hwnd
                && live_snapshot.hwnd == fallback_hwnd
            {
                if let Some(resolved_hwnd) =
                    crate::control::uia_verifier::resolve_live_hwnd(element, deadline)
                {
                    live_snapshot.hwnd = Some(resolved_hwnd);
                }
            }
        }
        let _validation = self
            .fingerprints
            .validate_live(
                ref_id,
                &live_snapshot,
                self.config.bounds_tolerance,
                self.config.check_bounds_on_validate,
            )
            .map_err(|err| err.to_adapter_error())?;

        // 2. Dual-Layer Routing + Pre-Action State from prefetched cache.
        let caps = inspect_capabilities_from_prefetched(element);
        let decision = self
            .router
            .route(action, &caps)
            .map_err(|err| err.to_adapter_error())?;
        let explicit_expected = expected.is_some();
        let expected_outcome = expected.unwrap_or_else(|| default_expected_outcome(action));
        let before = observe_state_targeted_from_prefetched(element, &expected_outcome);
        let validate_ms = validate_started.elapsed().as_secs_f64() * 1000.0;

        // 3. Act
        let act_started = Instant::now();
        let delivered = match decision.layer {
            ExecutionLayer::SemanticBackground => imp::execute_semantic(
                element,
                action,
                decision.pattern,
                Some(caps.invoke),
                before.toggle_state,
                deadline,
            )?,
            ExecutionLayer::PhysicalFallback => {
                if !self.config.fallback_policy.allows_physical() {
                    return Err(agent_desktop_core::RouteError::PhysicalFallbackDenied {
                        action: action.kind_name().to_string(),
                        reason: "PhysicalFallbackPolicy::Deny prevented SendInput dispatch"
                            .to_string(),
                    }
                    .to_adapter_error());
                }
                // Level 3: In-process physical input guard.
                let _physical_lease = if let Some(locks) = &self.locks {
                    Some(
                        locks
                            .acquire_physical_input_guard(
                                &self.agent_id,
                                Some(std::time::Duration::from_millis(500)),
                                Some(deadline.remaining()),
                            )
                            .map_err(|err| lease_error_to_adapter_error(&err))?,
                    )
                } else {
                    None
                };
                // Level 4: Global inter-process physical input mutex (dropped right before Verify).
                let _physical_mutex = PhysicalInputMutex::acquire(deadline).map_err(|err| {
                    err.with_disposition(agent_desktop_core::DeliverySemantics::not_delivered())
                })?;
                imp::execute_physical_guarded(element, action, live_snapshot.bounds, deadline)?
            }
        };
        let act_ms = act_started.elapsed().as_secs_f64() * 1000.0;

        // 4. Verify — MUST read LIVE (`observe_state_targeted`), never from stale cache.
        let verifier = UiaVerifier::new(
            VerifyMode::for_action(action, &expected_outcome, explicit_expected)
                .poll_config(self.config.poll_config),
        );
        let verification = verifier.verify_with_observer(
            &expected_outcome,
            before,
            delivered,
            deadline,
            || Some(observe_state_targeted(element, &expected_outcome)),
        );
        let verify_ms = verification.verify_ms;
        let total_ms = total_started.elapsed().as_secs_f64() * 1000.0;

        Ok(HybridExecutionResult {
            ref_id: ref_id.to_string(),
            layer: decision.layer,
            pattern: decision.pattern,
            verdict: verification.verdict,
            verification,
            metrics: HybridActionMetrics {
                validate_ms,
                act_ms,
                verify_ms,
                total_ms,
            },
        })
    }

    /// Executes an action on `element`, verifying post-action state with a
    /// custom observer closure (for verifying effects on a target or sibling
    /// element).
    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_observer(
        &self,
        ref_id: &str,
        element: &UIAElement,
        action: &ControlAction,
        expected: Option<ExpectedOutcome>,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
        mut observer: impl FnMut() -> Option<StateObservation>,
    ) -> Result<HybridExecutionResult, AdapterError> {
        let total_started = Instant::now();
        deadline
            .ensure_remaining()
            .map_err(|err| err.with_disposition(DeliverySemantics::not_delivered()))?;

        // Level 1: In-process per-HWND lease (`LockManager`).
        let _window_lease = if let (Some(locks), Some(hwnd)) = (&self.locks, fallback_hwnd) {
            Some(
                locks
                    .acquire_window_lease_guard(
                        hwnd,
                        &self.agent_id,
                        None,
                        Some(deadline.remaining()),
                    )
                    .map_err(|err| lease_error_to_adapter_error(&err))?,
            )
        } else {
            None
        };

        // Level 2: Cross-process per-HWND mutex (`Local\computer-use-hwnd-<hwnd>`).
        let _window_mutex = match fallback_hwnd {
            Some(hwnd) => Some(WindowActionMutex::acquire(hwnd, deadline).map_err(|err| {
                err.with_disposition(agent_desktop_core::DeliverySemantics::not_delivered())
            })?),
            None => None,
        };

        // 1. Observe + Stale-Ref Fingerprint Validation
        let validate_started = Instant::now();
        let live_snapshot = capture_live_snapshot(element, fallback_hwnd, deadline);
        let _validation = self
            .fingerprints
            .validate_live(
                ref_id,
                &live_snapshot,
                self.config.bounds_tolerance,
                self.config.check_bounds_on_validate,
            )
            .map_err(|err| err.to_adapter_error())?;

        // 2. Dual-Layer Routing (Layer 1 Semantic vs Layer 2 Guarded Physical)
        let caps = inspect_capabilities(element);
        let decision = self
            .router
            .route(action, &caps)
            .map_err(|err| err.to_adapter_error())?;
        let before = observer().unwrap_or_else(|| observe_state(element));
        let validate_ms = validate_started.elapsed().as_secs_f64() * 1000.0;

        // 3. Act
        let act_started = Instant::now();
        let delivered = match decision.layer {
            ExecutionLayer::SemanticBackground => imp::execute_semantic(
                element,
                action,
                decision.pattern,
                Some(caps.invoke),
                before.toggle_state,
                deadline,
            )?,
            ExecutionLayer::PhysicalFallback => {
                // Defense-in-depth policy check before touching physical input.
                if !self.config.fallback_policy.allows_physical() {
                    return Err(agent_desktop_core::RouteError::PhysicalFallbackDenied {
                        action: action.kind_name().to_string(),
                        reason: "PhysicalFallbackPolicy::Deny prevented SendInput dispatch"
                            .to_string(),
                    }
                    .to_adapter_error());
                }
                // Level 3: In-process physical input guard.
                let _physical_lease = if let Some(locks) = &self.locks {
                    Some(
                        locks
                            .acquire_physical_input_guard(
                                &self.agent_id,
                                Some(std::time::Duration::from_millis(500)),
                                Some(deadline.remaining()),
                            )
                            .map_err(|err| lease_error_to_adapter_error(&err))?,
                    )
                } else {
                    None
                };
                // Level 4: Global inter-process physical input mutex (dropped right before Verify).
                let _physical_mutex = PhysicalInputMutex::acquire(deadline).map_err(|err| {
                    err.with_disposition(agent_desktop_core::DeliverySemantics::not_delivered())
                })?;
                imp::execute_physical_guarded(element, action, live_snapshot.bounds, deadline)?
            }
        };
        let act_ms = act_started.elapsed().as_secs_f64() * 1000.0;

        // 4. Verify (Observe -> Act -> Verify adaptive readback)
        let explicit_expected = expected.is_some();
        let expected_outcome = expected.unwrap_or_else(|| default_expected_outcome(action));
        let verifier = UiaVerifier::new(
            VerifyMode::for_action(action, &expected_outcome, explicit_expected)
                .poll_config(self.config.poll_config),
        );
        let verification =
            verifier.verify_with_observer(&expected_outcome, before, delivered, deadline, observer);
        let verify_ms = verification.verify_ms;
        let total_ms = total_started.elapsed().as_secs_f64() * 1000.0;

        Ok(HybridExecutionResult {
            ref_id: ref_id.to_string(),
            layer: decision.layer,
            pattern: decision.pattern,
            verdict: verification.verdict,
            verification,
            metrics: HybridActionMetrics {
                validate_ms,
                act_ms,
                verify_ms,
                total_ms,
            },
        })
    }

    /// Resolves a unique live element from `candidates` using multi-factor
    /// fingerprint validation (rejecting duplicates as `AmbiguousTarget`), then
    /// executes the action on the unique match.
    pub fn execute_from_candidates(
        &self,
        ref_id: &str,
        candidates: &[UIAElement],
        action: &ControlAction,
        expected: Option<ExpectedOutcome>,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> Result<HybridExecutionResult, AdapterError> {
        deadline.ensure_remaining()?;
        let snapshots: Vec<_> = candidates
            .iter()
            .map(|el| capture_live_snapshot(el, fallback_hwnd, deadline))
            .collect();
        let (matched_idx, _) = self
            .fingerprints
            .validate_candidates(
                ref_id,
                &snapshots,
                self.config.bounds_tolerance,
                self.config.check_bounds_on_validate,
            )
            .map_err(|err| err.to_adapter_error())?;

        let target = candidates.get(matched_idx).ok_or_else(|| {
            AdapterError::new(
                agent_desktop_core::ErrorCode::StaleRef,
                "Matched candidate index out of range",
            )
        })?;
        self.execute(ref_id, target, action, expected, fallback_hwnd, deadline)
    }
}

/// Computes the physical-pixel center point of a UIA `BoundingRectangle` after
/// validating finite positive dimensions.
pub fn dpi_calibrated_center(bounds: &Rect) -> Option<Point> {
    if !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
        || bounds.width <= 0.0
        || bounds.height <= 0.0
    {
        return None;
    }
    Some(Point {
        x: bounds.x + bounds.width / 2.0,
        y: bounds.y + bounds.height / 2.0,
    })
}

fn default_expected_outcome(action: &ControlAction) -> ExpectedOutcome {
    match action {
        ControlAction::SetValue { value } => ExpectedOutcome::ValueEquals {
            expected: value.clone(),
        },
        ControlAction::Toggle { target } => ExpectedOutcome::ToggleState { target: *target },
        ControlAction::SelectItem => ExpectedOutcome::Selected { expected: true },
        ControlAction::Expand => ExpectedOutcome::ExpandState { expanded: true },
        ControlAction::Collapse => ExpectedOutcome::ExpandState { expanded: false },
        ControlAction::Scroll { direction, .. } => ExpectedOutcome::Scrolled {
            direction: direction.clone(),
        },
        ControlAction::Invoke => ExpectedOutcome::AnyStateChanged,
        ControlAction::RightClick | ControlAction::Hover | ControlAction::Drag { .. } => {
            ExpectedOutcome::None
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use agent_desktop_core::{
        AdapterError, ControlAction, Deadline, DeliverySemantics, Direction, DragParams, ErrorCode,
        MouseButton, MouseEvent, MouseEventKind, Rect, SemanticPattern,
    };
    use uiautomation::patterns::{
        UIExpandCollapsePattern, UIInvokePattern, UILegacyIAccessiblePattern, UIScrollPattern,
        UISelectionItemPattern, UITogglePattern, UIValuePattern,
    };

    use super::dpi_calibrated_center;
    use crate::actions::mutation::{classify_success, classify_write};
    use crate::actions::physical_target::{
        ensure_click_delivery_ready, ensure_elevation_allows, focus_lost_before_delivery,
        read_click_bounds, verify_foreground_binding,
    };
    use crate::actions::scroll::scroll_amounts;
    use crate::input::drag::synthesize_drag;
    use crate::input::keyboard::{preflight_text, synthesize_text};
    use crate::input::mouse::synthesize_mouse;
    use crate::system::runtime::dpi::ensure_per_monitor_v2;
    use crate::tree::element::UIAElement;
    use crate::tree::properties::property_ids::TreeProperty;
    use crate::tree::properties::read_one;

    const SELFLAG_TAKESELECTION: i32 = 0x2;
    const MAX_SCROLL_STEPS: u32 = 1_000;

    pub(super) fn execute_semantic(
        element: &UIAElement,
        action: &ControlAction,
        pattern: Option<SemanticPattern>,
        known_invoke_available: Option<bool>,
        known_toggle_state: Option<bool>,
        deadline: Deadline,
    ) -> Result<bool, AdapterError> {
        deadline.ensure_remaining()?;
        match (action, pattern) {
            (ControlAction::Invoke, Some(SemanticPattern::Invoke)) => {
                let invoke_avail = known_invoke_available.unwrap_or_else(|| {
                    read_one(element, TreeProperty::InvokeAvailable).flag() == Some(true)
                });
                if invoke_avail {
                    match element.0.get_pattern::<UIInvokePattern>() {
                        Ok(pat) => match pat.invoke() {
                            Ok(()) => classify_success(),
                            Err(err) => classify_write("Invoke", "InvokePattern.Invoke", &err),
                        },
                        Err(err) => classify_write("get_pattern", "InvokePattern.Invoke", &err),
                    }
                } else {
                    match element.0.get_pattern::<UILegacyIAccessiblePattern>() {
                        Ok(pat) => match pat.do_default_action() {
                            Ok(()) => classify_success(),
                            Err(err) => classify_write(
                                "DoDefaultAction",
                                "LegacyIAccessible.DoDefaultAction",
                                &err,
                            ),
                        },
                        Err(err) => {
                            classify_write("get_pattern", "LegacyIAccessible.DoDefaultAction", &err)
                        }
                    }
                }
            }
            (ControlAction::SetValue { value }, Some(SemanticPattern::Value)) => {
                match element.0.get_pattern::<UIValuePattern>() {
                    Ok(pat) => match pat.set_value(value) {
                        Ok(()) => classify_success(),
                        Err(err) => classify_write("SetValue", "ValuePattern.SetValue", &err),
                    },
                    Err(err) => classify_write("get_pattern", "ValuePattern.SetValue", &err),
                }
            }
            (ControlAction::Toggle { target }, Some(SemanticPattern::Toggle)) => {
                let current = known_toggle_state.or_else(|| {
                    match read_one(element, TreeProperty::ToggleState).number() {
                        Some(0) => Some(false),
                        Some(1) => Some(true),
                        _ => None,
                    }
                });
                if let (Some(want), Some(now)) = (*target, current) {
                    if want == now {
                        return Ok(true);
                    }
                }
                let pat = element.0.get_pattern::<UITogglePattern>().map_err(|err| {
                    classify_write("get_pattern", "TogglePattern.Toggle", &err)
                        .err()
                        .unwrap_or_else(|| {
                            AdapterError::new(
                                ErrorCode::ActionFailed,
                                "TogglePattern unavailable on element",
                            )
                        })
                })?;
                match pat.toggle() {
                    Ok(()) => classify_success(),
                    Err(err) => classify_write("Toggle", "TogglePattern.Toggle", &err),
                }
            }
            (ControlAction::SelectItem, Some(SemanticPattern::SelectionItem)) => {
                match element.0.get_pattern::<UISelectionItemPattern>() {
                    Ok(pat) => match pat.select() {
                        Ok(()) => classify_success(),
                        Err(err) => classify_write("Select", "SelectionItemPattern.Select", &err),
                    },
                    Err(_) => match element.0.get_pattern::<UILegacyIAccessiblePattern>() {
                        Ok(pat) => match pat.select(SELFLAG_TAKESELECTION) {
                            Ok(()) => classify_success(),
                            Err(err) => classify_write("Select", "LegacyIAccessible.Select", &err),
                        },
                        Err(err) => {
                            classify_write("get_pattern", "SelectionItemPattern.Select", &err)
                        }
                    },
                }
            }
            (
                ControlAction::Expand | ControlAction::Collapse,
                Some(SemanticPattern::ExpandCollapse),
            ) => match element.0.get_pattern::<UIExpandCollapsePattern>() {
                Ok(pattern) => {
                    let result = if matches!(action, ControlAction::Expand) {
                        pattern.expand()
                    } else {
                        pattern.collapse()
                    };
                    match result {
                        Ok(()) => classify_success(),
                        Err(err) => classify_write("ExpandCollapse", "ExpandCollapsePattern", &err),
                    }
                }
                Err(err) => classify_write("get_pattern", "ExpandCollapsePattern", &err),
            },
            (ControlAction::Scroll { direction, amount }, Some(SemanticPattern::Scroll)) => {
                if *amount == 0 || *amount > MAX_SCROLL_STEPS {
                    return Err(AdapterError::new(
                        ErrorCode::InvalidArgs,
                        format!("Scroll amount must be between 1 and {MAX_SCROLL_STEPS}"),
                    )
                    .with_disposition(DeliverySemantics::not_delivered()));
                }
                let pat = element.0.get_pattern::<UIScrollPattern>().map_err(|err| {
                    classify_write("get_pattern", "ScrollPattern.Scroll", &err)
                        .err()
                        .unwrap_or_else(|| {
                            AdapterError::new(
                                ErrorCode::ActionNotSupported,
                                "ScrollPattern unavailable on element",
                            )
                        })
                })?;
                let (h_amt, v_amt) = scroll_amounts(direction);
                for _ in 0..*amount {
                    deadline.ensure_remaining()?;
                    if let Err(err) = pat.scroll(h_amt, v_amt) {
                        return classify_write("Scroll", "ScrollPattern.Scroll", &err);
                    }
                }
                Ok(true)
            }
            _ => Err(AdapterError::new(
                ErrorCode::ActionNotSupported,
                format!(
                    "Action '{}' has no Layer 1 semantic pattern handler",
                    action.kind_name()
                ),
            )
            .with_disposition(DeliverySemantics::not_delivered())),
        }
    }

    pub(super) fn execute_physical_guarded(
        element: &UIAElement,
        action: &ControlAction,
        cached_bounds: Option<Rect>,
        deadline: Deadline,
    ) -> Result<bool, AdapterError> {
        deadline.ensure_remaining()?;

        // Establish Per-Monitor DPI Awareness v2 so UIA BoundingRectangle maps
        // 1:1 to SendInput physical virtual-screen coordinates.
        ensure_per_monitor_v2()?;

        // Enforce elevation & foreground guards before physical pointer synthesis.
        ensure_elevation_allows(element)?;
        let foreground_ready = ensure_click_delivery_ready(element, deadline)?;
        if !foreground_ready {
            return Err(focus_lost_before_delivery());
        }

        let live_bounds = read_click_bounds(element).or_else(|err| cached_bounds.ok_or(err))?;
        let center = dpi_calibrated_center(&live_bounds).ok_or_else(|| {
            AdapterError::new(
                ErrorCode::ActionFailed,
                "Target BoundingRectangle is degenerate or non-finite for physical fallback",
            )
            .with_disposition(DeliverySemantics::not_delivered())
        })?;
        center.validate()?;
        verify_foreground_binding(element, &center, deadline)?;

        match action {
            ControlAction::Invoke
            | ControlAction::Toggle { .. }
            | ControlAction::SelectItem
            | ControlAction::Expand
            | ControlAction::Collapse => {
                synthesize_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Click { count: 1 },
                        point: center,
                        button: MouseButton::Left,
                        modifiers: Vec::new(),
                    },
                    deadline,
                )?;
                Ok(true)
            }
            ControlAction::RightClick => {
                synthesize_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Click { count: 1 },
                        point: center,
                        button: MouseButton::Right,
                        modifiers: Vec::new(),
                    },
                    deadline,
                )?;
                Ok(true)
            }
            ControlAction::Hover => {
                synthesize_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Move,
                        point: center,
                        button: MouseButton::Left,
                        modifiers: Vec::new(),
                    },
                    deadline,
                )?;
                Ok(true)
            }
            ControlAction::Drag { to, duration_ms } => {
                to.validate()?;
                synthesize_drag(
                    DragParams {
                        from: center,
                        to: to.clone(),
                        duration_ms: *duration_ms,
                        drop_delay_ms: None,
                    },
                    deadline,
                )?;
                Ok(true)
            }
            ControlAction::Scroll { direction, amount } => {
                let delta = f64::from((*amount).clamp(1, MAX_SCROLL_STEPS));
                let (delta_x, delta_y) = match direction {
                    Direction::Up => (0.0, delta),
                    Direction::Down => (0.0, -delta),
                    Direction::Right => (delta, 0.0),
                    Direction::Left => (-delta, 0.0),
                };
                synthesize_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Wheel { delta_x, delta_y },
                        point: center,
                        button: MouseButton::Left,
                        modifiers: Vec::new(),
                    },
                    deadline,
                )?;
                Ok(true)
            }
            ControlAction::SetValue { value } => {
                preflight_text(value, deadline)?;
                synthesize_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Click { count: 1 },
                        point: center,
                        button: MouseButton::Left,
                        modifiers: Vec::new(),
                    },
                    deadline,
                )?;
                synthesize_text(value, deadline, |chunk_deadline| {
                    let ready = ensure_click_delivery_ready(element, chunk_deadline)?;
                    if ready {
                        Ok(())
                    } else {
                        Err(focus_lost_before_delivery())
                    }
                })?;
                Ok(true)
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use agent_desktop_core::{AdapterError, ControlAction, Deadline, Rect, SemanticPattern};

    use crate::tree::element::UIAElement;

    pub(super) fn execute_semantic(
        _element: &UIAElement,
        action: &ControlAction,
        _pattern: Option<SemanticPattern>,
        _known_invoke_available: Option<bool>,
        _known_toggle_state: Option<bool>,
        _deadline: Deadline,
    ) -> Result<bool, AdapterError> {
        Err(AdapterError::not_supported(action.kind_name()))
    }

    pub(super) fn execute_physical_guarded(
        _element: &UIAElement,
        action: &ControlAction,
        _cached_bounds: Option<Rect>,
        _deadline: Deadline,
    ) -> Result<bool, AdapterError> {
        Err(AdapterError::not_supported(action.kind_name()))
    }
}
