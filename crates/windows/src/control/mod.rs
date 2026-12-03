//! Windows Dual-Layer Hybrid Control implementation (`HybridExecutor` + `UiaVerifier`).

pub mod hybrid_executor;
mod interprocess_lock;
pub mod uia_verifier;

pub use hybrid_executor::{HybridExecutor, HybridExecutorConfig, dpi_calibrated_center};
pub use interprocess_lock::InterprocessActionMutex;
pub use uia_verifier::{
    UiaVerifier, capture_fingerprint, capture_live_snapshot, inspect_capabilities, observe_state,
};
