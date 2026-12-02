//! Incremental region-hashed diff engine for consecutive snapshots.
//!
//! Compares two consecutive [`StructuredSnapshot`]s of the same window by
//! `region_id` and `content_hash`:
//! - Returns a compact [`SnapshotUpdate::Delta`] (`added`, `removed`,
//!   `changed` regions and their affected controls) when the ratio of affected
//!   regions is `<= full_fallback_threshold` (default `0.40`, i.e., 40%).
//! - Automatically falls back to [`SnapshotUpdate::Full`] on the initial
//!   snapshot, when the target window changes, or when more than 40% of
//!   regions changed.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::snapshot::structured::{StructuredSnapshot, UiControl, UiRegion};

/// Default change-ratio threshold above which the engine emits a full snapshot
/// instead of an incremental delta (40%).
pub const DEFAULT_FULL_FALLBACK_THRESHOLD: f64 = 0.40;

/// Why a full snapshot was emitted instead of a delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FullSnapshotReason {
    Initial,
    WindowChanged,
    ThresholdExceeded,
    PreviousEmpty,
}

/// Summary statistics for an incremental diff computation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffStats {
    pub total_regions: usize,
    pub changed_regions: usize,
    pub change_ratio: f64,
}

/// Region- and control-level delta between two consecutive snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegionDelta {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<UiRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<UiRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_controls: Vec<UiControl>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_control_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_controls: Vec<UiControl>,
}

impl RegionDelta {
    /// Returns true when no regions or controls changed between snapshots.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.added_controls.is_empty()
            && self.removed_control_refs.is_empty()
            && self.changed_controls.is_empty()
    }
}

/// Output of [`IncrementalDiffEngine`]: either a full structured snapshot or a
/// compact delta against the previous snapshot of the same window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SnapshotUpdate {
    Full {
        snapshot: StructuredSnapshot,
        reason: FullSnapshotReason,
    },
    Delta {
        window_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        base_snapshot_id: Option<String>,
        thin_tree: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        thin_tree_reason: Option<String>,
        delta: RegionDelta,
        stats: DiffStats,
    },
}

/// Stateful per-session engine tracking the last [`StructuredSnapshot`] and
/// emitting either a [`SnapshotUpdate::Delta`] or [`SnapshotUpdate::Full`].
#[derive(Debug, Clone)]
pub struct IncrementalDiffEngine {
    full_fallback_threshold: f64,
    last_snapshot: Option<StructuredSnapshot>,
}

impl Default for IncrementalDiffEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalDiffEngine {
    /// Creates an engine with the default 40% full-snapshot fallback threshold.
    pub fn new() -> Self {
        Self {
            full_fallback_threshold: DEFAULT_FULL_FALLBACK_THRESHOLD,
            last_snapshot: None,
        }
    }

    /// Creates an engine with a custom fallback threshold clamped to `0.0..=1.0`.
    pub fn with_threshold(threshold: f64) -> Self {
        let clamped = if threshold.is_finite() {
            threshold.clamp(0.0, 1.0)
        } else {
            DEFAULT_FULL_FALLBACK_THRESHOLD
        };
        Self {
            full_fallback_threshold: clamped,
            last_snapshot: None,
        }
    }

    /// Returns the configured full-snapshot fallback threshold.
    pub fn threshold(&self) -> f64 {
        self.full_fallback_threshold
    }

    /// Clears stored baseline state so the next snapshot emits `Full(Initial)`.
    pub fn reset(&mut self) {
        self.last_snapshot = None;
    }

    /// Computes the update for `current` against the previous snapshot and
    /// stores `current` as the new baseline.
    pub fn diff_and_commit(&mut self, current: StructuredSnapshot) -> SnapshotUpdate {
        let update = compute_update(
            self.last_snapshot.as_ref(),
            &current,
            self.full_fallback_threshold,
        );
        self.last_snapshot = Some(current);
        update
    }
}

