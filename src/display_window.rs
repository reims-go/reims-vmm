//! Zero-external-dependency native Win32 GDI interactive display window for `virtio-gpu` + `virtio-input`.
//!
//! Design notes for buttery-smooth responsiveness even when guest vCPUs are saturated:
//! - Uses standard blocking `GetMessageW(..., NULL, 0, 0)` + `WM_TIMER` (16 ms) so titlebar drag,
//!   resize, clicks, and key events have 0 ms artificial sleep latency and keep painting during drag.
//! - All `VirtioInputInjector` calls are dispatched asynchronously on a dedicated input worker thread
//!   with mouse-move coalescing so `wnd_proc` NEVER contends on VM/PCI/IOAPIC locks.
//! - Framebuffer sync uses `try_lock()` and converts RGBA->BGRA outside the display mutex.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint, HALFTONE,
    InvalidateRect, PAINTSTRUCT, SRCCOPY, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostQuitMessage, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::devices::virtio::gpu::DisplayState;
use crate::devices::virtio::input::{TABLET_ABS_MAX, VirtioInputInjector};

const REFRESH_TIMER_ID: usize = 1;
const REFRESH_INTERVAL_MS: u32 = 16;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn enable_per_monitor_dpi_awareness() {
    type SetDpiCtxFn = unsafe extern "system" fn(isize) -> i32;
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    let user32 = to_wide("user32.dll");
    unsafe {
        let hmod = GetModuleHandleW(user32.as_ptr());
        if hmod.is_null() {
            return;
        }
        let proc = GetProcAddress(hmod, c"SetProcessDpiAwarenessContext".as_ptr().cast());
        if let Some(f) = proc {
            let set_dpi: SetDpiCtxFn = std::mem::transmute(f);
            let _ = set_dpi(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }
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

#[derive(Clone, Copy)]
enum UiInputEvent {
    Pointer { x: u32, y: u32, buttons: u8 },
    Scroll(i32),
    Key { code: u16, pressed: bool },
}

/// Non-blocking input mailbox with move-coalescing so the Win32 UI thread never stalls.
struct AsyncInputQueue {
    inner: Mutex<InputQueueInner>,
    cv: Condvar,
}

struct InputQueueInner {
    queue: VecDeque<UiInputEvent>,
    closed: bool,
}

impl AsyncInputQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(InputQueueInner {
                queue: VecDeque::with_capacity(64),
                closed: false,
            }),
            cv: Condvar::new(),
        })
    }

    fn push(&self, ev: UiInputEvent) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        // Coalesce consecutive pointer moves with identical button mask to prevent queue storms.
        if let UiInputEvent::Pointer { buttons, .. } = ev
            && let Some(UiInputEvent::Pointer {
                buttons: last_buttons,
                ..
            }) = inner.queue.back()
            && *last_buttons == buttons
        {
            inner.queue.pop_back();
        }
        if inner.queue.len() >= 128 {
            inner.queue.pop_front();
        }
        inner.queue.push_back(ev);
        self.cv.notify_one();
    }

    fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        self.cv.notify_all();
    }

    fn pop_blocking(&self) -> Option<UiInputEvent> {
        let mut inner = self.inner.lock().unwrap();
        loop {
            if let Some(ev) = inner.queue.pop_front() {
                return Some(ev);
            }
            if inner.closed {
                return None;
            }
            inner = self.cv.wait(inner).unwrap();
        }
    }
}

struct WindowState {
    display: Arc<Mutex<DisplayState>>,
    input: Arc<AsyncInputQueue>,
    stop: Arc<AtomicBool>,
    on_close: Box<dyn FnMut() + Send>,
    rgba_scratch: Vec<u8>,
    bgra: Vec<u8>,
    bgra_w: u32,
    bgra_h: u32,
    last_frame: u64,
    buttons: u8,
    closed: bool,
}

