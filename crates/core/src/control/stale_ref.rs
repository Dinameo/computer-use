//! Stale-ref multi-factor fingerprint validation.
//!
//! Stores a multi-factor identity fingerprint
//! `(hwnd, runtime_id, control_type, automation_id, name, bounds)` for each
//! `ref_id` and validates live UIA candidates before any action executes.
//! Any identity drift, ambiguity, or excessive bounds shift is rejected with a
//! structured error (`StaleRef`, `AmbiguousTarget`, or `BoundsShifted`) so the
//! router never performs a blind coordinate click on a moved or recycled target.

use std::hash::{Hash, Hasher};

use rustc_hash::{FxHashMap, FxHasher};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{AdapterError, DeliverySemantics, ErrorCode, Rect};

/// Default maximum allowed center shift in physical pixels before rejecting as
/// [`StaleRefError::BoundsShifted`].
pub const DEFAULT_MAX_CENTER_SHIFT_PX: f64 = 12.0;

/// Default maximum allowed width/height delta in physical pixels before
/// rejecting as [`StaleRefError::BoundsShifted`].
pub const DEFAULT_MAX_SIZE_DELTA_PX: f64 = 12.0;

/// Multi-factor identity fingerprint captured for a `ref_id` at observe time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementFingerprint {
    pub ref_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<Vec<i32>>,
    pub control_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

impl ElementFingerprint {
    /// Computes a deterministic 64-bit hash across the fingerprint's identity
    /// fields for fast telemetry/diff logging.
    pub fn fingerprint_hash(&self) -> u64 {
        let mut hasher = FxHasher::default();
        self.hwnd.hash(&mut hasher);
        self.runtime_id.hash(&mut hasher);
        normalize_token(&self.control_type).hash(&mut hasher);
        self.automation_id.hash(&mut hasher);
        self.name.hash(&mut hasher);
        if let Some(bounds) = self.bounds {
            bounds.bounds_hash().hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// Live attributes observed on a candidate element immediately prior to act.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveElementSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<Vec<i32>>,
    pub control_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_offscreen: Option<bool>,
}

/// Configurable tolerance thresholds for geometry drift validation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundsTolerance {
    pub max_center_shift_px: f64,
    pub max_size_delta_px: f64,
    /// When `true` (default), a changed accessible `name` is rejected as
    /// `StaleRef` even if `hwnd`/`runtime_id` were recycled by the toolkit.
    pub require_name_match: bool,
}

impl Default for BoundsTolerance {
    fn default() -> Self {
        Self {
            max_center_shift_px: DEFAULT_MAX_CENTER_SHIFT_PX,
            max_size_delta_px: DEFAULT_MAX_SIZE_DELTA_PX,
            require_name_match: true,
        }
    }
}

/// Structured rejection returned when a live element fails fingerprint checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StaleRefError {
    #[error("stale ref '{ref_id}': {reason}")]
    StaleRef { ref_id: String, reason: String },

    #[error("ambiguous target for ref '{ref_id}' ({candidate_count} matching candidates): {reason}")]
    AmbiguousTarget {
        ref_id: String,
        candidate_count: usize,
        reason: String,
    },

    #[error(
        "bounds shifted for ref '{ref_id}': center moved {center_shift_px:.1}px, size delta {size_delta_px:.1}px"
    )]
    BoundsShifted {
        ref_id: String,
        expected: Rect,
        actual: Rect,
        center_shift_px: f64,
        size_delta_px: f64,
    },
}

impl StaleRefError {
    /// Converts this validation failure into a core [`AdapterError`] with
    /// explicit `not_delivered` disposition so callers know nothing executed.
    pub fn into_adapter_error(&self) -> AdapterError {
        match self {
            Self::StaleRef { ref_id, reason } => AdapterError::new(
                ErrorCode::StaleRef,
                format!("Ref '{ref_id}' is stale: {reason}"),
            )
            .with_details(serde_json::json!({
                "kind": "stale_ref",
                "ref_id": ref_id,
                "reason": reason,
            }))
            .with_suggestion("Take a fresh snapshot and re-bind the target ref before retrying.")
            .with_disposition(DeliverySemantics::not_delivered()),

            Self::AmbiguousTarget {
                ref_id,
                candidate_count,
                reason,
            } => AdapterError::new(
                ErrorCode::AmbiguousTarget,
                format!("Ref '{ref_id}' matched {candidate_count} live candidates: {reason}"),
            )
            .with_details(serde_json::json!({
                "kind": "ambiguous_target",
                "ref_id": ref_id,
                "candidate_count": candidate_count,
                "reason": reason,
            }))
            .with_suggestion(
                "Refresh the snapshot with a unique runtime_id or automation_id before acting.",
            )
            .with_disposition(DeliverySemantics::not_delivered()),

            Self::BoundsShifted {
                ref_id,
                expected,
                actual,
                center_shift_px,
                size_delta_px,
            } => AdapterError::new(
                ErrorCode::StaleRef,
                format!(
                    "Ref '{ref_id}' bounds shifted beyond tolerance (center {center_shift_px:.1}px, size {size_delta_px:.1}px)"
                ),
            )
            .with_details(serde_json::json!({
                "kind": "bounds_shifted",
                "ref_id": ref_id,
                "expected": expected,
                "actual": actual,
                "center_shift_px": center_shift_px,
                "size_delta_px": size_delta_px,
            }))
            .with_suggestion(
                "Element geometry changed since capture; refresh snapshot instead of clicking stale coordinates.",
            )
            .with_disposition(DeliverySemantics::not_delivered()),
        }
    }
}

