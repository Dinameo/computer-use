//! Single-window Win32 Multi-Cursor Click-Through Overlay.
//!
//! Renders N concurrent virtual cursors with distinct hex colors, edge-clamped
//! agent name pill badges, click ripples, typing indicators, lease-wait rings,
//! and idle fade-out onto one topmost click-through layered window
//! (`WS_POPUP` + `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST |
//! `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`), supporting Per-Monitor DPI v2 and
//! multi-monitor Virtual Screen coordinates.

use agent_desktop_core::multi_agent::{AgentCursorState, AgentInfo, parse_hex_rgb};
use agent_desktop_core::AdapterError;

/// Delay before an idle cursor begins fading out.
pub const IDLE_FADE_START_MS: u64 = 2_000;
/// Duration over which an idle cursor fades from 1.0 down to [`IDLE_MIN_OPACITY`].
pub const IDLE_FADE_DURATION_MS: u64 = 1_500;
/// Minimum resting opacity for an idle cursor before TTL eviction.
pub const IDLE_MIN_OPACITY: f64 = 0.25;

const PILL_HEIGHT: i32 = 22;
const PILL_PADDING_X: i32 = 8;
const PILL_MIN_WIDTH: i32 = 44;
const PILL_MAX_WIDTH: i32 = 180;
const PILL_OFFSET_X: i32 = 16;
const PILL_OFFSET_Y: i32 = 18;
const EDGE_MARGIN: i32 = 6;
const CURSOR_EXTENT_PX: i32 = 44;
const MAX_SURFACE_PIXELS: usize = 16_777_216;

/// Virtual screen bounding box across all connected monitors in physical pixels.
/// `x` and `y` may be negative when a secondary monitor sits left of or above primary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualScreenBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Default for VirtualScreenBounds {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    }
}

/// Screen-space rectangle for an agent's name pill badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PillRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Rendered premultiplied 32bpp BGRA frame ready for `UpdateLayeredWindow`.
#[derive(Debug, Clone)]
pub struct MultiCursorFrame {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
}

impl MultiCursorFrame {
    pub fn empty() -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            width: 0,
            height: 0,
            pixels: Vec::new(),
        }
    }

    /// Reads the premultiplied BGRA pixel at surface-local `(x, y)`.
    pub fn pixel_at(&self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        self.pixels.get(idx).copied()
    }

    fn blend_pixel(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: f64) {
        if alpha <= 0.0 || x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        let Some(dst) = self.pixels.get(idx).copied() else {
            return;
        };
        let sa = alpha.clamp(0.0, 1.0);
        let da = f64::from((dst >> 24) as u8) / 255.0;
        let out_a = sa + da * (1.0 - sa);

        let sr = f64::from(rgb[0]) / 255.0;
        let sg = f64::from(rgb[1]) / 255.0;
        let sb = f64::from(rgb[2]) / 255.0;

        let dr = f64::from(((dst >> 16) & 0xFF) as u8) / 255.0;
        let dg = f64::from(((dst >> 8) & 0xFF) as u8) / 255.0;
        let db = f64::from((dst & 0xFF) as u8) / 255.0;

        let out_r = ((sr * sa + dr * (1.0 - sa)).clamp(0.0, 1.0) * 255.0).round() as u32;
        let out_g = ((sg * sa + dg * (1.0 - sa)).clamp(0.0, 1.0) * 255.0).round() as u32;
        let out_b = ((sb * sa + db * (1.0 - sa)).clamp(0.0, 1.0) * 255.0).round() as u32;
        let out_a_u8 = (out_a.clamp(0.0, 1.0) * 255.0).round() as u32;

        self.pixels[idx] = (out_a_u8 << 24) | (out_r << 16) | (out_g << 8) | out_b;
    }
}

/// Computes cursor opacity based on state and elapsed idle time.
pub fn idle_opacity(state: AgentCursorState, idle_elapsed_ms: u64) -> f64 {
    if state != AgentCursorState::Idle || idle_elapsed_ms <= IDLE_FADE_START_MS {
        return 1.0;
    }
    let past = idle_elapsed_ms.saturating_sub(IDLE_FADE_START_MS);
    let t = (past as f64 / IDLE_FADE_DURATION_MS as f64).clamp(0.0, 1.0);
    1.0 - t * (1.0 - IDLE_MIN_OPACITY)
}

