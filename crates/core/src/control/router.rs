//! Dual-Layer Action Router (Layer 1: Semantic/Background vs Layer 2: Physical Fallback).
//!
//! - **Layer 1 (Semantic / Background — Priority):** Routes actions to UIA
//!   Control Patterns (`Invoke`, `Value`, `Toggle`, `SelectionItem`, `Scroll`)
//!   that execute in the background without moving the user's mouse cursor or
//!   stealing desktop foreground.
//! - **Layer 2 (Physical Fallback — Guarded):** Used only when the control lacks
//!   the required semantic pattern or the action is inherently physical
//!   (`RightClick`, `Hover`, `Drag`). Strictly gated by [`PhysicalFallbackPolicy`]
//!   (`Deny` by default in headless mode; `AllowWithGuard` when explicitly permitted).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{AdapterError, DeliverySemantics, Direction, ErrorCode, InteractionPolicy, Point};

/// High-level action dispatched through the Dual-Layer Action Router.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ControlAction {
    Invoke,
    SetValue {
        value: String,
    },
    Toggle {
        /// `None` flips current state; `Some(true/false)` targets a specific checked state.
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<bool>,
    },
    SelectItem,
    Expand,
    Collapse,
    Scroll {
        direction: Direction,
        amount: u32,
    },
    RightClick,
    Hover,
    Drag {
        to: Point,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
}

impl ControlAction {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::SetValue { .. } => "set_value",
            Self::Toggle { .. } => "toggle",
            Self::SelectItem => "select_item",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Scroll { .. } => "scroll",
            Self::RightClick => "right_click",
            Self::Hover => "hover",
            Self::Drag { .. } => "drag",
        }
    }
}

/// UIA Control Pattern selected for Layer 1 semantic/background execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticPattern {
    Invoke,
    Value,
    Toggle,
    SelectionItem,
    ExpandCollapse,
    Scroll,
}

/// Observed UIA pattern & geometry capabilities of a live control.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlCapabilities {
    pub invoke: bool,
    pub value_writable: bool,
    pub toggle: bool,
    pub selection_item: bool,
    pub expand_collapse: bool,
    pub scroll: bool,
    pub legacy_default_action: bool,
    pub has_bounds: bool,
}

/// Guard policy governing Layer 2 physical `SendInput` fallback.
///
/// Defaults to [`PhysicalFallbackPolicy::Deny`] so headless/background agents
/// never silently hijack the user's mouse cursor or desktop foreground.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalFallbackPolicy {
    /// Headless default: refuse every Layer 2 physical fallback with `PolicyDenied`.
    #[default]
    Deny,
    /// Permit Layer 2 physical fallback only after elevation, foreground, DPI,
    /// and live-bounds guards succeed.
    AllowWithGuard,
}

impl PhysicalFallbackPolicy {
    /// Derives a fallback policy from core's [`InteractionPolicy`].
    pub fn from_interaction_policy(policy: InteractionPolicy) -> Self {
        if policy.is_headed() {
            Self::AllowWithGuard
        } else {
            Self::Deny
        }
    }

    pub fn allows_physical(self) -> bool {
        matches!(self, Self::AllowWithGuard)
    }
}

/// Which execution layer the router selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionLayer {
    /// Layer 1: Semantic UIA Control Pattern execution in background.
    SemanticBackground,
    /// Layer 2: Guarded physical `SendInput` execution at DPI-calibrated bounds center.
    PhysicalFallback,
}

/// Routing outcome describing how an action will be executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub layer: ExecutionLayer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<SemanticPattern>,
    pub requires_physical_guard: bool,
    pub reason: String,
}

/// Structured failure returned when routing refuses execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteError {
    #[error("physical fallback denied for '{action}': {reason}")]
    PhysicalFallbackDenied { action: String, reason: String },

    #[error("no eligible route for '{action}': {reason}")]
    NoEligibleRoute { action: String, reason: String },
}

impl RouteError {
    pub fn to_adapter_error(&self) -> AdapterError {
        match self {
            Self::PhysicalFallbackDenied { action, reason } => AdapterError::new(
                ErrorCode::PolicyDenied,
                format!("Physical fallback denied for '{action}': {reason}"),
            )
            .with_details(serde_json::json!({
                "kind": "physical_fallback_denied",
                "action": action,
                "reason": reason,
                "policy": "deny",
            }))
            .with_suggestion(
                "Use a control exposing semantic UIA patterns or explicitly enable PhysicalFallbackPolicy::AllowWithGuard in headed mode.",
            )
            .with_disposition(DeliverySemantics::not_delivered()),

            Self::NoEligibleRoute { action, reason } => AdapterError::new(
                ErrorCode::ActionNotSupported,
                format!("No eligible route for '{action}': {reason}"),
            )
            .with_details(serde_json::json!({
                "kind": "no_eligible_route",
                "action": action,
                "reason": reason,
            }))
            .with_disposition(DeliverySemantics::not_delivered()),
        }
    }
}

