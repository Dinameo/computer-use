//! Observe → Act → Verify engine with bounded adaptive polling.
//!
//! Replaces fixed `sleep` calls with fast immediate readback followed by
//! exponentially backed-off adaptive polling bounded by both the verification
//! timeout and the operation [`Deadline`]. Classifies every outcome into one of
//! four explicit verdicts:
//! - [`VerificationVerdict::DeliveredVerified`]
//! - [`VerificationVerdict::DeliveredUnverified`]
//! - [`VerificationVerdict::NotDelivered`]
//! - [`VerificationVerdict::PostActionMismatch`]

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::control::router::{ExecutionLayer, SemanticPattern};
use crate::{Deadline, Direction, Rect};

/// Default initial adaptive poll interval in milliseconds.
pub const DEFAULT_INITIAL_POLL_MS: u64 = 8;
/// Default maximum adaptive poll interval in milliseconds.
pub const DEFAULT_MAX_POLL_MS: u64 = 80;
/// Default verification timeout in milliseconds.
pub const DEFAULT_VERIFY_TIMEOUT_MS: u64 = 600;

/// Final delivery & post-action readback classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationVerdict {
    /// Action delivered and post-action readback proved the expected state.
    DeliveredVerified,
    /// Action call succeeded, but post-action state could not be proven
    /// (e.g., transient invoke button or password/unreadable state).
    DeliveredUnverified,
    /// Action was not delivered (pre-delivery failure or rejected API call).
    NotDelivered,
    /// Action was delivered, but post-action readback contradicted the expected state.
    PostActionMismatch,
}

/// Verification strategy selected for an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    Skip,
    ImmediateOnce,
    FastTransient { timeout_ms: u64 },
    BoundedAdaptive { timeout_ms: u64 },
}

impl VerifyMode {
    pub fn for_action(
        action: &crate::control::router::ControlAction,
        expected: &ExpectedOutcome,
        explicit: bool,
    ) -> Self {
        use crate::control::router::ControlAction;
        if matches!(expected, ExpectedOutcome::None) {
            Self::Skip
        } else if matches!(action, ControlAction::Invoke) {
            if !explicit && matches!(expected, ExpectedOutcome::AnyStateChanged) {
                Self::ImmediateOnce
            } else {
                Self::FastTransient { timeout_ms: 150 }
            }
        } else {
            Self::BoundedAdaptive {
                timeout_ms: DEFAULT_VERIFY_TIMEOUT_MS,
            }
        }
    }

    pub fn poll_config(self, mut config: AdaptivePollConfig) -> AdaptivePollConfig {
        match self {
            Self::Skip | Self::ImmediateOnce => config.timeout_ms = 0,
            Self::FastTransient { timeout_ms } | Self::BoundedAdaptive { timeout_ms } => {
                config.timeout_ms = timeout_ms
            }
        }
        config
    }
}

/// Bounded adaptive polling schedule (exponential backoff with cap).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptivePollConfig {
    pub initial_interval_ms: u64,
    pub max_interval_ms: u64,
    pub timeout_ms: u64,
    /// Numerator of the backoff growth factor (default 3 -> 1.5x).
    pub backoff_num: u64,
    /// Denominator of the backoff growth factor (default 2 -> 1.5x).
    pub backoff_den: u64,
}

impl Default for AdaptivePollConfig {
    fn default() -> Self {
        Self {
            initial_interval_ms: DEFAULT_INITIAL_POLL_MS,
            max_interval_ms: DEFAULT_MAX_POLL_MS,
            timeout_ms: DEFAULT_VERIFY_TIMEOUT_MS,
            backoff_num: 3,
            backoff_den: 2,
        }
    }
}

impl AdaptivePollConfig {
    /// Computes the next polling interval with safe saturating arithmetic.
    pub fn next_interval_ms(&self, current_ms: u64) -> u64 {
        let den = self.backoff_den.max(1);
        let num = self.backoff_num.max(den);
        let base = current_ms.max(1);
        let grown = base
            .saturating_mul(num)
            .div_ceil(den)
            .max(base.saturating_add(1));
        grown.min(self.max_interval_ms.max(self.initial_interval_ms.max(1)))
    }
}

/// Snapshot of observable UI control state before or after an action.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StateObservation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toggle_state: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_focus: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_percent_vertical: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_percent_horizontal: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand_collapse_state: Option<bool>,
}

