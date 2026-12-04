use agent_desktop_core::{AdapterError, Deadline, ErrorCode};

#[path = "automation_classify.rs"]
mod classify;

pub(crate) use classify::uia_failure_disposition;
pub use classify::{
    ERR_ALREADY_RUNNING, ERR_FORMAT, ERR_INACTIVE, ERR_INVALID_ARG, ERR_INVALID_OBJECT, ERR_NONE,
    ERR_NOTFOUND, ERR_NULL_PTR, ERR_TIMEOUT, ERR_TYPE, UiaFailure, root_resolution_error,
    uia_failure_error,
};

/// Longest this crate will wait to learn whether a window thread is pumping.
///
/// Bounded independently of the operation deadline: the probe exists to avoid
/// an unbounded block, so spending the whole remaining budget on it would
/// defeat its purpose.
const PUMP_PROBE_CAP_MS: u64 = 2_000;

/// How long a UI Automation call may wait to reach a target's provider.
///
/// This is a backstop against an unbounded hang, not a latency budget - the
/// operation `Deadline` bounds latency and is checked around every call. It is
/// UI Automation's own documented default, kept explicit so the value is a
/// decision rather than an inheritance.
///
/// The already-hung case does not wait this out. `root_from_hwnd` probes with
/// `SendMessageTimeoutW` first and fails in `PUMP_PROBE_CAP_MS`; this bound
/// only catches a target that stops dispatching after answering that probe.
pub const CONNECTION_TIMEOUT_MS: u32 = 2_000;

/// How long one UI Automation transaction may take end to end.
pub const TRANSACTION_TIMEOUT_MS: u32 = 20_000;

/// Reports a window whose thread is not dispatching messages.
///
/// Distinct from a window that does not exist: the handle is valid, the
/// provider is simply unreachable, and retrying later can succeed. Stamped
/// with the same `complete`/`retryable` detail pair `uia_failure_error`
/// carries off `ReadDisposition::Retryable::retry_details()`: every consumer
/// that keys retry on this crate's errors - `resolve.rs`'s resolution retry
/// loop and core's ref-action poll alike - reads that explicit stamp, not the
/// error code, so a busy-but-alive window must carry it or it settles as a
/// dead end instead of a transient the caller can wait out.
pub fn unresponsive_window_error() -> AdapterError {
    AdapterError::new(
        ErrorCode::AppUnresponsive,
        "The window's thread is not dispatching messages",
    )
    .with_suggestion("Wait for the application to become responsive, then retry")
    .with_platform_detail("WM_GETOBJECT would block: the window thread did not answer WM_NULL")
    .with_details(serde_json::json!({
        "kind": "window_not_pumping",
        "complete": false,
        "retryable": true,
    }))
}

/// Pinned separately from `automation_tests.rs` because this crate's other
/// tests belong to a concurrent change; this predicate is a pure function of
/// the error the module already builds, so it needs no platform surface to
/// check.
#[cfg(test)]
mod unresponsive_window_error_tests {
    use super::unresponsive_window_error;

    #[test]
    fn it_carries_the_explicit_retryable_stamp_every_consumer_keys_on() {
        let error = unresponsive_window_error();

        assert!(error.is_explicitly_retryable());
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{UiaFailure, root_resolution_error, uia_failure_error};
    use crate::tree::element::UIAElement;
    use crate::tree::properties::property_ids::{TreeProperty, uia_property};
    use crate::tree::properties::read_set::IDENTITY_SET;
    use crate::tree::walk::cache::build_walk_cache_request;
    use agent_desktop_core::{AdapterError, Deadline};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use uiautomation::core::{UICacheRequest, UITreeWalker};
    use uiautomation::types::{ElementMode, Handle, TreeScope, UIProperty};
    use uiautomation::{Error as UiaError, UIAutomation};
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation, IUIAutomation2};
    use windows_sys::Win32::System::Com::{APTTYPE, APTTYPEQUALIFIER, CoGetApartmentType};

