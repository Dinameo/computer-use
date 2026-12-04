//! Windows Dual-Layer Hybrid Control implementation (`HybridExecutor` + `UiaVerifier` + `TargetResolver`).

pub mod hybrid_executor;
pub mod interprocess_lock;
pub mod target_resolver;
pub mod uia_verifier;

pub use hybrid_executor::{
    HybridExecutor, HybridExecutorConfig, dpi_calibrated_center, lease_error_to_adapter_error,
};
pub use interprocess_lock::{InterprocessActionMutex, PhysicalInputMutex, WindowActionMutex};
pub use target_resolver::{
    ResolvedTarget, TargetQuery, resolve_hwnd_window_fast, resolve_target_element,
};
pub use uia_verifier::{
    UiaVerifier, capture_fingerprint, capture_live_snapshot,
    capture_live_snapshot_from_prefetched, inspect_capabilities,
    inspect_capabilities_from_prefetched, observe_state, observe_state_targeted,
    observe_state_targeted_from_prefetched,
};
