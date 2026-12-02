//! Multi-agent registry with high-contrast auto-color allocation,
//! heartbeat/TTL eviction (no ghost cursors), and isolated per-agent ref namespaces.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Default agent inactivity TTL before automatic eviction.
pub const DEFAULT_AGENT_TTL: Duration = Duration::from_secs(15);

/// High-contrast, colorblind-conscious palette automatically assigned to
/// agents that do not specify a custom hex cursor color.
pub const DEFAULT_AGENT_PALETTE: &[&str] = &[
    "#2563EB", // Royal Blue
    "#EA580C", // Burnt Orange
    "#7C3AED", // Violet
    "#059669", // Emerald
    "#DC2626", // Crimson Red
    "#0891B2", // Cyan
    "#D97706", // Amber
    "#DB2777", // Magenta
    "#4F46E5", // Indigo
    "#16A34A", // Green
    "#9333EA", // Purple
    "#0284C7", // Sky Blue
];

/// Visual/activity state reported by an agent for its virtual cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCursorState {
    Moving,
    Clicking,
    Typing,
    WaitingLease,
    #[default]
    Idle,
}

/// Public snapshot of a registered agent's metadata and cursor state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub agent_id: String,
    pub agent_name: String,
    pub cursor_color: String,
    pub x: f64,
    pub y: f64,
    pub state: AgentCursorState,
    pub target_hwnd: Option<u64>,
    pub ref_namespace: String,
    pub idle_elapsed_ms: u64,
}

/// Errors produced by [`AgentRegistry`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum RegistryError {
    #[error("agent_id must not be empty")]
    EmptyAgentId,
    #[error("agent_name must not be empty")]
    EmptyAgentName,
    #[error("invalid hex color '{0}': expected #RRGGBB")]
    InvalidColor(String),
    #[error("agent '{0}' is not registered")]
    AgentNotFound(String),
}

#[derive(Debug, Clone)]
struct AgentEntry {
    agent_id: String,
    agent_name: String,
    cursor_color: String,
    x: f64,
    y: f64,
    state: AgentCursorState,
    target_hwnd: Option<u64>,
    ref_namespace: String,
    refs: HashMap<String, String>,
    last_heartbeat: Instant,
    last_active: Instant,
}

impl AgentEntry {
    fn to_info(&self, now: Instant) -> AgentInfo {
        let idle_elapsed_ms = if self.state == AgentCursorState::Idle {
            u64::try_from(now.saturating_duration_since(self.last_active).as_millis())
                .unwrap_or(u64::MAX)
        } else {
            0
        };
        AgentInfo {
            agent_id: self.agent_id.clone(),
            agent_name: self.agent_name.clone(),
            cursor_color: self.cursor_color.clone(),
            x: self.x,
            y: self.y,
            state: self.state,
            target_hwnd: self.target_hwnd,
            ref_namespace: self.ref_namespace.clone(),
            idle_elapsed_ms,
        }
    }
}

/// Manages N concurrent agents, their unique cursor colors, TTL heartbeats,
/// and isolated ref namespaces.
#[derive(Debug)]
pub struct AgentRegistry {
    ttl: Duration,
    agents: HashMap<String, AgentEntry>,
    palette_cursor: usize,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_AGENT_TTL)
    }
}