/// Expected post-action effect to check during the Verify phase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExpectedOutcome {
    /// Target's readable text value equals `expected`.
    ValueEquals { expected: String },
    /// Target's toggle state equals `target`, or flipped relative to pre-action when `None`.
    ToggleState { target: Option<bool> },
    /// Target's `SelectionItem.IsSelected` equals `expected`.
    Selected { expected: bool },
    /// Target scrolled along `direction` (scroll percent moved or bounds shifted).
    Scrolled { direction: Direction },
    /// Target's expand/collapse state equals the requested expanded value.
    ExpandState { expanded: bool },
    /// Any observable field in [`StateObservation`] changed relative to pre-action state.
    AnyStateChanged,
    /// No deterministic state assertion (records readback as `DeliveredUnverified`).
    None,
}

/// Internal evaluation of one readback probe against an [`ExpectedOutcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectationMatch {
    Matched(String),
    Mismatch(String),
    Unverifiable(String),
}

/// Detailed verification report produced by the Verify phase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub verdict: VerificationVerdict,
    pub probes: u32,
    pub verify_ms: f64,
    pub before: StateObservation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<StateObservation>,
    pub detail: String,
}

/// Per-stage latency telemetry for one hybrid action execution.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HybridActionMetrics {
    pub validate_ms: f64,
    pub act_ms: f64,
    pub verify_ms: f64,
    pub total_ms: f64,
}

/// Full structured result of executing an action through the hybrid controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridExecutionResult {
    pub ref_id: String,
    pub layer: ExecutionLayer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<SemanticPattern>,
    pub verdict: VerificationVerdict,
    pub verification: VerificationReport,
    pub metrics: HybridActionMetrics,
}

/// Evaluates one post-action [`StateObservation`] against [`ExpectedOutcome`].
pub fn evaluate_expectation(
    expected: &ExpectedOutcome,
    before: &StateObservation,
    after: &StateObservation,
) -> ExpectationMatch {
    match expected {
        ExpectedOutcome::ValueEquals { expected } => match after.value.as_deref() {
            Some(actual) if normalize_value(actual) == normalize_value(expected) => {
                ExpectationMatch::Matched("readback value matched expected text".to_string())
            }
            Some(actual) => ExpectationMatch::Mismatch(format!(
                "expected value of {} chars, readback had {} chars",
                expected.chars().count(),
                actual.chars().count()
            )),
            None => ExpectationMatch::Unverifiable(
                "post-action value is unreadable or password-protected".to_string(),
            ),
        },

        ExpectedOutcome::ToggleState { target } => {
            match (before.toggle_state, after.toggle_state) {
                (_, Some(actual)) => match target {
                    Some(want) if actual == *want => {
                        ExpectationMatch::Matched(format!("toggle state confirmed as {actual}"))
                    }
                    Some(want) => ExpectationMatch::Mismatch(format!(
                        "expected toggle state {want}, readback was {actual}"
                    )),
                    None => match before.toggle_state {
                        Some(prev) if actual != prev => ExpectationMatch::Matched(format!(
                            "toggle state flipped ({prev} -> {actual})"
                        )),
                        Some(prev) => ExpectationMatch::Mismatch(format!(
                            "toggle state remained unchanged at {prev}"
                        )),
                        None => ExpectationMatch::Unverifiable(
                            "pre-action toggle state was unavailable for flip comparison"
                                .to_string(),
                        ),
                    },
                },
                (_, None) => ExpectationMatch::Unverifiable(
                    "post-action toggle state is unreadable".to_string(),
                ),
            }
        }

        ExpectedOutcome::Selected { expected } => match after.is_selected {
            Some(actual) if actual == *expected => {
                ExpectationMatch::Matched(format!("selection state confirmed as {actual}"))
            }
            Some(actual) => ExpectationMatch::Mismatch(format!(
                "expected is_selected={expected}, readback was {actual}"
            )),
            None => ExpectationMatch::Unverifiable(
                "post-action selection state is unreadable".to_string(),
            ),
        },

        ExpectedOutcome::Scrolled { direction } => {
            let (before_pct, after_pct) = match direction {
                Direction::Up | Direction::Down => (
                    before.scroll_percent_vertical,
                    after.scroll_percent_vertical,
                ),
                Direction::Left | Direction::Right => (
                    before.scroll_percent_horizontal,
                    after.scroll_percent_horizontal,
                ),
            };
            match (before_pct, after_pct) {
                (Some(b), Some(a)) => {
                    let delta = match direction {
                        Direction::Down | Direction::Right => a - b,
                        Direction::Up | Direction::Left => b - a,
                    };
                    if delta > f64::EPSILON {
                        ExpectationMatch::Matched(format!(
                            "scroll percent moved in {direction:?} direction ({b:.2} -> {a:.2})"
                        ))
                    } else {
                        ExpectationMatch::Mismatch(format!(
                            "scroll percent did not advance in {direction:?} direction ({b:.2} -> {a:.2})"
                        ))
                    }
                }
                _ => match (before.bounds, after.bounds) {
                    (Some(b), Some(a)) if b.bounds_hash() != a.bounds_hash() => {
                        ExpectationMatch::Matched(
                            "scroll verified via bounds shift fallback".to_string(),
                        )
                    }
                    _ => ExpectationMatch::Unverifiable(
                        "scroll percent and bounds delta unavailable".to_string(),
                    ),
                },
            }
        }

        ExpectedOutcome::ExpandState { expanded } => match after.expand_collapse_state {
            Some(actual) if actual == *expanded => {
                ExpectationMatch::Matched(format!("expand state confirmed as {actual}"))
            }
            Some(actual) => {
                ExpectationMatch::Mismatch(format!("expected expanded={expanded}, got {actual}"))
            }
            None => {
                ExpectationMatch::Unverifiable("expand/collapse state is unavailable".to_string())
            }
        },

        ExpectedOutcome::AnyStateChanged => {
            if after != before {
                ExpectationMatch::Matched("post-action element state changed".to_string())
            } else {
                ExpectationMatch::Unverifiable(
                    "element state remained identical after delivery (transient effect possible)"
                        .to_string(),
                )
            }
        }

        ExpectedOutcome::None => ExpectationMatch::Unverifiable(
            "no deterministic post-action assertion requested".to_string(),
        ),
    }
}

