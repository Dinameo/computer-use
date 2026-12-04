use std::collections::HashSet;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Serialize;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetParent, GetWindowLongPtrW, GetWindowTextW,
    GetWindowThreadProcessId, GWLP_USERDATA, IsWindow, MSG, MoveWindow, PostMessageW,
    PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SendMessageW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WNDCLASSW, WS_BORDER, WS_CHILD, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

pub const IDC_SAVE_BTN: usize = 4001;
pub const IDC_BUILD_BTN: usize = 4002;
pub const IDC_RUN_BTN: usize = 4003;
pub const IDC_MOVE_BTN: usize = 4004;
pub const IDC_CHECK_BOX: usize = 4005;
pub const IDC_EDIT_BOX: usize = 4006;
pub const IDC_STATUS_LBL: usize = 4007;
const IDC_DYNAMIC_BASE: usize = 4100;

const BS_AUTOCHECKBOX: u32 = 0x0003;

const MSG_SHIFT_MOVABLE: u32 = WM_APP + 1;
const MSG_RENAME_BUILD: u32 = WM_APP + 2;
const MSG_SPAWN_TEMP_BTN: u32 = WM_APP + 3;
const MSG_DESTROY_CHILD: u32 = WM_APP + 4;

static REGISTER_CLASSES: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FixtureProfile {
    Light,
    Heavy,
}