impl AgentRegistry {
    /// Creates a new registry with the specified heartbeat TTL.
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            agents: HashMap::new(),
            palette_cursor: 0,
        }
    }

    /// Returns the configured heartbeat TTL.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Registers a new agent or updates an existing agent's metadata.
    ///
    /// When `requested_color` is `None`, assigns the next unused high-contrast
    /// color from [`DEFAULT_AGENT_PALETTE`].
    pub fn register(
        &mut self,
        agent_id: impl Into<String>,
        agent_name: impl Into<String>,
        requested_color: Option<&str>,
    ) -> Result<AgentInfo, RegistryError> {
        self.register_at(agent_id, agent_name, requested_color, Instant::now())
    }

    /// Registers an agent using an explicit timestamp (useful for deterministic testing).
    pub fn register_at(
        &mut self,
        agent_id: impl Into<String>,
        agent_name: impl Into<String>,
        requested_color: Option<&str>,
        now: Instant,
    ) -> Result<AgentInfo, RegistryError> {
        let agent_id = agent_id.into();
        let agent_name = agent_name.into();

        if agent_id.trim().is_empty() {
            return Err(RegistryError::EmptyAgentId);
        }
        if agent_name.trim().is_empty() {
            return Err(RegistryError::EmptyAgentName);
        }

        let chosen_color = match requested_color {
            Some(raw) => normalize_hex_color(raw)
                .ok_or_else(|| RegistryError::InvalidColor(raw.to_owned()))?,
            None => {
                if let Some(existing) = self.agents.get(&agent_id) {
                    existing.cursor_color.clone()
                } else {
                    self.allocate_color()
                }
            }
        };

        if let Some(existing) = self.agents.get_mut(&agent_id) {
            existing.agent_name = agent_name;
            existing.cursor_color = chosen_color;
            existing.last_heartbeat = now;
            return Ok(existing.to_info(now));
        }

        let ref_namespace = format!("agent::{agent_id}::");
        let entry = AgentEntry {
            agent_id: agent_id.clone(),
            agent_name,
            cursor_color: chosen_color,
            x: 0.0,
            y: 0.0,
            state: AgentCursorState::Idle,
            target_hwnd: None,
            ref_namespace,
            refs: HashMap::new(),
            last_heartbeat: now,
            last_active: now,
        };
        let info = entry.to_info(now);
        self.agents.insert(agent_id, entry);
        Ok(info)
    }

    /// Removes an agent and its isolated ref namespace.
    pub fn unregister(&mut self, agent_id: &str) -> Option<AgentInfo> {
        let now = Instant::now();
        self.agents
            .remove(agent_id)
            .map(|entry| entry.to_info(now))
    }

    /// Refreshes an agent's heartbeat timestamp so it is not evicted by TTL.
    pub fn heartbeat(&mut self, agent_id: &str) -> Result<(), RegistryError> {
        self.heartbeat_at(agent_id, Instant::now())
    }

    /// Refreshes an agent's heartbeat at an explicit timestamp.
    pub fn heartbeat_at(&mut self, agent_id: &str, now: Instant) -> Result<(), RegistryError> {
        let entry = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| RegistryError::AgentNotFound(agent_id.to_owned()))?;
        entry.last_heartbeat = now;
        Ok(())
    }

    /// Updates an agent's virtual cursor coordinates, state, and optional target HWND.
    pub fn update_cursor(
        &mut self,
        agent_id: &str,
        x: f64,
        y: f64,
        state: AgentCursorState,
        target_hwnd: Option<u64>,
    ) -> Result<AgentInfo, RegistryError> {
        self.update_cursor_at(agent_id, x, y, state, target_hwnd, Instant::now())
    }

    /// Updates an agent's cursor at an explicit timestamp.
    pub fn update_cursor_at(
        &mut self,
        agent_id: &str,
        x: f64,
        y: f64,
        state: AgentCursorState,
        target_hwnd: Option<u64>,
        now: Instant,
    ) -> Result<AgentInfo, RegistryError> {
        let entry = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| RegistryError::AgentNotFound(agent_id.to_owned()))?;
        let was_idle = entry.state == AgentCursorState::Idle;
        entry.x = x;
        entry.y = y;
        entry.state = state;
        entry.target_hwnd = target_hwnd;
        entry.last_heartbeat = now;
        if state != AgentCursorState::Idle || !was_idle {
            entry.last_active = now;
        }
        Ok(entry.to_info(now))
    }

    /// Evicts all agents whose last heartbeat exceeded the configured TTL.
    /// Returns the list of evicted `agent_id`s.
    pub fn cleanup_expired(&mut self) -> Vec<String> {
        self.cleanup_expired_at(Instant::now())
    }

    /// Evicts expired agents evaluated at `now`.
    pub fn cleanup_expired_at(&mut self, now: Instant) -> Vec<String> {
        let ttl = self.ttl;
        let expired: Vec<String> = self
            .agents
            .iter()
            .filter_map(|(id, entry)| {
                if now.saturating_duration_since(entry.last_heartbeat) >= ttl {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();
        for id in &expired {
            self.agents.remove(id);
        }
        expired
    }

    /// Returns a snapshot of a single agent if registered.
    pub fn get(&self, agent_id: &str) -> Option<AgentInfo> {
        let now = Instant::now();
        self.agents.get(agent_id).map(|entry| entry.to_info(now))
    }

    /// Lists all active agents sorted deterministically by `agent_id`.
    pub fn list_active(&self) -> Vec<AgentInfo> {
        self.list_active_at(Instant::now())
    }

    /// Lists all active agents evaluated at `now`, sorted by `agent_id`.
    pub fn list_active_at(&self, now: Instant) -> Vec<AgentInfo> {
        let mut out: Vec<AgentInfo> = self
            .agents
            .values()
            .map(|entry| entry.to_info(now))
            .collect();
        out.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        out
    }

    /// Number of currently registered agents.
    pub fn len(&self) -> usize {
        self.agents.len()
    }

    /// Returns `true` when no agents are registered.
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    /// Qualifies a local element ref into the agent's isolated namespace.
    pub fn qualify_ref(&self, agent_id: &str, raw_ref: &str) -> Result<String, RegistryError> {
        let entry = self
            .agents
            .get(agent_id)
            .ok_or_else(|| RegistryError::AgentNotFound(agent_id.to_owned()))?;
        Ok(format!("{}{raw_ref}", entry.ref_namespace))
    }

    /// Stores a ref mapping inside an agent's isolated ref namespace.
    pub fn set_agent_ref(
        &mut self,
        agent_id: &str,
        local_ref: impl Into<String>,
        target_descriptor: impl Into<String>,
    ) -> Result<String, RegistryError> {
        let entry = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| RegistryError::AgentNotFound(agent_id.to_owned()))?;
        let local_ref = local_ref.into();
        let qualified = format!("{}{local_ref}", entry.ref_namespace);
        entry.refs.insert(local_ref, target_descriptor.into());
        Ok(qualified)
    }

    /// Looks up a local ref strictly within `agent_id`'s isolated namespace.
    pub fn get_agent_ref(&self, agent_id: &str, local_ref: &str) -> Option<&str> {
        self.agents
            .get(agent_id)
            .and_then(|entry| entry.refs.get(local_ref))
            .map(String::as_str)
    }

    /// Clears all refs owned by `agent_id`.
    pub fn clear_agent_refs(&mut self, agent_id: &str) -> Result<(), RegistryError> {
        let entry = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| RegistryError::AgentNotFound(agent_id.to_owned()))?;
        entry.refs.clear();
        Ok(())
    }

    fn allocate_color(&mut self) -> String {
        let in_use: HashSet<&str> = self
            .agents
            .values()
            .map(|entry| entry.cursor_color.as_str())
            .collect();

        for offset in 0..DEFAULT_AGENT_PALETTE.len() {
            let idx = (self.palette_cursor + offset) % DEFAULT_AGENT_PALETTE.len();
            if let Some(&candidate) = DEFAULT_AGENT_PALETTE.get(idx) {
                if !in_use.contains(candidate) {
                    self.palette_cursor = (idx + 1) % DEFAULT_AGENT_PALETTE.len();
                    return candidate.to_owned();
                }
            }
        }

        // All palette slots are occupied: advance round-robin deterministically.
        let idx = self.palette_cursor % DEFAULT_AGENT_PALETTE.len();
        self.palette_cursor = (idx + 1) % DEFAULT_AGENT_PALETTE.len();
        DEFAULT_AGENT_PALETTE
            .get(idx)
            .copied()
            .unwrap_or("#2563EB")
            .to_owned()
    }
}

