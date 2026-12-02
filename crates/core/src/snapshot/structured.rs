//! Two-layer structured UI snapshot extraction (`regions` vs `controls`).
//!
//! Splits a raw [`AccessibilityNode`] tree into:
//! - **Regions** (`Window`, `Pane`, `ToolBar`, `MenuBar`, `Tab`, `Document`,
//!   `Dialog`, `DataGrid`, and semantic containers), each with a deterministic
//!   `region_id` and a fast `FxHasher` `content_hash`.
//! - **Controls** (`Button`, `Edit`/`TextField`, `ComboBox`, `CheckBox`,
//!   `RadioButton`, `MenuItem`, `TabItem`, `ListItem`, `TreeItem`, `Slider`,
//!   `Hyperlink`, etc.) carrying stable `ref_id`s bound to their parent region.

use std::hash::{Hash, Hasher};

use rustc_hash::FxHasher;
use serde::{Deserialize, Serialize};

use crate::snapshot::thin_tree::{ThinTreeDiagnostic, diagnose_thin_tree};
use crate::tree::roles::is_interactive_role;
use crate::{AccessibilityNode, Rect};

/// Classification layer of an accessibility node in the two-layer model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeLayer {
    Region,
    Control,
    Auxiliary,
}

/// A high-level structural workspace or container region.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiRegion {
    pub region_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_region_id: Option<String>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub control_refs: Vec<String>,
    pub content_hash: u64,
}

/// An interactive UI control belonging to a [`UiRegion`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiControl {
    pub ref_id: String,
    pub region_id: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_actions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

fn default_snapshot_source() -> String {
    "uia".to_string()
}

/// Two-layer structured snapshot ready for low-latency agent consumption and
/// incremental diffing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructuredSnapshot {
    pub window_id: String,
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default = "default_snapshot_source")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_fallback_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_hint: Option<String>,
    pub complete: bool,
    pub thin_tree: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thin_tree_reason: Option<String>,
    pub diagnostics: ThinTreeDiagnostic,
    pub regions: Vec<UiRegion>,
    pub controls: Vec<UiControl>,
}

/// Returns true when a role token (canonical or Windows UIA ControlType name)
/// represents a structural workspace region.
pub fn is_region_role(role: &str) -> bool {
    matches!(
        normalize_role_token(role).as_str(),
        "window"
            | "pane"
            | "toolbar"
            | "menubar"
            | "menu"
            | "tablist"
            | "tabpanel"
            | "document"
            | "webarea"
            | "dialog"
            | "alertdialog"
            | "sheet"
            | "datagrid"
            | "grid"
            | "table"
            | "region"
            | "main"
            | "navigation"
            | "complementary"
            | "banner"
            | "contentinfo"
            | "form"
            | "scrollarea"
            | "group"
            | "application"
    )
}

/// Returns true when a role token (canonical or Windows UIA ControlType name)
/// represents an interactive UI control.
pub fn is_control_role(role: &str) -> bool {
    let token = normalize_role_token(role);
    if is_interactive_role(&token) {
        return true;
    }
    matches!(
        token.as_str(),
        "button"
            | "edit"
            | "textfield"
            | "combobox"
            | "checkbox"
            | "radiobutton"
            | "menuitem"
            | "tabitem"
            | "listitem"
            | "option"
            | "treeitem"
            | "slider"
            | "hyperlink"
            | "link"
            | "switch"
            | "menubutton"
            | "cell"
            | "listbox"
            | "incrementor"
            | "dockitem"
            | "colorwell"
    )
}

/// Classifies a node into `Region`, `Control`, or `Auxiliary`.
///
/// Handles the dual meaning of `tab`: in Windows UIA, `Tab` without a `ref_id`
/// and with children is a tab-strip region, whereas a `tab` carrying a
/// `ref_id` (canonical `agent-desktop-core` interactive role) is a control.
pub fn classify_node(node: &AccessibilityNode) -> NodeLayer {
    let token = normalize_role_token(&node.role);
    if token == "tab" {
        return if node.ref_id.is_some() || node.children.is_empty() {
            NodeLayer::Control
        } else {
            NodeLayer::Region
        };
    }
    if is_control_role(&token) {
        return NodeLayer::Control;
    }
    if is_region_role(&token) {
        return NodeLayer::Region;
    }
    if node
        .ref_id
        .as_deref()
        .is_some_and(|r| !r.starts_with("cdp:"))
    {
        return NodeLayer::Control;
    }
    NodeLayer::Auxiliary
}

