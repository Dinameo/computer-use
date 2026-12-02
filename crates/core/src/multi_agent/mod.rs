//! Multi-agent coordination primitives: registry, per-window leases,
//! short-lived physical input mutex, and JSON-framed hub IPC protocol.

pub mod lease;
pub mod protocol;
pub mod registry;

pub use lease::{
    HwndKey, LeaseConfig, LeaseError, LockManager, PhysicalInputGuard, WindowLeaseGuard,
    WindowLeaseToken,
};
pub use protocol::{
    DEFAULT_HUB_PIPE_NAME, HubRequest, HubResponse, MAX_FRAME_BYTES, ProtocolError, decode_frame,
    encode_frame, hub_pipe_name,
};
pub use registry::{
    AgentCursorState, AgentInfo, AgentRegistry, DEFAULT_AGENT_PALETTE, DEFAULT_AGENT_TTL,
    RegistryError, normalize_hex_color, parse_hex_rgb,
};
