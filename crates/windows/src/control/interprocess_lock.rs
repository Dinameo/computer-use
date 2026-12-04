use agent_desktop_core::{AdapterError, Deadline, DeliverySemantics, ErrorCode};

#[cfg(target_os = "windows")]
const LEGACY_GLOBAL_MUTEX_NAME: &str = r"Local\AgentDesktopCuActV1";
#[cfg(target_os = "windows")]
const PHYSICAL_INPUT_MUTEX_NAME: &str = r"Local\computer-use-physical-input";

#[cfg(target_os = "windows")]
fn encode_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(target_os = "windows")]
fn acquire_named_mutex(
    name: &str,
    label: &str,
    deadline: Deadline,
) -> Result<windows_sys::Win32::Foundation::HANDLE, AdapterError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

    let wide = encode_wide_null(name);
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    if handle.is_null() {
        return Err(AdapterError::new(
            ErrorCode::Internal,
            format!(
                "Could not create {label} mutex '{name}': {}",
                std::io::Error::last_os_error()
            ),
        )
        .with_disposition(DeliverySemantics::not_delivered()));
    }

    let timeout = deadline.remaining().as_millis().min(u32::MAX as u128) as u32;
    let waited = unsafe { WaitForSingleObject(handle, timeout) };
    if waited == WAIT_OBJECT_0 {
        return Ok(handle);
    }
    if waited == WAIT_ABANDONED {
        tracing::warn!(mutex = name, "Acquired abandoned inter-process mutex");
        return Ok(handle);
    }

    let error = if waited == WAIT_TIMEOUT {
        AdapterError::new(
            ErrorCode::Timeout,
            format!("Timed out waiting for another UI action to release its inter-process lock ({label})"),
        )
        .with_disposition(DeliverySemantics::not_delivered())
    } else {
        let code = unsafe { GetLastError() };
        AdapterError::new(
            ErrorCode::Internal,
            format!("Waiting for {label} mutex failed with Win32 error {code}"),
        )
        .with_disposition(DeliverySemantics::not_delivered())
    };
    unsafe {
        CloseHandle(handle);
    }
    Err(error)
}

#[cfg(target_os = "windows")]
fn probe_legacy_global_fence(deadline: Deadline) -> Result<(), AdapterError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{
        OpenMutexW, ReleaseMutex, WaitForSingleObject,
    };

    let wide = encode_wide_null(LEGACY_GLOBAL_MUTEX_NAME);
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide.as_ptr()) };
    if handle.is_null() {
        let code = unsafe { GetLastError() };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        return Err(AdapterError::new(
            ErrorCode::Internal,
            format!("OpenMutexW for legacy inter-process lock fence failed with Win32 error {code}"),
        )
        .with_disposition(DeliverySemantics::not_delivered()));
    }

    let timeout = deadline.remaining().as_millis().min(u32::MAX as u128) as u32;
    let waited = unsafe { WaitForSingleObject(handle, timeout) };
    if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
        if waited == WAIT_ABANDONED {
            tracing::warn!(
                mutex = LEGACY_GLOBAL_MUTEX_NAME,
                "Observed abandoned legacy global inter-process lock fence"
            );
        }
        unsafe {
            ReleaseMutex(handle);
            CloseHandle(handle);
        }
        return Ok(());
    }

    let error = if waited == WAIT_TIMEOUT {
        AdapterError::new(
            ErrorCode::Timeout,
            "Timed out waiting for another UI action to release its inter-process lock",
        )
        .with_disposition(DeliverySemantics::not_delivered())
    } else {
        let code = unsafe { GetLastError() };
        AdapterError::new(
            ErrorCode::Internal,
            format!("Waiting for legacy inter-process lock fence failed with Win32 error {code}"),
        )
        .with_disposition(DeliverySemantics::not_delivered())
    };
    unsafe {
        CloseHandle(handle);
    }
    Err(error)
}

/// Tier-1 per-window inter-process lock: `Local\computer-use-hwnd-<hwnd>`.
///
/// Distinct top-level windows never block each other across CLI and MCP
/// processes, while concurrent actions targeting the same `hwnd` serialize.
pub struct WindowActionMutex {
    #[cfg(target_os = "windows")]
    handle: windows_sys::Win32::Foundation::HANDLE,
    hwnd: u64,
}

