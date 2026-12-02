//! Generalized `thin_tree` diagnostic for UI accessibility snapshots.
//!
//! Inherits the Chromium shell-shaped detection contract from
//! `crates/windows/src/tree/chromium.rs` (including the depth-clamped walk
//! safeguard) and extends it to non-Chromium shallow windows that expose
//! little or no interactive structure.

use serde::{Deserialize, Serialize};

use crate::AccessibilityNode;
use crate::tree::roles::is_interactive_role;

/// Maximum node count at which a full-depth Chromium/Electron walk is
/// considered a pre-activation shell (matches `SHELL_NODE_CEILING` in
/// `crates/windows/src/tree/chromium.rs`).
pub const DEFAULT_CHROMIUM_SHELL_CEILING: usize = 32;

/// Maximum node count at which a non-Chromium full-depth walk with zero
/// interactive controls is flagged as a thin tree.
pub const DEFAULT_GENERIC_THIN_NODE_CEILING: usize = 6;

/// Maximum depth at which a near-empty non-Chromium tree (<= 2 nodes) is
/// flagged as a minimal shell.
pub const DEFAULT_GENERIC_THIN_DEPTH_CEILING: u8 = 2;

/// Structured diagnostic describing whether a snapshot's accessibility tree is
/// suspiciously shallow or incomplete for interaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinTreeDiagnostic {
    pub thin_tree: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub nodes_observed: usize,
    pub interactive_controls: usize,
    pub max_depth_reached: u8,
}

impl ThinTreeDiagnostic {
    /// Creates a healthy (non-thin) diagnostic record.
    pub fn healthy(
        nodes_observed: usize,
        interactive_controls: usize,
        max_depth_reached: u8,
    ) -> Self {
        Self {
            thin_tree: false,
            reason: None,
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        }
    }

    /// Creates a flagged `thin_tree` diagnostic record with a structured reason.
    pub fn flagged(
        reason: impl Into<String>,
        nodes_observed: usize,
        interactive_controls: usize,
        max_depth_reached: u8,
    ) -> Self {
        Self {
            thin_tree: true,
            reason: Some(reason.into()),
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        }
    }
}

/// Evaluates whether a completed walk's metrics indicate a `thin_tree`.
///
/// Mirrors `reached_full_depth` from `crates/windows/src/tree/chromium.rs`:
/// a depth-clamped or incomplete walk never claims `thin_tree` because the
/// traversal stopped by budget rather than running out of UI elements.
pub fn diagnose_thin_tree_from_walk(
    nodes_observed: usize,
    max_depth_reached: u8,
    max_depth_requested: u8,
    interactive_controls: usize,
    is_chromium: bool,
    complete: bool,
) -> ThinTreeDiagnostic {
    if !complete {
        return ThinTreeDiagnostic::healthy(
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        );
    }

    let reached_full_depth = max_depth_reached < max_depth_requested;
    if !reached_full_depth {
        return ThinTreeDiagnostic::healthy(
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        );
    }

    if is_chromium && nodes_observed <= DEFAULT_CHROMIUM_SHELL_CEILING {
        return ThinTreeDiagnostic::flagged(
            format!(
                "chromium_shell_shaped: full-depth walk observed {nodes_observed} nodes (<= {DEFAULT_CHROMIUM_SHELL_CEILING})"
            ),
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        );
    }

    if nodes_observed <= DEFAULT_GENERIC_THIN_NODE_CEILING && interactive_controls == 0 {
        return ThinTreeDiagnostic::flagged(
            format!(
                "shallow_no_interactive_controls: full-depth walk observed {nodes_observed} nodes and 0 interactive controls"
            ),
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        );
    }

    if nodes_observed <= 2 && max_depth_reached <= DEFAULT_GENERIC_THIN_DEPTH_CEILING {
        return ThinTreeDiagnostic::flagged(
            format!(
                "minimal_tree_shell: full-depth walk observed only {nodes_observed} nodes at depth {max_depth_reached}"
            ),
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        );
    }

    ThinTreeDiagnostic::healthy(nodes_observed, interactive_controls, max_depth_reached)
}

/// Evaluates `ThinTreeDiagnostic` directly from a materialized
/// [`AccessibilityNode`] tree.
pub fn diagnose_thin_tree(
    tree: &AccessibilityNode,
    max_depth_requested: u8,
    is_chromium: bool,
    complete: bool,
) -> ThinTreeDiagnostic {
    let mut nodes_observed = 0usize;
    let mut interactive_controls = 0usize;
    let mut max_depth_reached = 0u8;

    measure_tree(
        tree,
        0,
        &mut nodes_observed,
        &mut interactive_controls,
        &mut max_depth_reached,
    );

    let effective_is_chromium = if has_cdp_refs(tree) && interactive_controls > 0 {
        false
    } else {
        is_chromium
    };

    diagnose_thin_tree_from_walk(
        nodes_observed,
        max_depth_reached,
        max_depth_requested,
        interactive_controls,
        effective_is_chromium,
        complete,
    )
}