/// Deterministic Dual-Layer Action Router.
#[derive(Debug, Clone, Copy, Default)]
pub struct ActionRouter {
    policy: PhysicalFallbackPolicy,
}

impl ActionRouter {
    pub fn new(policy: PhysicalFallbackPolicy) -> Self {
        Self { policy }
    }

    pub fn headless() -> Self {
        Self::new(PhysicalFallbackPolicy::Deny)
    }

    pub fn allow_with_guard() -> Self {
        Self::new(PhysicalFallbackPolicy::AllowWithGuard)
    }

    pub fn policy(&self) -> PhysicalFallbackPolicy {
        self.policy
    }

    /// Chooses between Layer 1 (Semantic/Background) and Layer 2 (Physical Fallback).
    pub fn route(
        &self,
        action: &ControlAction,
        caps: &ControlCapabilities,
    ) -> Result<RouteDecision, RouteError> {
        // Layer 1: Always prefer semantic/background UIA Control Patterns when available.
        match action {
            ControlAction::Invoke => {
                if caps.invoke || caps.legacy_default_action {
                    return Ok(RouteDecision {
                        layer: ExecutionLayer::SemanticBackground,
                        pattern: Some(SemanticPattern::Invoke),
                        requires_physical_guard: false,
                        reason: if caps.invoke {
                            "InvokePattern available for background execution".to_string()
                        } else {
                            "LegacyIAccessible.DoDefaultAction available for background execution"
                                .to_string()
                        },
                    });
                }
                self.route_physical(
                    action,
                    caps,
                    "control lacks Invoke/LegacyDefaultAction pattern",
                )
            }
            ControlAction::SetValue { .. } => {
                if caps.value_writable {
                    return Ok(RouteDecision {
                        layer: ExecutionLayer::SemanticBackground,
                        pattern: Some(SemanticPattern::Value),
                        requires_physical_guard: false,
                        reason: "Writable ValuePattern available for background execution"
                            .to_string(),
                    });
                }
                self.route_physical(action, caps, "control lacks writable ValuePattern")
            }
            ControlAction::Toggle { .. } => {
                if caps.toggle {
                    return Ok(RouteDecision {
                        layer: ExecutionLayer::SemanticBackground,
                        pattern: Some(SemanticPattern::Toggle),
                        requires_physical_guard: false,
                        reason: "TogglePattern available for background execution".to_string(),
                    });
                }
                self.route_physical(action, caps, "control lacks TogglePattern")
            }
            ControlAction::SelectItem => {
                if caps.selection_item {
                    return Ok(RouteDecision {
                        layer: ExecutionLayer::SemanticBackground,
                        pattern: Some(SemanticPattern::SelectionItem),
                        requires_physical_guard: false,
                        reason: "SelectionItemPattern available for background execution"
                            .to_string(),
                    });
                }
                self.route_physical(action, caps, "control lacks SelectionItemPattern")
            }
            ControlAction::Expand | ControlAction::Collapse => {
                if caps.expand_collapse {
                    Ok(RouteDecision {
                        layer: ExecutionLayer::SemanticBackground,
                        pattern: Some(SemanticPattern::ExpandCollapse),
                        requires_physical_guard: false,
                        reason: "ExpandCollapsePattern available".to_string(),
                    })
                } else {
                    self.route_physical(action, caps, "control lacks ExpandCollapsePattern")
                }
            }
            ControlAction::Scroll { .. } => {
                if caps.scroll {
                    return Ok(RouteDecision {
                        layer: ExecutionLayer::SemanticBackground,
                        pattern: Some(SemanticPattern::Scroll),
                        requires_physical_guard: false,
                        reason: "ScrollPattern available for background execution".to_string(),
                    });
                }
                self.route_physical(action, caps, "control lacks ScrollPattern")
            }
            ControlAction::RightClick | ControlAction::Hover | ControlAction::Drag { .. } => {
                self.route_physical(action, caps, "action requires physical pointer synthesis")
            }
        }
    }

