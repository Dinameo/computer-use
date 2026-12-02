//! Optional, loopback-only Chromium DevTools accessibility snapshots.
mod ax_mapper;
mod client;

pub use ax_mapper::map_ax_tree;
pub use client::{CdpTarget, list_targets};