fn has_cdp_refs(node: &AccessibilityNode) -> bool {
    node.ref_id
        .as_deref()
        .is_some_and(|r| r.starts_with("cdp:"))
        || node.children.iter().any(has_cdp_refs)
}

fn measure_tree(
    node: &AccessibilityNode,
    depth: u8,
    nodes_observed: &mut usize,
    interactive_controls: &mut usize,
    max_depth_reached: &mut u8,
) {
    *nodes_observed += 1;
    if depth > *max_depth_reached {
        *max_depth_reached = depth;
    }
    let is_non_cdp_ref = node
        .ref_id
        .as_deref()
        .is_some_and(|r| !r.starts_with("cdp:"));
    if is_non_cdp_ref
        || is_interactive_role(&node.role)
        || crate::snapshot::structured::is_control_role(&node.role)
    {
        *interactive_controls += 1;
    }
    let next_depth = depth.saturating_add(1);
    for child in &node.children {
        measure_tree(
            child,
            next_depth,
            nodes_observed,
            interactive_controls,
            max_depth_reached,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeIdentity, NodePresentation};

    fn make_node(role: &str, name: &str, ref_id: Option<&str>, children: Vec<AccessibilityNode>) -> AccessibilityNode {
        AccessibilityNode {
            ref_id: ref_id.map(str::to_string),
            role: role.to_string(),
            identity: NodeIdentity {
                name: Some(name.to_string()),
                ..Default::default()
            },
            presentation: NodePresentation::default(),
            children_count: None,
            subtree_truncated: false,
            children,
        }
    }

    #[test]
    fn depth_clamped_chromium_walk_is_not_thin() {
        let diag = diagnose_thin_tree_from_walk(12, 3, 3, 0, true, true);
        assert!(!diag.thin_tree);
        assert!(diag.reason.is_none());
    }

    #[test]
    fn incomplete_walk_is_not_thin() {
        let diag = diagnose_thin_tree_from_walk(2, 1, 50, 0, true, false);
        assert!(!diag.thin_tree);
        assert!(diag.reason.is_none());
    }

    #[test]
    fn full_depth_chromium_shell_is_flagged_thin() {
        let diag = diagnose_thin_tree_from_walk(18, 6, 50, 2, true, true);
        assert!(diag.thin_tree);
        let reason = diag.reason.as_deref().unwrap_or("");
        assert!(reason.contains("chromium_shell_shaped"));
    }

    #[test]
    fn full_depth_settled_chromium_tree_is_not_thin() {
        let diag = diagnose_thin_tree_from_walk(165, 20, 50, 42, true, true);
        assert!(!diag.thin_tree);
        assert!(diag.reason.is_none());
    }

    #[test]
    fn generic_shallow_window_without_controls_is_flagged_thin() {
        let tree = make_node(
            "window",
            "Blank Canvas",
            None,
            vec![make_node("pane", "Surface", None, vec![])],
        );
        let diag = diagnose_thin_tree(&tree, 50, false, true);
        assert!(diag.thin_tree);
        assert_eq!(diag.nodes_observed, 2);
        assert_eq!(diag.interactive_controls, 0);
        let reason = diag.reason.as_deref().unwrap_or("");
        assert!(reason.contains("shallow_no_interactive_controls"));
    }

    #[test]
    fn generic_window_with_interactive_controls_is_healthy() {
        let tree = make_node(
            "window",
            "Dialog",
            None,
            vec![
                make_node("button", "OK", Some("e1"), vec![]),
                make_node("button", "Cancel", Some("e2"), vec![]),
            ],
        );
        let diag = diagnose_thin_tree(&tree, 50, false, true);
        assert!(!diag.thin_tree);
        assert_eq!(diag.nodes_observed, 3);
        assert_eq!(diag.interactive_controls, 2);
    }

    #[test]
    fn compact_cdp_tree_with_controls_is_not_flagged_as_chromium_shell() {
        let tree = make_node(
            "window",
            "w-1",
            None,
            vec![make_node(
                "webarea",
                "Page",
                Some("cdp:1"),
                vec![
                    make_node("button", "Sign in", Some("cdp:2"), vec![]),
                    make_node("textfield", "Email", Some("cdp:3"), vec![]),
                ],
            )],
        );
        let diag = diagnose_thin_tree(&tree, 50, true, true);
        assert!(!diag.thin_tree, "compact CDP tree with controls must not be flagged thin: {diag:?}");
        assert_eq!(diag.interactive_controls, 2);
    }
}