/// Successful fingerprint validation metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidationOutcome {
    pub ref_id: String,
    pub matched_by_runtime_id: bool,
    pub center_shift_px: f64,
    pub size_delta_px: f64,
}

/// Stores captured [`ElementFingerprint`]s keyed by `ref_id`.
#[derive(Debug, Default, Clone)]
pub struct FingerprintStore {
    entries: FxHashMap<String, ElementFingerprint>,
}

impl FingerprintStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, fingerprint: ElementFingerprint) {
        self.entries.insert(fingerprint.ref_id.clone(), fingerprint);
    }

    pub fn get(&self, ref_id: &str) -> Option<&ElementFingerprint> {
        self.entries.get(ref_id)
    }

    pub fn remove(&mut self, ref_id: &str) -> Option<ElementFingerprint> {
        self.entries.remove(ref_id)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Validates a single live element snapshot against the stored fingerprint.
    pub fn validate_live(
        &self,
        ref_id: &str,
        live: &LiveElementSnapshot,
        tolerance: BoundsTolerance,
        check_bounds: bool,
    ) -> Result<ValidationOutcome, StaleRefError> {
        let Some(expected) = self.entries.get(ref_id) else {
            return Err(StaleRefError::StaleRef {
                ref_id: ref_id.to_string(),
                reason: "ref_id is not registered in fingerprint store".to_string(),
            });
        };
        validate_fingerprint(expected, live, tolerance, check_bounds)
    }

    /// Resolves and validates a unique live candidate from a slice of live
    /// elements. Rejects 0 matches with `StaleRef` (or `BoundsShifted` when
    /// identity matched but geometry drifted) and >1 matches with
    /// `AmbiguousTarget`.
    pub fn validate_candidates(
        &self,
        ref_id: &str,
        candidates: &[LiveElementSnapshot],
        tolerance: BoundsTolerance,
        check_bounds: bool,
    ) -> Result<(usize, ValidationOutcome), StaleRefError> {
        let Some(expected) = self.entries.get(ref_id) else {
            return Err(StaleRefError::StaleRef {
                ref_id: ref_id.to_string(),
                reason: "ref_id is not registered in fingerprint store".to_string(),
            });
        };
        validate_candidates_against(expected, candidates, tolerance, check_bounds)
    }
}

