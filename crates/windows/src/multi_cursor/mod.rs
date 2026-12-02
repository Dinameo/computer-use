//! Multi-cursor Windows Named Pipe Hub and single-window click-through
//! multi-cursor Win32 overlay.

pub mod hub;
pub mod overlay;

pub use hub::{MultiCursorClient, MultiCursorHub, MultiCursorHubConfig};
pub use overlay::{
    MultiCursorFrame, MultiCursorOverlayHandle, PillRect, VirtualScreenBounds,
    compute_clamped_pill_rect, idle_opacity, query_virtual_screen_bounds,
    render_multi_cursor_frame,
};
