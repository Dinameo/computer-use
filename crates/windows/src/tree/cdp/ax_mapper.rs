use std::collections::{HashMap, HashSet};

use agent_desktop_core::{AccessibilityNode, NodeIdentity, NodePresentation, Rect};
use serde_json::Value;

/// Map a Chromium Accessibility domain node list into the shared tree model.
///
/// Supports both flat CDP `Accessibility.getFullAXTree` node lists (`nodeId` +
/// `childIds` / `parentId`) and nested JSON trees (`children`). CSS coordinates
/// are scaled by the supplied device scale factor and shifted by viewport origin.
pub fn map_ax_tree(
    nodes: &[Value],
    window_id: &str,
    scale: f64,
    origin: (f64, f64),
) -> AccessibilityNode {
    let effective_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };

    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for node in nodes {
        if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
            by_id.insert(id, node);
        }
    }

    let mut referenced: HashSet<&str> = HashSet::new();
    let mut parent_children: HashMap<&str, Vec<&str>> = HashMap::new();
    for node in nodes {
        if let Some(child_ids) = node.get("childIds").and_then(Value::as_array) {
            for cid in child_ids.iter().filter_map(Value::as_str) {
                referenced.insert(cid);
            }
        }
        if let (Some(node_id), Some(parent_id)) = (
            node.get("nodeId").and_then(Value::as_str),
            node.get("parentId").and_then(Value::as_str),
        ) && by_id.contains_key(parent_id)
        {
            referenced.insert(node_id);
            parent_children.entry(parent_id).or_default().push(node_id);
        }
    }

    let mut roots: Vec<&Value> = nodes
        .iter()
        .filter(|node| match node.get("nodeId").and_then(Value::as_str) {
            Some(id) => !referenced.contains(id),
            None => true,
        })
        .collect();
    if roots.is_empty()
        && let Some(first) = nodes.first()
    {
        roots.push(first);
    }

    let mut visited: HashSet<String> = HashSet::new();
    let mut mapped = Vec::new();
    for root in roots {
        mapped.extend(map_node(
            root,
            &by_id,
            &parent_children,
            &mut visited,
            effective_scale,
            origin,
        ));
    }

    AccessibilityNode {
        ref_id: None,
        role: "window".into(),
        identity: NodeIdentity {
            name: Some(window_id.into()),
            ..Default::default()
        },
        presentation: NodePresentation::default(),
        children_count: Some(mapped.len() as u32),
        subtree_truncated: false,
        children: mapped,
    }
}