/// Pure function computing either a full snapshot or a region-hashed delta.
pub fn compute_update(
    previous: Option<&StructuredSnapshot>,
    current: &StructuredSnapshot,
    full_fallback_threshold: f64,
) -> SnapshotUpdate {
    let Some(prev) = previous else {
        return SnapshotUpdate::Full {
            snapshot: current.clone(),
            reason: FullSnapshotReason::Initial,
        };
    };

    if prev.window_id != current.window_id {
        return SnapshotUpdate::Full {
            snapshot: current.clone(),
            reason: FullSnapshotReason::WindowChanged,
        };
    }

    if prev.regions.is_empty() {
        return SnapshotUpdate::Full {
            snapshot: current.clone(),
            reason: FullSnapshotReason::PreviousEmpty,
        };
    }

    let prev_regions: BTreeMap<&str, &UiRegion> = prev
        .regions
        .iter()
        .map(|r| (r.region_id.as_str(), r))
        .collect();
    let curr_regions: BTreeMap<&str, &UiRegion> = current
        .regions
        .iter()
        .map(|r| (r.region_id.as_str(), r))
        .collect();

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let mut affected_region_ids: BTreeSet<&str> = BTreeSet::new();

    for (id, curr_region) in &curr_regions {
        match prev_regions.get(id) {
            None => {
                affected_region_ids.insert(id);
                added.push((*curr_region).clone());
            }
            Some(prev_region) => {
                if prev_region.content_hash != curr_region.content_hash {
                    affected_region_ids.insert(id);
                    changed.push((*curr_region).clone());
                }
            }
        }
    }

    for id in prev_regions.keys() {
        if !curr_regions.contains_key(id) {
            affected_region_ids.insert(id);
            removed.push((*id).to_string());
        }
    }

    let total_regions = prev.regions.len().max(current.regions.len());
    let changed_regions = added.len() + removed.len() + changed.len();
    let change_ratio = if total_regions == 0 {
        0.0
    } else {
        changed_regions as f64 / total_regions as f64
    };

    if change_ratio > full_fallback_threshold {
        return SnapshotUpdate::Full {
            snapshot: current.clone(),
            reason: FullSnapshotReason::ThresholdExceeded,
        };
    }

    let (added_controls, removed_control_refs, changed_controls) =
        diff_controls(prev, current, &affected_region_ids);

    SnapshotUpdate::Delta {
        window_id: current.window_id.clone(),
        snapshot_id: current.snapshot_id.clone(),
        base_snapshot_id: prev.snapshot_id.clone(),
        thin_tree: current.thin_tree,
        thin_tree_reason: current.thin_tree_reason.clone(),
        delta: RegionDelta {
            added,
            removed,
            changed,
            added_controls,
            removed_control_refs,
            changed_controls,
        },
        stats: DiffStats {
            total_regions,
            changed_regions,
            change_ratio,
        },
    }
}

fn diff_controls(
    prev: &StructuredSnapshot,
    current: &StructuredSnapshot,
    affected_region_ids: &BTreeSet<&str>,
) -> (Vec<UiControl>, Vec<String>, Vec<UiControl>) {
    if affected_region_ids.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }

    let prev_controls: BTreeMap<&str, &UiControl> = prev
        .controls
        .iter()
        .filter(|c| affected_region_ids.contains(c.region_id.as_str()))
        .map(|c| (c.ref_id.as_str(), c))
        .collect();
    let curr_controls: BTreeMap<&str, &UiControl> = current
        .controls
        .iter()
        .filter(|c| affected_region_ids.contains(c.region_id.as_str()))
        .map(|c| (c.ref_id.as_str(), c))
        .collect();

    let mut added_controls = Vec::new();
    let mut removed_control_refs = Vec::new();
    let mut changed_controls = Vec::new();

    for (ref_id, curr_ctrl) in &curr_controls {
        match prev_controls.get(ref_id) {
            None => added_controls.push((*curr_ctrl).clone()),
            Some(prev_ctrl) if prev_ctrl != curr_ctrl => {
                changed_controls.push((*curr_ctrl).clone());
            }
            Some(_) => {}
        }
    }

    for ref_id in prev_controls.keys() {
        if !curr_controls.contains_key(ref_id) {
            removed_control_refs.push((*ref_id).to_string());
        }
    }

    (added_controls, removed_control_refs, changed_controls)
}