impl WindowActionMutex {
    /// Acquires `Local\computer-use-hwnd-<hwnd>` within `deadline`.
    ///
    /// Probes the legacy global fence (`Local\AgentDesktopCuActV1`) via
    /// `OpenMutexW` first: when no legacy caller holds
    /// [`InterprocessActionMutex`], `OpenMutexW` returns `ERROR_FILE_NOT_FOUND`
    /// in sub-microsecond time without creating the global kernel object.
    pub fn acquire(hwnd: u64, deadline: Deadline) -> Result<Self, AdapterError> {
        #[cfg(target_os = "windows")]
        {
            probe_legacy_global_fence(deadline)?;
            let name = format!(r"Local\computer-use-hwnd-{hwnd}");
            let label = format!("window 0x{hwnd:x}");
            let handle = acquire_named_mutex(&name, &label, deadline)?;
            Ok(Self { handle, hwnd })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = deadline;
            Ok(Self { hwnd })
        }
    }

    pub fn hwnd(&self) -> u64 {
        self.hwnd
    }
}

impl Drop for WindowActionMutex {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::ReleaseMutex;
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}

/// Tier-2 global physical input mutex: `Local\computer-use-physical-input`.
///
/// Acquired exclusively inside `ExecutionLayer::PhysicalFallback` immediately
/// before foreground/bounds checks and `SendInput`, and released as soon as
/// physical dispatch completes (prior to post-action `Verify` polling).
pub struct PhysicalInputMutex {
    #[cfg(target_os = "windows")]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl PhysicalInputMutex {
    pub fn acquire(deadline: Deadline) -> Result<Self, AdapterError> {
        #[cfg(target_os = "windows")]
        {
            let handle = acquire_named_mutex(
                PHYSICAL_INPUT_MUTEX_NAME,
                "physical input",
                deadline,
            )?;
            Ok(Self { handle })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = deadline;
            Ok(Self {})
        }
    }
}

impl Drop for PhysicalInputMutex {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::ReleaseMutex;
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}

/// Serializes ref-addressed CLI and MCP actions across processes in this logon
/// session (retained for backward compatibility with legacy global callers).
pub struct InterprocessActionMutex {
    #[cfg(target_os = "windows")]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl InterprocessActionMutex {
    pub fn acquire(deadline: Deadline) -> Result<Self, AdapterError> {
        #[cfg(target_os = "windows")]
        {
            let handle = acquire_named_mutex(
                LEGACY_GLOBAL_MUTEX_NAME,
                "CLI action",
                deadline,
            )?;
            Ok(Self { handle })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = deadline;
            Ok(Self {})
        }
    }
}

impl Drop for InterprocessActionMutex {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::ReleaseMutex;
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    const CHILD_MARKER_ENV: &str = "AGENT_DESKTOP_CLI_ACT_MUTEX_TEST_MARKER";

    #[test]
    fn serializes_cli_and_mcp_action_clients() {
        if let Some(marker) = std::env::var_os(CHILD_MARKER_ENV) {
            // The child models a CLI process; the parent holds the same lease
            // as the MCP handler before starting this process.
            std::fs::write(marker, b"ready").expect("write child readiness marker");
            let _guard =
                InterprocessActionMutex::acquire(Deadline::after(15_000).expect("child deadline"))
                    .expect("child acquires mutex after parent releases it");
            return;
        }

        let marker = std::env::temp_dir().join(format!(
            "agent-desktop-cli-act-mutex-{}-{}.ready",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock")
                .as_nanos()
        ));
        let guard =
            InterprocessActionMutex::acquire(Deadline::after(5_000).expect("parent deadline"))
                .expect("parent acquires mutex");
        let mut child =
            std::process::Command::new(std::env::current_exe().expect("test executable path"))
                .args([
                    "--exact",
                    "control::interprocess_lock::tests::serializes_cli_and_mcp_action_clients",
                    "--nocapture",
                ])
                .env(CHILD_MARKER_ENV, &marker)
                .spawn()
                .expect("spawn mutex test child");

        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < ready_deadline {
            assert!(
                child.try_wait().expect("poll child process").is_none(),
                "child exited before attempting the lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(marker.exists(), "child reached mutex acquisition");
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            child.try_wait().expect("check blocked child").is_none(),
            "child must remain blocked while parent holds the mutex"
        );

        drop(guard);
        let result = child.wait().expect("wait for child process");
        let _ = std::fs::remove_file(marker);
        assert!(result.success(), "child must acquire the released mutex");
    }
}