/// Computes an edge-clamped pill badge rectangle inside `bounds`.
///
/// Prefers bottom-right of the cursor hotspot; flips left/above if near the
/// right or bottom edge, and hard-clamps inside `bounds` with [`EDGE_MARGIN`].
pub fn compute_clamped_pill_rect(
    cursor_x: f64,
    cursor_y: f64,
    pill_width: i32,
    pill_height: i32,
    bounds: VirtualScreenBounds,
) -> PillRect {
    let w = pill_width.clamp(PILL_MIN_WIDTH, PILL_MAX_WIDTH);
    let h = pill_height.max(16);

    let cx = cursor_x.round() as i32;
    let cy = cursor_y.round() as i32;

    let max_x = bounds.x + bounds.width - EDGE_MARGIN - w;
    let min_x = bounds.x + EDGE_MARGIN;
    let max_y = bounds.y + bounds.height - EDGE_MARGIN - h;
    let min_y = bounds.y + EDGE_MARGIN;

    let mut x = cx + PILL_OFFSET_X;
    if x > max_x {
        x = cx - w - 10;
    }
    let mut y = cy + PILL_OFFSET_Y;
    if y > max_y {
        y = cy - h - 10;
    }

    let clamped_x = if min_x <= max_x {
        x.clamp(min_x, max_x)
    } else {
        bounds.x
    };
    let clamped_y = if min_y <= max_y {
        y.clamp(min_y, max_y)
    } else {
        bounds.y
    };

    PillRect {
        x: clamped_x,
        y: clamped_y,
        width: w,
        height: h,
    }
}

/// Estimates pill badge width for an agent name.
fn estimate_pill_width(name: &str) -> i32 {
    #[cfg(target_os = "windows")]
    if let Some(measured) = crate::system::cursor_overlay::text::measure_label(name, 13.0) {
        return (measured.ceil() as i32 + PILL_PADDING_X * 2).clamp(PILL_MIN_WIDTH, PILL_MAX_WIDTH);
    }
    let chars = i32::try_from(name.chars().count()).unwrap_or(16);
    (chars * 7 + PILL_PADDING_X * 2).clamp(PILL_MIN_WIDTH, PILL_MAX_WIDTH)
}

/// Renders all active agents into a single premultiplied BGRA [`MultiCursorFrame`]
/// sized to the tight union bounding box of their cursors and pill badges,
/// clamped to `bounds`.
pub fn render_multi_cursor_frame(
    agents: &[AgentInfo],
    bounds: VirtualScreenBounds,
    anim_tick_ms: u64,
) -> MultiCursorFrame {
    if agents.is_empty() || bounds.width <= 0 || bounds.height <= 0 {
        return MultiCursorFrame::empty();
    }

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    let mut layouts: Vec<(&AgentInfo, [u8; 3], PillRect, f64)> = Vec::with_capacity(agents.len());
    for agent in agents {
        let rgb = parse_hex_rgb(&agent.cursor_color).unwrap_or([0x25, 0x63, 0xEB]);
        let pill_w = estimate_pill_width(&agent.agent_name);
        let pill = compute_clamped_pill_rect(agent.x, agent.y, pill_w, PILL_HEIGHT, bounds);
        let opacity = idle_opacity(agent.state, agent.idle_elapsed_ms);

        let cx = agent.x.round() as i32;
        let cy = agent.y.round() as i32;

        min_x = min_x.min(cx - CURSOR_EXTENT_PX).min(pill.x - 4);
        min_y = min_y.min(cy - CURSOR_EXTENT_PX).min(pill.y - 4);
        max_x = max_x.max(cx + CURSOR_EXTENT_PX).max(pill.x + pill.width + 4);
        max_y = max_y.max(cy + CURSOR_EXTENT_PX).max(pill.y + pill.height + 4);

        layouts.push((agent, rgb, pill, opacity));
    }

    let bx0 = min_x.max(bounds.x);
    let by0 = min_y.max(bounds.y);
    let bx1 = max_x.min(bounds.x + bounds.width);
    let by1 = max_y.min(bounds.y + bounds.height);

    let width = bx1 - bx0;
    let height = by1 - by0;
    if width <= 0 || height <= 0 {
        return MultiCursorFrame::empty();
    }

    let Some(pixel_count) = (width as usize).checked_mul(height as usize) else {
        return MultiCursorFrame::empty();
    };
    if pixel_count > MAX_SURFACE_PIXELS {
        return MultiCursorFrame::empty();
    }

    let mut frame = MultiCursorFrame {
        origin_x: bx0,
        origin_y: by0,
        width,
        height,
        pixels: vec![0u32; pixel_count],
    };

    for (agent, rgb, pill, opacity) in layouts {
        let lx = agent.x.round() as i32 - bx0;
        let ly = agent.y.round() as i32 - by0;

        match agent.state {
            AgentCursorState::Clicking => {
                draw_click_ripple(&mut frame, lx, ly, rgb, opacity, anim_tick_ms);
            }
            AgentCursorState::Typing => {
                draw_typing_indicator(&mut frame, lx, ly, rgb, opacity, anim_tick_ms);
            }
            AgentCursorState::WaitingLease => {
                draw_waiting_ring(&mut frame, lx, ly, rgb, opacity, anim_tick_ms);
            }
            AgentCursorState::Moving | AgentCursorState::Idle => {}
        }

        draw_cursor_arrow(&mut frame, lx, ly, rgb, opacity);

        let local_pill = PillRect {
            x: pill.x - bx0,
            y: pill.y - by0,
            width: pill.width,
            height: pill.height,
        };
        draw_pill_badge(&mut frame, local_pill, &agent.agent_name, rgb, opacity);
    }

    frame
}

