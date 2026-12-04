//! Windows UIA live observation, fingerprint capture, capability detection,
//! and adaptive Observe → Act → Verify readback.

use std::time::{Duration, Instant};

use agent_desktop_core::control::DEFAULT_INITIAL_POLL_MS;
use agent_desktop_core::{
    AdaptivePollConfig, ControlCapabilities, Deadline, ElementFingerprint, ExpectationMatch,
    ExpectedOutcome, LiveElementSnapshot, StateObservation, VerificationReport,
    VerificationVerdict, evaluate_expectation,
};

use crate::tree::element::UIAElement;

/// Captures a multi-factor [`ElementFingerprint`] from a live Windows UIA element.
pub fn capture_fingerprint(
    ref_id: impl Into<String>,
    element: &UIAElement,
    fallback_hwnd: Option<u64>,
    deadline: Deadline,
) -> ElementFingerprint {
    imp::capture_fingerprint(ref_id.into(), element, fallback_hwnd, deadline)
}

/// Captures a [`LiveElementSnapshot`] from a live Windows UIA element for
/// stale-ref validation prior to acting.
pub fn capture_live_snapshot(
    element: &UIAElement,
    fallback_hwnd: Option<u64>,
    deadline: Deadline,
) -> LiveElementSnapshot {
    imp::capture_live_snapshot(element, fallback_hwnd, deadline)
}

/// Captures a [`LiveElementSnapshot`] from an element whose `ACT_PREFETCH_SET`
/// properties were already prefetched into its UIA cache, falling back to live
/// reads for any uncached slot.
pub fn capture_live_snapshot_from_prefetched(
    element: &UIAElement,
    fallback_hwnd: Option<u64>,
    deadline: Deadline,
) -> LiveElementSnapshot {
    imp::capture_live_snapshot_from_prefetched(element, fallback_hwnd, deadline)
}

/// Inspects a live Windows UIA element's control pattern & bounds capabilities
/// for the Dual-Layer Action Router.
pub fn inspect_capabilities(element: &UIAElement) -> ControlCapabilities {
    imp::inspect_capabilities(element)
}

/// Inspects control pattern & bounds capabilities from a prefetched UIA element
/// cache (falling back to live reads if uncached).
pub fn inspect_capabilities_from_prefetched(element: &UIAElement) -> ControlCapabilities {
    imp::inspect_capabilities_from_prefetched(element)
}

/// Reads an `IsPassword`-gated [`StateObservation`] from a live Windows UIA element.
pub fn observe_state(element: &UIAElement) -> StateObservation {
    imp::observe_state(element)
}

/// Reads only the UIA state needed to evaluate `expected` (live COM read).
pub fn observe_state_targeted(
    element: &UIAElement,
    expected: &ExpectedOutcome,
) -> StateObservation {
    imp::observe_state_targeted(element, expected)
}

/// Reads only the pre-action UIA state needed to evaluate `expected`, using
/// prefetched UIA cache values when available.
pub fn observe_state_targeted_from_prefetched(
    element: &UIAElement,
    expected: &ExpectedOutcome,
) -> StateObservation {
    imp::observe_state_targeted_from_prefetched(element, expected)
}

#[cfg(target_os = "windows")]
pub(crate) fn resolve_live_hwnd(element: &UIAElement, deadline: Deadline) -> Option<u64> {
    imp::resolve_hwnd(element, deadline)
}

/// Windows UIA post-action verifier backed by bounded adaptive polling with
/// `[1, 3, 8] ms` initial micro-backoff.
#[derive(Debug, Clone, Copy, Default)]
pub struct UiaVerifier {
    config: AdaptivePollConfig,
}