/// Computes the fractional JSON byte-size reduction of `update` relative to
/// serializing `full` directly (`0.0` = no reduction, `0.85` = 85% smaller).
pub fn payload_reduction_ratio(
    full: &StructuredSnapshot,
    update: &SnapshotUpdate,
) -> Result<f64, serde_json::Error> {
    let full_bytes = serde_json::to_vec(full)?.len();
    if full_bytes == 0 {
        return Ok(0.0);
    }
    let update_bytes = serde_json::to_vec(update)?.len();
    if update_bytes >= full_bytes {
        return Ok(0.0);
    }
    Ok(1.0 - (update_bytes as f64 / full_bytes as f64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::structured::extract_structured_snapshot;
    use crate::{AccessibilityNode, NodeIdentity, NodePresentation};

    fn node(
        role: &str,
        name: &str,
        ref_id: Option<&str>,
        value: Option<&str>,
        children: Vec<AccessibilityNode>,
    ) -> AccessibilityNode {
        AccessibilityNode {
            ref_id: ref_id.map(str::to_string),
            role: role.to_string(),
            identity: NodeIdentity {
                name: Some(name.to_string()),
                value: value.map(str::to_string),
                ..Default::default()
            },
            presentation: NodePresentation::default(),
            children_count: None,
            subtree_truncated: false,
            children,
        }
    }

    fn build_workspace_tree(editor_text: &str, include_extra_pane: bool) -> AccessibilityNode {
        let mut children = vec![
            node(
                "MenuBar",
                "TopMenu",
                None,
                None,
                vec![
                    node("MenuItem", "File", Some("e1"), None, vec![]),
                    node("MenuItem", "Edit", Some("e2"), None, vec![]),
                    node("MenuItem", "View", Some("e3"), None, vec![]),
                ],
            ),
            node(
                "ToolBar",
                "Actions",
                None,
                None,
                vec![
                    node("Button", "Build", Some("e4"), None, vec![]),
                    node("Button", "Test", Some("e5"), None, vec![]),
                    node("Button", "Run", Some("e6"), None, vec![]),
                ],
            ),
            node(
                "Pane",
                "Explorer",
                None,
                None,
                vec![
                    node("TreeItem", "Cargo.toml", Some("e7"), None, vec![]),
                    node("TreeItem", "src", Some("e8"), None, vec![]),
                    node("TreeItem", "lib.rs", Some("e9"), None, vec![]),
                ],
            ),
            node(
                "Document",
                "Editor",
                None,
                None,
                vec![node(
                    "Edit",
                    "CodeInput",
                    Some("e10"),
                    Some(editor_text),
                    vec![],
                )],
            ),
            node(
                "Pane",
                "Terminal",
                None,
                None,
                vec![node("Button", "Clear", Some("e11"), None, vec![])],
            ),
        ];
        if include_extra_pane {
            children.push(node(
                "Dialog",
                "Find",
                None,
                None,
                vec![node("Edit", "Query", Some("e12"), Some("fn"), vec![])],
            ));
        }
        node("Window", "IDE", None, None, children)
    }

    #[test]
    fn initial_snapshot_returns_full_and_subsequent_small_change_returns_delta() {
        let mut engine = IncrementalDiffEngine::new();
        let snap1 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s1".into()),
            &build_workspace_tree("fn main() {}", false),
            50,
            false,
            true,
        );
        let first = engine.diff_and_commit(snap1);
        assert!(matches!(
            first,
            SnapshotUpdate::Full {
                reason: FullSnapshotReason::Initial,
                ..
            }
        ));

        // Modify only 1 out of 6 regions (16.7% <= 40%): must return Delta.
        let snap2 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s2".into()),
            &build_workspace_tree("fn main() { println!(\"hi\"); }", false),
            50,
            false,
            true,
        );
        let update = engine.diff_and_commit(snap2.clone());
        match &update {
            SnapshotUpdate::Delta {
                delta,
                stats,
                base_snapshot_id,
                ..
            } => {
                assert_eq!(base_snapshot_id.as_deref(), Some("s1"));
                assert_eq!(stats.changed_regions, 1);
                assert!(stats.change_ratio <= DEFAULT_FULL_FALLBACK_THRESHOLD);
                assert_eq!(delta.changed.len(), 1);
                assert!(delta.added.is_empty());
                assert!(delta.removed.is_empty());
                assert_eq!(delta.changed_controls.len(), 1);
                assert_eq!(delta.changed_controls[0].ref_id, "e10");
            }
            SnapshotUpdate::Full { .. } => panic!("expected incremental delta"),
        }

        // Verify meaningful JSON payload reduction when using incremental diff.
        let reduction = payload_reduction_ratio(&snap2, &update).expect("valid json");
        assert!(
            reduction > 0.40,
            "expected >40% payload reduction for 1-region delta, got {:.1}%",
            reduction * 100.0
        );
    }

    #[test]
    fn window_switch_triggers_full_snapshot_fallback() {
        let mut engine = IncrementalDiffEngine::new();
        let snap1 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s1".into()),
            &build_workspace_tree("a", false),
            50,
            false,
            true,
        );
        let _ = engine.diff_and_commit(snap1);

        let snap2 = extract_structured_snapshot(
            "hwnd:2",
            "Browser",
            Some("s2".into()),
            &build_workspace_tree("a", false),
            50,
            false,
            true,
        );
        let update = engine.diff_and_commit(snap2);
        assert!(matches!(
            update,
            SnapshotUpdate::Full {
                reason: FullSnapshotReason::WindowChanged,
                ..
            }
        ));
    }

    #[test]
    fn change_ratio_over_40_percent_triggers_full_snapshot_fallback() {
        let mut engine = IncrementalDiffEngine::new();
        let snap1 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s1".into()),
            &build_workspace_tree("a", false),
            50,
            false,
            true,
        );
        let _ = engine.diff_and_commit(snap1);

        // Replace tree with a drastically different set of regions (>40% changed).
        let radically_different = node(
            "Window",
            "IDE",
            None,
            None,
            vec![
                node(
                    "Dialog",
                    "Settings",
                    None,
                    None,
                    vec![node("CheckBox", "DarkMode", Some("e20"), None, vec![])],
                ),
                node(
                    "DataGrid",
                    "Keybindings",
                    None,
                    None,
                    vec![node("Button", "Reset", Some("e21"), None, vec![])],
                ),
            ],
        );
        let snap2 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s2".into()),
            &radically_different,
            50,
            false,
            true,
        );
        let update = engine.diff_and_commit(snap2);
        assert!(matches!(
            update,
            SnapshotUpdate::Full {
                reason: FullSnapshotReason::ThresholdExceeded,
                ..
            }
        ));
    }

    #[test]
    fn adding_and_removing_single_region_produces_accurate_delta() {
        let mut engine = IncrementalDiffEngine::new();
        let snap1 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s1".into()),
            &build_workspace_tree("v1", false),
            50,
            false,
            true,
        );
        let _ = engine.diff_and_commit(snap1);

        let snap2 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s2".into()),
            &build_workspace_tree("v1", true),
            50,
            false,
            true,
        );
        let added_update = engine.diff_and_commit(snap2);
        match added_update {
            SnapshotUpdate::Delta { delta, .. } => {
                assert_eq!(delta.added.len(), 1);
                assert_eq!(delta.added[0].role, "dialog");
                assert_eq!(delta.added_controls.len(), 1);
                assert_eq!(delta.added_controls[0].ref_id, "e12");
                assert!(delta.removed.is_empty());
            }
            SnapshotUpdate::Full { .. } => panic!("expected delta when 1 region added"),
        }

        let snap3 = extract_structured_snapshot(
            "hwnd:1",
            "IDE",
            Some("s3".into()),
            &build_workspace_tree("v1", false),
            50,
            false,
            true,
        );
        let removed_update = engine.diff_and_commit(snap3);
        match removed_update {
            SnapshotUpdate::Delta { delta, .. } => {
                assert_eq!(delta.removed.len(), 1);
                assert_eq!(delta.removed_control_refs, vec!["e12"]);
                assert!(delta.added.is_empty());
            }
            SnapshotUpdate::Full { .. } => panic!("expected delta when 1 region removed"),
        }
    }
}