fn draw_click_ripple(
    frame: &mut MultiCursorFrame,
    cx: i32,
    cy: i32,
    rgb: [u8; 3],
    opacity: f64,
    anim_tick_ms: u64,
) {
    let phase = ((anim_tick_ms % 600) as f64) / 600.0;
    let radius = 6.0 + phase * 20.0;
    let ring_alpha = (1.0 - phase) * 0.75 * opacity;
    draw_ring(frame, cx, cy, radius, 2.2, rgb, ring_alpha);
}

fn draw_waiting_ring(
    frame: &mut MultiCursorFrame,
    cx: i32,
    cy: i32,
    rgb: [u8; 3],
    opacity: f64,
    anim_tick_ms: u64,
) {
    let pulse = 0.45 + 0.35 * (((anim_tick_ms % 1000) as f64 / 1000.0) * std::f64::consts::TAU).sin().abs();
    draw_ring(frame, cx, cy, 14.0, 2.0, rgb, pulse * opacity);
}

fn draw_typing_indicator(
    frame: &mut MultiCursorFrame,
    cx: i32,
    cy: i32,
    rgb: [u8; 3],
    opacity: f64,
    anim_tick_ms: u64,
) {
    let active_dot = (anim_tick_ms / 200) % 3;
    for i in 0..3u64 {
        let dx = cx + 18 + (i as i32) * 6;
        let dy = cy + 6;
        let a = if i == active_dot { 0.95 } else { 0.4 } * opacity;
        draw_filled_circle(frame, dx, dy, 2.2, rgb, a);
    }
}

fn draw_ring(
    frame: &mut MultiCursorFrame,
    cx: i32,
    cy: i32,
    radius: f64,
    thickness: f64,
    rgb: [u8; 3],
    alpha: f64,
) {
    let r_outer = (radius + thickness).ceil() as i32;
    let half_t = thickness * 0.5;
    for dy in -r_outer..=r_outer {
        for dx in -r_outer..=r_outer {
            let dist = ((dx * dx + dy * dy) as f64).sqrt();
            let edge_dist = (dist - radius).abs();
            if edge_dist <= half_t + 0.75 {
                let cov = ((half_t + 0.75 - edge_dist) / 0.75).clamp(0.0, 1.0);
                frame.blend_pixel(cx + dx, cy + dy, rgb, alpha * cov);
            }
        }
    }
}