impl FixtureProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Heavy => "heavy",
        }
    }

    pub fn pane_count(self) -> usize {
        match self {
            Self::Light => 4,
            Self::Heavy => 10,
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct WindowStateData {
    pub status_hwnd: AtomicUsize,
    pub movable_hwnd: AtomicUsize,
    pub build_hwnd: AtomicUsize,
    pub save_clicks: AtomicUsize,
    pub build_clicks: AtomicUsize,
    pub move_clicks: AtomicUsize,
    pub temp_clicks: AtomicUsize,
    pub total_clicks: AtomicUsize,
    pub next_dynamic_id: AtomicUsize,
}

impl WindowStateData {
    fn new() -> Self {
        Self {
            status_hwnd: AtomicUsize::new(0),
            movable_hwnd: AtomicUsize::new(0),
            build_hwnd: AtomicUsize::new(0),
            save_clicks: AtomicUsize::new(0),
            build_clicks: AtomicUsize::new(0),
            move_clicks: AtomicUsize::new(0),
            temp_clicks: AtomicUsize::new(0),
            total_clicks: AtomicUsize::new(0),
            next_dynamic_id: AtomicUsize::new(IDC_DYNAMIC_BASE),
        }
    }
}

unsafe extern "system" fn root_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let control_id = wparam & 0xFFFF;
            let ptr_data =
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowStateData;
            if !ptr_data.is_null() {
                let state = unsafe { &*ptr_data };
                let label = match control_id {
                    IDC_SAVE_BTN => {
                        state.save_clicks.fetch_add(1, Ordering::SeqCst);
                        Some("Save")
                    }
                    IDC_BUILD_BTN => {
                        state.build_clicks.fetch_add(1, Ordering::SeqCst);
                        Some("Build")
                    }
                    IDC_RUN_BTN => Some("Run"),
                    IDC_MOVE_BTN => {
                        state.move_clicks.fetch_add(1, Ordering::SeqCst);
                        None
                    }
                    id if id >= IDC_DYNAMIC_BASE => {
                        state.temp_clicks.fetch_add(1, Ordering::SeqCst);
                        Some("Dynamic")
                    }
                    _ => None,
                };
                if let Some(action_name) = label {
                    let count = state.total_clicks.fetch_add(1, Ordering::SeqCst) + 1;
                    let status_hwnd = state.status_hwnd.load(Ordering::SeqCst) as HWND;
                    if !status_hwnd.is_null() {
                        let txt = wide(&format!("Status: {action_name}#{count}"));
                        unsafe { SetWindowTextW(status_hwnd, txt.as_ptr()) };
                    }
                }
            }
            0
        }
        MSG_SHIFT_MOVABLE => {
            let ptr_data =
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowStateData;
            if !ptr_data.is_null() {
                let state = unsafe { &*ptr_data };
                let movable = state.movable_hwnd.load(Ordering::SeqCst) as HWND;
                if !movable.is_null() {
                    let dx = wparam as i32;
                    let dy = lparam as i32;
                    unsafe { MoveWindow(movable, dx, dy, 84, 28, 1) };
                }
            }
            1
        }
        MSG_RENAME_BUILD => {
            let ptr_data =
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowStateData;
            if !ptr_data.is_null() {
                let state = unsafe { &*ptr_data };
                let build_hwnd = state.build_hwnd.load(Ordering::SeqCst) as HWND;
                if !build_hwnd.is_null() {
                    let name_ptr = lparam as *const u16;
                    if !name_ptr.is_null() {
                        unsafe { SetWindowTextW(build_hwnd, name_ptr) };
                    }
                }
            }
            1
        }
        MSG_SPAWN_TEMP_BTN => {
            let ptr_data =
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowStateData;
            let parent = wparam as HWND;
            let name_ptr = lparam as *const u16;
            if ptr_data.is_null() || parent.is_null() || name_ptr.is_null() {
                return 0;
            }
            let state = unsafe { &*ptr_data };
            let child_id = state.next_dynamic_id.fetch_add(1, Ordering::SeqCst);
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            let btn_cls = wide("BUTTON");
            let child = unsafe {
                CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    name_ptr,
                    WS_CHILD | WS_VISIBLE,
                    290,
                    48,
                    120,
                    28,
                    parent,
                    child_id as _,
                    hinstance,
                    ptr::null(),
                )
            };
            child as isize
        }
        MSG_DESTROY_CHILD => {
            let target = wparam as HWND;
            if !target.is_null() && unsafe { IsWindow(target) } != 0 {
                unsafe { DestroyWindow(target) };
                1
            } else {
                0
            }
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn pane_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_COMMAND {
        let parent = unsafe { GetParent(hwnd) };
        if !parent.is_null() {
            return unsafe { SendMessageW(parent, msg, wparam, lparam) };
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_classes_registered() {
    REGISTER_CLASSES.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(ptr::null());
        let root_class = wide("CuP3BenchRootWindow");
        let root_wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(root_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: root_class.as_ptr(),
        };
        RegisterClassW(&root_wc);

        let pane_class = wide("CuP3BenchRegionPane");
        let pane_wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(pane_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: pane_class.as_ptr(),
        };
        RegisterClassW(&pane_wc);
    });
}

#[derive(Debug, Clone, Copy)]
pub struct FixtureHandles {
    pub root: usize,
    pub tid: u32,
    pub pane0: usize,
    pub save_btn: usize,
    pub build_btn: usize,
    pub movable_btn: usize,
    pub checkbox: usize,
    pub edit: usize,
    pub status_label: usize,
}

struct StaComGuard(bool);

impl StaComGuard {
    unsafe fn initialize() -> Result<Self, i32> {
        // S_OK (0) and S_FALSE (1) both require a matching CoUninitialize call.
        let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        if hr == 0 || hr == 1 {
            Ok(Self(true))
        } else {
            Err(hr)
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

pub struct FixtureWindow {
    pub handles: FixtureHandles,
    pub title: String,
    pub state: Box<WindowStateData>,
    stop: Arc<AtomicBool>,
    gui_thread: Option<JoinHandle<()>>,
}

impl FixtureWindow {
    pub fn spawn(
        title: &str,
        x: i32,
        y: i32,
        profile: FixtureProfile,
        headed_physical: bool,
    ) -> Result<Self, String> {
        ensure_classes_registered();
        let state = Box::new(WindowStateData::new());
        let state_addr = (&*state as *const WindowStateData) as usize;
        let title_owned = title.to_string();
        let title_thread = title_owned.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel::<Result<FixtureHandles, String>>();

        let thread_name = format!("p3-bench-sta-{}", title_thread.replace('\0', ""));
        let gui_thread = thread::Builder::new()
            .name(thread_name)
            .spawn(move || unsafe {
                let _sta_com = match StaComGuard::initialize() {
                    Ok(guard) => guard,
                    Err(hr) => {
                        let _ = tx.send(Err(format!(
                            "CoInitializeEx(COINIT_APARTMENTTHREADED) failed: HRESULT 0x{hr:08X}"
                        )));
                        return;
                    }
                };
                let hinstance = GetModuleHandleW(ptr::null());
                let root_cls = wide("CuP3BenchRootWindow");
                let pane_cls = wide("CuP3BenchRegionPane");
                let btn_cls = wide("BUTTON");
                let edit_cls = wide("EDIT");
                let static_cls = wide("STATIC");

                let (win_w, win_h) = match profile {
                    FixtureProfile::Light => (480, 320),
                    FixtureProfile::Heavy => (560, 480),
                };
                let ex_style = if headed_physical { 0 } else { WS_EX_NOACTIVATE };
                let style = if headed_physical {
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE
                } else {
                    WS_OVERLAPPEDWINDOW
                };

                let wtitle = wide(&title_thread);
                let root = CreateWindowExW(
                    ex_style,
                    root_cls.as_ptr(),
                    wtitle.as_ptr(),
                    style,
                    x,
                    y,
                    win_w,
                    win_h,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if root.is_null() {
                    let _ = tx.send(Err("CreateWindowExW failed for root fixture window".into()));
                    return;
                }
                let tid = GetWindowThreadProcessId(root, ptr::null_mut());
                if tid == 0 {
                    DestroyWindow(root);
                    let _ = tx.send(Err("GetWindowThreadProcessId returned 0 for fixture window".into()));
                    return;
                }
                SetWindowLongPtrW(root, GWLP_USERDATA, state_addr as isize);

                let pane_count = profile.pane_count();
                let mut pane_handles = Vec::with_capacity(pane_count);
                for p in 0..pane_count {
                    let pane_title = wide(&format!("Pane {p}"));
                    let (py, ph) = match profile {
                        FixtureProfile::Light => (8 + (p as i32) * 68, 64),
                        FixtureProfile::Heavy => {
                            if p == 0 {
                                (6, 66)
                            } else {
                                (74 + ((p as i32) - 1) * 38, 36)
                            }
                        }
                    };
                    let pane = CreateWindowExW(
                        0,
                        pane_cls.as_ptr(),
                        pane_title.as_ptr(),
                        WS_CHILD | WS_VISIBLE,
                        8,
                        py,
                        win_w - 32,
                        ph,
                        root,
                        ptr::null_mut(),
                        hinstance,
                        ptr::null(),
                    );
                    if pane.is_null() {
                        DestroyWindow(root);
                        let _ = tx.send(Err(format!("CreateWindowExW failed for Pane {p}")));
                        return;
                    }
                    pane_handles.push(pane);
                }

                let pane0 = pane_handles[0];
                let save_btn = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    wide("Save").as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    4,
                    4,
                    66,
                    26,
                    pane0,
                    IDC_SAVE_BTN as _,
                    hinstance,
                    ptr::null(),
                );
                let build_btn = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    wide("Build").as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    74,
                    4,
                    66,
                    26,
                    pane0,
                    IDC_BUILD_BTN as _,
                    hinstance,
                    ptr::null(),
                );
                let run_btn = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    wide("Run").as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    144,
                    4,
                    66,
                    26,
                    pane0,
                    IDC_RUN_BTN as _,
                    hinstance,
                    ptr::null(),
                );
                let movable_btn = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    wide("Movable").as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    214,
                    4,
                    72,
                    26,
                    pane0,
                    IDC_MOVE_BTN as _,
                    hinstance,
                    ptr::null(),
                );
                let checkbox = CreateWindowExW(
                    0,
                    btn_cls.as_ptr(),
                    wide("Auto-Verify").as_ptr(),
                    WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                    290,
                    4,
                    120,
                    26,
                    pane0,
                    IDC_CHECK_BOX as _,
                    hinstance,
                    ptr::null(),
                );
                let edit = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    wide("ready").as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_BORDER,
                    4,
                    34,
                    210,
                    26,
                    pane0,
                    IDC_EDIT_BOX as _,
                    hinstance,
                    ptr::null(),
                );
                let status_label = CreateWindowExW(
                    0,
                    static_cls.as_ptr(),
                    wide("Idle").as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    220,
                    34,
                    200,
                    26,
                    pane0,
                    IDC_STATUS_LBL as _,
                    hinstance,
                    ptr::null(),
                );

                if save_btn.is_null()
                    || build_btn.is_null()
                    || run_btn.is_null()
                    || movable_btn.is_null()
                    || checkbox.is_null()
                    || edit.is_null()
                    || status_label.is_null()
                {
                    DestroyWindow(root);
                    let _ = tx.send(Err("CreateWindowExW failed for Pane 0 core controls".into()));
                    return;
                }

                // Populate remaining interactive controls across panes so UIA control counts
                // match Light (~25 total controls) or Heavy (~304 total controls).
                let extra_ok = match profile {
                    FixtureProfile::Light => {
                        let counts = [0usize, 5, 5, 4];
                        let mut ok = true;
                        for (p_idx, &cnt) in counts.iter().enumerate() {
                            let parent = pane_handles[p_idx];
                            for c_idx in 0..cnt {
                                let is_chk = c_idx + 1 == cnt;
                                let style = if is_chk {
                                    WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX
                                } else {
                                    WS_CHILD | WS_VISIBLE
                                };
                                let label = if is_chk {
                                    format!("P{p_idx}-Chk-{c_idx}")
                                } else {
                                    format!("P{p_idx}-Btn-{c_idx}")
                                };
                                let h = CreateWindowExW(
                                    0,
                                    btn_cls.as_ptr(),
                                    wide(&label).as_ptr(),
                                    style,
                                    4 + (c_idx as i32) * 84,
                                    8,
                                    80,
                                    26,
                                    parent,
                                    ptr::null_mut(),
                                    hinstance,
                                    ptr::null(),
                                );
                                if h.is_null() {
                                    ok = false;
                                    break;
                                }
                            }
                            if !ok {
                                break;
                            }
                        }
                        ok
                    }
                    FixtureProfile::Heavy => {
                        let mut ok = true;
                        for (p_idx, &parent) in pane_handles.iter().enumerate() {
                            let start_slot = if p_idx == 0 { 6 } else { 0 };
                            for c_idx in start_slot..30 {
                                let (cls_ptr, style, label) = if c_idx % 10 == 9 {
                                    (
                                        edit_cls.as_ptr(),
                                        WS_CHILD | WS_VISIBLE | WS_BORDER,
                                        format!("H-P{p_idx}-Edit-{c_idx}"),
                                    )
                                } else if c_idx % 5 == 4 {
                                    (
                                        btn_cls.as_ptr(),
                                        WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
                                        format!("H-P{p_idx}-Chk-{c_idx}"),
                                    )
                                } else {
                                    (
                                        btn_cls.as_ptr(),
                                        WS_CHILD | WS_VISIBLE,
                                        format!("H-P{p_idx}-Btn-{c_idx}"),
                                    )
                                };
                                let col = c_idx % 10;
                                let row = c_idx / 10;
                                let y_off = if p_idx == 0 { 36 + row * 10 } else { 2 + row * 10 };
                                let h = CreateWindowExW(
                                    0,
                                    cls_ptr,
                                    wide(&label).as_ptr(),
                                    style,
                                    2 + col * 50,
                                    y_off,
                                    48,
                                    9,
                                    parent,
                                    ptr::null_mut(),
                                    hinstance,
                                    ptr::null(),
                                );
                                if h.is_null() {
                                    ok = false;
                                    break;
                                }
                            }
                            if !ok {
                                break;
                            }
                        }
                        ok
                    }
                };
                if !extra_ok {
                    DestroyWindow(root);
                    let _ = tx.send(Err("CreateWindowExW failed for fixture filler controls".into()));
                    return;
                }

                let state_ref = &*(state_addr as *const WindowStateData);
                state_ref
                    .status_hwnd
                    .store(status_label as usize, Ordering::SeqCst);
                state_ref
                    .movable_hwnd
                    .store(movable_btn as usize, Ordering::SeqCst);
                state_ref
                    .build_hwnd
                    .store(build_btn as usize, Ordering::SeqCst);

                if !headed_physical {
                    ShowWindow(root, SW_SHOWNOACTIVATE);
                }

                let _ = tx.send(Ok(FixtureHandles {
                    root: root as usize,
                    tid,
                    pane0: pane0 as usize,
                    save_btn: save_btn as usize,
                    build_btn: build_btn as usize,
                    movable_btn: movable_btn as usize,
                    checkbox: checkbox as usize,
                    edit: edit as usize,
                    status_label: status_label as usize,
                }));

                let mut msg: MSG = std::mem::zeroed();
                while !stop_thread.load(Ordering::Acquire) {
                    let got = GetMessageW(&mut msg, ptr::null_mut(), 0, 0);
                    if got <= 0 {
                        break;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if IsWindow(root) != 0 {
                    DestroyWindow(root);
                }
            })
            .map_err(|e| format!("failed to spawn Win32 fixture thread: {e}"))?;

        let handles = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "Win32 fixture GUI thread timed out creating window".to_owned())??;

        Ok(Self {
            handles,
            title: title_owned,
            state,
            stop,
            gui_thread: Some(gui_thread),
        })
    }

    pub fn hwnd_u64(&self) -> u64 {
        self.handles.root as u64
    }

    pub fn tid(&self) -> u32 {
        self.handles.tid
    }

    pub fn set_edit_text(&self, value: &str) {
        let w = wide(value);
        unsafe { SetWindowTextW(self.handles.edit as HWND, w.as_ptr()) };
    }

    pub fn read_edit_text(&self) -> String {
        let mut buf = [0u16; 512];
        let written = unsafe {
            GetWindowTextW(
                self.handles.edit as HWND,
                buf.as_mut_ptr(),
                buf.len() as i32,
            )
        };
        String::from_utf16_lossy(&buf[..written.max(0) as usize])
    }

    pub fn shift_movable(&self, x: i32, y: i32) {
        unsafe {
            SendMessageW(
                self.handles.root as HWND,
                MSG_SHIFT_MOVABLE,
                x as usize,
                y as isize,
            );
        }
    }

    pub fn rename_build(&self, new_name: &str) {
        let w = wide(new_name);
        unsafe {
            SendMessageW(
                self.handles.root as HWND,
                MSG_RENAME_BUILD,
                0,
                w.as_ptr() as isize,
            );
        }
    }

    pub fn spawn_temp_button(&self, name: &str) -> Result<usize, String> {
        let w = wide(name);
        let hwnd = unsafe {
            SendMessageW(
                self.handles.root as HWND,
                MSG_SPAWN_TEMP_BTN,
                self.handles.pane0,
                w.as_ptr() as isize,
            )
        };
        if hwnd <= 0 {
            Err("failed to spawn temporary Win32 child button".to_owned())
        } else {
            Ok(hwnd as usize)
        }
    }

    pub fn destroy_child_control(&self, child_hwnd: usize) -> bool {
        let res = unsafe {
            SendMessageW(
                self.handles.root as HWND,
                MSG_DESTROY_CHILD,
                child_hwnd,
                0,
            )
        };
        res != 0
    }
}

impl Drop for FixtureWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            PostMessageW(self.handles.root as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(handle) = self.gui_thread.take() {
            let _ = handle.join();
        }
    }
}