fn map_node(
    value: &Value,
    by_id: &HashMap<&str, &Value>,
    parent_children: &HashMap<&str, Vec<&str>>,
    visited: &mut HashSet<String>,
    scale: f64,
    origin: (f64, f64),
) -> Vec<AccessibilityNode> {
    let node_id = value.get("nodeId").and_then(Value::as_str);
    if let Some(id) = node_id
        && !visited.insert(id.to_owned())
    {
        return Vec::new();
    }

    let mut children = Vec::new();
    if let Some(inline_children) = value.get("children").and_then(Value::as_array) {
        for child in inline_children {
            children.extend(map_node(
                child,
                by_id,
                parent_children,
                visited,
                scale,
                origin,
            ));
        }
    }
    if let Some(child_ids) = value.get("childIds").and_then(Value::as_array) {
        for cid in child_ids.iter().filter_map(Value::as_str) {
            if let Some(child) = by_id.get(cid) {
                children.extend(map_node(
                    child,
                    by_id,
                    parent_children,
                    visited,
                    scale,
                    origin,
                ));
            }
        }
    }
    if let Some(id) = node_id
        && let Some(linked_children) = parent_children.get(id)
    {
        for cid in linked_children {
            if let Some(child) = by_id.get(cid) {
                children.extend(map_node(
                    child,
                    by_id,
                    parent_children,
                    visited,
                    scale,
                    origin,
                ));
            }
        }
    }

    let ignored = value
        .get("ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if ignored {
        return children;
    }

    let raw_role = value
        .pointer("/role/value")
        .and_then(Value::as_str)
        .or_else(|| value.get("role").and_then(Value::as_str))
        .unwrap_or("unknown");
    let role = normalize_ax_role(raw_role);

    let backend_id = value.get("backendDOMNodeId").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
    });
    let name = value
        .pointer("/name/value")
        .and_then(Value::as_str)
        .or_else(|| value.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let description = value
        .pointer("/description/value")
        .and_then(Value::as_str)
        .or_else(|| value.get("description").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let node_value = extract_ax_string(
        value
            .pointer("/value/value")
            .or_else(|| value.get("value")),
    );
    let states = extract_states(value);
    let bounds = extract_bounds(value, scale, origin);

    vec![AccessibilityNode {
        ref_id: backend_id.map(|id| format!("cdp:{id}")),
        role,
        identity: NodeIdentity {
            name,
            value: node_value,
            description,
            ..Default::default()
        },
        presentation: NodePresentation {
            bounds,
            states,
            ..Default::default()
        },
        children_count: Some(children.len() as u32),
        subtree_truncated: false,
        children,
    }]
}

fn normalize_ax_role(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "rootwebarea" | "webarea" => "webarea".into(),
        "textbox" | "searchbox" | "textfield" => "textfield".into(),
        "checkbox" => "checkbox".into(),
        "radiobutton" | "radio" => "radiobutton".into(),
        "combobox" => "combobox".into(),
        "menuitem" => "menuitem".into(),
        "tabitem" => "tabitem".into(),
        "listitem" => "listitem".into(),
        "treeitem" => "treeitem".into(),
        "menubar" => "menubar".into(),
        "toolbar" => "toolbar".into(),
        "tablist" => "tablist".into(),
        "tabpanel" => "tabpanel".into(),
        "spinbutton" => "incrementor".into(),
        "gridcell" => "cell".into(),
        "img" => "image".into(),
        _ => lower,
    }
}

