#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![allow(
    unknown_lints,
    clippy::chunks_exact_to_as_chunks,
    clippy::needless_bool,
    clippy::question_mark,
    clippy::useless_format,
    clippy::manual_slice_fill,
    clippy::manual_take
)]

mod actions;
mod adapter;
pub mod control;
mod input;
pub mod multi_cursor;
mod notifications;
pub mod ocr;
mod system;
pub mod tree;

pub use adapter::WindowsAdapter;
pub use control::{
    HybridExecutor, HybridExecutorConfig, InterprocessActionMutex, PhysicalInputMutex,
    ResolvedTarget, TargetQuery, UiaVerifier, WindowActionMutex, capture_fingerprint,
    capture_live_snapshot, capture_live_snapshot_from_prefetched, dpi_calibrated_center,
    inspect_capabilities, inspect_capabilities_from_prefetched, lease_error_to_adapter_error,
    observe_state, observe_state_targeted, observe_state_targeted_from_prefetched,
    resolve_hwnd_window_fast, resolve_target_element,
};
pub use multi_cursor::{MultiCursorClient, MultiCursorHub, MultiCursorHubConfig};
#[cfg(target_os = "windows")]
pub use system::private_file::WindowsPrivateFile;
#[cfg(target_os = "windows")]
pub use system::runtime::com_runtime::bootstrap_hosted_library;
pub use system::runtime::com_runtime::{
    ensure_hosted_library_mta_and_dpi, ensure_owned_process_mta_and_dpi,
    is_mta_established_for_new_threads,
};
pub use tree::bulk_subtree::{
    BulkWalkOptions, DEFAULT_MAX_BULK_NODES, HARD_MAX_BULK_NODES, walk_uia_subtree_bulk,
};
pub use tree::walk::walker_source::{
    decode_uia_runtime_tag, encode_uia_runtime_tag, role_matches_uia_control_type,
};

/// The argv token the overlay's renderer carries.
///
/// Published because recognising that process is necessarily out-of-process
/// work: it is detached, holds no console and no window this crate can be
/// asked about, so anything reaping a stray one enumerates command lines from
/// outside this crate entirely. A second copy of the string would drift in
/// silence, and the way it would announce itself is a reaper that matches
/// nothing and leaves a topmost overlay on screen.
pub use system::cursor_overlay::pipe_name::CHILD_ARGV_FLAG as CURSOR_OVERLAY_CHILD_FLAG;