pub fn count_distinct_window_tids(hwnds: &[usize]) -> usize {
    let mut tids = HashSet::with_capacity(hwnds.len());
    for &hwnd in hwnds {
        if hwnd == 0 {
            continue;
        }
        let tid = unsafe { GetWindowThreadProcessId(hwnd as HWND, ptr::null_mut()) };
        if tid != 0 {
            tids.insert(tid);
        }
    }
    tids.len()
}

pub struct FixtureFleet {
    pub windows: Vec<FixtureWindow>,
    tracked_hwnds: Vec<usize>,
    tracked_tids: Vec<u32>,
}

impl FixtureFleet {
    pub fn spawn(
        count: usize,
        profile: FixtureProfile,
        label: &str,
        headed_physical: bool,
    ) -> Result<Self, String> {
        let mut windows = Vec::with_capacity(count);
        let mut tracked_hwnds = Vec::with_capacity(count);
        let mut tracked_tids = Vec::with_capacity(count);
        for i in 0..count {
            let col = (i % 4) as i32;
            let row = (i / 4) as i32;
            let x = 24 + col * 240;
            let y = 36 + row * 180;
            let title = format!("CU-P3-{label}-W{}", i + 1);
            let win = FixtureWindow::spawn(&title, x, y, profile, headed_physical)?;
            tracked_hwnds.push(win.handles.root);
            tracked_tids.push(win.handles.tid);
            windows.push(win);
        }
        thread::sleep(Duration::from_millis(80));
        let distinct: HashSet<u32> = tracked_tids.iter().copied().collect();
        if distinct.len() != count {
            return Err(format!(
                "Multi-TID STA fixture invariant violated: expected {count} distinct TIDs, got {}",
                distinct.len()
            ));
        }
        Ok(Self {
            windows,
            tracked_hwnds,
            tracked_tids,
        })
    }

