//! JSON framing protocol for the Windows Named Pipe Multi-Cursor Hub.
//!
//! Wire format: 4-byte little-endian payload length followed by UTF-8 JSON.

use crate::multi_agent::registry::{AgentCursorState, AgentInfo};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default Named Pipe path when no session suffix is specified.
pub const DEFAULT_HUB_PIPE_NAME: &str = r"\\.\pipe\computer-use-hub";

/// Maximum frame payload size (256 KiB).
pub const MAX_FRAME_BYTES: usize = 256 * 1024;

/// Builds the Windows Named Pipe path for an optional session name.
///
/// - `None` or empty -> `\\.\pipe\computer-use-hub`
/// - `Some("demo_1")` -> `\\.\pipe\computer-use-hub-demo_1`
pub fn hub_pipe_name(session: Option<&str>) -> String {
    let Some(raw) = session else {
        return DEFAULT_HUB_PIPE_NAME.to_owned();
    };
    let sanitized: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if sanitized.is_empty() {
        DEFAULT_HUB_PIPE_NAME.to_owned()
    } else {
        format!(r"\\.\pipe\computer-use-hub-{sanitized}")
    }
}

/// Errors encountered while encoding or decoding hub frames.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("frame payload size {0} exceeds maximum {MAX_FRAME_BYTES} bytes")]
    FrameTooLarge(usize),
    #[error("frame payload is empty")]
    EmptyFrame,
    #[error("json serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Client-to-hub request message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HubRequest {
    Register {
        agent_id: String,
        agent_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor_color: Option<String>,
    },
    Unregister {
        agent_id: String,
    },
    Heartbeat {
        agent_id: String,
    },
    UpdateCursor {
        agent_id: String,
        x: f64,
        y: f64,
        state: AgentCursorState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hwnd: Option<u64>,
    },
    AcquireWindowLease {
        agent_id: String,
        hwnd: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    ReleaseWindowLease {
        agent_id: String,
        hwnd: u64,
    },
    AcquirePhysicalInput {
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    ReleasePhysicalInput {
        agent_id: String,
    },
    ListAgents,
    Ping,
    Shutdown,
}

/// Hub-to-client response message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HubResponse {
    Registered {
        agent: AgentInfo,
    },
    Ok,
    CursorUpdated {
        agent: AgentInfo,
    },
    LeaseAcquired {
        lease_id: u64,
        hwnd: u64,
        agent_id: String,
        ttl_ms: u64,
    },
    PhysicalInputAcquired {
        lease_id: u64,
        agent_id: String,
        ttl_ms: u64,
    },
    Agents {
        agents: Vec<AgentInfo>,
    },
    Pong {
        active_agents: usize,
    },
    WindowBusy {
        hwnd: u64,
        holder_agent_id: String,
        remaining_ms: u64,
    },
    PhysicalInputBusy {
        holder_agent_id: String,
        remaining_ms: u64,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Encodes a serializable message into a 4-byte LE length-prefixed JSON frame.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| ProtocolError::FrameTooLarge(payload.len()))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Decodes a JSON payload slice (without the 4-byte length prefix).
pub fn decode_frame<T: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<T, ProtocolError> {
    if payload.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    Ok(serde_json::from_slice(payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_defaults_and_sanitizes() {
        assert_eq!(hub_pipe_name(None), r"\\.\pipe\computer-use-hub");
        assert_eq!(hub_pipe_name(Some("")), r"\\.\pipe\computer-use-hub");
        assert_eq!(
            hub_pipe_name(Some("sess-01_test")),
            r"\\.\pipe\computer-use-hub-sess-01_test"
        );
        assert_eq!(
            hub_pipe_name(Some("../bad\\name!")),
            r"\\.\pipe\computer-use-hub-badname"
        );
    }

    #[test]
    fn frame_roundtrip_preserves_request_and_response() {
        let req = HubRequest::UpdateCursor {
            agent_id: "agent-1".to_owned(),
            x: 320.5,
            y: 480.25,
            state: AgentCursorState::Clicking,
            target_hwnd: Some(0x1234),
        };
        let encoded = encode_frame(&req).unwrap();
        let len = u32::from_le_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]) as usize;
        assert_eq!(len, encoded.len() - 4);
        let decoded: HubRequest = decode_frame(&encoded[4..]).unwrap();
        assert_eq!(decoded, req);
    }
}