fn draw_filled_circle(
    frame: &mut MultiCursorFrame,
    cx: i32,
    cy: i32,
    radius: f64,
    rgb: [u8; 3],
    alpha: f64,
) {
    let r = radius.ceil() as i32 + 1;
    for dy in -r..=r {
        for dx in -r..=r {
            let dist = ((dx * dx + dy * dy) as f64).sqrt();
            if dist <= radius + 0.5 {
                let cov = ((radius + 0.5 - dist) / 1.0).clamp(0.0, 1.0);
                frame.blend_pixel(cx + dx, cy + dy, rgb, alpha * cov);
            }
        }
    }
}

/// Draws a classic pointer arrow anchored at hotspot `(hx, hy)` with a crisp
/// white outline and agent-colored interior.
fn draw_cursor_arrow(
    frame: &mut MultiCursorFrame,
    hx: i32,
    hy: i32,
    rgb: [u8; 3],
    opacity: f64,
) {
    // Classic 18px-tall arrow polygon in hotspot-local coordinates.
    const POLY: &[(f64, f64)] = &[
        (0.0, 0.0),
        (0.0, 17.0),
        (4.5, 13.0),
        (7.5, 19.0),
        (10.0, 17.8),
        (7.0, 12.0),
        (12.5, 12.0),
    ];

    for dy in -1..=20 {
        for dx in -1..=14 {
            let px = f64::from(dx) + 0.5;
            let py = f64::from(dy) + 0.5;
            let inside = point_in_polygon(px, py, POLY);
            if inside {
                let edge_dist = min_distance_to_edges(px, py, POLY);
                if edge_dist < 1.3 {
                    frame.blend_pixel(hx + dx, hy + dy, [255, 255, 255], opacity);
                } else {
                    frame.blend_pixel(hx + dx, hy + dy, rgb, opacity);
                }
            } else {
                let edge_dist = min_distance_to_edges(px, py, POLY);
                if edge_dist < 1.0 {
                    let cov = (1.0 - edge_dist).clamp(0.0, 1.0);
                    frame.blend_pixel(hx + dx, hy + dy, [255, 255, 255], opacity * cov);
                }
            }
        }
    }
}

