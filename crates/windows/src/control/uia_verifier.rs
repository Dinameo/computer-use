//! Windows UIA live observation, fingerprint capture, capability detection,
//! and adaptive Observe → Act → Verify readback.

use agent_desktop_core::{
    AdaptivePollConfig, ControlCapabilities, Deadline, ElementFingerprint, ExpectedOutcome,
    LiveElementSnapshot, StateObservation, VerificationReport, adaptive_verify,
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

/// Inspects a live Windows UIA element's control pattern & bounds capabilities
/// for the Dual-Layer Action Router.
pub fn inspect_capabilities(element: &UIAElement) -> ControlCapabilities {
    imp::inspect_capabilities(element)
}

/// Reads an `IsPassword`-gated [`StateObservation`] from a live Windows UIA element.
pub fn observe_state(element: &UIAElement) -> StateObservation {
    imp::observe_state(element)
}

/// Reads only the UIA state needed to evaluate `expected`.
pub fn observe_state_targeted(
    element: &UIAElement,
    expected: &ExpectedOutcome,
) -> StateObservation {
    imp::observe_state_targeted(element, expected)
}

/// Windows UIA post-action verifier backed by bounded adaptive polling.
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
        adaptive_verify(expected, before, delivered, self.config, deadline, || {
            Some(observe_state_targeted(element, expected))
        })
    }

    /// Runs bounded adaptive readback using a custom state observer closure
    /// (useful when an action on one control mutates a sibling status control).
    pub fn verify_with_observer(
        &self,
        expected: &ExpectedOutcome,
        before: StateObservation,
        delivered: bool,
        deadline: Deadline,
        observer: impl FnMut() -> Option<StateObservation>,
    ) -> VerificationReport {
        adaptive_verify(expected, before, delivered, self.config, deadline, observer)
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use agent_desktop_core::{
        ControlCapabilities, Deadline, Direction, ElementFingerprint, ExpectedOutcome,
        LiveElementSnapshot, LocatorField, Rect, StateObservation,
    };
    use uiautomation::patterns::{UIScrollPattern, UIValuePattern};
    use uiautomation::types::ControlType;

    use crate::tree::automation::automation_client;
    use crate::tree::element::UIAElement;
    use crate::tree::hit_test::corroborate::first_native_hwnd;
    use crate::tree::properties::property_ids::TreeProperty;
    use crate::tree::properties::{read_one, rect_has_area};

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
        let is_password = read_one(element, TreeProperty::IsPassword).flag() == Some(true);
        let hwnd = resolve_hwnd(element, deadline).or(fallback_hwnd);
        let runtime_id = element
            .0
            .get_runtime_id()
            .ok()
            .filter(|rid| !rid.is_empty());
        let control_type = read_control_type_name(element);
        let automation_id = read_one(element, TreeProperty::AutomationId).non_blank_text();
        let name = if is_password {
            None
        } else {
            read_one(element, TreeProperty::Name).non_blank_text()
        };
        let bounds = read_bounds(element);
        let is_enabled = read_one(element, TreeProperty::IsEnabled).flag();
        let is_offscreen = read_one(element, TreeProperty::IsOffscreen).flag();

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
        let invoke = read_one(element, TreeProperty::InvokeAvailable).flag() == Some(true);
        let value_available = read_one(element, TreeProperty::ValueAvailable).flag() == Some(true);
        let value_read_only = read_one(element, TreeProperty::ValueIsReadOnly).flag() == Some(true);
        let value_writable = value_available && !value_read_only;
        let toggle = read_one(element, TreeProperty::ToggleAvailable).flag() == Some(true);
        let selection_item =
            read_one(element, TreeProperty::SelectionItemAvailable).flag() == Some(true);
        let scroll = read_one(element, TreeProperty::ScrollAvailable).flag() == Some(true);
        let expand_collapse =
            read_one(element, TreeProperty::ExpandCollapseAvailable).flag() == Some(true);
        let legacy_default_action = read_one(element, TreeProperty::LegacyDefaultAction)
            .non_blank_text()
            .is_some();
        let has_bounds = read_bounds(element).is_some_and(|rect| rect_has_area(&rect));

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
        let is_password = read_one(element, TreeProperty::IsPassword).flag() == Some(true);

        let value = if is_password {
            None
        } else {
            read_text_value(element)
        };

        let toggle_state = match read_one(element, TreeProperty::ToggleState).number() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        };

        let is_selected = read_one(element, TreeProperty::SelectionItemIsSelected).flag();
        let has_focus = read_one(element, TreeProperty::HasKeyboardFocus).flag();
        let is_enabled = read_one(element, TreeProperty::IsEnabled).flag();
        let name = if is_password {
            None
        } else {
            match read_one(element, TreeProperty::Name).text() {
                LocatorField::Known(text) => Some(text),
                _ => None,
            }
        };
        let bounds = read_bounds(element);

        let (scroll_percent_vertical, scroll_percent_horizontal) =
            if read_one(element, TreeProperty::ScrollAvailable).flag() == Some(true) {
                match element.0.get_pattern::<UIScrollPattern>() {
                    Ok(pattern) => (
                        pattern
                            .get_vertical_scroll_percent()
                            .ok()
                            .filter(|v| *v >= 0.0),
                        pattern
                            .get_horizontal_scroll_percent()
                            .ok()
                            .filter(|v| *v >= 0.0),
                    ),
                    Err(_) => (None, None),
                }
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
            expand_collapse_state: match read_one(element, TreeProperty::ExpandCollapseState)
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
        match expected {
            ExpectedOutcome::ValueEquals { .. } => {
                let is_password = read_one(element, TreeProperty::IsPassword).flag() == Some(true);
                StateObservation {
                    value: (!is_password).then(|| read_text_value(element)).flatten(),
                    ..StateObservation::default()
                }
            }
            ExpectedOutcome::ToggleState { .. } => StateObservation {
                toggle_state: match read_one(element, TreeProperty::ToggleState).number() {
                    Some(0) => Some(false),
                    Some(1) => Some(true),
                    _ => None,
                },
                ..StateObservation::default()
            },
            ExpectedOutcome::Selected { .. } => StateObservation {
                is_selected: read_one(element, TreeProperty::SelectionItemIsSelected).flag(),
                ..StateObservation::default()
            },
            ExpectedOutcome::Scrolled { direction } => {
                let percent =
                    if read_one(element, TreeProperty::ScrollAvailable).flag() == Some(true) {
                        element
                            .0
                            .get_pattern::<UIScrollPattern>()
                            .ok()
                            .and_then(|pattern| match direction {
                                Direction::Up | Direction::Down => pattern
                                    .get_vertical_scroll_percent()
                                    .ok()
                                    .filter(|value| *value >= 0.0),
                                Direction::Left | Direction::Right => pattern
                                    .get_horizontal_scroll_percent()
                                    .ok()
                                    .filter(|value| *value >= 0.0),
                            })
                    } else {
                        None
                    };
                let bounds = if percent.is_none() {
                    read_bounds(element)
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
                expand_collapse_state: match read_one(element, TreeProperty::ExpandCollapseState)
                    .number()
                {
                    Some(1) => Some(true),
                    Some(0) => Some(false),
                    _ => None,
                },
                ..StateObservation::default()
            },
            ExpectedOutcome::AnyStateChanged => observe_state(element),
            ExpectedOutcome::None => StateObservation::default(),
        }
    }

    fn read_text_value(element: &UIAElement) -> Option<String> {
        if let LocatorField::Known(text) = read_one(element, TreeProperty::Value).text() {
            return Some(text);
        }
        if read_one(element, TreeProperty::ValueAvailable).flag() == Some(true) {
            if let Ok(pattern) = element.0.get_pattern::<UIValuePattern>() {
                if let Ok(text) = pattern.get_value() {
                    return Some(text);
                }
            }
        }
        match read_one(element, TreeProperty::LegacyValue).text() {
            LocatorField::Known(text) => Some(text),
            _ => None,
        }
    }

    fn read_control_type_name(element: &UIAElement) -> String {
        match read_one(element, TreeProperty::ControlType).number() {
            Some(id) => match ControlType::try_from(id) {
                Ok(ct) => format!("{ct:?}"),
                Err(_) => format!("ControlType({id})"),
            },
            None => "Unknown".to_string(),
        }
    }

    fn read_bounds(element: &UIAElement) -> Option<Rect> {
        match read_one(element, TreeProperty::BoundingRectangle).bounds() {
            LocatorField::Known(rect) => Some(rect),
            _ => None,
        }
    }

    fn resolve_hwnd(element: &UIAElement, deadline: Deadline) -> Option<u64> {
        if let Ok(handle) = element.0.get_native_window_handle() {
            let raw: isize = handle.into();
            if raw != 0 {
                return Some(raw as usize as u64);
            }
        }
        let client = automation_client().ok()?;
        let walker = client.get_raw_view_walker().ok()?;
        let hwnd = first_native_hwnd(element, &walker, deadline)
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

    pub(super) fn inspect_capabilities(_element: &UIAElement) -> ControlCapabilities {
        ControlCapabilities::default()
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
}