    /// Properties prefetched in a single COM round-trip for `TargetResolver`
    /// and `HybridExecutor::execute_with_snapshot`.
    pub(crate) const ACT_PREFETCH_SET: &[TreeProperty] = &[
        TreeProperty::Name,
        TreeProperty::AutomationId,
        TreeProperty::ClassName,
        TreeProperty::ControlType,
        TreeProperty::RuntimeId,
        TreeProperty::BoundingRectangle,
        TreeProperty::IsPassword,
        TreeProperty::IsEnabled,
        TreeProperty::IsOffscreen,
        TreeProperty::HasKeyboardFocus,
        TreeProperty::Value,
        TreeProperty::LegacyValue,
        TreeProperty::LegacyDefaultAction,
        TreeProperty::ToggleState,
        TreeProperty::ExpandCollapseState,
        TreeProperty::SelectionItemIsSelected,
        TreeProperty::ValueIsReadOnly,
        TreeProperty::InvokeAvailable,
        TreeProperty::ValueAvailable,
        TreeProperty::ToggleAvailable,
        TreeProperty::SelectionItemAvailable,
        TreeProperty::ScrollAvailable,
        TreeProperty::ExpandCollapseAvailable,
        TreeProperty::LegacyAvailable,
    ];

    /// Reusable per-thread UI Automation COM context bound to the calling
    /// thread's COM apartment.
    ///
    /// Field declaration order is load-bearing for `Drop`: all
    /// `UICacheRequest`s and `raw_walker` release their COM interfaces *before*
    /// `client` (`IUIAutomation`) is released last. Once stored here, every
    /// `UICacheRequest` is treated as strictly immutable (`Clone` is `AddRef`).
    pub(crate) struct ThreadUiaContext {
        pub(crate) full_walk_cache: UICacheRequest,
        pub(crate) identity_walk_cache: UICacheRequest,
        pub(crate) act_prefetch_cache: UICacheRequest,
        pub(crate) bulk_subtree_full_cache: UICacheRequest,
        pub(crate) bulk_children_full_cache: UICacheRequest,
        pub(crate) raw_walker: UITreeWalker,
        pub(crate) raw_iui2: IUIAutomation2,
        pub(crate) client: UIAutomation,
        pub(crate) apartment_key: (i32, i32, i32),
    }

    thread_local! {
        static THREAD_UIA: RefCell<Option<ThreadUiaHolder>> = const { RefCell::new(None) };
    }

    /// This thread's cached UIA context, released when the thread ends, except
    /// on the main thread (where COM has already been torn down when TLS
    /// destructors run at process exit) or when COM was explicitly
    /// uninitialized beforehand.
    struct ThreadUiaHolder {
        ctx: std::mem::ManuallyDrop<ThreadUiaContext>,
        on_main_thread: bool,
    }

    impl Drop for ThreadUiaHolder {
        fn drop(&mut self) {
            if !self.on_main_thread && has_active_com_apartment() {
                unsafe { std::mem::ManuallyDrop::drop(&mut self.ctx) };
            }
        }
    }

    /// Fast atomic latch avoiding `FIRST_TOUCH` lock and `get_root_element()`
    /// warm-up RPC on every subsequent thread after UIA's client core is up.
    static FIRST_TOUCH_DONE: AtomicBool = AtomicBool::new(false);
    static FIRST_TOUCH: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn current_apartment_key() -> (i32, i32, i32) {
        let mut apt_type: APTTYPE = 0;
        let mut apt_qualifier: APTTYPEQUALIFIER = 0;
        let hr = unsafe { CoGetApartmentType(&mut apt_type, &mut apt_qualifier) };
        (hr, apt_type, apt_qualifier)
    }

    fn has_active_com_apartment() -> bool {
        current_apartment_key().0 >= 0
    }

    fn build_act_prefetch_cache(client: &UIAutomation) -> Result<UICacheRequest, AdapterError> {
        let request = client.create_cache_request().map_err(|error| {
            uia_failure_error(failure_of(&error), "create an action cache request")
        })?;
        request
            .set_element_mode(ElementMode::Full)
            .map_err(|error| {
                uia_failure_error(failure_of(&error), "set the action cache element mode")
            })?;
        request
            .set_tree_scope(TreeScope::Element)
            .map_err(|error| {
                uia_failure_error(failure_of(&error), "set the action cache tree scope")
            })?;
        for &property in ACT_PREFETCH_SET {
            request
                .add_property(uia_property(property))
                .map_err(|error| {
                    uia_failure_error(
                        failure_of(&error),
                        "add a property to the action cache request",
                    )
                })?;
        }
        for extra in [
            UIProperty::NativeWindowHandle,
            UIProperty::ScrollVerticalScrollPercent,
            UIProperty::ScrollHorizontalScrollPercent,
        ] {
            request.add_property(extra).map_err(|error| {
                uia_failure_error(
                    failure_of(&error),
                    "add a native property to the action cache request",
                )
            })?;
        }
        Ok(request)
    }