/// Validates a single [`LiveElementSnapshot`] against an [`ElementFingerprint`].
pub fn validate_fingerprint(
    expected: &ElementFingerprint,
    live: &LiveElementSnapshot,
    tolerance: BoundsTolerance,
    check_bounds: bool,
) -> Result<ValidationOutcome, StaleRefError> {
    if let (Some(exp_hwnd), Some(live_hwnd)) = (expected.hwnd, live.hwnd) {
        if exp_hwnd != live_hwnd {
            return Err(StaleRefError::StaleRef {
                ref_id: expected.ref_id.clone(),
                reason: format!("host hwnd changed ({exp_hwnd:#x} -> {live_hwnd:#x})"),
            });
        }
    }

    if normalize_token(&expected.control_type) != normalize_token(&live.control_type) {
        return Err(StaleRefError::StaleRef {
            ref_id: expected.ref_id.clone(),
            reason: format!(
                "control_type changed ('{}' -> '{}')",
                expected.control_type, live.control_type
            ),
        });
    }

    let matched_by_runtime_id = match (&expected.runtime_id, &live.runtime_id) {
        (Some(exp_rid), Some(live_rid)) if !exp_rid.is_empty() && !live_rid.is_empty() => {
            if exp_rid != live_rid {
                return Err(StaleRefError::StaleRef {
                    ref_id: expected.ref_id.clone(),
                    reason: format!("runtime_id mismatch ({exp_rid:?} -> {live_rid:?})"),
                });
            }
            true
        }
        (Some(exp_rid), None) if !exp_rid.is_empty() => {
            return Err(StaleRefError::StaleRef {
                ref_id: expected.ref_id.clone(),
                reason: "live element no longer reports runtime_id".to_string(),
            });
        }
        _ => false,
    };

    if let Some(exp_aid) = non_empty_trimmed(expected.automation_id.as_deref()) {
        let live_aid = non_empty_trimmed(live.automation_id.as_deref());
        if live_aid != Some(exp_aid) {
            return Err(StaleRefError::StaleRef {
                ref_id: expected.ref_id.clone(),
                reason: format!(
                    "automation_id mismatch ('{exp_aid}' -> '{}')",
                    live_aid.unwrap_or("<none>")
                ),
            });
        }
    }

    if tolerance.require_name_match {
        if let Some(exp_name) = non_empty_trimmed(expected.name.as_deref()) {
            let live_name = non_empty_trimmed(live.name.as_deref());
            if live_name != Some(exp_name) {
                return Err(StaleRefError::StaleRef {
                    ref_id: expected.ref_id.clone(),
                    reason: format!(
                        "name changed ('{exp_name}' -> '{}')",
                        live_name.unwrap_or("<none>")
                    ),
                });
            }
        }
    }

    let (center_shift_px, size_delta_px) = match (expected.bounds, live.bounds) {
        (Some(exp_rect), Some(live_rect)) => {
            if !rect_is_valid(&live_rect) {
                if check_bounds {
                    return Err(StaleRefError::BoundsShifted {
                        ref_id: expected.ref_id.clone(),
                        expected: exp_rect,
                        actual: live_rect,
                        center_shift_px: f64::INFINITY,
                        size_delta_px: f64::INFINITY,
                    });
                }
                (0.0, 0.0)
            } else {
                let (shift, size_delta) = bounds_drift(&exp_rect, &live_rect);
                if check_bounds
                    && (shift > tolerance.max_center_shift_px
                        || size_delta > tolerance.max_size_delta_px)
                {
                    return Err(StaleRefError::BoundsShifted {
                        ref_id: expected.ref_id.clone(),
                        expected: exp_rect,
                        actual: live_rect,
                        center_shift_px: shift,
                        size_delta_px: size_delta,
                    });
                }
                (shift, size_delta)
            }
        }
        (Some(_), None) if check_bounds => {
            return Err(StaleRefError::StaleRef {
                ref_id: expected.ref_id.clone(),
                reason: "live element no longer exposes readable bounds".to_string(),
            });
        }
        _ => (0.0, 0.0),
    };

    Ok(ValidationOutcome {
        ref_id: expected.ref_id.clone(),
        matched_by_runtime_id,
        center_shift_px,
        size_delta_px,
    })
}

/// Validates a set of live candidates against a stored [`ElementFingerprint`].
pub fn validate_candidates_against(
    expected: &ElementFingerprint,
    candidates: &[LiveElementSnapshot],
    tolerance: BoundsTolerance,
    check_bounds: bool,
) -> Result<(usize, ValidationOutcome), StaleRefError> {
    if candidates.is_empty() {
        return Err(StaleRefError::StaleRef {
            ref_id: expected.ref_id.clone(),
            reason: "no live candidates available".to_string(),
        });
    }

    // Check identity match first (without bounds rejection) to separate
    // identity ambiguity from single-element geometry shift.
    let mut identity_matches: Vec<usize> = Vec::new();
    let mut first_stale: Option<StaleRefError> = None;

    for (idx, candidate) in candidates.iter().enumerate() {
        match validate_fingerprint(expected, candidate, tolerance, false) {
            Ok(_) => identity_matches.push(idx),
            Err(err) => {
                if first_stale.is_none() {
                    first_stale = Some(err);
                }
            }
        }
    }

    match identity_matches.len() {
        0 => Err(first_stale.unwrap_or_else(|| StaleRefError::StaleRef {
            ref_id: expected.ref_id.clone(),
            reason: "no live candidate matched fingerprint".to_string(),
        })),
        1 => {
            let idx = identity_matches[0];
            let outcome = validate_fingerprint(expected, &candidates[idx], tolerance, check_bounds)?;
            Ok((idx, outcome))
        }
        count => Err(StaleRefError::AmbiguousTarget {
            ref_id: expected.ref_id.clone(),
            candidate_count: count,
            reason: format!(
                "{count} live elements share control_type '{}' and matching identity attributes",
                expected.control_type
            ),
        }),
    }
}