/// Extracts a two-layer [`StructuredSnapshot`] from an [`AccessibilityNode`]
/// tree, computing per-region `content_hash` values and `thin_tree`
/// diagnostics.
pub fn extract_structured_snapshot(
    window_id: impl Into<String>,
    app: impl Into<String>,
    snapshot_id: Option<String>,
    tree: &AccessibilityNode,
    max_depth_requested: u8,
    is_chromium: bool,
    complete: bool,
) -> StructuredSnapshot {
    let diagnostics = diagnose_thin_tree(tree, max_depth_requested, is_chromium, complete);
    let mut regions: Vec<UiRegion> = Vec::new();
    let mut controls: Vec<UiControl> = Vec::new();
    let mut synthetic_ref_counter = 0usize;

    let root_region_id = make_region_id(None, &tree.role, tree.identity.name.as_deref(), 0);
    regions.push(UiRegion {
        region_id: root_region_id.clone(),
        parent_region_id: None,
        role: normalize_role_token(&tree.role),
        name: tree.identity.name.clone(),
        bounds: tree.presentation.bounds,
        control_refs: Vec::new(),
        content_hash: 0,
    });

    if classify_node(tree) == NodeLayer::Control {
        let ctrl = build_control(tree, &root_region_id, &mut synthetic_ref_counter);
        regions[0].control_refs.push(ctrl.ref_id.clone());
        controls.push(ctrl);
    }

    for (idx, child) in tree.children.iter().enumerate() {
        walk_node(
            child,
            idx,
            0,
            &mut regions,
            &mut controls,
            &mut synthetic_ref_counter,
        );
    }

    compute_region_hashes(&mut regions, &controls);

    StructuredSnapshot {
        window_id: window_id.into(),
        app: app.into(),
        snapshot_id,
        source: default_snapshot_source(),
        cdp_fallback_error: None,
        cdp_hint: None,
        complete,
        thin_tree: diagnostics.thin_tree,
        thin_tree_reason: diagnostics.reason.clone(),
        diagnostics,
        regions,
        controls,
    }
}

fn walk_node(
    node: &AccessibilityNode,
    sibling_index: usize,
    current_region_idx: usize,
    regions: &mut Vec<UiRegion>,
    controls: &mut Vec<UiControl>,
    synthetic_ref_counter: &mut usize,
) {
    let mut active_region_idx = current_region_idx;

    match classify_node(node) {
        NodeLayer::Region => {
            let parent_id = regions[current_region_idx].region_id.clone();
            let region_id = make_region_id(
                Some(&parent_id),
                &node.role,
                node.identity.name.as_deref(),
                sibling_index,
            );
            let new_idx = regions.len();
            regions.push(UiRegion {
                region_id,
                parent_region_id: Some(parent_id),
                role: normalize_role_token(&node.role),
                name: node.identity.name.clone(),
                bounds: node.presentation.bounds,
                control_refs: Vec::new(),
                content_hash: 0,
            });
            active_region_idx = new_idx;
        }
        NodeLayer::Control => {
            let owner_region_id = regions[current_region_idx].region_id.clone();
            let ctrl = build_control(node, &owner_region_id, synthetic_ref_counter);
            regions[current_region_idx]
                .control_refs
                .push(ctrl.ref_id.clone());
            controls.push(ctrl);
        }
        NodeLayer::Auxiliary => {}
    }

    for (idx, child) in node.children.iter().enumerate() {
        walk_node(
            child,
            idx,
            active_region_idx,
            regions,
            controls,
            synthetic_ref_counter,
        );
    }
}

fn build_control(
    node: &AccessibilityNode,
    region_id: &str,
    synthetic_ref_counter: &mut usize,
) -> UiControl {
    let ref_id = match &node.ref_id {
        Some(existing) if !existing.is_empty() => existing.clone(),
        _ => {
            *synthetic_ref_counter += 1;
            format!("c{}", *synthetic_ref_counter)
        }
    };
    UiControl {
        ref_id,
        region_id: region_id.to_string(),
        role: normalize_role_token(&node.role),
        name: node.identity.name.clone(),
        value: node.identity.value.clone(),
        states: node.presentation.states.clone(),
        available_actions: node.presentation.available_actions.clone(),
        bounds: node.presentation.bounds,
    }
}

fn make_region_id(
    parent_id: Option<&str>,
    role: &str,
    name: Option<&str>,
    sibling_index: usize,
) -> String {
    let role_tok = normalize_role_token(role);
    let segment = match name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(label) => format!("{role_tok}[{label}]#{sibling_index}"),
        None => format!("{role_tok}#{sibling_index}"),
    };
    match parent_id {
        Some(parent) => format!("{parent}/{segment}"),
        None => segment,
    }
}

fn compute_region_hashes(regions: &mut [UiRegion], controls: &[UiControl]) {
    for region in regions.iter_mut() {
        let mut hasher = FxHasher::default();
        region.region_id.hash(&mut hasher);
        region.role.hash(&mut hasher);
        region.name.hash(&mut hasher);
        hash_rect(region.bounds, &mut hasher);

        for ctrl in controls.iter().filter(|c| c.region_id == region.region_id) {
            ctrl.ref_id.hash(&mut hasher);
            ctrl.role.hash(&mut hasher);
            ctrl.name.hash(&mut hasher);
            ctrl.value.hash(&mut hasher);
            ctrl.states.hash(&mut hasher);
            ctrl.available_actions.hash(&mut hasher);
            hash_rect(ctrl.bounds, &mut hasher);
        }

        region.content_hash = hasher.finish();
    }
}

