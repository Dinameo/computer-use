//! Hybrid control engine: Dual-Layer Action Router, Stale-Ref Fingerprint
//! Validator, and Observe → Act → Verify adaptive verification.

pub mod router;
pub mod stale_ref;
pub mod verify;

pub use router::{
    ActionRouter, ControlAction, ControlCapabilities, ExecutionLayer, PhysicalFallbackPolicy,
    RouteDecision, RouteError, SemanticPattern,
};
pub use stale_ref::{
    BoundsTolerance, DEFAULT_MAX_CENTER_SHIFT_PX, DEFAULT_MAX_SIZE_DELTA_PX, ElementFingerprint,
    FingerprintStore, LiveElementSnapshot, StaleRefError, ValidationOutcome, bounds_drift,
    validate_candidates_against, validate_fingerprint,
};
pub use verify::{
    AdaptivePollConfig, DEFAULT_INITIAL_POLL_MS, DEFAULT_MAX_POLL_MS, DEFAULT_VERIFY_TIMEOUT_MS,
    ExpectationMatch, ExpectedOutcome, HybridActionMetrics, HybridExecutionResult,
    StateObservation, VerificationReport, VerificationVerdict, VerifyMode, adaptive_verify,
    evaluate_expectation,
};