    fn build_bulk_walk_cache(
        client: &UIAutomation,
        scope: TreeScope,
        mode: ElementMode,
    ) -> Result<UICacheRequest, AdapterError> {
        let request = client.create_cache_request().map_err(|error| {
            uia_failure_error(failure_of(&error), "create a bulk walk cache request")
        })?;
        request
            .set_element_mode(mode)
            .map_err(|error| {
                uia_failure_error(failure_of(&error), "set the bulk walk cache element mode")
            })?;
        request.set_tree_scope(scope).map_err(|error| {
            uia_failure_error(failure_of(&error), "set the bulk walk cache tree scope")
        })?;
        let raw_filter = client.create_true_condition().map_err(|error| {
            uia_failure_error(
                failure_of(&error),
                "create true condition for raw bulk walk cache",
            )
        })?;
        request.set_tree_filter(raw_filter).map_err(|error| {
            uia_failure_error(
                failure_of(&error),
                "set raw view filter on bulk walk cache request",
            )
        })?;
        for &property in &TreeProperty::WALK_SET {
            request
                .add_property(uia_property(property))
                .map_err(|error| {
                    uia_failure_error(
                        failure_of(&error),
                        "add a walk property to the bulk walk cache request",
                    )
                })?;
        }
        request
            .add_property(uia_property(TreeProperty::RuntimeId))
            .map_err(|error| {
                uia_failure_error(
                    failure_of(&error),
                    "add RuntimeId to the bulk walk cache request",
                )
            })?;
        Ok(request)
    }

    fn build_thread_context(
        apartment_key: (i32, i32, i32),
    ) -> Result<ThreadUiaContext, AdapterError> {
        let (client, raw_iui2) = create_serialized_client()?;
        let raw_walker = client
            .get_raw_view_walker()
            .map_err(|error| uia_error(&error, "open the raw view tree walker"))?;
        let full_walk_cache = build_walk_cache_request(&client, &TreeProperty::WALK_SET)?;
        let identity_walk_cache = build_walk_cache_request(&client, &IDENTITY_SET)?;
        let act_prefetch_cache = build_act_prefetch_cache(&client)?;
        let bulk_subtree_full_cache =
            build_bulk_walk_cache(&client, TreeScope::Subtree, ElementMode::Full)?;
        let bulk_children_full_cache =
            build_bulk_walk_cache(&client, TreeScope::Children, ElementMode::Full)?;
        Ok(ThreadUiaContext {
            full_walk_cache,
            identity_walk_cache,
            act_prefetch_cache,
            bulk_subtree_full_cache,
            bulk_children_full_cache,
            raw_walker,
            raw_iui2,
            client,
            apartment_key,
        })
    }

    /// Executes `f` with this thread's cached [`ThreadUiaContext`], re-creating
    /// it only if not yet initialized or if the thread's COM apartment changed.
    ///
    /// Initialization mutates the TLS slot before releasing the mutable borrow
    /// and re-borrowing immutably for `f`, so nested calls to `with_thread_uia`
    /// or `automation_client` inside `f` never contend on `RefCell`.
    pub(crate) fn with_thread_uia<R>(
        f: impl FnOnce(&ThreadUiaContext) -> Result<R, AdapterError>,
    ) -> Result<R, AdapterError> {
        let key = current_apartment_key();
        THREAD_UIA.with(|cell| {
            let needs_init = cell
                .borrow()
                .as_ref()
                .is_none_or(|holder| holder.ctx.apartment_key != key);
            if needs_init {
                let ctx = build_thread_context(key)?;
                let holder = ThreadUiaHolder {
                    ctx: std::mem::ManuallyDrop::new(ctx),
                    on_main_thread: std::thread::current().name() == Some("main"),
                };
                *cell.borrow_mut() = Some(holder);
            }
            let borrow = cell.borrow();
            match borrow.as_ref() {
                Some(holder) => f(&holder.ctx),
                None => Err(AdapterError::internal(
                    "ThreadUiaContext missing immediately after initialization",
                )),
            }
        })
    }

    /// Splits a crate error onto the `result()` discriminator.
    pub fn failure_of(error: &UiaError) -> UiaFailure {
        match error.result() {
            Some(hresult) => UiaFailure::Hresult(hresult.0),
            None => UiaFailure::Sentinel(error.code()),
        }
    }