fn draw_pill_badge(
    frame: &mut MultiCursorFrame,
    rect: PillRect,
    label: &str,
    rgb: [u8; 3],
    opacity: f64,
) {
    let radius = (rect.height as f64) * 0.5;
    for y in rect.y..(rect.y + rect.height) {
        for x in rect.x..(rect.x + rect.width) {
            let sd = rounded_rect_sdf(
                f64::from(x) + 0.5,
                f64::from(y) + 0.5,
                f64::from(rect.x),
                f64::from(rect.y),
                f64::from(rect.width),
                f64::from(rect.height),
                radius,
            );
            if sd <= 0.5 {
                let cov = (0.5 - sd).clamp(0.0, 1.0);
                if sd > -1.0 {
                    frame.blend_pixel(x, y, [255, 255, 255], opacity * 0.9 * cov);
                } else {
                    frame.blend_pixel(x, y, rgb, opacity * 0.94 * cov);
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    draw_pill_text_win32(frame, rect, label, opacity);
    #[cfg(not(target_os = "windows"))]
    let _ = label;
}

#[cfg(target_os = "windows")]
fn draw_pill_text_win32(frame: &mut MultiCursorFrame, rect: PillRect, label: &str, opacity: f64) {
    use crate::system::cursor_overlay::dib::Dib;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
        DT_CENTER, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW,
        FW_SEMIBOLD, GdiFlush, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor,
        TRANSPARENT,
    };

    let inset_x = rect.x + 4;
    let inset_y = rect.y + 2;
    let w = rect.width - 8;
    let h = rect.height - 4;
    if w <= 2 || h <= 2 || label.is_empty() {
        return;
    }

    let Some(mut dib) = Dib::create(w, h) else {
        return;
    };
    // Fill scratch DIB with black (0) so white text anti-aliasing luminance gives glyph alpha.
    dib.pixels().fill(0);

    let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
    let font = unsafe {
        CreateFontW(
            -13,
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        )
    };
    if font.is_null() {
        return;
    }

    let text_w: Vec<u16> = label.encode_utf16().collect();
    let mut draw_rect = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    unsafe {
        let prev = SelectObject(dib.dc(), font);
        SetBkMode(dib.dc(), TRANSPARENT as i32);
        SetTextColor(dib.dc(), 0x00FF_FFFF);
        let _ = DrawTextW(
            dib.dc(),
            text_w.as_ptr(),
            i32::try_from(text_w.len()).unwrap_or(0),
            &mut draw_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        GdiFlush();
        SelectObject(dib.dc(), prev);
        DeleteObject(font);
    }

    let src_pixels = dib.pixels();
    for dy in 0..h {
        for dx in 0..w {
            let p = src_pixels[(dy as usize) * (w as usize) + (dx as usize)];
            let lum = ((p >> 16) & 0xFF).max((p >> 8) & 0xFF).max(p & 0xFF);
            if lum > 0 {
                let cov = (f64::from(lum) / 255.0) * opacity;
                frame.blend_pixel(inset_x + dx, inset_y + dy, [255, 255, 255], cov);
            }
        }
    }
}

fn point_in_polygon(px: f64, py: f64, poly: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n.saturating_sub(1);
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let intersects = ((yi > py) != (yj > py))
            && (px < (xj - xi) * (py - yi) / ((yj - yi) + f64::EPSILON) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn min_distance_to_edges(px: f64, py: f64, poly: &[(f64, f64)]) -> f64 {
    let mut best = f64::INFINITY;
    let n = poly.len();
    for i in 0..n {
        let (x1, y1) = poly[i];
        let (x2, y2) = poly[(i + 1) % n];
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 0.0 {
            (((px - x1) * dx + (py - y1) * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let proj_x = x1 + t * dx;
        let proj_y = y1 + t * dy;
        let d = ((px - proj_x).powi(2) + (py - proj_y).powi(2)).sqrt();
        if d < best {
            best = d;
        }
    }
    best
}

fn rounded_rect_sdf(px: f64, py: f64, x: f64, y: f64, w: f64, h: f64, r: f64) -> f64 {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let hx = (w * 0.5 - r).max(0.0);
    let hy = (h * 0.5 - r).max(0.0);
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

/// Queries the Windows Virtual Screen bounds across all monitors in physical pixels.
#[cfg(target_os = "windows")]
pub fn query_virtual_screen_bounds() -> VirtualScreenBounds {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        VirtualScreenBounds::default()
    } else {
        VirtualScreenBounds {
            x,
            y,
            width,
            height,
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn query_virtual_screen_bounds() -> VirtualScreenBounds {
    VirtualScreenBounds::default()
}

/// Handle to a running single-window Win32 Multi-Cursor Click-Through Overlay thread.
pub struct MultiCursorOverlayHandle {
    #[cfg(target_os = "windows")]
    inner: win32::OverlayThread,
}

impl MultiCursorOverlayHandle {
    /// Spawns the dedicated Win32 overlay UI thread and creates the click-through
    /// topmost layered window.
    pub fn start() -> Result<Self, AdapterError> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32::OverlayThread::start()?,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(AdapterError::not_supported("multi_cursor_overlay"))
        }
    }

    /// Pushes a fresh snapshot of all active agents to the overlay renderer.
    pub fn update_agents(&self, agents: Vec<AgentInfo>) {
        #[cfg(target_os = "windows")]
        self.inner.update_agents(agents);
        #[cfg(not(target_os = "windows"))]
        let _ = agents;
    }

    /// Stops the overlay thread and destroys the Win32 layered window.
    pub fn stop(self) {
        drop(self);
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use super::{query_virtual_screen_bounds, render_multi_cursor_frame};
    use crate::system::cursor_overlay::dib::Dib;
    use agent_desktop_core::AdapterError;
    use agent_desktop_core::multi_agent::AgentInfo;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG,
        PM_REMOVE, PeekMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
        UpdateLayeredWindow, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const CLASS_NAME: &str = "AgentDesktopMultiCursorOverlay";
    static REGISTER_CLASS: std::sync::Once = std::sync::Once::new();

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) struct OverlayThread {
        shared_agents: Arc<Mutex<Vec<AgentInfo>>>,
        dirty: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    }

    impl OverlayThread {
        pub(super) fn start() -> Result<Self, AdapterError> {
            let shared_agents = Arc::new(Mutex::new(Vec::<AgentInfo>::new()));
            let dirty = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));

            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), AdapterError>>(1);
            let agents_ref = Arc::clone(&shared_agents);
            let dirty_ref = Arc::clone(&dirty);
            let stop_ref = Arc::clone(&stop);

            let join = thread::Builder::new()
                .name("multi-cursor-overlay".to_owned())
                .spawn(move || {
                    let _ = crate::system::runtime::dpi::ensure_per_monitor_v2();
                    let hwnd = match create_overlay_window() {
                        Ok(h) => {
                            let _ = ready_tx.send(Ok(()));
                            h
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };

                    let start_time = Instant::now();
                    let mut last_present = Instant::now() - Duration::from_millis(100);

                    while !stop_ref.load(Ordering::Acquire) {
                        pump_messages(hwnd);

                        let should_draw = dirty_ref.swap(false, Ordering::AcqRel)
                            || last_present.elapsed() >= Duration::from_millis(33);

                        if should_draw {
                            let snapshot = {
                                let guard = agents_ref
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                guard.clone()
                            };
                            let bounds = query_virtual_screen_bounds();
                            let tick_ms = u64::try_from(start_time.elapsed().as_millis())
                                .unwrap_or(u64::MAX);
                            let frame = render_multi_cursor_frame(&snapshot, bounds, tick_ms);
                            present_frame(hwnd, &frame);
                            last_present = Instant::now();
                        }

                        thread::sleep(Duration::from_millis(12));
                    }

                    unsafe {
                        ShowWindow(hwnd, SW_HIDE);
                        DestroyWindow(hwnd);
                    }
                })
                .map_err(|e| {
                    AdapterError::internal(format!("failed to spawn multi-cursor overlay thread: {e}"))
                })?;

            match ready_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(())) => Ok(Self {
                    shared_agents,
                    dirty,
                    stop,
                    join: Some(join),
                }),
                Ok(Err(e)) => {
                    let _ = join.join();
                    Err(e)
                }
                Err(_) => {
                    stop.store(true, Ordering::Release);
                    let _ = join.join();
                    Err(AdapterError::internal(
                        "multi-cursor overlay window did not initialize within timeout",
                    ))
                }
            }
        }

        pub(super) fn update_agents(&self, agents: Vec<AgentInfo>) {
            let mut guard = self
                .shared_agents
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = agents;
            self.dirty.store(true, Ordering::Release);
        }
    }

    impl Drop for OverlayThread {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
        }
    }

    fn create_overlay_window() -> Result<HWND, AdapterError> {
        REGISTER_CLASS.call_once(|| {
            let class_w = to_wide(CLASS_NAME);
            let mut wc: WNDCLASSEXW = unsafe { std::mem::zeroed() };
            wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
            wc.lpfnWndProc = Some(wnd_proc);
            wc.hInstance = unsafe { GetModuleHandleW(std::ptr::null()) };
            wc.lpszClassName = class_w.as_ptr();
            unsafe { RegisterClassExW(&wc) };
        });

        let class_w = to_wide(CLASS_NAME);
        let title_w = to_wide("agent-desktop multi-cursor overlay");
        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_NOACTIVATE
            | WS_EX_TOOLWINDOW;

        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                class_w.as_ptr(),
                title_w.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(AdapterError::internal(
                "CreateWindowExW failed for multi-cursor overlay",
            ));
        }
        Ok(hwnd)
    }

    fn pump_messages(hwnd: HWND) {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn present_frame(hwnd: HWND, frame: &super::MultiCursorFrame) {
        if frame.width <= 0 || frame.height <= 0 || frame.pixels.is_empty() {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            return;
        }
        let Some(mut dib) = Dib::create(frame.width, frame.height) else {
            return;
        };
        let count = (frame.width as usize) * (frame.height as usize);
        if frame.pixels.len() < count {
            return;
        }
        dib.pixels()[..count].copy_from_slice(&frame.pixels[..count]);

        let pos = POINT {
            x: frame.origin_x,
            y: frame.origin_y,
        };
        let src = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: frame.width,
            cy: frame.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = UpdateLayeredWindow(
                hwnd,
                dib.screen_dc(),
                &pos,
                &size,
                dib.dc(),
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}
