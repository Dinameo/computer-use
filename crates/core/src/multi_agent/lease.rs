//! Concurrency control for multi-agent desktop automation:
//!
//! 1. **Per-Window Write Lease**: N agents operate in true parallelism on
//!    distinct `HWND`s. Contention on the same `HWND` is serialized in FIFO
//!    order with a short TTL (default 3s, 2–5s range) and returns
//!    `LeaseError::WindowBusy { holder_agent_id, .. }` on timeout.
//! 2. **Short-lived Global Physical Input Mutex**: serializes Layer 2 physical
//!    input (`SendInput`) bursts so agents never interleave keystrokes or fight
//!    over the OS hardware pointer.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Platform-agnostic window handle key (`HWND as usize as u64` on Windows).
pub type HwndKey = u64;

/// Default Per-Window Write Lease TTL (3 seconds, within the 2–5s target).
pub const DEFAULT_WINDOW_LEASE_TTL: Duration = Duration::from_secs(3);

/// Default FIFO wait timeout when another agent holds the same HWND.
pub const DEFAULT_WINDOW_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default TTL for the short-lived Global Physical Input Mutex.
pub const DEFAULT_PHYSICAL_INPUT_TTL: Duration = Duration::from_millis(500);

/// Default wait timeout for acquiring the Global Physical Input Mutex.
pub const DEFAULT_PHYSICAL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration for [`LockManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseConfig {
    pub default_window_ttl: Duration,
    pub default_window_wait_timeout: Duration,
    pub default_physical_ttl: Duration,
    pub default_physical_wait_timeout: Duration,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            default_window_ttl: DEFAULT_WINDOW_LEASE_TTL,
            default_window_wait_timeout: DEFAULT_WINDOW_WAIT_TIMEOUT,
            default_physical_ttl: DEFAULT_PHYSICAL_INPUT_TTL,
            default_physical_wait_timeout: DEFAULT_PHYSICAL_WAIT_TIMEOUT,
        }
    }
}

/// Token returned when a per-window write lease is acquired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowLeaseToken {
    pub lease_id: u64,
    pub hwnd: HwndKey,
    pub agent_id: String,
    pub ttl_ms: u64,
}

/// Errors returned by [`LockManager`].
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum LeaseError {
    #[error("window {hwnd:#x} is busy, held by '{holder_agent_id}' ({remaining_ms}ms remaining)")]
    WindowBusy {
        hwnd: HwndKey,
        holder_agent_id: String,
        remaining_ms: u64,
    },
    #[error(
        "global physical input mutex is busy, held by '{holder_agent_id}' ({remaining_ms}ms remaining)"
    )]
    PhysicalInputBusy {
        holder_agent_id: String,
        remaining_ms: u64,
    },
    #[error("agent '{agent_id}' does not hold lease for window {hwnd:#x}")]
    LeaseNotHeld { hwnd: HwndKey, agent_id: String },
    #[error("agent '{agent_id}' does not hold the physical input mutex")]
    PhysicalInputNotHeld { agent_id: String },
    #[error("agent_id must not be empty")]
    InvalidAgentId,
}

#[derive(Debug)]
struct HolderState {
    lease_id: u64,
    agent_id: String,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct SlotInner {
    holder: Option<HolderState>,
    waiters: VecDeque<u64>,
}

impl SlotInner {
    fn evict_if_expired(&mut self, now: Instant) -> bool {
        if let Some(holder) = &self.holder {
            if now >= holder.expires_at {
                self.holder = None;
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Default)]
struct LockSlot {
    inner: Mutex<SlotInner>,
    cvar: Condvar,
}

/// Coordinates per-window write leases and the global physical input mutex.
#[derive(Debug)]
pub struct LockManager {
    config: LeaseConfig,
    windows: Mutex<HashMap<HwndKey, Arc<LockSlot>>>,
    physical: Arc<LockSlot>,
    next_id: AtomicU64,
}

impl Default for LockManager {
    fn default() -> Self {
        Self::new(LeaseConfig::default())
    }
}

impl LockManager {
    /// Creates a new `LockManager` with the given [`LeaseConfig`].
    pub fn new(config: LeaseConfig) -> Self {
        Self {
            config,
            windows: Mutex::new(HashMap::new()),
            physical: Arc::new(LockSlot::default()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Acquires a per-window write lease for `hwnd`, serializing FIFO if another
    /// agent holds `hwnd`. Calls targeting different `hwnd`s never block each other.
    pub fn acquire_window_lease(
        &self,
        hwnd: HwndKey,
        agent_id: &str,
        ttl: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Result<WindowLeaseToken, LeaseError> {
        if agent_id.trim().is_empty() {
            return Err(LeaseError::InvalidAgentId);
        }
        let ttl = ttl.unwrap_or(self.config.default_window_ttl);
        let timeout = timeout.unwrap_or(self.config.default_window_wait_timeout);
        let slot = self.window_slot(hwnd);

        let lease_id = self
            .acquire_slot(&slot, agent_id, ttl, timeout)
            .map_err(|(holder_agent_id, remaining_ms)| LeaseError::WindowBusy {
                hwnd,
                holder_agent_id,
                remaining_ms,
            })?;

        Ok(WindowLeaseToken {
            lease_id,
            hwnd,
            agent_id: agent_id.to_owned(),
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
        })
    }

    /// Acquires a per-window write lease wrapped in an RAII guard that releases
    /// automatically on [`Drop`].
    pub fn acquire_window_lease_guard(
        &self,
        hwnd: HwndKey,
        agent_id: &str,
        ttl: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Result<WindowLeaseGuard<'_>, LeaseError> {
        let token = self.acquire_window_lease(hwnd, agent_id, ttl, timeout)?;
        Ok(WindowLeaseGuard {
            manager: self,
            token,
            released: false,
        })
    }

    /// Releases a per-window write lease held by `agent_id`.
    pub fn release_window_lease(&self, hwnd: HwndKey, agent_id: &str) -> Result<(), LeaseError> {
        let slot = {
            let guard = self
                .windows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(&hwnd).cloned()
        };
        let Some(slot) = slot else {
            return Err(LeaseError::LeaseNotHeld {
                hwnd,
                agent_id: agent_id.to_owned(),
            });
        };
        if self.release_slot(&slot, agent_id) {
            Ok(())
        } else {
            Err(LeaseError::LeaseNotHeld {
                hwnd,
                agent_id: agent_id.to_owned(),
            })
        }
    }

    /// Acquires the short-lived global physical input mutex (`SendInput` guard).
    pub fn acquire_physical_input(
        &self,
        agent_id: &str,
        ttl: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Result<u64, LeaseError> {
        if agent_id.trim().is_empty() {
            return Err(LeaseError::InvalidAgentId);
        }
        let ttl = ttl.unwrap_or(self.config.default_physical_ttl);
        let timeout = timeout.unwrap_or(self.config.default_physical_wait_timeout);

        self.acquire_slot(&self.physical, agent_id, ttl, timeout)
            .map_err(
                |(holder_agent_id, remaining_ms)| LeaseError::PhysicalInputBusy {
                    holder_agent_id,
                    remaining_ms,
                },
            )
    }

    /// Acquires the global physical input mutex wrapped in an RAII guard that
    /// releases automatically on [`Drop`].
    pub fn acquire_physical_input_guard(
        &self,
        agent_id: &str,
        ttl: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Result<PhysicalInputGuard<'_>, LeaseError> {
        let lease_id = self.acquire_physical_input(agent_id, ttl, timeout)?;
        Ok(PhysicalInputGuard {
            manager: self,
            lease_id,
            agent_id: agent_id.to_owned(),
            released: false,
        })
    }

    /// Releases the global physical input mutex held by `agent_id`.
    pub fn release_physical_input(&self, agent_id: &str) -> Result<(), LeaseError> {
        if self.release_slot(&self.physical, agent_id) {
            Ok(())
        } else {
            Err(LeaseError::PhysicalInputNotHeld {
                agent_id: agent_id.to_owned(),
            })
        }
    }

    /// Releases all window leases and any physical input lock held by `agent_id`.
    /// Called on agent unregister, disconnect, or TTL eviction.
    pub fn release_all_for_agent(&self, agent_id: &str) -> Vec<HwndKey> {
        let mut released_hwnds = Vec::new();
        let slots: Vec<(HwndKey, Arc<LockSlot>)> = {
            let guard = self
                .windows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.iter().map(|(&k, v)| (k, Arc::clone(v))).collect()
        };
        for (hwnd, slot) in slots {
            if self.release_slot(&slot, agent_id) {
                released_hwnds.push(hwnd);
            }
        }
        let _ = self.release_slot(&self.physical, agent_id);
        released_hwnds
    }

    /// Returns the current non-expired holder of `hwnd`, if any.
    pub fn current_window_holder(&self, hwnd: HwndKey) -> Option<String> {
        let slot = {
            let guard = self
                .windows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(&hwnd).cloned()
        }?;
        let mut inner = slot
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.evict_if_expired(Instant::now());
        inner.holder.as_ref().map(|h| h.agent_id.clone())
    }

    /// Returns the current non-expired holder of the physical input mutex, if any.
    pub fn current_physical_holder(&self) -> Option<String> {
        let mut inner = self
            .physical
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.evict_if_expired(Instant::now());
        inner.holder.as_ref().map(|h| h.agent_id.clone())
    }

    /// Sweeps expired leases across all slots and wakes waiting agents.
    pub fn sweep_expired(&self) -> usize {
        let now = Instant::now();
        let mut swept = 0usize;
        let slots: Vec<Arc<LockSlot>> = {
            let guard = self
                .windows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().cloned().collect()
        };
        for slot in slots {
            let mut inner = slot
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.evict_if_expired(now) {
                swept += 1;
                slot.cvar.notify_all();
            }
        }
        {
            let mut inner = self
                .physical
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.evict_if_expired(now) {
                swept += 1;
                self.physical.cvar.notify_all();
            }
        }
        swept
    }

    fn window_slot(&self, hwnd: HwndKey) -> Arc<LockSlot> {
        let mut guard = self
            .windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            guard
                .entry(hwnd)
                .or_insert_with(|| Arc::new(LockSlot::default())),
        )
    }

    fn acquire_slot(
        &self,
        slot: &LockSlot,
        agent_id: &str,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<u64, (String, u64)> {
        let deadline = Instant::now() + timeout;
        let ticket = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut inner = slot
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Re-entrant renewal by current holder.
        let now = Instant::now();
        inner.evict_if_expired(now);
        if let Some(holder) = inner.holder.as_mut() {
            if holder.agent_id == agent_id {
                holder.expires_at = now + ttl;
                return Ok(holder.lease_id);
            }
        }

        // Fast path: unoccupied and no FIFO queue ahead of us.
        if inner.holder.is_none() && inner.waiters.is_empty() {
            let lease_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            inner.holder = Some(HolderState {
                lease_id,
                agent_id: agent_id.to_owned(),
                expires_at: now + ttl,
            });
            return Ok(lease_id);
        }

        // Enqueue in strict FIFO order.
        inner.waiters.push_back(ticket);

        loop {
            let now = Instant::now();
            inner.evict_if_expired(now);

            let is_my_turn = inner.waiters.front().copied() == Some(ticket);
            if inner.holder.is_none() && is_my_turn {
                inner.waiters.pop_front();
                let lease_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                inner.holder = Some(HolderState {
                    lease_id,
                    agent_id: agent_id.to_owned(),
                    expires_at: now + ttl,
                });
                return Ok(lease_id);
            }

            if now >= deadline {
                if let Some(pos) = inner.waiters.iter().position(|&t| t == ticket) {
                    inner.waiters.remove(pos);
                }
                // Wake next waiter in case we were at the front.
                slot.cvar.notify_all();
                let (holder_agent_id, remaining_ms) = match &inner.holder {
                    Some(holder) => (
                        holder.agent_id.clone(),
                        u64::try_from(holder.expires_at.saturating_duration_since(now).as_millis())
                            .unwrap_or(u64::MAX),
                    ),
                    None => ("unknown".to_owned(), 0),
                };
                return Err((holder_agent_id, remaining_ms));
            }

            // Sleep until either our wait deadline or the holder's TTL expiry,
            // whichever comes first.
            let mut wait_dur = deadline.saturating_duration_since(now);
            if let Some(holder) = &inner.holder {
                let until_expiry = holder.expires_at.saturating_duration_since(now);
                if until_expiry < wait_dur {
                    wait_dur = until_expiry;
                }
            }
            if wait_dur.is_zero() {
                continue;
            }
            let (new_guard, _) = slot
                .cvar
                .wait_timeout(inner, wait_dur)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = new_guard;
        }
    }

    fn release_slot(&self, slot: &LockSlot, agent_id: &str) -> bool {
        let mut inner = slot
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = inner
            .holder
            .as_ref()
            .is_some_and(|holder| holder.agent_id == agent_id);
        if matches {
            inner.holder = None;
            slot.cvar.notify_all();
            true
        } else {
            false
        }
    }
}

/// RAII guard for a per-window write lease. Automatically releases the lease
/// when dropped.
pub struct WindowLeaseGuard<'a> {
    manager: &'a LockManager,
    token: WindowLeaseToken,
    released: bool,
}

impl WindowLeaseGuard<'_> {
    /// Returns the underlying [`WindowLeaseToken`].
    pub fn token(&self) -> &WindowLeaseToken {
        &self.token
    }

    /// Explicitly releases the lease before drop.
    pub fn release(mut self) -> Result<(), LeaseError> {
        self.released = true;
        self.manager
            .release_window_lease(self.token.hwnd, &self.token.agent_id)
    }
}

impl Drop for WindowLeaseGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self
                .manager
                .release_window_lease(self.token.hwnd, &self.token.agent_id);
        }
    }
}

/// RAII guard for the short-lived global physical input mutex. Automatically
/// releases the mutex when dropped.
pub struct PhysicalInputGuard<'a> {
    manager: &'a LockManager,
    lease_id: u64,
    agent_id: String,
    released: bool,
}

impl PhysicalInputGuard<'_> {
    /// Returns the lease identifier.
    pub fn lease_id(&self) -> u64 {
        self.lease_id
    }

    /// Explicitly releases the physical input mutex before drop.
    pub fn release(mut self) -> Result<(), LeaseError> {
        self.released = true;
        self.manager.release_physical_input(&self.agent_id)
    }
}

impl Drop for PhysicalInputGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.manager.release_physical_input(&self.agent_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn different_hwnds_run_in_true_parallel() {
        let mgr = Arc::new(LockManager::default());
        let barrier = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();

        for idx in 0..3u64 {
            let mgr = Arc::clone(&mgr);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let agent_id = format!("agent-{idx}");
                let hwnd = 0x1000 + idx;
                let _guard = mgr
                    .acquire_window_lease_guard(
                        hwnd,
                        &agent_id,
                        Some(Duration::from_secs(2)),
                        Some(Duration::from_millis(200)),
                    )
                    .unwrap();
                // All 3 threads must reach the barrier simultaneously while holding their leases.
                barrier.wait();
                assert_eq!(mgr.current_window_holder(hwnd).as_deref(), Some(agent_id.as_str()));
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(mgr.current_window_holder(0x1000), None);
        assert_eq!(mgr.current_window_holder(0x1001), None);
        assert_eq!(mgr.current_window_holder(0x1002), None);
    }

    #[test]
    fn same_hwnd_serializes_fifo_and_returns_window_busy_on_timeout() {
        let mgr = Arc::new(LockManager::default());
        let hwnd = 0xDEAD;

        let guard = mgr
            .acquire_window_lease_guard(
                hwnd,
                "agent-1",
                Some(Duration::from_secs(3)),
                Some(Duration::from_millis(100)),
            )
            .unwrap();

        let err = mgr.acquire_window_lease(
            hwnd,
            "agent-2",
            Some(Duration::from_secs(3)),
            Some(Duration::from_millis(60)),
        );
        assert!(matches!(
            err,
            Err(LeaseError::WindowBusy {
                hwnd: 0xDEAD,
                ref holder_agent_id,
                ..
            }) if holder_agent_id == "agent-1"
        ));

        drop(guard);

        let token = mgr
            .acquire_window_lease(
                hwnd,
                "agent-2",
                Some(Duration::from_secs(3)),
                Some(Duration::from_millis(100)),
            )
            .unwrap();
        assert_eq!(token.agent_id, "agent-2");
    }

    #[test]
    fn ttl_expiry_auto_releases_abandoned_lease() {
        let mgr = LockManager::default();
        let hwnd = 0xBEEF;
        mgr.acquire_window_lease(
            hwnd,
            "ghost-agent",
            Some(Duration::from_millis(80)),
            Some(Duration::from_millis(50)),
        )
        .unwrap();

        let token = mgr
            .acquire_window_lease(
                hwnd,
                "agent-next",
                Some(Duration::from_secs(2)),
                Some(Duration::from_millis(300)),
            )
            .unwrap();
        assert_eq!(token.agent_id, "agent-next");
    }

    #[test]
    fn physical_input_mutex_serializes_and_releases_on_drop() {
        let mgr = Arc::new(LockManager::default());
        let g1 = mgr
            .acquire_physical_input_guard(
                "agent-1",
                Some(Duration::from_millis(500)),
                Some(Duration::from_millis(100)),
            )
            .unwrap();

        let busy = mgr.acquire_physical_input(
            "agent-2",
            Some(Duration::from_millis(500)),
            Some(Duration::from_millis(50)),
        );
        assert!(matches!(
            busy,
            Err(LeaseError::PhysicalInputBusy { ref holder_agent_id, .. })
                if holder_agent_id == "agent-1"
        ));

        drop(g1);

        let g2 = mgr
            .acquire_physical_input_guard(
                "agent-2",
                Some(Duration::from_millis(500)),
                Some(Duration::from_millis(100)),
            )
            .unwrap();
        assert_eq!(mgr.current_physical_holder().as_deref(), Some("agent-2"));
        drop(g2);
        assert_eq!(mgr.current_physical_holder(), None);
    }
}