/// Parses a `#RRGGBB` hex string into `[r, g, b]` bytes.
pub fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let stripped = hex.trim().strip_prefix('#')?;
    if stripped.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(stripped.get(0..2)?, 16).ok()?;
    let g = u8::from_str_radix(stripped.get(2..4)?, 16).ok()?;
    let b = u8::from_str_radix(stripped.get(4..6)?, 16).ok()?;
    Some([r, g, b])
}

/// Validates and normalizes a hex color string to uppercase `#RRGGBB`.
pub fn normalize_hex_color(hex: &str) -> Option<String> {
    let [r, g, b] = parse_hex_rgb(hex)?;
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_assigns_distinct_high_contrast_colors() {
        let mut reg = AgentRegistry::default();
        let a1 = reg.register("agent-1", "Researcher", None).unwrap();
        let a2 = reg.register("agent-2", "Coder", None).unwrap();
        let a3 = reg.register("agent-3", "Tester", None).unwrap();

        assert_eq!(a1.cursor_color, "#2563EB");
        assert_eq!(a2.cursor_color, "#EA580C");
        assert_eq!(a3.cursor_color, "#7C3AED");

        let colors: HashSet<&str> = [
            a1.cursor_color.as_str(),
            a2.cursor_color.as_str(),
            a3.cursor_color.as_str(),
        ]
        .into_iter()
        .collect();
        assert_eq!(colors.len(), 3);
    }

    #[test]
    fn validates_and_normalizes_custom_hex_color() {
        let mut reg = AgentRegistry::default();
        let a1 = reg.register("agent-1", "Custom", Some("#0f1a2b")).unwrap();
        assert_eq!(a1.cursor_color, "#0F1A2B");
        assert_eq!(parse_hex_rgb("#0F1A2B"), Some([0x0F, 0x1A, 0x2B]));

        let err = reg.register("agent-2", "Bad", Some("not-a-color"));
        assert!(matches!(err, Err(RegistryError::InvalidColor(_))));
    }

    #[test]
    fn ttl_cleanup_evicts_stale_agents_and_keeps_heartbeated_ones() {
        let mut reg = AgentRegistry::new(Duration::from_millis(100));
        let t0 = Instant::now();
        reg.register_at("a1", "Alpha", None, t0).unwrap();
        reg.register_at("a2", "Beta", None, t0).unwrap();

        let t1 = t0 + Duration::from_millis(60);
        reg.heartbeat_at("a2", t1).unwrap();

        let t2 = t0 + Duration::from_millis(110);
        let evicted = reg.cleanup_expired_at(t2);
        assert_eq!(evicted, vec!["a1".to_owned()]);
        assert!(reg.get("a1").is_none());
        assert!(reg.get("a2").is_some());
    }

    #[test]
    fn ref_namespaces_are_isolated_per_agent() {
        let mut reg = AgentRegistry::default();
        reg.register("a1", "Alpha", None).unwrap();
        reg.register("a2", "Beta", None).unwrap();

        let q1 = reg.set_agent_ref("a1", "e1", "hwnd=100;btn=Save").unwrap();
        let q2 = reg.set_agent_ref("a2", "e1", "hwnd=200;btn=Run").unwrap();

        assert_ne!(q1, q2);
        assert_eq!(reg.get_agent_ref("a1", "e1"), Some("hwnd=100;btn=Save"));
        assert_eq!(reg.get_agent_ref("a2", "e1"), Some("hwnd=200;btn=Run"));

        reg.unregister("a1");
        assert_eq!(reg.get_agent_ref("a1", "e1"), None);
        assert_eq!(reg.get_agent_ref("a2", "e1"), Some("hwnd=200;btn=Run"));
    }
}