fn extract_ax_string(raw: Option<&Value>) -> Option<String> {
    match raw {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

fn extract_states(value: &Value) -> Vec<String> {
    let mut states = Vec::new();
    let Some(props) = value.get("properties").and_then(Value::as_array) else {
        return states;
    };
    for prop in props {
        let Some(prop_name) = prop.get("name").and_then(Value::as_str) else {
            continue;
        };
        let prop_val = prop.pointer("/value/value").or_else(|| prop.get("value"));
        let is_active = match prop_val {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) if prop_name.eq_ignore_ascii_case("checked") => {
                s.eq_ignore_ascii_case("true")
            }
            _ => false,
        };
        if is_active {
            states.push(prop_name.trim().to_ascii_lowercase());
        }
    }
    states
}

fn extract_bounds(value: &Value, scale: f64, origin: (f64, f64)) -> Option<Rect> {
    let raw = value
        .get("bounds")
        .or_else(|| value.get("boundingBox"))?;
    let (x, y, width, height) = if let Some(arr) = raw.as_array() {
        if arr.len() != 4 {
            return None;
        }
        (
            arr[0].as_f64()?,
            arr[1].as_f64()?,
            arr[2].as_f64()?,
            arr[3].as_f64()?,
        )
    } else if let Some(obj) = raw.as_object() {
        (
            obj.get("x").and_then(Value::as_f64)?,
            obj.get("y").and_then(Value::as_f64)?,
            obj.get("width").and_then(Value::as_f64)?,
            obj.get("height").and_then(Value::as_f64)?,
        )
    } else {
        return None;
    };

    if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite()) {
        return None;
    }

    Some(Rect {
        x: x * scale + origin.0,
        y: y * scale + origin.1,
        width: width * scale,
        height: height * scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_desktop_core::{
        IncrementalDiffEngine, SnapshotUpdate, extract_structured_snapshot,
    };
    use serde_json::json;

    #[test]
    fn ignored_nodes_promote_valid_children_across_nested_levels() {
        let nodes = vec![json!({
            "nodeId": "1",
            "ignored": true,
            "role": { "type": "role", "value": "RootWebArea" },
            "children": [{
                "nodeId": "2",
                "ignored": true,
                "role": { "type": "role", "value": "generic" },
                "children": [
                    {
                        "nodeId": "3",
                        "ignored": false,
                        "backendDOMNodeId": 101,
                        "role": { "type": "role", "value": "button" },
                        "name": { "type": "computedString", "value": "Save" }
                    },
                    {
                        "nodeId": "4",
                        "ignored": false,
                        "backendDOMNodeId": 102,
                        "role": { "type": "role", "value": "textbox" },
                        "name": { "type": "computedString", "value": "Title" },
                        "value": { "type": "string", "value": "Draft" }
                    }
                ]
            }]
        })];

        let tree = map_ax_tree(&nodes, "w-4242", 1.0, (0.0, 0.0));
        assert_eq!(tree.role, "window");
        assert_eq!(tree.identity.name.as_deref(), Some("w-4242"));
        assert_eq!(tree.children.len(), 2);
        assert_eq!(tree.children[0].ref_id.as_deref(), Some("cdp:101"));
        assert_eq!(tree.children[0].role, "button");
        assert_eq!(tree.children[0].identity.name.as_deref(), Some("Save"));
        assert_eq!(tree.children[1].ref_id.as_deref(), Some("cdp:102"));
        assert_eq!(tree.children[1].role, "textfield");
        assert_eq!(tree.children[1].identity.value.as_deref(), Some("Draft"));
    }

    #[test]
    fn maps_css_bounds_using_dpi_scale_and_viewport_origin() {
        let nodes = vec![
            json!({
                "nodeId": "1",
                "backendDOMNodeId": 500,
                "role": { "value": "button" },
                "name": { "value": "ArrayBounds" },
                "bounds": [10.0, 20.0, 100.0, 40.0]
            }),
            json!({
                "nodeId": "2",
                "backendDOMNodeId": 501,
                "role": { "value": "link" },
                "name": { "value": "ObjectBounds" },
                "boundingBox": { "x": 30.0, "y": 50.0, "width": 80.0, "height": 24.0 }
            }),
        ];

        for scale in [1.0, 1.25, 1.5, 2.0] {
            let origin = (120.0, 80.0);
            let tree = map_ax_tree(&nodes, "w-77", scale, origin);
            let r0 = tree.children[0].presentation.bounds.expect("bounds 0");
            assert_eq!(
                r0,
                Rect {
                    x: 10.0 * scale + 120.0,
                    y: 20.0 * scale + 80.0,
                    width: 100.0 * scale,
                    height: 40.0 * scale,
                }
            );
            let r1 = tree.children[1].presentation.bounds.expect("bounds 1");
            assert_eq!(
                r1,
                Rect {
                    x: 30.0 * scale + 120.0,
                    y: 50.0 * scale + 80.0,
                    width: 80.0 * scale,
                    height: 24.0 * scale,
                }
            );
        }
    }

    #[test]
    fn flat_cdp_list_projects_to_structured_snapshot_and_incremental_diff() {
        let make_nodes = |search_value: &str| {
            vec![
                json!({
                    "nodeId": "root",
                    "ignored": false,
                    "backendDOMNodeId": 1,
                    "role": { "value": "RootWebArea" },
                    "name": { "value": "Workspace" },
                    "childIds": ["nav", "ignored-wrap", "main"]
                }),
                json!({
                    "nodeId": "nav",
                    "parentId": "root",
                    "backendDOMNodeId": 2,
                    "role": { "value": "navigation" },
                    "name": { "value": "Sidebar" },
                    "childIds": ["nav-btn"]
                }),
                json!({
                    "nodeId": "nav-btn",
                    "parentId": "nav",
                    "backendDOMNodeId": 10,
                    "role": { "value": "button" },
                    "name": { "value": "Home" }
                }),
                json!({
                    "nodeId": "ignored-wrap",
                    "parentId": "root",
                    "ignored": true,
                    "role": { "value": "generic" },
                    "childIds": ["promoted-link"]
                }),
                json!({
                    "nodeId": "promoted-link",
                    "parentId": "ignored-wrap",
                    "backendDOMNodeId": 11,
                    "role": { "value": "link" },
                    "name": { "value": "Docs" }
                }),
                json!({
                    "nodeId": "main",
                    "parentId": "root",
                    "backendDOMNodeId": 3,
                    "role": { "value": "main" },
                    "name": { "value": "Content" },
                    "childIds": ["search", "label"]
                }),
                json!({
                    "nodeId": "search",
                    "parentId": "main",
                    "backendDOMNodeId": 20,
                    "role": { "value": "searchbox" },
                    "name": { "value": "Query" },
                    "value": { "value": search_value },
                    "properties": [
                        { "name": "focused", "value": { "type": "boolean", "value": true } }
                    ]
                }),
                json!({
                    "nodeId": "label",
                    "parentId": "main",
                    "backendDOMNodeId": 21,
                    "role": { "value": "StaticText" },
                    "name": { "value": "Results ready" }
                }),
            ]
        };

        let tree1 = map_ax_tree(&make_nodes("abc"), "w-900", 1.5, (10.0, 20.0));
        let mut snap1 = extract_structured_snapshot(
            "w-900",
            "chrome.exe",
            Some("s1".into()),
            &tree1,
            12,
            true,
            true,
        );
        snap1.source = "cdp".into();

        assert_eq!(snap1.window_id, "w-900");
        assert!(!snap1.thin_tree, "CDP tree with controls must not be flagged thin");
        assert_eq!(snap1.controls.len(), 3);
        let refs: Vec<&str> = snap1.controls.iter().map(|c| c.ref_id.as_str()).collect();
        assert_eq!(refs, vec!["cdp:10", "cdp:11", "cdp:20"]);
        assert_eq!(snap1.controls[2].states, vec!["focused"]);
        // Regions: window#0, webarea[Workspace]#0, navigation[Sidebar]#0, main[Content]#2
        assert_eq!(snap1.regions.len(), 4);

        let mut engine = IncrementalDiffEngine::new();
        assert!(matches!(
            engine.diff_and_commit(snap1.clone()),
            SnapshotUpdate::Full { .. }
        ));

        // Repeat identical snapshot -> Delta with 0 changed regions.
        let tree_same = map_ax_tree(&make_nodes("abc"), "w-900", 1.5, (10.0, 20.0));
        let snap_same = extract_structured_snapshot(
            "w-900",
            "chrome.exe",
            Some("s2".into()),
            &tree_same,
            12,
            true,
            true,
        );
        match engine.diff_and_commit(snap_same) {
            SnapshotUpdate::Delta { stats, delta, .. } => {
                assert_eq!(stats.changed_regions, 0);
                assert!(delta.is_empty());
            }
            SnapshotUpdate::Full { .. } => panic!("expected delta for identical CDP tree"),
        }

        // Update search value -> Delta with 1 changed region (main) and 1 changed control (cdp:20).
        let tree_changed = map_ax_tree(&make_nodes("abcd"), "w-900", 1.5, (10.0, 20.0));
        let snap_changed = extract_structured_snapshot(
            "w-900",
            "chrome.exe",
            Some("s3".into()),
            &tree_changed,
            12,
            true,
            true,
        );
        match engine.diff_and_commit(snap_changed) {
            SnapshotUpdate::Delta { stats, delta, .. } => {
                assert_eq!(stats.changed_regions, 1);
                assert_eq!(delta.changed_controls.len(), 1);
                assert_eq!(delta.changed_controls[0].ref_id, "cdp:20");
                assert_eq!(delta.changed_controls[0].value.as_deref(), Some("abcd"));
            }
            SnapshotUpdate::Full { .. } => panic!("expected delta for 1 changed region"),
        }
    }
}
