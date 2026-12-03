use agent_desktop_core::{AdapterError, Deadline, ErrorCode};

/// Serializes ref-addressed CLI and MCP actions across processes in this logon
/// session.
///
/// CLI invocations and MCP server processes do not share their in-memory
/// `LockManager`; both paths use this named mutex around the complete action.
/// This conservatively serializes actions on different windows too.
pub struct InterprocessActionMutex {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl InterprocessActionMutex {
    pub fn acquire(deadline: Deadline) -> Result<Self, AdapterError> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

        const NAME: &str = r"Local\AgentDesktopCuActV1";
        let name: Vec<u16> = std::ffi::OsStr::new(NAME)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(AdapterError::new(
                ErrorCode::Internal,
                format!(
                    "Could not create the CLI action mutex: {}",
                    std::io::Error::last_os_error()
                ),
            ));
        }

        let timeout = deadline.remaining().as_millis().min(u32::MAX as u128) as u32;
        let waited = unsafe { WaitForSingleObject(handle, timeout) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            return Ok(Self { handle });
        }

        let error = if waited == WAIT_TIMEOUT {
            AdapterError::new(
                ErrorCode::Timeout,
                "Timed out waiting for another UI action to release its inter-process lock",
            )
        } else {
            let code = unsafe { GetLastError() };
            AdapterError::new(
                ErrorCode::Internal,
                format!("Waiting for the CLI action mutex failed with Win32 error {code}"),
            )
        };
        unsafe {
            CloseHandle(handle);
        }
        Err(error)
    }
}

impl Drop for InterprocessActionMutex {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::ReleaseMutex;
        unsafe {
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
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
