//! Bulk 1-RPC UI Automation subtree prefetch and in-RAM arena `TreeSource`.
//!
//! Eliminates thousands of individual cross-process `RawViewWalker` and
//! `GetCurrentPropertyValue` COM RPCs on `CachePolicy::Skip` Win32 windows and
//! out-of-process WinUI3/WPF providers by prefetching the entire raw-view
//! subtree (`TreeScope::Subtree` + `TrueCondition` + `WALK_SET` + `RuntimeId`)
//! in a single `BuildUpdatedCache` call, materializing an index-linked arena in
//! RAM (`TreeSource<Node = usize>`), and feeding it directly through
//! [`walk_from_root`].

use agent_desktop_core::{AdapterError, ObservationRoot, SnapshotSurface};

use super::element::UIAElement;
use super::walk::walker::{WalkBudget, WalkOutcome};

/// Default maximum number of UIA elements materialized into the bulk arena.
pub const DEFAULT_MAX_BULK_NODES: usize = 4_096;

/// Hard upper bound on bulk arena capacity.
pub const HARD_MAX_BULK_NODES: usize = 10_000;

/// Options controlling [`walk_uia_subtree_bulk`].
#[derive(Debug, Clone, Copy)]
pub struct BulkWalkOptions {
    pub max_arena_nodes: usize,
    pub identity_only: bool,
    pub force_shallow_children: bool,
}

impl Default for BulkWalkOptions {
    fn default() -> Self {
        Self {
            max_arena_nodes: DEFAULT_MAX_BULK_NODES,
            identity_only: false,
            force_shallow_children: false,
        }
    }
}

