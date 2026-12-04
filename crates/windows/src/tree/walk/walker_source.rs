use std::fmt::Write as _;

use agent_desktop_core::{AdapterError, ObservationRoot, SnapshotSurface};

use super::walker::{WalkBudget, WalkOutcome, walk_from_root};
use crate::tree::element::UIAElement;

const RUNTIME_TAG_PREFIX: &str = "uia-rid:";
pub(crate) const MAX_RUNTIME_ID_LEN: usize = 32;

/// Encodes a UI Automation `RuntimeId` and optional `ControlType` name into a
/// compact location tag suitable for `IdentifierEvidence::with_retained_object`.
///
/// Deliberately omits the `"token:"` prefix so `agent-desktop-core` treats it
/// as an adapter location hint rather than an opaque identity `element_token`.
/// Example output: `"uia-rid:42,198204;ct=Edit"`.
pub fn encode_uia_runtime_tag(runtime_id: &[i32], control_type_name: Option<&str>) -> String {
    let mut out = String::from(RUNTIME_TAG_PREFIX);
    for (idx, part) in runtime_id.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(&mut out, "{part}");
    }
    if let Some(ct) = control_type_name.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(";ct=");
        out.push_str(ct);
    }
    out
}

/// Decodes a tag previously produced by [`encode_uia_runtime_tag`].
pub fn decode_uia_runtime_tag(tag: &str) -> Option<(Vec<i32>, Option<String>)> {
    let rest = tag.trim().strip_prefix(RUNTIME_TAG_PREFIX)?;
    let (rid_raw, ct_opt) = match rest.split_once(";ct=") {
        Some((rid_part, ct_part)) => {
            let ct_trimmed = ct_part.trim();
            (
                rid_part,
                (!ct_trimmed.is_empty()).then(|| ct_trimmed.to_string()),
            )
        }
        None => (rest, None),
    };
    let rid_trimmed = rid_raw.trim();
    if rid_trimmed.is_empty() {
        return None;
    }
    let mut rid = Vec::new();
    for piece in rid_trimmed.split(',') {
        let parsed = piece.trim().parse::<i32>().ok()?;
        rid.push(parsed);
        if rid.len() > MAX_RUNTIME_ID_LEN {
            return None;
        }
    }
    if rid.is_empty() {
        return None;
    }
    Some((rid, ct_opt))
}