impl WindowState {
    fn sync_frame(&mut self) -> bool {
        let (w, h, frame_count) = {
            let Ok(st) = self.display.try_lock() else {
                return false;
            };
            if st.frame_count == self.last_frame
                && self.bgra_w == st.width
                && self.bgra_h == st.height
            {
                return false;
            }
            let expected = (st.width as usize) * (st.height as usize) * 4;
            if st.rgba.len() < expected {
                return false;
            }
            self.rgba_scratch.clear();
            self.rgba_scratch.extend_from_slice(&st.rgba[..expected]);
            (st.width, st.height, st.frame_count)
        };

        let expected = (w as usize) * (h as usize) * 4;
        self.bgra.resize(expected, 0);
        for (src, dst) in self.rgba_scratch[..expected]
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
        self.last_frame = frame_count;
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
        self.input.push(UiInputEvent::Pointer {
            x: tx,
            y: ty,
            buttons: self.buttons,
        });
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
        WM_ERASEBKGND => 1,
        WM_TIMER if wparam == REFRESH_TIMER_ID => {
            if state.stop.load(Ordering::Acquire) {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return 0;
            }
            if state.sync_frame() {
                unsafe {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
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
                    let _ = SetStretchBltMode(hdc, HALFTONE);
                    let _ = SetBrushOrgEx(hdc, 0, 0, std::ptr::null_mut());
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
            // Only forward move events when dragging or hovering inside client area.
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
                state.input.push(UiInputEvent::Scroll(steps));
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if let Some(code) = win32_lparam_to_evdev(lparam) {
                state.input.push(UiInputEvent::Key {
                    code,
                    pressed: true,
                });
            }
            0
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if let Some(code) = win32_lparam_to_evdev(lparam) {
                state.input.push(UiInputEvent::Key {
                    code,
                    pressed: false,
                });
            }
            0
        }
        WM_CLOSE => {
            (state.on_close)();
            0
        }
        WM_DESTROY => {
            state.closed = true;
            unsafe {
                let _ = KillTimer(hwnd, REFRESH_TIMER_ID);
                PostQuitMessage(0);
            }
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
/// keyboard/mouse input asynchronously to `virtio-input` until `stop` becomes `true`.
pub fn run_display_window(cfg: DisplayWindowConfig) {
    let input_queue = AsyncInputQueue::new();
    let worker_q = Arc::clone(&input_queue);
    let worker_kb = Arc::clone(&cfg.keyboard);
    let worker_tab = Arc::clone(&cfg.tablet);
    let input_worker = std::thread::spawn(move || {
        while let Some(ev) = worker_q.pop_blocking() {
            match ev {
                UiInputEvent::Pointer { x, y, buttons } => worker_tab.send_pointer(x, y, buttons),
                UiInputEvent::Scroll(delta) => worker_tab.send_scroll(delta),
                UiInputEvent::Key { code, pressed } => worker_kb.send_key(code, pressed),
            }
        }
    });

    // Opt into Per-Monitor V2 DPI awareness so Windows DWM does not bitmap-upscale the window.
    enable_per_monitor_dpi_awareness();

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

    // Prefer native 1:1 physical pixel size for razor-sharp rendering; only downscale if the
    // framebuffer exceeds 85% of the primary monitor's physical resolution.
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);
    let max_w = (screen_w * 85) / 100;
    let max_h = (screen_h * 85) / 100;
    let mut client_w = cfg.initial_w as i32;
    let mut client_h = cfg.initial_h as i32;
    if client_w > max_w || client_h > max_h {
        let sx = f64::from(max_w) / f64::from(client_w.max(1));
        let sy = f64::from(max_h) / f64::from(client_h.max(1));
        let scale = sx.min(sy).min(1.0);
        client_w = ((f64::from(client_w) * scale).round() as i32).max(480);
        client_h = ((f64::from(client_h) * scale).round() as i32).max(320);
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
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
        input_queue.close();
        let _ = input_worker.join();
        return;
    }

    let mut state = Box::new(WindowState {
        display: cfg.display,
        input: Arc::clone(&input_queue),
        stop: Arc::clone(&cfg.stop),
        on_close: cfg.on_close,
        rgba_scratch: Vec::new(),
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
        let _ = SetTimer(hwnd, REFRESH_TIMER_ID, REFRESH_INTERVAL_MS, None);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if !state.closed {
            let _ = KillTimer(hwnd, REFRESH_TIMER_ID);
            let _ = DestroyWindow(hwnd);
        }
    }
    input_queue.close();
    let _ = input_worker.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_win32_scancodes_to_linux_evdev() {
        assert_eq!(win32_lparam_to_evdev(0x1C << 16), Some(28));
        assert_eq!(win32_lparam_to_evdev((0x48 << 16) | (1 << 24)), Some(103));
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