/// Computes `(center_shift_px, max_size_delta_px)` between two rectangles.
pub fn bounds_drift(expected: &Rect, actual: &Rect) -> (f64, f64) {
    let exp_cx = expected.x + expected.width / 2.0;
    let exp_cy = expected.y + expected.height / 2.0;
    let act_cx = actual.x + actual.width / 2.0;
    let act_cy = actual.y + actual.height / 2.0;
    let center_shift = ((act_cx - exp_cx).powi(2) + (act_cy - exp_cy).powi(2)).sqrt();
    let dw = (actual.width - expected.width).abs();
    let dh = (actual.height - expected.height).abs();
    (center_shift, dw.max(dh))
}

fn rect_is_valid(rect: &Rect) -> bool {
    rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
        && rect.width > 0.0
        && rect.height > 0.0
}

fn normalize_token(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    fn sample_fingerprint() -> ElementFingerprint {
        ElementFingerprint {
            ref_id: "btn_save".to_string(),
            hwnd: Some(0x1001),
            runtime_id: Some(vec![42, 1001]),
            control_type: "Button".to_string(),
            automation_id: Some("save-btn".to_string()),
            name: Some("Save".to_string()),
            bounds: Some(sample_rect(100.0, 50.0, 80.0, 30.0)),
        }
    }

    fn sample_live() -> LiveElementSnapshot {
        LiveElementSnapshot {
            hwnd: Some(0x1001),
            runtime_id: Some(vec![42, 1001]),
            control_type: "button".to_string(),
            automation_id: Some("save-btn".to_string()),
            name: Some("Save".to_string()),
            bounds: Some(sample_rect(102.0, 51.0, 80.0, 30.0)),
            is_enabled: Some(true),
            is_offscreen: Some(false),
        }
    }

    #[test]
    fn matching_fingerprint_passes_within_tolerance() {
        let mut store = FingerprintStore::new();
        store.register(sample_fingerprint());
        let outcome = store
            .validate_live("btn_save", &sample_live(), BoundsTolerance::default(), true)
            .expect("valid live element must pass");
        assert!(outcome.matched_by_runtime_id);
        assert!(outcome.center_shift_px < 5.0);
        assert_eq!(outcome.size_delta_px, 0.0);
    }

    #[test]
    fn runtime_id_change_rejects_as_stale_ref() {
        let mut store = FingerprintStore::new();
        store.register(sample_fingerprint());
        let mut live = sample_live();
        live.runtime_id = Some(vec![42, 9999]);
        let err = store
            .validate_live("btn_save", &live, BoundsTolerance::default(), true)
            .expect_err("runtime_id drift must fail");
        assert!(matches!(err, StaleRefError::StaleRef { .. }));
        assert_eq!(err.into_adapter_error().code, ErrorCode::StaleRef);
    }

    #[test]
    fn name_or_hwnd_change_rejects_as_stale_ref() {
        let mut store = FingerprintStore::new();
        store.register(sample_fingerprint());

        let mut renamed = sample_live();
        renamed.name = Some("Delete".to_string());
        assert!(matches!(
            store.validate_live("btn_save", &renamed, BoundsTolerance::default(), true),
            Err(StaleRefError::StaleRef { .. })
        ));

        let mut other_hwnd = sample_live();
        other_hwnd.hwnd = Some(0x2002);
        assert!(matches!(
            store.validate_live("btn_save", &other_hwnd, BoundsTolerance::default(), true),
            Err(StaleRefError::StaleRef { .. })
        ));
    }

    #[test]
    fn shifted_bounds_rejects_with_bounds_shifted() {
        let mut store = FingerprintStore::new();
        store.register(sample_fingerprint());
        let mut moved = sample_live();
        moved.bounds = Some(sample_rect(250.0, 50.0, 80.0, 30.0));
        let err = store
            .validate_live("btn_save", &moved, BoundsTolerance::default(), true)
            .expect_err("large bounds move must be rejected");
        match err {
            StaleRefError::BoundsShifted {
                center_shift_px, ..
            } => assert!((center_shift_px - 150.0).abs() < 0.01),
            other => panic!("expected BoundsShifted, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_candidates_reject_as_ambiguous_target() {
        let mut fp = sample_fingerprint();
        fp.runtime_id = None;
        fp.automation_id = None;
        let mut store = FingerprintStore::new();
        store.register(fp);

        let mut c1 = sample_live();
        c1.runtime_id = None;
        c1.automation_id = None;
        let c2 = c1.clone();

        let err = store
            .validate_candidates("btn_save", &[c1, c2], BoundsTolerance::default(), true)
            .expect_err("two identical candidates must reject as ambiguous");
        assert!(matches!(
            err,
            StaleRefError::AmbiguousTarget {
                candidate_count: 2,
                ..
            }
        ));
        assert_eq!(err.into_adapter_error().code, ErrorCode::AmbiguousTarget);
    }
}