/// Walks a live UI Automation subtree using 1-RPC bulk `UICacheRequest`
/// prefetching (or level-batched `TreeScope::Children` prefetching on shallow
/// Chromium queries / huge-DOM fallback) while preserving 100% output parity
/// with [`super::walk::walker_source::walk_uia_subtree`].
pub fn walk_uia_subtree_bulk(
    root: &UIAElement,
    root_source: &ObservationRoot<'_>,
    surface: SnapshotSurface,
    budget: WalkBudget,
    options: BulkWalkOptions,
) -> Result<WalkOutcome, AdapterError> {
    imp::walk_uia_subtree_bulk(root, root_source, surface, budget, options)
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::VecDeque;

    use agent_desktop_core::{
        AdapterError, ErrorCode, LocatorEvidence, ObservationRoot, SnapshotSurface,
    };
    use uiautomation::types::ControlType;
    use uiautomation::{Error as UiaError, UIAutomation};

    use super::{BulkWalkOptions, HARD_MAX_BULK_NODES};
    use crate::tree::automation::{
        ERR_NONE, ERR_TIMEOUT, ThreadUiaContext, UiaFailure, failure_of, uia_error,
        uia_failure_error, with_thread_uia,
    };
    use crate::tree::chromium::is_chromium_root;
    use crate::tree::element::UIAElement;
    use crate::tree::name_evidence::read_label;
    use crate::tree::properties::property_ids::TreeProperty;
    use crate::tree::properties::read_set::ReadSet;
    use crate::tree::properties::{ElementProperties, read_cached};
    use crate::tree::walk::walker::{
        NodeKey, TreeSource, WalkBudget, WalkOutcome, walk_from_root, walk_identity_vocabulary,
        walk_vocabulary,
    };
    use crate::tree::walk::walker_source::{
        MAX_RUNTIME_ID_LEN, encode_uia_runtime_tag, runtime_id_of, same_element,
    };

    const E_OUTOFMEMORY_HR: i32 = 0x8007_000E_u32 as i32;
    const UIA_E_TIMEOUT_HR: i32 = 0x8004_0205_u32 as i32;
    const RPC_E_SERVERFAULT_HR: i32 = 0x8001_0105_u32 as i32;

    struct BulkArenaNode {
        element: UIAElement,
        runtime_id: Option<Vec<i32>>,
        first_child: Option<usize>,
        next_sibling: Option<usize>,
        child_fault: Option<UiaFailure>,
    }

    impl BulkArenaNode {
        fn new(element: UIAElement) -> Self {
            let runtime_id = runtime_id_of(&element, true)
                .filter(|r| !r.is_empty() && r.len() <= MAX_RUNTIME_ID_LEN);
            Self {
                element,
                runtime_id,
                first_child: None,
                next_sibling: None,
                child_fault: None,
            }
        }
    }

    struct BulkUiaTreeSource {
        client: UIAutomation,
        arena: Vec<BulkArenaNode>,
        read_set: ReadSet,
        chromium_provenance: bool,
    }

    pub(super) fn walk_uia_subtree_bulk(
        root: &UIAElement,
        root_source: &ObservationRoot<'_>,
        surface: SnapshotSurface,
        budget: WalkBudget,
        options: BulkWalkOptions,
    ) -> Result<WalkOutcome, AdapterError> {
        budget.deadline.ensure_remaining()?;
        let arena_cap = options.max_arena_nodes.clamp(1, HARD_MAX_BULK_NODES);
        let chromium_provenance = is_chromium_root(root);
        let read_set = ReadSet::for_walk(options.identity_only, chromium_provenance);
        let prefer_shallow =
            options.force_shallow_children || (chromium_provenance && budget.max_logical_depth <= 5);

        let source = with_thread_uia(|ctx| {
            let arena = if prefer_shallow {
                build_level_batched_arena(ctx, root, &budget, arena_cap, chromium_provenance)?
            } else {
                match build_whole_subtree_arena(ctx, root, &budget, arena_cap, chromium_provenance)
                {
                    Ok(nodes) => nodes,
                    Err(err)
                        if should_fallback_to_level_batched(&err)
                            && !budget.deadline.is_expired() =>
                    {
                        build_level_batched_arena(
                            ctx,
                            root,
                            &budget,
                            arena_cap,
                            chromium_provenance,
                        )?
                    }
                    Err(err) => {
                        return Err(uia_error(&err, "prefetch bulk UIA subtree"));
                    }
                }
            };

            Ok(BulkUiaTreeSource {
                client: ctx.client.clone(),
                arena,
                read_set,
                chromium_provenance,
            })
        })?;

        walk_from_root(&source, &0usize, root_source, surface, budget)
    }

    fn should_fallback_to_level_batched(err: &UiaError) -> bool {
        let failure = failure_of(err);
        match failure {
            UiaFailure::Sentinel(ERR_TIMEOUT) => true,
            UiaFailure::Hresult(hr)
                if hr == E_OUTOFMEMORY_HR
                    || hr == UIA_E_TIMEOUT_HR
                    || hr == RPC_E_SERVERFAULT_HR =>
            {
                true
            }
            other => uia_failure_error(other, "bulk subtree prefetch").code == ErrorCode::Timeout,
        }
    }

    fn cached_children_vec(element: &UIAElement) -> Result<Vec<UIAElement>, UiaFailure> {
        match element.0.get_cached_children() {
            Ok(children) => Ok(children.into_iter().map(UIAElement::from).collect()),
            Err(err) => {
                let failure = failure_of(&err);
                if failure.is_exhaustion() {
                    Ok(Vec::new())
                } else {
                    Err(failure)
                }
            }
        }
    }

    fn link_children(
        arena: &mut Vec<BulkArenaNode>,
        parent_idx: usize,
        children: Vec<UIAElement>,
        arena_cap: usize,
        max_siblings: usize,
    ) -> std::ops::Range<usize> {
        let remaining_cap = arena_cap.saturating_sub(arena.len());
        let limit = remaining_cap.min(max_siblings.saturating_add(1));
        let start = arena.len();
        for child in children.into_iter().take(limit) {
            arena.push(BulkArenaNode::new(child));
        }
        let end = arena.len();
        if start < end {
            arena[parent_idx].first_child = Some(start);
            for (idx, item) in arena.iter_mut().enumerate().take(end - 1).skip(start) {
                item.next_sibling = Some(idx + 1);
            }
        }
        start..end
    }

    fn build_whole_subtree_arena(
        ctx: &ThreadUiaContext,
        root: &UIAElement,
        budget: &WalkBudget,
        arena_cap: usize,
        chromium_provenance: bool,
    ) -> Result<Vec<BulkArenaNode>, UiaError> {
        let cached_root =
            UIAElement::from(root.0.build_updated_cache(&ctx.bulk_subtree_full_cache)?);
        let mut arena = Vec::with_capacity(arena_cap.min(256));
        arena.push(BulkArenaNode::new(cached_root));

        let mut queue: VecDeque<(usize, u8, u8)> = VecDeque::new();
        queue.push_back((0, 0, 0));

        while let Some((parent_idx, logical_depth, raw_depth)) = queue.pop_front() {
            if arena.len() >= arena_cap || raw_depth > budget.max_raw_depth {
                continue;
            }
            let is_wrapper = if chromium_provenance {
                let (props, _) = read_cached(&arena[parent_idx].element, &TreeProperty::WALK_SET);
                crate::tree::walk::wrapper::is_web_wrapper(&props)
            } else {
                false
            };
            let child_logical = logical_depth.saturating_add(u8::from(!is_wrapper));
            if child_logical > budget.max_logical_depth.saturating_add(1) {
                continue;
            }

            let children_res = cached_children_vec(&arena[parent_idx].element);
            match children_res {
                Ok(children) => {
                    if children.is_empty() {
                        continue;
                    }
                    let range = link_children(
                        &mut arena,
                        parent_idx,
                        children,
                        arena_cap,
                        budget.max_siblings,
                    );
                    if raw_depth < budget.max_raw_depth && child_logical <= budget.max_logical_depth
                    {
                        let next_raw = raw_depth.saturating_add(1);
                        for child_idx in range {
                            queue.push_back((child_idx, child_logical, next_raw));
                        }
                    }
                }
                Err(fault) => {
                    arena[parent_idx].child_fault = Some(fault);
                }
            }
        }

        Ok(arena)
    }

    fn build_level_batched_arena(
        ctx: &ThreadUiaContext,
        root: &UIAElement,
        budget: &WalkBudget,
        arena_cap: usize,
        chromium_provenance: bool,
    ) -> Result<Vec<BulkArenaNode>, AdapterError> {
        let cached_root = root
            .0
            .build_updated_cache(&ctx.full_walk_cache)
            .map(UIAElement::from)
            .map_err(|err| uia_error(&err, "prefetch bulk root element"))?;

        let mut arena = Vec::with_capacity(arena_cap.min(256));
        arena.push(BulkArenaNode::new(cached_root));

        let mut queue: VecDeque<(usize, u8, u8)> = VecDeque::new();
        queue.push_back((0, 0, 0));

        while let Some((parent_idx, logical_depth, raw_depth)) = queue.pop_front() {
            if budget.deadline.is_expired()
                || arena.len() >= arena_cap
                || raw_depth > budget.max_raw_depth
            {
                continue;
            }

            let is_wrapper = if chromium_provenance {
                let (props, _) = read_cached(&arena[parent_idx].element, &TreeProperty::WALK_SET);
                crate::tree::walk::wrapper::is_web_wrapper(&props)
            } else {
                false
            };
            let child_logical = logical_depth.saturating_add(u8::from(!is_wrapper));
            if child_logical > budget.max_logical_depth.saturating_add(1) {
                continue;
            }

            let updated_parent = match arena[parent_idx]
                .element
                .0
                .build_updated_cache(&ctx.bulk_children_full_cache)
            {
                Ok(el) => UIAElement::from(el),
                Err(err) => {
                    let failure = failure_of(&err);
                    if !failure.is_exhaustion() {
                        arena[parent_idx].child_fault = Some(failure);
                    }
                    continue;
                }
            };

            match cached_children_vec(&updated_parent) {
                Ok(children) => {
                    if children.is_empty() {
                        continue;
                    }
                    let range = link_children(
                        &mut arena,
                        parent_idx,
                        children,
                        arena_cap,
                        budget.max_siblings,
                    );
                    if raw_depth < budget.max_raw_depth && child_logical <= budget.max_logical_depth
                    {
                        let next_raw = raw_depth.saturating_add(1);
                        for child_idx in range {
                            queue.push_back((child_idx, child_logical, next_raw));
                        }
                    }
                }
                Err(fault) => {
                    arena[parent_idx].child_fault = Some(fault);
                }
            }
        }

        Ok(arena)
    }

    fn control_type_name(properties: &ElementProperties) -> Option<String> {
        properties
            .get(TreeProperty::ControlType)
            .number()
            .map(|id| match ControlType::try_from(id) {
                Ok(ct) => format!("{ct:?}"),
                Err(_) => format!("ControlType({id})"),
            })
    }

    impl TreeSource for BulkUiaTreeSource {
        type Node = usize;

        fn first_child(&self, &idx: &usize) -> Result<usize, UiaFailure> {
            let Some(node) = self.arena.get(idx) else {
                return Err(UiaFailure::Sentinel(ERR_NONE));
            };
            if let Some(fault) = node.child_fault {
                return Err(fault);
            }
            node.first_child.ok_or(UiaFailure::Sentinel(ERR_NONE))
        }

        fn next_sibling(&self, &idx: &usize) -> Result<usize, UiaFailure> {
            self.arena
                .get(idx)
                .and_then(|node| node.next_sibling)
                .ok_or(UiaFailure::Sentinel(ERR_NONE))
        }

        fn identity(&self, &idx: &usize) -> NodeKey {
            match self
                .arena
                .get(idx)
                .and_then(|node| node.runtime_id.clone())
            {
                Some(rid) => NodeKey::Runtime(rid),
                None => NodeKey::Unavailable,
            }
        }

        fn same_element(&self, &left: &usize, &right: &usize) -> bool {
            if left == right {
                return true;
            }
            let (Some(l), Some(r)) = (self.arena.get(left), self.arena.get(right)) else {
                return false;
            };
            same_element(&self.client, &l.element, &r.element)
        }

        fn evidence(&self, &idx: &usize) -> (ElementProperties, LocatorEvidence, u64) {
            let Some(slot) = self.arena.get(idx) else {
                let empty = ElementProperties::default();
                let ev = empty.locator_evidence(
                    crate::tree::properties::element_properties::ResolvedVocabulary::unknown(),
                );
                return (empty, ev, 1);
            };
            let node = &slot.element;
            let (properties, errors) = read_cached(node, self.read_set.properties());
            let failed = u64::try_from(errors.len()).unwrap_or(u64::MAX);
            let label = read_label(node, true);
            let vocabulary = if self.read_set.reads_geometry_states_and_actions() {
                walk_vocabulary(&properties, &label)
            } else {
                walk_identity_vocabulary(&properties, &label)
            };
            let mut locator_evidence = properties.locator_evidence(vocabulary);
            if let Some(ref rid) = slot.runtime_id {
                let ct_name = control_type_name(&properties);
                let tag = encode_uia_runtime_tag(rid, ct_name.as_deref());
                locator_evidence.identifiers =
                    locator_evidence.identifiers.with_retained_object(tag);
            }
            (properties, locator_evidence, failed)
        }

        fn is_web_wrapper(&self, _node: &usize, properties: &ElementProperties) -> bool {
            self.chromium_provenance && crate::tree::walk::wrapper::is_web_wrapper(properties)
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use agent_desktop_core::{AdapterError, ObservationRoot, SnapshotSurface};

    use super::BulkWalkOptions;
    use crate::tree::element::UIAElement;
    use crate::tree::walk::walker::{WalkBudget, WalkOutcome};
    use crate::tree::walk::walker_source::walk_uia_subtree;

    pub(super) fn walk_uia_subtree_bulk(
        root: &UIAElement,
        root_source: &ObservationRoot<'_>,
        surface: SnapshotSurface,
        budget: WalkBudget,
        options: BulkWalkOptions,
    ) -> Result<WalkOutcome, AdapterError> {
        walk_uia_subtree(root, root_source, surface, budget, options.identity_only)
    }
}
