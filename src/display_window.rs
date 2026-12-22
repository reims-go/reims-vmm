//! Zero-external-dependency native Win32 GDI interactive display window for `virtio-gpu` + `virtio-input`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint, InvalidateRect,
    PAINTSTRUCT, SRCCOPY, StretchDIBits,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, IDC_ARROW, LoadCursorW, MSG,
    PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOW, SetWindowLongPtrW, ShowWindow,
    TranslateMessage, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::devices::virtio::gpu::DisplayState;
use crate::devices::virtio::input::{TABLET_ABS_MAX, VirtioInputInjector};

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Maps a Windows `WM_KEYDOWN`/`WM_KEYUP` `lParam` hardware scan code to a Linux `evdev` keycode.
pub fn win32_lparam_to_evdev(lparam: isize) -> Option<u16> {
    let sc = ((lparam >> 16) & 0xFF) as u16;
    let extended = ((lparam >> 24) & 1) != 0;
    if sc == 0 {
        return None;
    }
    if !extended {
        return (sc <= 88).then_some(sc);
    }
    match sc {
        0x1C => Some(96),  // KEY_KPENTER
        0x1D => Some(97),  // KEY_RIGHTCTRL
        0x35 => Some(98),  // KEY_KPSLASH
        0x37 => Some(99),  // KEY_SYSRQ
        0x38 => Some(100), // KEY_RIGHTALT
        0x47 => Some(102), // KEY_HOME
        0x48 => Some(103), // KEY_UP
        0x49 => Some(104), // KEY_PAGEUP
        0x4B => Some(105), // KEY_LEFT
        0x4D => Some(106), // KEY_RIGHT
        0x4F => Some(107), // KEY_END
        0x50 => Some(108), // KEY_DOWN
        0x51 => Some(109), // KEY_PAGEDOWN
        0x52 => Some(110), // KEY_INSERT
        0x53 => Some(111), // KEY_DELETE
        0x5B => Some(125), // KEY_LEFTMETA
        0x5C => Some(126), // KEY_RIGHTMETA
        0x5D => Some(127), // KEY_COMPOSE
        _ => None,
    }
}

/// Scales a window client pixel `(x, y)` inside `(client_w, client_h)` into `0..=TABLET_ABS_MAX`.
pub fn scale_client_to_tablet(x: i32, y: i32, client_w: i32, client_h: i32) -> (u32, u32) {
    let cw = client_w.max(1) as u64;
    let ch = client_h.max(1) as u64;
    let cx = (x.clamp(0, client_w.max(1) - 1) as u64) * u64::from(TABLET_ABS_MAX) / cw;
    let cy = (y.clamp(0, client_h.max(1) - 1) as u64) * u64::from(TABLET_ABS_MAX) / ch;
    (cx as u32, cy as u32)
}

struct WindowState {
    display: Arc<Mutex<DisplayState>>,
    keyboard: Arc<VirtioInputInjector>,
    tablet: Arc<VirtioInputInjector>,
    on_close: Box<dyn FnMut() + Send>,
    bgra: Vec<u8>,
    bgra_w: u32,
    bgra_h: u32,
    last_frame: u64,
    buttons: u8,
    closed: bool,
}

impl WindowState {
    fn sync_frame(&mut self) -> bool {
        let st = self.display.lock().unwrap();
        if st.frame_count == self.last_frame && self.bgra_w == st.width && self.bgra_h == st.height
        {
            return false;
        }
        let w = st.width;
        let h = st.height;
        let expected = (w as usize) * (h as usize) * 4;
        if st.rgba.len() < expected {
            return false;
        }
        self.bgra.resize(expected, 0);
        for (src, dst) in st.rgba[..expected]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(self.bgra.as_chunks_mut::<4>().0.iter_mut())
        {
            dst[0] = src[2]; // B
            dst[1] = src[1]; // G
            dst[2] = src[0]; // R
            dst[3] = 0xFF;
        }
        self.bgra_w = w;
        self.bgra_h = h;
        self.last_frame = st.frame_count;
        true
    }