fn hash_rect(rect: Option<Rect>, hasher: &mut FxHasher) {
    match rect {
        Some(r) => {
            1u8.hash(hasher);
            ((r.x * 100.0).round() as i64).hash(hasher);
            ((r.y * 100.0).round() as i64).hash(hasher);
            ((r.width * 100.0).round() as i64).hash(hasher);
            ((r.height * 100.0).round() as i64).hash(hasher);
        }
        None => {
            0u8.hash(hasher);
        }
    }
}

fn normalize_role_token(role: &str) -> String {
    role.trim().to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeIdentity, NodePresentation};

    fn node(
        role: &str,
        name: Option<&str>,
        ref_id: Option<&str>,
        value: Option<&str>,
        children: Vec<AccessibilityNode>,
    ) -> AccessibilityNode {
        AccessibilityNode {
            ref_id: ref_id.map(str::to_string),
            role: role.to_string(),
            identity: NodeIdentity {
                name: name.map(str::to_string),
                value: value.map(str::to_string),
                ..Default::default()
            },
            presentation: NodePresentation::default(),
            children_count: None,
            subtree_truncated: false,
            children,
        }
    }

    #[test]
    fn classifies_uia_and_canonical_regions_and_controls() {
        for r in [
            "Window", "Pane", "ToolBar", "MenuBar", "Document", "Dialog", "DataGrid",
        ] {
            assert!(is_region_role(r), "{r} should be a region role");
        }
        for c in [
            "Button",
            "Edit",
            "ComboBox",
            "CheckBox",
            "RadioButton",
            "MenuItem",
            "TabItem",
            "ListItem",
            "TreeItem",
            "Slider",
            "Hyperlink",
        ] {
            assert!(is_control_role(c), "{c} should be a control role");
        }
    }

    #[test]
    fn tab_container_is_region_while_tab_with_ref_is_control() {
        let tab_container = node(
            "Tab",
            Some("Settings Tabs"),
            None,
            None,
            vec![node("TabItem", Some("General"), Some("e1"), None, vec![])],
        );
        assert_eq!(classify_node(&tab_container), NodeLayer::Region);
        assert_eq!(classify_node(&tab_container.children[0]), NodeLayer::Control);

        let canonical_tab = node("tab", Some("General"), Some("e2"), None, vec![]);
        assert_eq!(classify_node(&canonical_tab), NodeLayer::Control);
    }

    #[test]
    fn extracts_two_layer_regions_and_controls_with_stable_hashes() {
        let tree = node(
            "Window",
            Some("Editor"),
            None,
            None,
            vec![
                node(
                    "ToolBar",
                    Some("Main"),
                    None,
                    None,
                    vec![
                        node("Button", Some("Save"), Some("e1"), None, vec![]),
                        node("Button", Some("Run"), Some("e2"), None, vec![]),
                    ],
                ),
                node(
                    "Document",
                    Some("main.rs"),
                    None,
                    None,
                    vec![
                        node("Edit", Some("Code"), Some("e3"), Some("fn main() {}"), vec![]),
                        node("StaticText", Some("Line 1"), None, None, vec![]),
                    ],
                ),
            ],
        );

        let snap1 = extract_structured_snapshot(
            "hwnd:100",
            "Editor",
            Some("s1".into()),
            &tree,
            50,
            false,
            true,
        );
        let snap2 = extract_structured_snapshot(
            "hwnd:100",
            "Editor",
            Some("s2".into()),
            &tree,
            50,
            false,
            true,
        );

        assert_eq!(snap1.regions.len(), 3);
        assert_eq!(snap1.controls.len(), 3);
        assert!(!snap1.thin_tree);
        assert_eq!(snap1.regions[1].role, "toolbar");
        assert_eq!(snap1.regions[1].control_refs, vec!["e1", "e2"]);
        assert_eq!(snap1.regions[2].role, "document");
        assert_eq!(snap1.regions[2].control_refs, vec!["e3"]);

        // Identical trees must produce identical region hashes.
        for (a, b) in snap1.regions.iter().zip(snap2.regions.iter()) {
            assert_eq!(a.region_id, b.region_id);
            assert_eq!(a.content_hash, b.content_hash);
        }
        assert_eq!(snap1.source, "uia");
        assert!(snap1.cdp_fallback_error.is_none());
        assert!(snap1.cdp_hint.is_none());
    }

    #[test]
    fn cdp_refs_keep_region_and_auxiliary_classification() {
        let webarea = node("webarea", Some("App"), Some("cdp:10"), None, vec![]);
        let static_text = node("statictext", Some("Label"), Some("cdp:11"), None, vec![]);
        let button = node("button", Some("Submit"), Some("cdp:12"), None, vec![]);

        assert_eq!(classify_node(&webarea), NodeLayer::Region);
        assert_eq!(classify_node(&static_text), NodeLayer::Auxiliary);
        assert_eq!(classify_node(&button), NodeLayer::Control);
    }
}