    fn route_physical(
        &self,
        action: &ControlAction,
        caps: &ControlCapabilities,
        fallback_reason: &str,
    ) -> Result<RouteDecision, RouteError> {
        match self.policy {
            PhysicalFallbackPolicy::Deny => Err(RouteError::PhysicalFallbackDenied {
                action: action.kind_name().to_string(),
                reason: format!(
                    "{fallback_reason}; PhysicalFallbackPolicy::Deny blocks SendInput cursor/foreground takeover"
                ),
            }),
            PhysicalFallbackPolicy::AllowWithGuard => {
                if !caps.has_bounds {
                    return Err(RouteError::NoEligibleRoute {
                        action: action.kind_name().to_string(),
                        reason: format!(
                            "{fallback_reason}, and target exposes no valid BoundingRectangle for physical fallback"
                        ),
                    });
                }
                Ok(RouteDecision {
                    layer: ExecutionLayer::PhysicalFallback,
                    pattern: None,
                    requires_physical_guard: true,
                    reason: format!("{fallback_reason}; permitted via AllowWithGuard"),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer1_semantic_patterns_win_in_headless_mode() {
        let router = ActionRouter::headless();
        let caps = ControlCapabilities {
            invoke: true,
            value_writable: true,
            toggle: true,
            selection_item: true,
            expand_collapse: true,
            scroll: true,
            legacy_default_action: false,
            has_bounds: true,
        };

        let cases = [
            (ControlAction::Invoke, SemanticPattern::Invoke),
            (
                ControlAction::SetValue {
                    value: "hello".into(),
                },
                SemanticPattern::Value,
            ),
            (
                ControlAction::Toggle { target: Some(true) },
                SemanticPattern::Toggle,
            ),
            (ControlAction::SelectItem, SemanticPattern::SelectionItem),
            (
                ControlAction::Scroll {
                    direction: Direction::Down,
                    amount: 2,
                },
                SemanticPattern::Scroll,
            ),
        ];

        for (action, expected_pattern) in cases {
            let decision = router
                .route(&action, &caps)
                .expect("semantic route must succeed in headless mode");
            assert_eq!(decision.layer, ExecutionLayer::SemanticBackground);
            assert_eq!(decision.pattern, Some(expected_pattern));
            assert!(!decision.requires_physical_guard);
        }
    }

    #[test]
    fn expand_and_collapse_route_through_expand_pattern() {
        let router = ActionRouter::headless();
        let caps = ControlCapabilities {
            expand_collapse: true,
            ..ControlCapabilities::default()
        };
        for action in [ControlAction::Expand, ControlAction::Collapse] {
            let decision = router.route(&action, &caps).expect("semantic route");
            assert_eq!(decision.pattern, Some(SemanticPattern::ExpandCollapse));
        }
    }

    #[test]
    fn headless_policy_denies_missing_pattern_and_physical_actions() {
        let router = ActionRouter::headless();
        let no_patterns = ControlCapabilities {
            has_bounds: true,
            ..ControlCapabilities::default()
        };

        let err = router
            .route(&ControlAction::Invoke, &no_patterns)
            .expect_err("missing Invoke pattern must be denied under Deny policy");
        assert!(matches!(err, RouteError::PhysicalFallbackDenied { .. }));
        assert_eq!(err.to_adapter_error().code, ErrorCode::PolicyDenied);

        for action in [
            ControlAction::RightClick,
            ControlAction::Hover,
            ControlAction::Drag {
                to: Point { x: 200.0, y: 200.0 },
                duration_ms: Some(150),
            },
        ] {
            let err = router
                .route(&action, &no_patterns)
                .expect_err("physical action must be denied under Deny policy");
            assert!(matches!(err, RouteError::PhysicalFallbackDenied { .. }));
        }
    }

    #[test]
    fn allow_with_guard_permits_fallback_only_with_valid_bounds() {
        let router = ActionRouter::allow_with_guard();
        let with_bounds = ControlCapabilities {
            has_bounds: true,
            ..ControlCapabilities::default()
        };
        let decision = router
            .route(&ControlAction::RightClick, &with_bounds)
            .expect("RightClick should route to Layer 2 when guarded");
        assert_eq!(decision.layer, ExecutionLayer::PhysicalFallback);
        assert_eq!(decision.pattern, None);
        assert!(decision.requires_physical_guard);

        let without_bounds = ControlCapabilities::default();
        let err = router
            .route(&ControlAction::RightClick, &without_bounds)
            .expect_err("Layer 2 without valid bounds must refuse");
        assert!(matches!(err, RouteError::NoEligibleRoute { .. }));
    }
}