    fn send_mouse(&self, hwnd: HWND, lparam: LPARAM) {
        let x = (lparam & 0xFFFF) as i16 as i32;
        let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        // SAFETY: `hwnd` is the live window handle and `rect` is valid stack storage.
        unsafe {
            let _ = GetClientRect(hwnd, &mut rect);
        }
        let (tx, ty) = scale_client_to_tablet(x, y, rect.right - rect.left, rect.bottom - rect.top);
        self.tablet.send_pointer(tx, ty, self.buttons);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `ptr` points to the pinned `Box<WindowState>` alive for the entire window loop.
    let state = unsafe { &mut *ptr };

    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe {
                let _ = GetClientRect(hwnd, &mut rect);
            }
            if state.bgra_w > 0 && state.bgra_h > 0 && !state.bgra.is_empty() {
                let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
                bmi.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: state.bgra_w as i32,
                    biHeight: -(state.bgra_h as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                };
                unsafe {
                    StretchDIBits(
                        hdc,
                        0,
                        0,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        0,
                        0,
                        state.bgra_w as i32,
                        state.bgra_h as i32,
                        state.bgra.as_ptr().cast(),
                        &bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
            }
            unsafe {
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_MOUSEMOVE => {
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_LBUTTONDOWN => {
            state.buttons |= 1;
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_LBUTTONUP => {
            state.buttons &= !1;
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_RBUTTONDOWN => {
            state.buttons |= 2;
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_RBUTTONUP => {
            state.buttons &= !2;
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_MBUTTONDOWN => {
            state.buttons |= 4;
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_MBUTTONUP => {
            state.buttons &= !4;
            state.send_mouse(hwnd, lparam);
            0
        }
        WM_MOUSEWHEEL => {
            let wheel_delta = ((wparam >> 16) & 0xFFFF) as i16;
            let steps = i32::from(wheel_delta) / 120;
            if steps != 0 {
                state.tablet.send_scroll(steps);
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if let Some(code) = win32_lparam_to_evdev(lparam) {
                state.keyboard.send_key(code, true);
            }
            0
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if let Some(code) = win32_lparam_to_evdev(lparam) {
                state.keyboard.send_key(code, false);
            }
            0
        }
        WM_CLOSE => {
            (state.on_close)();
            0
        }
        WM_DESTROY => {
            state.closed = true;
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Configuration for [`run_display_window`].
pub struct DisplayWindowConfig {
    pub title: String,
    pub initial_w: u32,
    pub initial_h: u32,
    pub display: Arc<Mutex<DisplayState>>,
    pub keyboard: Arc<VirtioInputInjector>,
    pub tablet: Arc<VirtioInputInjector>,
    pub stop: Arc<AtomicBool>,
    pub on_close: Box<dyn FnMut() + Send>,
}

/// Runs a native Win32 display window pumping `virtio-gpu` frames (~60 Hz) and forwarding
/// keyboard/mouse input to `virtio-input` until `stop` becomes `true`.
pub fn run_display_window(cfg: DisplayWindowConfig) {
    let class_name = to_wide("ReimsVmmDisplayClass");
    let win_title = to_wide(&cfg.title);

    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: cfg.initial_w as i32,
        bottom: cfg.initial_h as i32,
    };
    unsafe {
        let _ = AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, 0);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            win_title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        eprintln!("[reims-vmm] warning: CreateWindowExW failed; running headless");
        return;
    }

    let mut state = Box::new(WindowState {
        display: cfg.display,
        keyboard: cfg.keyboard,
        tablet: cfg.tablet,
        on_close: cfg.on_close,
        bgra: Vec::new(),
        bgra_w: 0,
        bgra_h: 0,
        last_frame: u64::MAX,
        buttons: 0,
        closed: false,
    });
    let state_ptr: *mut WindowState = &mut *state;
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while !cfg.stop.load(Ordering::Acquire) && !state.closed {
        while unsafe { PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if state.sync_frame() {
            unsafe {
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if !state.closed {
            let _ = DestroyWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_win32_scancodes_to_linux_evdev() {
        // Enter (sc=0x1C, non-extended) -> KEY_ENTER (28)
        assert_eq!(win32_lparam_to_evdev(0x1C << 16), Some(28));
        // Arrow Up (sc=0x48, extended) -> KEY_UP (103)
        assert_eq!(win32_lparam_to_evdev((0x48 << 16) | (1 << 24)), Some(103));
        // Space (sc=0x39, non-extended) -> KEY_SPACE (57)
        assert_eq!(win32_lparam_to_evdev(0x39 << 16), Some(57));
        assert_eq!(win32_lparam_to_evdev(0), None);
    }

    #[test]
    fn scales_client_coords_into_tablet_range() {
        assert_eq!(scale_client_to_tablet(0, 0, 1280, 720), (0, 0));
        assert_eq!(scale_client_to_tablet(640, 360, 1280, 720), (16383, 16383));
        let (x, y) = scale_client_to_tablet(1279, 719, 1280, 720);
        assert!(x <= TABLET_ABS_MAX && x > 32700);
        assert!(y <= TABLET_ABS_MAX && y > 32700);
    }
}
