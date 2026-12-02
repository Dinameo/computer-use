//! Windows Dual-Layer Hybrid Control implementation (`HybridExecutor` + `UiaVerifier`).

pub mod hybrid_executor;
pub mod uia_verifier;

pub use hybrid_executor::{HybridExecutor, HybridExecutorConfig, dpi_calibrated_center};
pub use uia_verifier::{
    UiaVerifier, capture_fingerprint, capture_live_snapshot, inspect_capabilities, observe_state,
};