/// Executes bounded adaptive polling to verify post-action state.
///
/// Probe #1 runs immediately after `Act` (zero sleep on fast UIA updates).
/// Subsequent probes back off adaptively from `initial_interval_ms` up to
/// `max_interval_ms` until either `ExpectedOutcome` matches or `timeout_ms`
/// (capped by `deadline`) expires.
pub fn adaptive_verify(
    expected: &ExpectedOutcome,
    before: StateObservation,
    delivered: bool,
    config: AdaptivePollConfig,
    deadline: Deadline,
    mut read_state: impl FnMut() -> Option<StateObservation>,
) -> VerificationReport {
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

    let verify_budget = Duration::from_millis(config.timeout_ms);
    let end = deadline.capped(verify_budget);
    let mut interval_ms = config.initial_interval_ms.max(1);
    let mut probes: u32 = 0;
    let mut last_after: Option<StateObservation> = None;
    let mut last_eval: ExpectationMatch;

    loop {
        probes = probes.saturating_add(1);
        let observed = read_state();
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
            last_eval =
                ExpectationMatch::Unverifiable("live state readback returned none".to_string());
        }

        let remaining = end.remaining();
        if remaining.is_zero() {
            break;
        }
        let sleep_dur = Duration::from_millis(interval_ms).min(remaining);
        std::thread::sleep(sleep_dur);
        interval_ms = config.next_interval_ms(interval_ms);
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

/// Strips a single trailing `\r` or `\n` that Win32 RichEdit controls append to
/// `ValuePattern` readback, preserving exact content comparison.
fn normalize_value(raw: &str) -> &str {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\r'))
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_skips_observer_entirely() {
        let calls = std::cell::Cell::new(0);
        let report = adaptive_verify(
            &ExpectedOutcome::None,
            StateObservation::default(),
            true,
            AdaptivePollConfig::default(),
            Deadline::after(100).expect("deadline"),
            || {
                calls.set(calls.get() + 1);
                Some(StateObservation::default())
            },
        );
        assert_eq!(calls.get(), 0);
        assert_eq!(report.probes, 0);
        assert_eq!(report.verdict, VerificationVerdict::DeliveredUnverified);
    }

    #[test]
    fn expand_state_is_verifiable() {
        let result = evaluate_expectation(
            &ExpectedOutcome::ExpandState { expanded: true },
            &StateObservation::default(),
            &StateObservation {
                expand_collapse_state: Some(true),
                ..StateObservation::default()
            },
        );
        assert!(matches!(result, ExpectationMatch::Matched(_)));
    }

    #[test]
    fn verify_modes_use_immediate_and_fast_windows() {
        use crate::control::router::ControlAction;
        assert_eq!(
            VerifyMode::for_action(
                &ControlAction::Invoke,
                &ExpectedOutcome::AnyStateChanged,
                false
            ),
            VerifyMode::ImmediateOnce
        );
        assert_eq!(
            VerifyMode::for_action(
                &ControlAction::Invoke,
                &ExpectedOutcome::ValueEquals {
                    expected: "x".into()
                },
                true
            ),
            VerifyMode::FastTransient { timeout_ms: 150 }
        );
        assert_eq!(
            VerifyMode::for_action(&ControlAction::RightClick, &ExpectedOutcome::None, false),
            VerifyMode::Skip
        );
    }

    #[test]
    fn immediate_value_match_verifies_on_first_probe() {
        let before = StateObservation {
            value: Some("old".into()),
            ..StateObservation::default()
        };
        let deadline = Deadline::after(2_000).expect("deadline");
        let report = adaptive_verify(
            &ExpectedOutcome::ValueEquals {
                expected: "new".into(),
            },
            before,
            true,
            AdaptivePollConfig::default(),
            deadline,
            || {
                Some(StateObservation {
                    value: Some("new".into()),
                    ..StateObservation::default()
                })
            },
        );
        assert_eq!(report.verdict, VerificationVerdict::DeliveredVerified);
        assert_eq!(report.probes, 1);
    }

    #[test]
    fn delayed_convergence_succeeds_via_adaptive_polling() {
        let before = StateObservation {
            toggle_state: Some(false),
            ..StateObservation::default()
        };
        let deadline = Deadline::after(2_000).expect("deadline");
        let mut calls = 0u32;
        let report = adaptive_verify(
            &ExpectedOutcome::ToggleState { target: Some(true) },
            before,
            true,
            AdaptivePollConfig {
                initial_interval_ms: 2,
                max_interval_ms: 10,
                timeout_ms: 200,
                ..AdaptivePollConfig::default()
            },
            deadline,
            || {
                calls += 1;
                Some(StateObservation {
                    toggle_state: Some(calls >= 3),
                    ..StateObservation::default()
                })
            },
        );
        assert_eq!(report.verdict, VerificationVerdict::DeliveredVerified);
        assert_eq!(report.probes, 3);
    }

    #[test]
    fn persistent_value_mismatch_classifies_as_post_action_mismatch() {
        let before = StateObservation {
            value: Some("old".into()),
            ..StateObservation::default()
        };
        let deadline = Deadline::after(2_000).expect("deadline");
        let report = adaptive_verify(
            &ExpectedOutcome::ValueEquals {
                expected: "expected".into(),
            },
            before,
            true,
            AdaptivePollConfig {
                initial_interval_ms: 2,
                max_interval_ms: 5,
                timeout_ms: 25,
                ..AdaptivePollConfig::default()
            },
            deadline,
            || {
                Some(StateObservation {
                    value: Some("still-wrong".into()),
                    ..StateObservation::default()
                })
            },
        );
        assert_eq!(report.verdict, VerificationVerdict::PostActionMismatch);
        assert!(report.probes >= 2);
    }

    #[test]
    fn undelivered_action_immediately_returns_not_delivered() {
        let deadline = Deadline::after(2_000).expect("deadline");
        let report = adaptive_verify(
            &ExpectedOutcome::AnyStateChanged,
            StateObservation::default(),
            false,
            AdaptivePollConfig::default(),
            deadline,
            || panic!("read_state must not run when delivered is false"),
        );
        assert_eq!(report.verdict, VerificationVerdict::NotDelivered);
        assert_eq!(report.probes, 0);
    }

    #[test]
    fn unreadable_value_classifies_as_delivered_unverified() {
        let deadline = Deadline::after(2_000).expect("deadline");
        let report = adaptive_verify(
            &ExpectedOutcome::ValueEquals {
                expected: "secret".into(),
            },
            StateObservation::default(),
            true,
            AdaptivePollConfig {
                initial_interval_ms: 2,
                max_interval_ms: 4,
                timeout_ms: 15,
                ..AdaptivePollConfig::default()
            },
            deadline,
            || Some(StateObservation::default()),
        );
        assert_eq!(report.verdict, VerificationVerdict::DeliveredUnverified);
    }
}