    pub fn uia_error(error: &UiaError, context: &str) -> AdapterError {
        uia_failure_error(failure_of(error), context)
    }

    /// Hands out this thread's UI Automation client.
    pub fn automation_client() -> Result<UIAutomation, AdapterError> {
        with_thread_uia(|ctx| Ok(ctx.client.clone()))
    }

    /// Connection/transaction bounds used strictly for the process-wide one-shot
    /// `FIRST_TOUCH` UIA lazy initialization (`get_root_element`), preventing
    /// parallel cold CLI launches from eating the full 2,000 ms connection timeout
    /// before standard per-client bounds are restored.
    const FIRST_TOUCH_CONNECTION_TIMEOUT_MS: u32 = 80;
    const FIRST_TOUCH_TRANSACTION_TIMEOUT_MS: u32 = 120;
    const FAST_HWND_CONNECTION_TIMEOUT_MS: u32 = 80;

    struct ConnectionTimeoutRestore<'a> {
        raw_iui2: &'a IUIAutomation2,
    }

    impl Drop for ConnectionTimeoutRestore<'_> {
        fn drop(&mut self) {
            unsafe {
                let _ = self.raw_iui2.SetConnectionTimeout(super::CONNECTION_TIMEOUT_MS);
            }
        }
    }

    impl ThreadUiaContext {
        /// Scopes UIA's `ConnectionTimeout` down to `80 ms` for calls against an
        /// HWND already confirmed pumping by `window_is_pumping`, preventing
        /// concurrent cold processes from hitting UIAutomationCore's 2,000 ms
        /// provider-handshake stall while restoring `CONNECTION_TIMEOUT_MS` on drop.
        pub(crate) fn with_fast_hwnd_connection<R>(
            &self,
            deadline: Deadline,
            f: impl FnOnce() -> R,
        ) -> R {
            let cap_ms = u32::try_from(
                deadline
                    .remaining_ms()
                    .clamp(20, u64::from(FAST_HWND_CONNECTION_TIMEOUT_MS)),
            )
            .unwrap_or(FAST_HWND_CONNECTION_TIMEOUT_MS);
            unsafe {
                let _ = self.raw_iui2.SetConnectionTimeout(cap_ms);
            }
            let _restore = ConnectionTimeoutRestore {
                raw_iui2: &self.raw_iui2,
            };
            f()
        }
    }

    /// Builds this thread's client without racing UI Automation's own lazy
    /// initialization against another thread's.
    fn create_serialized_client() -> Result<(UIAutomation, IUIAutomation2), AdapterError> {
        if FIRST_TOUCH_DONE.load(Ordering::Acquire) {
            return create_bounded_client_pair();
        }
        let guard = FIRST_TOUCH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if FIRST_TOUCH_DONE.load(Ordering::Acquire) {
            drop(guard);
            return create_bounded_client_pair();
        }
        let (client, raw_iui2) = create_bounded_client_pair()?;
        unsafe {
            raw_iui2
                .SetConnectionTimeout(FIRST_TOUCH_CONNECTION_TIMEOUT_MS)
                .map_err(|error| unbounded_client_error(error.code().0))?;
            raw_iui2
                .SetTransactionTimeout(FIRST_TOUCH_TRANSACTION_TIMEOUT_MS)
                .map_err(|error| unbounded_client_error(error.code().0))?;
        }
        let _ = client.get_root_element();
        unsafe {
            raw_iui2
                .SetConnectionTimeout(super::CONNECTION_TIMEOUT_MS)
                .map_err(|error| unbounded_client_error(error.code().0))?;
            raw_iui2
                .SetTransactionTimeout(super::TRANSACTION_TIMEOUT_MS)
                .map_err(|error| unbounded_client_error(error.code().0))?;
        }
        FIRST_TOUCH_DONE.store(true, Ordering::Release);
        drop(guard);
        Ok((client, raw_iui2))
    }

    /// Builds a client whose calls are bounded, and fails rather than hand
    /// back one whose calls are not.
    fn create_bounded_client_pair() -> Result<(UIAutomation, IUIAutomation2), AdapterError> {
        let client: IUIAutomation2 = unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_ALL) }
            .map_err(|error| unbounded_client_error(error.code().0))?;
        unsafe {
            client
                .SetConnectionTimeout(super::CONNECTION_TIMEOUT_MS)
                .map_err(|error| unbounded_client_error(error.code().0))?;
            client
                .SetTransactionTimeout(super::TRANSACTION_TIMEOUT_MS)
                .map_err(|error| unbounded_client_error(error.code().0))?;
            client
                .SetAutoSetFocus(false)
                .map_err(|error| unbounded_client_error(error.code().0))?;
        }
        let raw_iui2 = client.clone();
        let automation: IUIAutomation = client.into();
        Ok((UIAutomation::from(automation), raw_iui2))
    }

    fn unbounded_client_error(hresult: i32) -> AdapterError {
        uia_failure_error(
            UiaFailure::Hresult(hresult),
            "create a UI Automation client whose calls are bounded",
        )
        .with_suggestion(
            "This build does not provide CUIAutomation8; observation is refused rather than run against a client that cannot time out",
        )
    }

    /// Resolves a top-level window handle to its UI Automation root element.
    pub fn root_from_hwnd(hwnd: isize, deadline: Deadline) -> Result<UIAElement, AdapterError> {
        deadline.ensure_remaining()?;
        with_thread_uia(|ctx| {
            if !window_exists(hwnd) {
                return Err(root_resolution_error(UiaFailure::Sentinel(
                    super::ERR_NOTFOUND,
                )));
            }
            let probe_ms = deadline.remaining_ms().min(super::PUMP_PROBE_CAP_MS);
            if !window_is_pumping(hwnd, probe_ms) {
                return Err(super::unresponsive_window_error());
            }
            let element = ctx
                .with_fast_hwnd_connection(deadline, || ctx.client.element_from_handle(Handle::from(hwnd)))
                .map_err(|error| root_resolution_error(failure_of(&error)))?;
            deadline.ensure_remaining()?;
            Ok(UIAElement::from(element))
        })
    }

    /// Reports whether a handle still addresses a live window.
    pub fn window_exists(hwnd: isize) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
        hwnd != 0 && unsafe { IsWindow(hwnd as *mut std::ffi::c_void) } != 0
    }

    /// Asks whether a window's thread is dispatching messages, without
    /// blocking on it.
    pub fn window_is_pumping(hwnd: isize, timeout_ms: u64) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL,
        };
        let mut answer: usize = 0;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd as *mut std::ffi::c_void,
                WM_NULL,
                0,
                0,
                SMTO_ABORTIFHUNG,
                u32::try_from(timeout_ms.max(1)).unwrap_or(u32::MAX),
                &mut answer,
            )
        };
        sent != 0
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::{UiaFailure, root_resolution_error};
    use crate::tree::element::{CannedElement, UIAElement};
    use agent_desktop_core::{AdapterError, Deadline};

    /// Canned arm so the classifier tests, and every module that calls the
    /// resolver, compile and run on a non-Windows lane.
    pub fn root_from_hwnd(hwnd: isize, deadline: Deadline) -> Result<UIAElement, AdapterError> {
        deadline.ensure_remaining()?;
        if hwnd == 0 {
            return Err(root_resolution_error(UiaFailure::Sentinel(
                super::ERR_NOTFOUND,
            )));
        }
        Ok(UIAElement::from(CannedElement))
    }

    /// No windows exist on the non-Windows lane, so no handle is a live window -
    /// the liveness re-verification consistently reports the window gone.
    pub fn window_exists(hwnd: isize) -> bool {
        hwnd != 0 && false
    }
}

pub use imp::root_from_hwnd;

#[cfg(target_os = "windows")]
pub(crate) use imp::{ThreadUiaContext, with_thread_uia};
#[cfg(target_os = "windows")]
pub use imp::{automation_client, failure_of, uia_error, window_exists, window_is_pumping};

#[cfg(not(target_os = "windows"))]
pub use imp::window_exists;

/// Rejects a window handle that cannot address a window before it reaches the
/// COM layer, so a null handle is an argument error rather than a COM failure.
pub fn validate_window_handle(hwnd: isize, deadline: Deadline) -> Result<(), AdapterError> {
    deadline.ensure_remaining()?;
    if hwnd == 0 {
        return Err(
            AdapterError::new(ErrorCode::InvalidArgs, "Window handle is empty")
                .with_suggestion("Pass a window handle obtained from a window listing"),
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "automation_tests.rs"]
mod tests;