fn normalize_role_token(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Returns `true` when `expected_role` (canonical `Role` name or UIA role alias)
/// is compatible with `live_control_type` (UIA `ControlType` Debug name).
pub fn role_matches_uia_control_type(expected_role: &str, live_control_type: &str) -> bool {
    let exp = normalize_role_token(expected_role);
    let live = normalize_role_token(live_control_type);
    if exp.is_empty() || live.is_empty() {
        return false;
    }
    if exp == live {
        return true;
    }
    match exp.as_str() {
        "textfield" | "edit" | "textbox" | "textinput" => {
            matches!(live.as_str(), "edit" | "document" | "textfield")
        }
        "button" | "pushbutton" => matches!(live.as_str(), "button"),
        "switch" => matches!(live.as_str(), "button" | "checkbox" | "switch"),
        "menubutton" | "splitbutton" => {
            matches!(live.as_str(), "button" | "splitbutton" | "menubutton")
        }
        "checkbox" => matches!(live.as_str(), "checkbox"),
        "radiobutton" | "radio" => matches!(live.as_str(), "radiobutton"),
        "combobox" => matches!(live.as_str(), "combobox"),
        "option" | "listitem" => matches!(live.as_str(), "listitem" | "option"),
        "listbox" | "list" => matches!(live.as_str(), "list" | "listbox"),
        "menu" | "menubar" => matches!(live.as_str(), "menu" | "menubar"),
        "menuitem" => matches!(live.as_str(), "menuitem"),
        "tab" | "tabitem" => matches!(live.as_str(), "tabitem" | "tab"),
        "tablist" => matches!(live.as_str(), "tab" | "tablist"),
        "outline" | "tree" => matches!(live.as_str(), "tree" | "outline"),
        "treeitem" => matches!(live.as_str(), "treeitem"),
        "link" | "hyperlink" => matches!(live.as_str(), "hyperlink" | "link"),
        "incrementor" | "spinner" => matches!(live.as_str(), "spinner" | "incrementor"),
        "slider" => matches!(live.as_str(), "slider"),
        "status" | "statusbar" => matches!(live.as_str(), "statusbar" | "status"),
        "statictext" | "text" | "label" => matches!(live.as_str(), "text" | "statictext"),
        "handle" | "thumb" => matches!(live.as_str(), "thumb" | "handle"),
        "grid" | "datagrid" => matches!(live.as_str(), "datagrid" | "grid"),
        "cell" => matches!(live.as_str(), "dataitem" | "custom" | "cell"),
        "row" | "dataitem" => matches!(live.as_str(), "dataitem" | "row"),
        "dialog" => matches!(live.as_str(), "pane" | "window" | "dialog"),
        "group" | "pane" => matches!(
            live.as_str(),
            "group" | "pane" | "calendar" | "header" | "titlebar" | "semanticzoom"
        ),
        "column" | "headeritem" => matches!(live.as_str(), "headeritem" | "column"),
        "toolbar" | "appbar" => matches!(live.as_str(), "toolbar" | "appbar"),
        "unknown" => matches!(live.as_str(), "custom" | "unknown"),
        _ => false,
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{MAX_RUNTIME_ID_LEN, encode_uia_runtime_tag};
    use crate::tree::automation::{UiaFailure, failure_of, uia_error, with_thread_uia};
    use crate::tree::element::UIAElement;
    use crate::tree::name_evidence::read_label;
    use crate::tree::properties::property_ids::{TreeProperty, uia_property};
    use crate::tree::properties::read_set::ReadSet;
    use crate::tree::properties::{read_cached, read_live, read_one, rect_has_area};
    use crate::tree::walk::cache::policy_for_root;
    use crate::tree::walk::walker::{
        DEFAULT_MAX_RAW_DEPTH, NodeKey, TreeSource, walk_identity_vocabulary, walk_vocabulary,
    };
    use agent_desktop_core::{AdapterError, Deadline, LocatorField, Rect};
    use uiautomation::UIAutomation;
    use uiautomation::core::{UICacheRequest, UITreeWalker};
    use uiautomation::types::ControlType;
    use uiautomation::variants::Value;

    /// The climb toward the root could not be completed with a confident
    /// answer: either the operation budget ran out between two cross-process
    /// walker calls, or a parent read failed with a fault other than
    /// exhaustion.
    #[derive(Debug)]
    pub struct BudgetExpired;

    /// Whether two proxies address the same element.
    pub fn same_element(client: &UIAutomation, left: &UIAElement, right: &UIAElement) -> bool {
        client.compare_elements(&left.0, &right.0).unwrap_or(false)
    }

    /// Reads `RuntimeId` from the element's cache when `cached` is true,
    /// falling back to `get_runtime_id()` when `cached` is false or uncached.
    pub(crate) fn runtime_id_of(node: &UIAElement, cached: bool) -> Option<Vec<i32>> {
        if cached {
            if let Ok(variant) = node
                .0
                .get_cached_property_value(uia_property(TreeProperty::RuntimeId))
            {
                return match variant.get_value() {
                    Ok(Value::ArrayI4(rid))
                        if !rid.is_empty() && rid.len() <= MAX_RUNTIME_ID_LEN =>
                    {
                        Some(rid)
                    }
                    Ok(Value::ArrayI4(_)) => None,
                    Ok(Value::SAFEARRAY(sa)) => {
                        let converted: Result<Vec<i32>, _> = sa.try_into();
                        converted
                            .ok()
                            .filter(|rid| !rid.is_empty() && rid.len() <= MAX_RUNTIME_ID_LEN)
                    }
                    Ok(Value::EMPTY | Value::NULL | Value::VOID) => None,
                    _ => node
                        .0
                        .get_runtime_id()
                        .ok()
                        .filter(|rid| !rid.is_empty() && rid.len() <= MAX_RUNTIME_ID_LEN),
                };
            }
        }
        node.0
            .get_runtime_id()
            .ok()
            .filter(|rid| !rid.is_empty() && rid.len() <= MAX_RUNTIME_ID_LEN)
    }

    pub(crate) fn control_type_name_from_properties(
        properties: &crate::tree::properties::ElementProperties,
    ) -> Option<String> {
        properties
            .get(TreeProperty::ControlType)
            .number()
            .map(|id| match ControlType::try_from(id) {
                Ok(ct) => format!("{ct:?}"),
                Err(_) => format!("ControlType({id})"),
            })
    }

    /// The identity every cycle guard keys on: the runtime id when the provider
    /// publishes one, and otherwise the marker that sends the guard to
    /// [`same_element`].
    pub fn identity(node: &UIAElement) -> NodeKey {
        match runtime_id_of(node, false) {
            Some(runtime_id) => NodeKey::Runtime(runtime_id),
            None => NodeKey::Unavailable,
        }
    }

    /// One step toward the root.
    pub fn parent_step(walker: &UITreeWalker, node: &UIAElement) -> Result<Option<UIAElement>, ()> {
        match walker.get_parent(&node.0) {
            Ok(parent) => Ok(Some(UIAElement::from(parent))),
            Err(error) => {
                if failure_of(&error).is_exhaustion() {
                    Ok(None)
                } else {
                    Err(())
                }
            }
        }
    }

    /// The nearest ancestor that advertises a scrollable viewport.
    pub fn nearest_scroll_viewport(
        target: &UIAElement,
        walker: &UITreeWalker,
        deadline: Deadline,
    ) -> Result<Option<UIAElement>, BudgetExpired> {
        let mut current = target.clone();
        for _ in 0..DEFAULT_MAX_RAW_DEPTH as usize {
            if deadline.is_expired() {
                return Err(BudgetExpired);
            }
            let parent = match parent_step(walker, &current) {
                Ok(Some(parent)) => parent,
                Ok(None) => return Ok(None),
                Err(()) => return Err(BudgetExpired),
            };
            if read_one(&parent, TreeProperty::ScrollAvailable).flag() == Some(true) {
                return Ok(Some(parent));
            }
            current = parent;
        }
        Ok(None)
    }

    /// A resolved viewport's rectangle right now.
    pub fn viewport_bounds(viewport: &UIAElement) -> Result<Option<Rect>, AdapterError> {
        use windows::Win32::Foundation::HWND;
        use windows_sys::Win32::Foundation::{POINT, RECT};
        use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

        let handle: HWND = viewport
            .0
            .get_native_window_handle()
            .map_err(|error| uia_error(&error, "read viewport window"))?
            .into();
        if !handle.0.is_null() {
            let mut rect = RECT::default();
            let mut origin = POINT::default();
            if unsafe { GetClientRect(handle.0, &mut rect) } == 0
                || unsafe { ClientToScreen(handle.0, &mut origin) } == 0
            {
                return Err(AdapterError::new(
                    agent_desktop_core::ErrorCode::ActionFailed,
                    "Could not read the native scroll viewport",
                ));
            }
            return Ok(Some(Rect {
                x: f64::from(origin.x),
                y: f64::from(origin.y),
                width: f64::from(rect.right - rect.left),
                height: f64::from(rect.bottom - rect.top),
            }));
        }
        match read_one(viewport, TreeProperty::BoundingRectangle).bounds() {
            LocatorField::Known(bounds) if rect_has_area(&bounds) => Ok(Some(bounds)),
            LocatorField::Absent => Ok(None),
            _ => Err(AdapterError::new(
                agent_desktop_core::ErrorCode::ActionFailed,
                "Could not read the scroll viewport bounds",
            )),
        }
    }

    /// The nearest scroll viewport's rectangle, for a caller that climbs once
    /// and reads once.
    pub fn nearest_scroll_viewport_bounds(
        target: &UIAElement,
        walker: &UITreeWalker,
        deadline: Deadline,
    ) -> Result<Option<Rect>, BudgetExpired> {
        nearest_scroll_viewport(target, walker, deadline)?
            .as_ref()
            .map(viewport_bounds)
            .transpose()
            .map(Option::flatten)
            .map_err(|_| BudgetExpired)
    }

    /// The production enumeration surface: the raw view walker, plus the cache
    /// request the provider class earned.
    pub struct UiaTreeSource {
        client: UIAutomation,
        walker: UITreeWalker,
        cache: Option<UICacheRequest>,
        read_set: ReadSet,
        chromium_provenance: bool,
    }

    impl UiaTreeSource {
        pub fn for_root(root: &UIAElement) -> Result<Self, AdapterError> {
            Self::for_root_reading(root, false)
        }

        /// A source for a walk that resolves a saved ref (`identity_only`) or
        /// publishes a snapshot. `ReadSet::for_walk` alone chooses the set.
        pub fn for_root_reading(
            root: &UIAElement,
            identity_only: bool,
        ) -> Result<Self, AdapterError> {
            let chromium_provenance = crate::tree::chromium::is_chromium_root(root);
            let read_set = ReadSet::for_walk(identity_only, chromium_provenance);
            let batches = policy_for_root(root).batches();
            with_thread_uia(|ctx| {
                let cache = if batches {
                    Some(match read_set {
                        ReadSet::Full => ctx.full_walk_cache.clone(),
                        ReadSet::Identity => ctx.identity_walk_cache.clone(),
                    })
                } else {
                    None
                };
                Ok(Self {
                    client: ctx.client.clone(),
                    walker: ctx.raw_walker.clone(),
                    cache,
                    read_set,
                    chromium_provenance,
                })
            })
        }

        /// Prefetches the walk property set onto the caller's root.
        pub fn prepare_root(&self, root: &UIAElement) -> Result<UIAElement, AdapterError> {
            match &self.cache {
                Some(request) => root
                    .0
                    .build_updated_cache(request)
                    .map(UIAElement::from)
                    .map_err(|error| {
                        uia_error(&error, "prefetch the properties of a root element")
                    }),
                None => Ok(root.clone()),
            }
        }
    }

    impl TreeSource for UiaTreeSource {
        type Node = UIAElement;

        fn first_child(&self, node: &UIAElement) -> Result<UIAElement, UiaFailure> {
            match &self.cache {
                Some(request) => self.walker.get_first_child_build_cache(&node.0, request),
                None => self.walker.get_first_child(&node.0),
            }
            .map(UIAElement::from)
            .map_err(|error| failure_of(&error))
        }

        fn next_sibling(&self, node: &UIAElement) -> Result<UIAElement, UiaFailure> {
            match &self.cache {
                Some(request) => self.walker.get_next_sibling_build_cache(&node.0, request),
                None => self.walker.get_next_sibling(&node.0),
            }
            .map(UIAElement::from)
            .map_err(|error| failure_of(&error))
        }

        fn identity(&self, node: &UIAElement) -> NodeKey {
            match runtime_id_of(node, self.cache.is_some()) {
                Some(runtime_id) => NodeKey::Runtime(runtime_id),
                None => NodeKey::Unavailable,
            }
        }

        fn same_element(&self, left: &UIAElement, right: &UIAElement) -> bool {
            same_element(&self.client, left, right)
        }

        fn evidence(
            &self,
            node: &UIAElement,
        ) -> (
            crate::tree::properties::ElementProperties,
            agent_desktop_core::LocatorEvidence,
            u64,
        ) {
            let cached = self.cache.is_some();
            let (properties, errors) = if cached {
                read_cached(node, self.read_set.properties())
            } else {
                read_live(node)
            };
            let failed = u64::try_from(errors.len()).unwrap_or(u64::MAX);
            let label = read_label(node, cached);
            let vocabulary = if self.read_set.reads_geometry_states_and_actions() {
                walk_vocabulary(&properties, &label)
            } else {
                walk_identity_vocabulary(&properties, &label)
            };
            let mut locator_evidence = properties.locator_evidence(vocabulary);
            if let Some(rid) = runtime_id_of(node, cached)
                .filter(|r| !r.is_empty() && r.len() <= MAX_RUNTIME_ID_LEN)
            {
                let ct_name = control_type_name_from_properties(&properties);
                let tag = encode_uia_runtime_tag(&rid, ct_name.as_deref());
                locator_evidence.identifiers =
                    locator_evidence.identifiers.with_retained_object(tag);
            }
            (properties, locator_evidence, failed)
        }

        fn is_web_wrapper(
            &self,
            _node: &UIAElement,
            properties: &crate::tree::properties::ElementProperties,
        ) -> bool {
            self.chromium_provenance && crate::tree::walk::wrapper::is_web_wrapper(properties)
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use crate::tree::automation::{ERR_NONE, UiaFailure};
    use crate::tree::element::UIAElement;
    use crate::tree::properties::ElementProperties;
    use crate::tree::properties::element_properties::ResolvedVocabulary;
    use crate::tree::walk::walker::{NodeKey, TreeSource};
    use agent_desktop_core::AdapterError;

    /// Canned arm so the walk's entry point, and every module that calls it,
    /// compile and run on a non-Windows lane. It enumerates nothing, which is
    /// the exhaustion answer, so a walk here yields a single complete node.
    pub struct UiaTreeSource;

    impl UiaTreeSource {
        pub fn for_root(_root: &UIAElement) -> Result<Self, AdapterError> {
            Ok(Self)
        }

        pub fn for_root_reading(
            _root: &UIAElement,
            _identity_only: bool,
        ) -> Result<Self, AdapterError> {
            Ok(Self)
        }

        pub fn prepare_root(&self, root: &UIAElement) -> Result<UIAElement, AdapterError> {
            Ok(root.clone())
        }
    }

    impl TreeSource for UiaTreeSource {
        type Node = UIAElement;

        fn first_child(&self, _node: &UIAElement) -> Result<UIAElement, UiaFailure> {
            Err(UiaFailure::Sentinel(ERR_NONE))
        }

        fn next_sibling(&self, _node: &UIAElement) -> Result<UIAElement, UiaFailure> {
            Err(UiaFailure::Sentinel(ERR_NONE))
        }

        fn identity(&self, _node: &UIAElement) -> NodeKey {
            NodeKey::Unavailable
        }

        fn same_element(&self, _left: &UIAElement, _right: &UIAElement) -> bool {
            false
        }

        fn evidence(
            &self,
            _node: &UIAElement,
        ) -> (
            crate::tree::properties::ElementProperties,
            agent_desktop_core::LocatorEvidence,
            u64,
        ) {
            (
                ElementProperties::default(),
                ElementProperties::default().locator_evidence(ResolvedVocabulary::unknown()),
                0,
            )
        }

        fn is_web_wrapper(
            &self,
            _node: &UIAElement,
            _properties: &crate::tree::properties::ElementProperties,
        ) -> bool {
            false
        }
    }
}

pub use imp::UiaTreeSource;

#[cfg(target_os = "windows")]
pub(crate) use imp::{
    BudgetExpired, identity, nearest_scroll_viewport, nearest_scroll_viewport_bounds, parent_step,
    runtime_id_of, same_element, viewport_bounds,
};

/// Walks a live UI Automation subtree from an arbitrary root element.
///
/// The cache policy is chosen once, from the root's provider class, and the
/// root is prefetched to match it, so the whole walk reads through one
/// consistent mechanism.
pub fn walk_uia_subtree(
    root: &UIAElement,
    root_source: &ObservationRoot<'_>,
    surface: SnapshotSurface,
    budget: WalkBudget,
    identity_only: bool,
) -> Result<WalkOutcome, AdapterError> {
    let source = UiaTreeSource::for_root_reading(root, identity_only)?;
    let prepared = source.prepare_root(root)?;
    walk_from_root(&source, &prepared, root_source, surface, budget)
}

#[cfg(test)]
#[path = "walker_source_tests.rs"]
mod tests;
