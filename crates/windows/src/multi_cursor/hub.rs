//! Windows Named Pipe Multi-Cursor Hub server and client.
//!
//! Accepts N concurrent agent connections over `\\.\pipe\computer-use-hub`
//! (or session-scoped `\\.\pipe\computer-use-hub-<session>`), coordinates
//! [`AgentRegistry`] and [`LockManager`], runs a background TTL reaper to
//! prevent ghost cursors or orphaned leases, and drives the single-window
//! [`MultiCursorOverlayHandle`].

use crate::multi_cursor::overlay::MultiCursorOverlayHandle;
use agent_desktop_core::multi_agent::{
    AgentCursorState, AgentInfo, AgentRegistry, DEFAULT_AGENT_TTL, HubRequest, HubResponse,
    LeaseConfig, LeaseError, LockManager, MAX_FRAME_BYTES, decode_frame, encode_frame,
    hub_pipe_name,
};
use agent_desktop_core::{AdapterError, ErrorCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Configuration for [`MultiCursorHub`].
#[derive(Debug, Clone)]
pub struct MultiCursorHubConfig {
    /// Full Windows Named Pipe path (e.g. `\\.\pipe\computer-use-hub`).
    pub pipe_name: String,
    /// Agent inactivity TTL before automatic cursor & lease eviction.
    pub agent_ttl: Duration,
    /// Lease TTLs and wait timeouts for [`LockManager`].
    pub lease_config: LeaseConfig,
    /// Whether to spawn the live Win32 click-through overlay window.
    pub enable_overlay: bool,
}

impl Default for MultiCursorHubConfig {
    fn default() -> Self {
        Self {
            pipe_name: hub_pipe_name(None),
            agent_ttl: DEFAULT_AGENT_TTL,
            lease_config: LeaseConfig::default(),
            enable_overlay: true,
        }
    }
}

impl MultiCursorHubConfig {
    /// Creates a config bound to a session-scoped pipe name.
    pub fn for_session(session: Option<&str>) -> Self {
        Self {
            pipe_name: hub_pipe_name(session),
            ..Self::default()
        }
    }
}

/// Shared state owned by the hub and accessed concurrently by client worker threads.
struct HubState {
    registry: Mutex<AgentRegistry>,
    locks: LockManager,
    overlay: Mutex<Option<MultiCursorOverlayHandle>>,
    stop: AtomicBool,
}

impl HubState {
    fn sync_overlay(&self) {
        let agents = {
            let guard = self
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.list_active()
        };
        let guard = self
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(overlay) = guard.as_ref() {
            overlay.update_agents(agents);
        }
    }

    fn handle_request(&self, req: HubRequest) -> HubResponse {
        match req {
            HubRequest::Register {
                agent_id,
                agent_name,
                cursor_color,
            } => {
                let res = {
                    let mut reg = self
                        .registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    reg.register(agent_id, agent_name, cursor_color.as_deref())
                };
                match res {
                    Ok(agent) => {
                        self.sync_overlay();
                        HubResponse::Registered { agent }
                    }
                    Err(e) => HubResponse::Error {
                        code: "registry_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::Unregister { agent_id } => {
                {
                    let mut reg = self
                        .registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    reg.unregister(&agent_id);
                }
                let _ = self.locks.release_all_for_agent(&agent_id);
                self.sync_overlay();
                HubResponse::Ok
            }
            HubRequest::Heartbeat { agent_id } => {
                let res = {
                    let mut reg = self
                        .registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    reg.heartbeat(&agent_id)
                };
                match res {
                    Ok(()) => HubResponse::Ok,
                    Err(e) => HubResponse::Error {
                        code: "registry_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::UpdateCursor {
                agent_id,
                x,
                y,
                state,
                target_hwnd,
            } => {
                let res = {
                    let mut reg = self
                        .registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    reg.update_cursor(&agent_id, x, y, state, target_hwnd)
                };
                match res {
                    Ok(agent) => {
                        self.sync_overlay();
                        HubResponse::CursorUpdated { agent }
                    }
                    Err(e) => HubResponse::Error {
                        code: "registry_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::AcquireWindowLease {
                agent_id,
                hwnd,
                ttl_ms,
                timeout_ms,
            } => {
                let ttl = ttl_ms.map(Duration::from_millis);
                let timeout = timeout_ms.map(Duration::from_millis);
                match self
                    .locks
                    .acquire_window_lease(hwnd, &agent_id, ttl, timeout)
                {
                    Ok(token) => {
                        let _ = self
                            .registry
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .heartbeat(&agent_id);
                        HubResponse::LeaseAcquired {
                            lease_id: token.lease_id,
                            hwnd: token.hwnd,
                            agent_id: token.agent_id,
                            ttl_ms: token.ttl_ms,
                        }
                    }
                    Err(LeaseError::WindowBusy {
                        hwnd,
                        holder_agent_id,
                        remaining_ms,
                    }) => HubResponse::WindowBusy {
                        hwnd,
                        holder_agent_id,
                        remaining_ms,
                    },
                    Err(e) => HubResponse::Error {
                        code: "lease_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::ReleaseWindowLease { agent_id, hwnd } => {
                match self.locks.release_window_lease(hwnd, &agent_id) {
                    Ok(()) => HubResponse::Ok,
                    Err(e) => HubResponse::Error {
                        code: "lease_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::AcquirePhysicalInput {
                agent_id,
                ttl_ms,
                timeout_ms,
            } => {
                let ttl = ttl_ms.map(Duration::from_millis);
                let timeout = timeout_ms.map(Duration::from_millis);
                match self.locks.acquire_physical_input(&agent_id, ttl, timeout) {
                    Ok(lease_id) => HubResponse::PhysicalInputAcquired {
                        lease_id,
                        agent_id,
                        ttl_ms: ttl_ms.unwrap_or(500),
                    },
                    Err(LeaseError::PhysicalInputBusy {
                        holder_agent_id,
                        remaining_ms,
                    }) => HubResponse::PhysicalInputBusy {
                        holder_agent_id,
                        remaining_ms,
                    },
                    Err(e) => HubResponse::Error {
                        code: "lease_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::ReleasePhysicalInput { agent_id } => {
                match self.locks.release_physical_input(&agent_id) {
                    Ok(()) => HubResponse::Ok,
                    Err(e) => HubResponse::Error {
                        code: "lease_error".to_owned(),
                        message: e.to_string(),
                    },
                }
            }
            HubRequest::ListAgents => {
                let agents = {
                    let guard = self
                        .registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.list_active()
                };
                HubResponse::Agents { agents }
            }
            HubRequest::Ping => {
                let active_agents = {
                    let guard = self
                        .registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.len()
                };
                HubResponse::Pong { active_agents }
            }
            HubRequest::Shutdown => {
                self.stop.store(true, Ordering::Release);
                HubResponse::Ok
            }
        }
    }
}

/// Running Windows Named Pipe Multi-Cursor Hub.
pub struct MultiCursorHub {
    pipe_name: String,
    state: Arc<HubState>,
    accept_thread: Option<JoinHandle<()>>,
    reaper_thread: Option<JoinHandle<()>>,
}

impl MultiCursorHub {
    /// Starts the Named Pipe Hub server, TTL reaper, and optional Win32 overlay.
    pub fn start(config: MultiCursorHubConfig) -> Result<Self, AdapterError> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = config;
            return Err(AdapterError::not_supported("multi_cursor_hub"));
        }

        #[cfg(target_os = "windows")]
        {
            let overlay = if config.enable_overlay {
                Some(MultiCursorOverlayHandle::start()?)
            } else {
                None
            };

            let state = Arc::new(HubState {
                registry: Mutex::new(AgentRegistry::new(config.agent_ttl)),
                locks: LockManager::new(config.lease_config),
                overlay: Mutex::new(overlay),
                stop: AtomicBool::new(false),
            });

            // Create the initial pipe instance synchronously so callers can
            // connect immediately once `start()` returns.
            let initial_pipe = win32_pipe::create_server_instance(&config.pipe_name)?;
            let pipe_name_accept = config.pipe_name.clone();
            let state_accept = Arc::clone(&state);

            let accept_thread = thread::Builder::new()
                .name("multi-cursor-hub-accept".to_owned())
                .spawn(move || {
                    win32_pipe::accept_loop(pipe_name_accept, initial_pipe, state_accept);
                })
                .map_err(|e| {
                    AdapterError::internal(format!("failed to spawn hub accept thread: {e}"))
                })?;

            let state_reaper = Arc::clone(&state);
            let reaper_interval = (config.agent_ttl / 4)
                .clamp(Duration::from_millis(25), Duration::from_millis(250));

            let reaper_thread = thread::Builder::new()
                .name("multi-cursor-hub-reaper".to_owned())
                .spawn(move || {
                    while !state_reaper.stop.load(Ordering::Acquire) {
                        thread::sleep(reaper_interval);
                        let evicted = {
                            let mut reg = state_reaper
                                .registry
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            reg.cleanup_expired()
                        };
                        if !evicted.is_empty() {
                            for agent_id in &evicted {
                                let _ = state_reaper.locks.release_all_for_agent(agent_id);
                            }
                            state_reaper.sync_overlay();
                        }
                        let _ = state_reaper.locks.sweep_expired();
                    }
                })
                .map_err(|e| {
                    AdapterError::internal(format!("failed to spawn hub reaper thread: {e}"))
                })?;

            Ok(Self {
                pipe_name: config.pipe_name,
                state,
                accept_thread: Some(accept_thread),
                reaper_thread: Some(reaper_thread),
            })
        }
    }

    /// Returns the Windows Named Pipe path served by this hub.
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Returns a snapshot of currently active agents.
    pub fn active_agents(&self) -> Vec<AgentInfo> {
        let guard = self
            .state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.list_active()
    }

    /// Returns the current holder of `hwnd`, if any.
    pub fn current_window_holder(&self, hwnd: u64) -> Option<String> {
        self.state.locks.current_window_holder(hwnd)
    }

    /// Returns the current holder of the physical input mutex, if any.
    pub fn current_physical_holder(&self) -> Option<String> {
        self.state.locks.current_physical_holder()
    }

    /// Updates an agent's cursor position and state directly in RAM (`HubState`)
    /// without Named Pipe IPC serialization, auto-registering `(fallback_name,
    /// fallback_color)` only when `agent_id` is not currently active.
    #[allow(clippy::too_many_arguments)]
    pub fn update_cursor_in_process(
        &self,
        agent_id: &str,
        fallback_name: &str,
        fallback_color: Option<&str>,
        x: f64,
        y: f64,
        state: AgentCursorState,
        target_hwnd: Option<u64>,
    ) -> Result<AgentInfo, AdapterError> {
        use agent_desktop_core::multi_agent::RegistryError;

        let updated = {
            let mut reg = self
                .state
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match reg.update_cursor(agent_id, x, y, state, target_hwnd) {
                Ok(agent) => Ok(agent),
                Err(RegistryError::AgentNotFound(_)) => reg
                    .register(agent_id, fallback_name, fallback_color)
                    .and_then(|_| reg.update_cursor(agent_id, x, y, state, target_hwnd)),
                Err(other) => Err(other),
            }
        };

        match updated {
            Ok(agent) => {
                self.state.sync_overlay();
                Ok(agent)
            }
            Err(err) => Err(AdapterError::new(ErrorCode::InvalidArgs, err.to_string())),
        }
    }

    /// Cleanly stops the hub, unblocks the accept loop, and destroys the overlay.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for MultiCursorHub {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        #[cfg(target_os = "windows")]
        {
            // Wake ConnectNamedPipe with a brief dummy connect.
            win32_pipe::wake_accept_loop(&self.pipe_name);
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reaper_thread.take() {
            let _ = handle.join();
        }
        let mut overlay_guard = self
            .state
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = overlay_guard.take();
    }
}

/// Persistent client connected to a [`MultiCursorHub`] over Windows Named Pipe.
pub struct MultiCursorClient {
    #[cfg(target_os = "windows")]
    handle: win32_pipe::OwnedPipeHandle,
}

impl MultiCursorClient {
    /// Connects to the hub Named Pipe, waiting up to `timeout` if the pipe is busy.
    pub fn connect(pipe_name: &str, timeout: Duration) -> Result<Self, AdapterError> {
        #[cfg(target_os = "windows")]
        {
            let handle = win32_pipe::connect_client(pipe_name, timeout)?;
            Ok(Self { handle })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (pipe_name, timeout);
            Err(AdapterError::not_supported("multi_cursor_client"))
        }
    }

    /// Connects to the hub Named Pipe without sleeping when the hub is offline:
    /// returns `Ok(None)` immediately (`< 0.2 ms`, zero sleep) if `CreateFileW`
    /// reports `ERROR_FILE_NOT_FOUND`, or waits up to `busy_timeout` via
    /// `WaitNamedPipeW` if `ERROR_PIPE_BUSY`.
    pub fn try_connect_fast(
        pipe_name: &str,
        busy_timeout: Duration,
    ) -> Result<Option<Self>, AdapterError> {
        #[cfg(target_os = "windows")]
        {
            let maybe_handle = win32_pipe::try_connect_client_fast(pipe_name, busy_timeout)?;
            Ok(maybe_handle.map(|handle| Self { handle }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (pipe_name, busy_timeout);
            Err(AdapterError::not_supported("multi_cursor_client"))
        }
    }

    /// Sends one framed [`HubRequest`] and reads back the [`HubResponse`].
    pub fn request(&mut self, req: &HubRequest) -> Result<HubResponse, AdapterError> {
        let wire = encode_frame(req)
            .map_err(|e| AdapterError::new(ErrorCode::InvalidArgs, e.to_string()))?;
        #[cfg(target_os = "windows")]
        {
            win32_pipe::write_all(self.handle.raw(), &wire)?;
            let resp_bytes = win32_pipe::read_frame(self.handle.raw())?;
            decode_frame(&resp_bytes)
                .map_err(|e| AdapterError::internal(format!("hub response decode failed: {e}")))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = wire;
            Err(AdapterError::not_supported("multi_cursor_client"))
        }
    }

    pub fn ping(&mut self) -> Result<usize, AdapterError> {
        match self.request(&HubRequest::Ping)? {
            HubResponse::Pong { active_agents } => Ok(active_agents),
            other => Err(AdapterError::internal(format!(
                "unexpected ping response: {other:?}"
            ))),
        }
    }

    pub fn register(
        &mut self,
        agent_id: impl Into<String>,
        agent_name: impl Into<String>,
        cursor_color: Option<String>,
    ) -> Result<AgentInfo, AdapterError> {
        match self.request(&HubRequest::Register {
            agent_id: agent_id.into(),
            agent_name: agent_name.into(),
            cursor_color,
        })? {
            HubResponse::Registered { agent } => Ok(agent),
            HubResponse::Error { message, .. } => {
                Err(AdapterError::new(ErrorCode::InvalidArgs, message))
            }
            other => Err(AdapterError::internal(format!(
                "unexpected register response: {other:?}"
            ))),
        }
    }

    pub fn unregister(&mut self, agent_id: impl Into<String>) -> Result<(), AdapterError> {
        match self.request(&HubRequest::Unregister {
            agent_id: agent_id.into(),
        })? {
            HubResponse::Ok => Ok(()),
            HubResponse::Error { message, .. } => Err(AdapterError::internal(message)),
            other => Err(AdapterError::internal(format!(
                "unexpected unregister response: {other:?}"
            ))),
        }
    }

    pub fn heartbeat(&mut self, agent_id: impl Into<String>) -> Result<(), AdapterError> {
        match self.request(&HubRequest::Heartbeat {
            agent_id: agent_id.into(),
        })? {
            HubResponse::Ok => Ok(()),
            HubResponse::Error { message, .. } => Err(AdapterError::internal(message)),
            other => Err(AdapterError::internal(format!(
                "unexpected heartbeat response: {other:?}"
            ))),
        }
    }

    pub fn update_cursor(
        &mut self,
        agent_id: impl Into<String>,
        x: f64,
        y: f64,
        state: AgentCursorState,
        target_hwnd: Option<u64>,
    ) -> Result<AgentInfo, AdapterError> {
        match self.request(&HubRequest::UpdateCursor {
            agent_id: agent_id.into(),
            x,
            y,
            state,
            target_hwnd,
        })? {
            HubResponse::CursorUpdated { agent } => Ok(agent),
            HubResponse::Error { message, .. } => Err(AdapterError::internal(message)),
            other => Err(AdapterError::internal(format!(
                "unexpected update_cursor response: {other:?}"
            ))),
        }
    }

    pub fn acquire_window_lease(
        &mut self,
        agent_id: impl Into<String>,
        hwnd: u64,
        ttl_ms: Option<u64>,
        timeout_ms: Option<u64>,
    ) -> Result<HubResponse, AdapterError> {
        self.request(&HubRequest::AcquireWindowLease {
            agent_id: agent_id.into(),
            hwnd,
            ttl_ms,
            timeout_ms,
        })
    }

    pub fn release_window_lease(
        &mut self,
        agent_id: impl Into<String>,
        hwnd: u64,
    ) -> Result<(), AdapterError> {
        match self.request(&HubRequest::ReleaseWindowLease {
            agent_id: agent_id.into(),
            hwnd,
        })? {
            HubResponse::Ok => Ok(()),
            HubResponse::Error { message, .. } => Err(AdapterError::internal(message)),
            other => Err(AdapterError::internal(format!(
                "unexpected release_window_lease response: {other:?}"
            ))),
        }
    }

    pub fn acquire_physical_input(
        &mut self,
        agent_id: impl Into<String>,
        ttl_ms: Option<u64>,
        timeout_ms: Option<u64>,
    ) -> Result<HubResponse, AdapterError> {
        self.request(&HubRequest::AcquirePhysicalInput {
            agent_id: agent_id.into(),
            ttl_ms,
            timeout_ms,
        })
    }

    pub fn release_physical_input(
        &mut self,
        agent_id: impl Into<String>,
    ) -> Result<(), AdapterError> {
        match self.request(&HubRequest::ReleasePhysicalInput {
            agent_id: agent_id.into(),
        })? {
            HubResponse::Ok => Ok(()),
            HubResponse::Error { message, .. } => Err(AdapterError::internal(message)),
            other => Err(AdapterError::internal(format!(
                "unexpected release_physical_input response: {other:?}"
            ))),
        }
    }

    pub fn list_agents(&mut self) -> Result<Vec<AgentInfo>, AdapterError> {
        match self.request(&HubRequest::ListAgents)? {
            HubResponse::Agents { agents } => Ok(agents),
            other => Err(AdapterError::internal(format!(
                "unexpected list_agents response: {other:?}"
            ))),
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_pipe {
    use super::{HubRequest, HubResponse, HubState, MAX_FRAME_BYTES, decode_frame, encode_frame};
    use agent_desktop_core::{AdapterError, ErrorCode};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        WaitNamedPipeW,
    };

    const PIPE_BUF_SIZE: u32 = 64 * 1024;

    pub(super) struct OwnedPipeHandle(isize);

    unsafe impl Send for OwnedPipeHandle {}

    impl OwnedPipeHandle {
        pub(super) fn raw(&self) -> HANDLE {
            self.0 as HANDLE
        }
    }

    impl Drop for OwnedPipeHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.raw());
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn create_server_instance(pipe_name: &str) -> Result<OwnedPipeHandle, AdapterError> {
        let wide = to_wide(pipe_name);
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUF_SIZE,
                PIPE_BUF_SIZE,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let code = unsafe { GetLastError() };
            return Err(AdapterError::internal(format!(
                "CreateNamedPipeW failed for '{pipe_name}' (win32 error {code})"
            )));
        }
        Ok(OwnedPipeHandle(handle as isize))
    }

    pub(super) fn accept_loop(
        pipe_name: String,
        mut current_pipe: OwnedPipeHandle,
        state: Arc<HubState>,
    ) {
        loop {
            let connected = unsafe { ConnectNamedPipe(current_pipe.raw(), std::ptr::null_mut()) };
            let ok = connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;

            if state.stop.load(Ordering::Acquire) {
                unsafe {
                    DisconnectNamedPipe(current_pipe.raw());
                }
                break;
            }

            if ok {
                let client_pipe = current_pipe;
                let state_ref = Arc::clone(&state);
                let _ = thread::Builder::new()
                    .name("multi-cursor-hub-client".to_owned())
                    .spawn(move || {
                        serve_client(client_pipe, state_ref);
                    });

                match create_server_instance(&pipe_name) {
                    Ok(next) => current_pipe = next,
                    Err(_) => break,
                }
            } else {
                unsafe {
                    DisconnectNamedPipe(current_pipe.raw());
                }
            }
        }
    }

    fn serve_client(pipe: OwnedPipeHandle, state: Arc<HubState>) {
        loop {
            if state.stop.load(Ordering::Acquire) {
                break;
            }
            let payload = match read_frame(pipe.raw()) {
                Ok(bytes) => bytes,
                Err(_) => break,
            };
            let req: HubRequest = match decode_frame(&payload) {
                Ok(req) => req,
                Err(e) => {
                    let resp = HubResponse::Error {
                        code: "decode_error".to_owned(),
                        message: e.to_string(),
                    };
                    if let Ok(wire) = encode_frame(&resp) {
                        let _ = write_all(pipe.raw(), &wire);
                    }
                    continue;
                }
            };

            let is_shutdown = matches!(req, HubRequest::Shutdown);
            let resp = state.handle_request(req);
            if let Ok(wire) = encode_frame(&resp) {
                if write_all(pipe.raw(), &wire).is_err() {
                    break;
                }
            }
            if is_shutdown {
                break;
            }
        }
        unsafe {
            FlushFileBuffers(pipe.raw());
            DisconnectNamedPipe(pipe.raw());
        }
    }

    pub(super) fn wake_accept_loop(pipe_name: &str) {
        let wide = to_wide(pipe_name);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(handle);
            }
        }
    }

    pub(super) fn connect_client(
        pipe_name: &str,
        timeout: Duration,
    ) -> Result<OwnedPipeHandle, AdapterError> {
        let wide = to_wide(pipe_name);
        let deadline = Instant::now() + timeout;

        loop {
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return Ok(OwnedPipeHandle(handle as isize));
            }

            let code = unsafe { GetLastError() };
            if Instant::now() >= deadline {
                return Err(AdapterError::new(
                    ErrorCode::Timeout,
                    format!("timed out connecting to hub pipe '{pipe_name}' (last error {code})"),
                ));
            }

            if code == ERROR_PIPE_BUSY {
                let remaining_ms =
                    u32::try_from(deadline.saturating_duration_since(Instant::now()).as_millis())
                        .unwrap_or(50)
                        .clamp(1, 50);
                unsafe {
                    WaitNamedPipeW(wide.as_ptr(), remaining_ms);
                }
            } else if code == ERROR_FILE_NOT_FOUND {
                thread::sleep(Duration::from_millis(5));
            } else {
                return Err(AdapterError::internal(format!(
                    "CreateFileW failed for '{pipe_name}' (win32 error {code})"
                )));
            }
        }
    }

    pub(super) fn try_connect_client_fast(
        pipe_name: &str,
        busy_timeout: Duration,
    ) -> Result<Option<OwnedPipeHandle>, AdapterError> {
        let wide = to_wide(pipe_name);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(Some(OwnedPipeHandle(handle as isize)));
        }

        let initial_code = unsafe { GetLastError() };
        if initial_code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if initial_code != ERROR_PIPE_BUSY {
            return Err(AdapterError::internal(format!(
                "CreateFileW failed for '{pipe_name}' (win32 error {initial_code})"
            )));
        }

        let deadline = Instant::now() + busy_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AdapterError::new(
                    ErrorCode::Timeout,
                    format!(
                        "timed out connecting to busy hub pipe '{pipe_name}' (last error {ERROR_PIPE_BUSY})"
                    ),
                ));
            }
            let wait_ms = u32::try_from(remaining.as_millis())
                .unwrap_or(u32::MAX)
                .clamp(1, 50);
            let waited = unsafe { WaitNamedPipeW(wide.as_ptr(), wait_ms) };
            if waited == 0 {
                let wait_code = unsafe { GetLastError() };
                if wait_code == ERROR_FILE_NOT_FOUND {
                    return Ok(None);
                }
            }

            let retry = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if retry != INVALID_HANDLE_VALUE {
                return Ok(Some(OwnedPipeHandle(retry as isize)));
            }

            let retry_code = unsafe { GetLastError() };
            if retry_code == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if retry_code != ERROR_PIPE_BUSY {
                return Err(AdapterError::internal(format!(
                    "CreateFileW failed for '{pipe_name}' (win32 error {retry_code})"
                )));
            }
        }
    }

    pub(super) fn write_all(handle: HANDLE, mut data: &[u8]) -> Result<(), AdapterError> {
        while !data.is_empty() {
            let chunk = u32::try_from(data.len()).unwrap_or(u32::MAX);
            let mut written = 0u32;
            let ok = unsafe {
                WriteFile(
                    handle,
                    data.as_ptr(),
                    chunk,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                let code = unsafe { GetLastError() };
                return Err(AdapterError::internal(format!(
                    "WriteFile failed on hub pipe (win32 error {code})"
                )));
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    fn read_exact(handle: HANDLE, buf: &mut [u8]) -> Result<(), AdapterError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let remaining = u32::try_from(buf.len() - offset).unwrap_or(u32::MAX);
            let mut read = 0u32;
            let ok = unsafe {
                ReadFile(
                    handle,
                    buf[offset..].as_mut_ptr(),
                    remaining,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || read == 0 {
                let code = unsafe { GetLastError() };
                if code == ERROR_BROKEN_PIPE {
                    return Err(AdapterError::internal("hub pipe closed by peer"));
                }
                return Err(AdapterError::internal(format!(
                    "ReadFile failed on hub pipe (win32 error {code})"
                )));
            }
            offset += read as usize;
        }
        Ok(())
    }

    pub(super) fn read_frame(handle: HANDLE) -> Result<Vec<u8>, AdapterError> {
        let mut header = [0u8; 4];
        read_exact(handle, &mut header)?;
        let len = u32::from_le_bytes(header) as usize;
        if len == 0 || len > MAX_FRAME_BYTES {
            return Err(AdapterError::internal(format!(
                "invalid hub frame length {len} (max {MAX_FRAME_BYTES})"
            )));
        }
        let mut payload = vec![0u8; len];
        read_exact(handle, &mut payload)?;
        Ok(payload)
    }
}
