//! Optional, loopback-only Chromium DevTools accessibility snapshots.
use std::time::{Duration, Instant};

use agent_desktop_core::{
    AccessibilityNode, StructuredSnapshot, snapshot::structured::extract_structured_snapshot,
};
use serde_json::Value;

use self::client::CdpError;

mod ax_mapper;
mod client;

pub use ax_mapper::map_ax_tree;
pub use client::{CdpOptions, CdpTarget, list_targets};

/// Read the accessibility tree for the page matching a Chromium window title.
///
/// Returns `Ok(None)` when CDP fallback is not explicitly enabled.
fn fetch_window_tree(
    options: &CdpOptions,
    window_title: &str,
    window_id: &str,
    timeout: Duration,
    scale: f64,
    origin: (f64, f64),
) -> Result<Option<AccessibilityNode>, CdpError> {
    let Some((endpoint, _)) = client::resolve_cdp_endpoint(options)? else {
        return Ok(None);
    };
    let budget = timeout.max(Duration::from_millis(1));
    let started = Instant::now();
    let targets = client::list_targets_checked(&endpoint, budget)?;
    let target = client::select_target(&targets, window_title)?;
    let ws_url = target.web_socket_debugger_url.as_deref().ok_or_else(|| {
        CdpError::new(
            "Selected CDP target has no WebSocket debugger URL",
            client::default_cdp_optin_hint(),
        )
    })?;
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(CdpError::new(
            "CDP operation timed out before fetching the accessibility tree",
            client::default_cdp_optin_hint(),
        ));
    }
    let nodes: Vec<Value> = client::fetch_ax_tree(ws_url, remaining)?;
    Ok(Some(map_ax_tree(&nodes, window_id, scale, origin)))
}

/// Replace a thin UIA snapshot with an opted-in CDP tree when it has controls.
///
/// On opt-out or CDP failure, the UIA snapshot remains intact and carries
/// guidance or an explicit error for the caller.
pub fn apply_cdp_fallback(
    snapshot: &mut StructuredSnapshot,
    options: &CdpOptions,
    window_title: &str,
    max_depth: u8,
    timeout: Duration,
    scale: f64,
    origin: (f64, f64),
) {
    if !snapshot.thin_tree {
        return;
    }

    match fetch_window_tree(
        options,
        window_title,
        &snapshot.window_id,
        timeout,
        scale,
        origin,
    ) {
        Ok(Some(tree)) => {
            let mut cdp_snapshot = extract_structured_snapshot(
                snapshot.window_id.clone(),
                snapshot.app.clone(),
                snapshot.snapshot_id.clone(),
                &tree,
                max_depth,
                true,
                true,
            );
            if cdp_snapshot.thin_tree {
                snapshot.cdp_fallback_error =
                    Some("CDP returned no interactive controls for the selected page".into());
                snapshot.cdp_hint =
                    Some("Ensure the matching browser page has loaded accessible content.".into());
            } else {
                cdp_snapshot.source = "cdp".into();
                *snapshot = cdp_snapshot;
            }
        }
        Ok(None) => {
            snapshot.cdp_hint = Some(client::default_cdp_optin_hint());
        }
        Err(error) => {
            snapshot.cdp_fallback_error = Some(error.message);
            snapshot.cdp_hint = Some(error.hint);
        }
    }
}

#[cfg(test)]
mod fallback_tests;