impl UiaVerifier {
    pub fn new(config: AdaptivePollConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> AdaptivePollConfig {
        self.config
    }

    /// Runs bounded adaptive readback against `element` until `expected` is
    /// confirmed or the verification timeout/deadline expires.
    pub fn verify_element(
        &self,
        element: &UIAElement,
        expected: &ExpectedOutcome,
        before: StateObservation,
        delivered: bool,
        deadline: Deadline,
    ) -> VerificationReport {
        self.verify_with_observer(expected, before, delivered, deadline, || {
            Some(observe_state_targeted(element, expected))
        })
    }

    /// Runs bounded adaptive readback using a custom state observer closure
    /// (probe #1 at `0 ms`, followed by `[1, 3, 8] ms` micro-backoff before
    /// standard exponential growth, strictly clamped to `deadline`).
    pub fn verify_with_observer(
        &self,
        expected: &ExpectedOutcome,
        before: StateObservation,
        delivered: bool,
        deadline: Deadline,
        mut observer: impl FnMut() -> Option<StateObservation>,
    ) -> VerificationReport {
        const MICRO_BACKOFF_MS: [u64; 3] = [1, 3, 8];

        let started = Instant::now();

        if !delivered {
            return VerificationReport {
                verdict: VerificationVerdict::NotDelivered,
                probes: 0,
                verify_ms: 0.0,
                before,
                after: None,
                detail: "action failed to deliver before verification".to_string(),
            };
        }

        if matches!(expected, ExpectedOutcome::None) {
            return VerificationReport {
                verdict: VerificationVerdict::DeliveredUnverified,
                probes: 0,
                verify_ms: started.elapsed().as_secs_f64() * 1000.0,
                before,
                after: None,
                detail: "delivered without deterministic readback assertion".to_string(),
            };
        }

        let verify_budget = Duration::from_millis(self.config.timeout_ms);
        let end = deadline.capped(verify_budget);
        let max_interval = self
            .config
            .max_interval_ms
            .max(self.config.initial_interval_ms.max(1));
        let mut interval_ms = self.config.initial_interval_ms.max(1);
        let mut sleep_step: usize = 0;
        let mut probes: u32 = 0;
        let mut last_after: Option<StateObservation> = None;
        let mut last_eval: ExpectationMatch;

        loop {
            probes = probes.saturating_add(1);
            let observed = observer();
            if let Some(ref obs) = observed {
                let eval = evaluate_expectation(expected, &before, obs);
                match eval {
                    ExpectationMatch::Matched(detail) => {
                        return VerificationReport {
                            verdict: VerificationVerdict::DeliveredVerified,
                            probes,
                            verify_ms: started.elapsed().as_secs_f64() * 1000.0,
                            before,
                            after: observed,
                            detail,
                        };
                    }
                    other => {
                        last_eval = other;
                        last_after = observed;
                    }
                }
            } else {
                last_eval = ExpectationMatch::Unverifiable(
                    "live state readback returned none".to_string(),
                );
            }

            let remaining = end.remaining();
            if remaining.is_zero() {
                break;
            }

            let planned_ms = if sleep_step < MICRO_BACKOFF_MS.len() {
                let micro = MICRO_BACKOFF_MS[sleep_step];
                let step_ms = if self.config.initial_interval_ms == DEFAULT_INITIAL_POLL_MS {
                    micro.min(max_interval)
                } else {
                    micro.min(interval_ms).min(max_interval)
                };
                sleep_step += 1;
                if sleep_step == MICRO_BACKOFF_MS.len()
                    && self.config.initial_interval_ms == DEFAULT_INITIAL_POLL_MS
                {
                    interval_ms = self.config.next_interval_ms(DEFAULT_INITIAL_POLL_MS);
                }
                step_ms
            } else {
                let cur = interval_ms;
                interval_ms = self.config.next_interval_ms(interval_ms);
                cur
            };

            let sleep_dur = Duration::from_millis(planned_ms.max(1)).min(remaining);
            std::thread::sleep(sleep_dur);
        }

        let (verdict, detail) = match last_eval {
            ExpectationMatch::Matched(msg) => (VerificationVerdict::DeliveredVerified, msg),
            ExpectationMatch::Mismatch(msg) => (VerificationVerdict::PostActionMismatch, msg),
            ExpectationMatch::Unverifiable(msg) => (VerificationVerdict::DeliveredUnverified, msg),
        };

        VerificationReport {
            verdict,
            probes,
            verify_ms: started.elapsed().as_secs_f64() * 1000.0,
            before,
            after: last_after,
            detail,
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use agent_desktop_core::{
        ControlCapabilities, Deadline, Direction, ElementFingerprint, ExpectedOutcome,
        LiveElementSnapshot, LocatorField, Rect, StateObservation,
    };
    use uiautomation::patterns::{UIScrollPattern, UIValuePattern};
    use uiautomation::types::{ControlType, UIProperty};
    use uiautomation::variants::Value;

    use crate::tree::automation::with_thread_uia;
    use crate::tree::element::UIAElement;
    use crate::tree::hit_test::corroborate::first_native_hwnd;
    use crate::tree::properties::property_ids::TreeProperty;
    use crate::tree::properties::{PropertyOutcome, read_cached, read_one, rect_has_area};
    use crate::tree::walk::walker_source::runtime_id_of;

    fn read_cached_or_live(element: &UIAElement, property: TreeProperty) -> PropertyOutcome {
        let (props, errors) = read_cached(element, &[property]);
        if errors.is_empty() {
            props.get(property)
        } else {
            read_one(element, property)
        }
    }

    fn read_selected(
        element: &UIAElement,
        property: TreeProperty,
        prefetched: bool,
    ) -> PropertyOutcome {
        if prefetched {
            read_cached_or_live(element, property)
        } else {
            read_one(element, property)
        }
    }

    pub(super) fn capture_fingerprint(
        ref_id: String,
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> ElementFingerprint {
        let live = capture_live_snapshot(element, fallback_hwnd, deadline);
        ElementFingerprint {
            ref_id,
            hwnd: live.hwnd,
            runtime_id: live.runtime_id,
            control_type: live.control_type,
            automation_id: live.automation_id,
            name: live.name,
            bounds: live.bounds,
        }
    }

    pub(super) fn capture_live_snapshot(
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> LiveElementSnapshot {
        capture_snapshot_impl(element, fallback_hwnd, deadline, false)
    }

    pub(super) fn capture_live_snapshot_from_prefetched(
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> LiveElementSnapshot {
        capture_snapshot_impl(element, fallback_hwnd, deadline, true)
    }

    fn capture_snapshot_impl(
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
        prefetched: bool,
    ) -> LiveElementSnapshot {
        let is_password =
            read_selected(element, TreeProperty::IsPassword, prefetched).flag() == Some(true);
        let hwnd = if prefetched {
            resolve_hwnd_prefetched(element, fallback_hwnd, deadline)
        } else {
            resolve_hwnd(element, deadline).or(fallback_hwnd)
        };
        let runtime_id = runtime_id_of(element, prefetched);
        let control_type = read_control_type_name(element, prefetched);
        let automation_id =
            read_selected(element, TreeProperty::AutomationId, prefetched).non_blank_text();
        let name = if is_password {
            None
        } else {
            read_selected(element, TreeProperty::Name, prefetched).non_blank_text()
        };
        let bounds = read_bounds(element, prefetched);
        let is_enabled = read_selected(element, TreeProperty::IsEnabled, prefetched).flag();
        let is_offscreen = read_selected(element, TreeProperty::IsOffscreen, prefetched).flag();

        LiveElementSnapshot {
            hwnd,
            runtime_id,
            control_type,
            automation_id,
            name,
            bounds,
            is_enabled,
            is_offscreen,
        }
    }

    pub(super) fn inspect_capabilities(element: &UIAElement) -> ControlCapabilities {
        inspect_capabilities_impl(element, false)
    }

    pub(super) fn inspect_capabilities_from_prefetched(
        element: &UIAElement,
    ) -> ControlCapabilities {
        inspect_capabilities_impl(element, true)
    }

    fn inspect_capabilities_impl(element: &UIAElement, prefetched: bool) -> ControlCapabilities {
        let invoke =
            read_selected(element, TreeProperty::InvokeAvailable, prefetched).flag() == Some(true);
        let value_available =
            read_selected(element, TreeProperty::ValueAvailable, prefetched).flag() == Some(true);
        let value_read_only =
            read_selected(element, TreeProperty::ValueIsReadOnly, prefetched).flag() == Some(true);
        let value_writable = value_available && !value_read_only;
        let toggle =
            read_selected(element, TreeProperty::ToggleAvailable, prefetched).flag() == Some(true);
        let selection_item =
            read_selected(element, TreeProperty::SelectionItemAvailable, prefetched).flag()
                == Some(true);
        let scroll =
            read_selected(element, TreeProperty::ScrollAvailable, prefetched).flag() == Some(true);
        let expand_collapse =
            read_selected(element, TreeProperty::ExpandCollapseAvailable, prefetched).flag()
                == Some(true);
        let legacy_default_action =
            read_selected(element, TreeProperty::LegacyDefaultAction, prefetched)
                .non_blank_text()
                .is_some();
        let has_bounds = read_bounds(element, prefetched).is_some_and(|rect| rect_has_area(&rect));

        ControlCapabilities {
            invoke,
            value_writable,
            toggle,
            selection_item,
            expand_collapse,
            scroll,
            legacy_default_action,
            has_bounds,
        }
    }

    pub(super) fn observe_state(element: &UIAElement) -> StateObservation {
        observe_state_impl(element, false)
    }

    fn observe_state_impl(element: &UIAElement, prefetched: bool) -> StateObservation {
        let is_password =
            read_selected(element, TreeProperty::IsPassword, prefetched).flag() == Some(true);

        let value = if is_password {
            None
        } else {
            read_text_value(element, prefetched)
        };

        let toggle_state = match read_selected(element, TreeProperty::ToggleState, prefetched)
            .number()
        {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        };

        let is_selected =
            read_selected(element, TreeProperty::SelectionItemIsSelected, prefetched).flag();
        let has_focus = read_selected(element, TreeProperty::HasKeyboardFocus, prefetched).flag();
        let is_enabled = read_selected(element, TreeProperty::IsEnabled, prefetched).flag();
        let name = if is_password {
            None
        } else {
            match read_selected(element, TreeProperty::Name, prefetched).text() {
                LocatorField::Known(text) => Some(text),
                _ => None,
            }
        };
        let bounds = read_bounds(element, prefetched);

        let (scroll_percent_vertical, scroll_percent_horizontal) = if read_selected(
            element,
            TreeProperty::ScrollAvailable,
            prefetched,
        )
        .flag()
            == Some(true)
        {
            read_scroll_percents(element, prefetched)
        } else {
            (None, None)
        };

        StateObservation {
            value,
            toggle_state,
            is_selected,
            has_focus,
            is_enabled,
            name,
            bounds,
            scroll_percent_vertical,
            scroll_percent_horizontal,
            expand_collapse_state: match read_selected(
                element,
                TreeProperty::ExpandCollapseState,
                prefetched,
            )
            .number()
            {
                Some(1) => Some(true),
                Some(0) => Some(false),
                _ => None,
            },
        }
    }

    pub(super) fn observe_state_targeted(
        element: &UIAElement,
        expected: &ExpectedOutcome,
    ) -> StateObservation {
        observe_state_targeted_impl(element, expected, false)
    }

    pub(super) fn observe_state_targeted_from_prefetched(
        element: &UIAElement,
        expected: &ExpectedOutcome,
    ) -> StateObservation {
        observe_state_targeted_impl(element, expected, true)
    }

    fn observe_state_targeted_impl(
        element: &UIAElement,
        expected: &ExpectedOutcome,
        prefetched: bool,
    ) -> StateObservation {
        match expected {
            ExpectedOutcome::ValueEquals { .. } => {
                let is_password = read_selected(element, TreeProperty::IsPassword, prefetched)
                    .flag()
                    == Some(true);
                StateObservation {
                    value: (!is_password)
                        .then(|| read_text_value(element, prefetched))
                        .flatten(),
                    ..StateObservation::default()
                }
            }
            ExpectedOutcome::ToggleState { .. } => StateObservation {
                toggle_state: match read_selected(element, TreeProperty::ToggleState, prefetched)
                    .number()
                {
                    Some(0) => Some(false),
                    Some(1) => Some(true),
                    _ => None,
                },
                ..StateObservation::default()
            },
            ExpectedOutcome::Selected { .. } => StateObservation {
                is_selected: read_selected(
                    element,
                    TreeProperty::SelectionItemIsSelected,
                    prefetched,
                )
                .flag(),
                ..StateObservation::default()
            },
            ExpectedOutcome::Scrolled { direction } => {
                let percent = if read_selected(element, TreeProperty::ScrollAvailable, prefetched)
                    .flag()
                    == Some(true)
                {
                    read_scroll_percent_axis(element, direction, prefetched)
                } else {
                    None
                };
                let bounds = if percent.is_none() {
                    read_bounds(element, prefetched)
                } else {
                    None
                };
                let mut state = StateObservation {
                    bounds,
                    ..StateObservation::default()
                };
                match direction {
                    Direction::Up | Direction::Down => state.scroll_percent_vertical = percent,
                    Direction::Left | Direction::Right => state.scroll_percent_horizontal = percent,
                }
                state
            }
            ExpectedOutcome::ExpandState { .. } => StateObservation {
                expand_collapse_state: match read_selected(
                    element,
                    TreeProperty::ExpandCollapseState,
                    prefetched,
                )
                .number()
                {
                    Some(1) => Some(true),
                    Some(0) => Some(false),
                    _ => None,
                },
                ..StateObservation::default()
            },
            ExpectedOutcome::AnyStateChanged => observe_state_impl(element, prefetched),
            ExpectedOutcome::None => StateObservation::default(),
        }
    }

    fn read_scroll_percents(element: &UIAElement, prefetched: bool) -> (Option<f64>, Option<f64>) {
        if prefetched {
            let v = cached_scroll_percent(element, UIProperty::ScrollVerticalScrollPercent);
            let h = cached_scroll_percent(element, UIProperty::ScrollHorizontalScrollPercent);
            if v.is_some() || h.is_some() {
                return (v, h);
            }
        }
        match element.0.get_pattern::<UIScrollPattern>() {
            Ok(pattern) => (
                pattern
                    .get_vertical_scroll_percent()
                    .ok()
                    .filter(|v| *v >= 0.0 && v.is_finite()),
                pattern
                    .get_horizontal_scroll_percent()
                    .ok()
                    .filter(|v| *v >= 0.0 && v.is_finite()),
            ),
            Err(_) => (None, None),
        }
    }

    fn read_scroll_percent_axis(
        element: &UIAElement,
        direction: &Direction,
        prefetched: bool,
    ) -> Option<f64> {
        if prefetched {
            let prop = match direction {
                Direction::Up | Direction::Down => UIProperty::ScrollVerticalScrollPercent,
                Direction::Left | Direction::Right => UIProperty::ScrollHorizontalScrollPercent,
            };
            if let Some(pct) = cached_scroll_percent(element, prop) {
                return Some(pct);
            }
        }
        element
            .0
            .get_pattern::<UIScrollPattern>()
            .ok()
            .and_then(|pattern| match direction {
                Direction::Up | Direction::Down => pattern
                    .get_vertical_scroll_percent()
                    .ok()
                    .filter(|value| *value >= 0.0 && value.is_finite()),
                Direction::Left | Direction::Right => pattern
                    .get_horizontal_scroll_percent()
                    .ok()
                    .filter(|value| *value >= 0.0 && value.is_finite()),
            })
    }

    fn cached_scroll_percent(element: &UIAElement, prop: UIProperty) -> Option<f64> {
        let variant = element.0.get_cached_property_value(prop).ok()?;
        match variant.get_value().ok()? {
            Value::R8(v) if v >= 0.0 && v.is_finite() => Some(v),
            Value::R4(v) => {
                let f = f64::from(v);
                (f >= 0.0 && f.is_finite()).then_some(f)
            }
            _ => None,
        }
    }

    fn read_text_value(element: &UIAElement, prefetched: bool) -> Option<String> {
        if let LocatorField::Known(text) =
            read_selected(element, TreeProperty::Value, prefetched).text()
        {
            return Some(text);
        }
        if read_selected(element, TreeProperty::ValueAvailable, prefetched).flag() == Some(true) {
            if let Ok(pattern) = element.0.get_pattern::<UIValuePattern>() {
                if let Ok(text) = pattern.get_value() {
                    return Some(text);
                }
            }
        }
        match read_selected(element, TreeProperty::LegacyValue, prefetched).text() {
            LocatorField::Known(text) => Some(text),
            _ => None,
        }
    }

    fn read_control_type_name(element: &UIAElement, prefetched: bool) -> String {
        match read_selected(element, TreeProperty::ControlType, prefetched).number() {
            Some(id) => match ControlType::try_from(id) {
                Ok(ct) => format!("{ct:?}"),
                Err(_) => format!("ControlType({id})"),
            },
            None => "Unknown".to_string(),
        }
    }

    fn read_bounds(element: &UIAElement, prefetched: bool) -> Option<Rect> {
        match read_selected(element, TreeProperty::BoundingRectangle, prefetched).bounds() {
            LocatorField::Known(rect) => Some(rect),
            _ => None,
        }
    }

    fn resolve_hwnd_prefetched(
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> Option<u64> {
        if let Ok(handle) = element.0.get_cached_native_window_handle() {
            let raw: isize = handle.into();
            if raw != 0 {
                return Some(raw as usize as u64);
            }
            if fallback_hwnd.is_some() {
                return fallback_hwnd;
            }
        }
        resolve_hwnd(element, deadline).or(fallback_hwnd)
    }

    pub(super) fn resolve_hwnd(element: &UIAElement, deadline: Deadline) -> Option<u64> {
        if let Ok(handle) = element.0.get_native_window_handle() {
            let raw: isize = handle.into();
            if raw != 0 {
                return Some(raw as usize as u64);
            }
        }
        let hwnd = with_thread_uia(|ctx| {
            Ok(first_native_hwnd(element, &ctx.raw_walker, deadline)
                .ok()
                .flatten())
        })
        .ok()
        .flatten()?;
        if hwnd != 0 {
            Some(hwnd as usize as u64)
        } else {
            None
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use agent_desktop_core::{
        ControlCapabilities, Deadline, ElementFingerprint, ExpectedOutcome, LiveElementSnapshot,
        StateObservation,
    };

    use crate::tree::element::UIAElement;

    pub(super) fn capture_fingerprint(
        ref_id: String,
        _element: &UIAElement,
        fallback_hwnd: Option<u64>,
        _deadline: Deadline,
    ) -> ElementFingerprint {
        ElementFingerprint {
            ref_id,
            hwnd: fallback_hwnd,
            runtime_id: None,
            control_type: "Unknown".to_string(),
            automation_id: None,
            name: None,
            bounds: None,
        }
    }

    pub(super) fn capture_live_snapshot(
        _element: &UIAElement,
        fallback_hwnd: Option<u64>,
        _deadline: Deadline,
    ) -> LiveElementSnapshot {
        LiveElementSnapshot {
            hwnd: fallback_hwnd,
            control_type: "Unknown".to_string(),
            ..LiveElementSnapshot::default()
        }
    }

    pub(super) fn capture_live_snapshot_from_prefetched(
        element: &UIAElement,
        fallback_hwnd: Option<u64>,
        deadline: Deadline,
    ) -> LiveElementSnapshot {
        capture_live_snapshot(element, fallback_hwnd, deadline)
    }

    pub(super) fn inspect_capabilities(_element: &UIAElement) -> ControlCapabilities {
        ControlCapabilities::default()
    }

    pub(super) fn inspect_capabilities_from_prefetched(
        element: &UIAElement,
    ) -> ControlCapabilities {
        inspect_capabilities(element)
    }

    pub(super) fn observe_state(_element: &UIAElement) -> StateObservation {
        StateObservation::default()
    }

    pub(super) fn observe_state_targeted(
        _element: &UIAElement,
        _expected: &ExpectedOutcome,
    ) -> StateObservation {
        StateObservation::default()
    }

    pub(super) fn observe_state_targeted_from_prefetched(
        element: &UIAElement,
        expected: &ExpectedOutcome,
    ) -> StateObservation {
        observe_state_targeted(element, expected)
    }
}