    pub fn hwnds(&self) -> Vec<usize> {
        self.tracked_hwnds.clone()
    }

    pub fn distinct_tids(&self) -> usize {
        self.tracked_tids.iter().copied().collect::<HashSet<u32>>().len()
    }
}

pub fn verify_all_destroyed(hwnds: &[usize]) -> bool {
    hwnds
        .iter()
        .all(|&h| unsafe { IsWindow(h as HWND) } == 0)
}

pub struct HeadlessSafetyProbe {
    initial_cursor: POINT,
    initial_fg: isize,
}

impl HeadlessSafetyProbe {
    pub fn capture() -> Self {
        let mut initial_cursor = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut initial_cursor);
        }
        let initial_fg = unsafe { GetForegroundWindow() } as isize;
        Self {
            initial_cursor,
            initial_fg,
        }
    }

    pub fn check_against(&self, tracked_hwnds: &[usize]) -> (bool, bool) {
        let mut now_cursor = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut now_cursor);
        }
        let now_fg = unsafe { GetForegroundWindow() } as isize;
        let mouse_moved =
            now_cursor.x != self.initial_cursor.x || now_cursor.y != self.initial_cursor.y;
        let focus_stolen_by_fixture = tracked_hwnds
            .iter()
            .any(|&h| h as isize == now_fg && now_fg != self.initial_fg);
        (mouse_moved, focus_stolen_by_fixture)
    }
}
