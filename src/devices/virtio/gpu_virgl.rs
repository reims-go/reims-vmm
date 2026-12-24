//! VirGL 3D backend for `virtio-gpu`: guest OpenGL command streams rendered on the host GPU by
//! `libvirglrenderer-1.dll`, loaded at runtime so the executable never links against it.
//!
//! Everything here runs on the GPU worker thread, which owns a hidden window and one *base* WGL
//! context that lives as long as the backend. virglrenderer asks for further contexts through
//! callbacks; they always join the base context's share group, never that of a context the guest
//! may already have destroyed. The base context is also used to read scanout textures back, so
//! virglrenderer's own GL state is left untouched.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GetLastError, HMODULE, HWND};
use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
use windows_sys::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE,
    PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LOAD_WITH_ALTERED_SEARCH_PATH,
    LoadLibraryExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_OWNDC, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, WNDCLASSW, WS_POPUP,
};

use super::gpu::*;
use crate::memory::GuestRam;

const VIRGL_DLL: &str = "libvirglrenderer-1.dll";

const CAPSET_VIRGL: u32 = 1;
const CAPSET_VIRGL2: u32 = 2;

/// `virgl_renderer_resource_{create_args,info}.flags`: guest row 0 is the *last* GL texture row.
/// Without it guest row 0 is GL row 0.
const RESOURCE_FLAG_Y_0_TOP: u32 = 1 << 0;
const PIPE_TEXTURE_2D: u32 = 2;
const BIND_RENDER_TARGET: u32 = 1 << 1;

// ---------------------------------------------------------------------------------------------
// virglrenderer C API (virglrenderer.h)

#[repr(C)]
struct Iovec {
    base: *mut c_void,
    len: usize,
}

#[repr(C)]
struct VirglBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

#[repr(C)]
struct ResourceCreateArgs {
    handle: u32,
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct ResourceInfo {
    handle: u32,
    virgl_format: u32,
    width: u32,
    height: u32,
    depth: u32,
    flags: u32,
    tex_id: u32,
    stride: u32,
    drm_fourcc: c_int,
    fd: c_int,
}

#[repr(C)]
struct GlCtxParam {
    version: c_int,
    shared: u8,
    major_ver: c_int,
    minor_ver: c_int,
    compat_ctx: c_int,
}

type GlContext = *mut c_void;

/// `struct virgl_renderer_callbacks`, version 1 (later members stay null).
#[repr(C)]
struct RendererCallbacks {
    version: c_int,
    write_fence: unsafe extern "C" fn(*mut c_void, u32),
    create_gl_context: unsafe extern "C" fn(*mut c_void, c_int, *mut GlCtxParam) -> GlContext,
    destroy_gl_context: unsafe extern "C" fn(*mut c_void, GlContext),
    make_current: unsafe extern "C" fn(*mut c_void, c_int, GlContext) -> c_int,
    later_versions: [*const c_void; 4],
}

// SAFETY: the table is immutable and only holds function pointers.
unsafe impl Sync for RendererCallbacks {}

static CALLBACKS: RendererCallbacks = RendererCallbacks {
    version: 1,
    write_fence: cb_write_fence,
    create_gl_context: cb_create_gl_context,
    destroy_gl_context: cb_destroy_gl_context,
    make_current: cb_make_current,
    later_versions: [null(); 4],
};

macro_rules! dll_api {
    ($(#[$m:meta])* struct $name:ident ($abi:literal) {
        $($field:ident = $sym:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*
    }) => {
        $(#[$m])*
        struct $name { $($field: unsafe extern $abi fn($($arg),*) $(-> $ret)?,)* }

        impl $name {
            /// Resolves every entry point through `lookup`.
            ///
            /// # Safety
            /// `lookup` must return addresses of functions with the declared signatures.
            unsafe fn load(lookup: impl Fn(&CStr) -> *const c_void) -> Result<Self, String> {
                Ok(Self { $($field: {
                    let p = lookup($sym);
                    if p.is_null() {
                        return Err(format!("missing entry point {}", $sym.to_string_lossy()));
                    }
                    // SAFETY: non-null, and the caller vouches for the signature.
                    unsafe {
                        std::mem::transmute::<
                            *const c_void,
                            unsafe extern $abi fn($($arg),*) $(-> $ret)?,
                        >(p)
                    }
                },)* })
            }
        }
    };
}

dll_api! {
    struct VirglApi("C") {
        init = c"virgl_renderer_init": fn(*mut c_void, c_int, *const RendererCallbacks) -> c_int;
        cleanup = c"virgl_renderer_cleanup": fn(*mut c_void);
        reset = c"virgl_renderer_reset": fn();
        poll = c"virgl_renderer_poll": fn();
        force_ctx_0 = c"virgl_renderer_force_ctx_0": fn();
        get_cap_set = c"virgl_renderer_get_cap_set": fn(u32, *mut u32, *mut u32);
        fill_caps = c"virgl_renderer_fill_caps": fn(u32, u32, *mut c_void);
        context_create = c"virgl_renderer_context_create": fn(u32, u32, *const c_char) -> c_int;
        context_destroy = c"virgl_renderer_context_destroy": fn(u32);
        ctx_attach_resource = c"virgl_renderer_ctx_attach_resource": fn(c_int, c_int);
        ctx_detach_resource = c"virgl_renderer_ctx_detach_resource": fn(c_int, c_int);
        resource_create = c"virgl_renderer_resource_create":
            fn(*mut ResourceCreateArgs, *mut Iovec, u32) -> c_int;
        resource_unref = c"virgl_renderer_resource_unref": fn(u32);
        resource_attach_iov = c"virgl_renderer_resource_attach_iov":
            fn(c_int, *mut Iovec, c_int) -> c_int;
        resource_detach_iov = c"virgl_renderer_resource_detach_iov":
            fn(c_int, *mut *mut Iovec, *mut c_int);
        resource_get_info = c"virgl_renderer_resource_get_info":
            fn(c_int, *mut ResourceInfo) -> c_int;
        // Parameters: res, ctx, level, stride, layer_stride, box, offset, iov, iov_count
        transfer_read_iov = c"virgl_renderer_transfer_read_iov":
            fn(u32, u32, u32, u32, u32, *mut VirglBox, u64, *mut Iovec, c_int) -> c_int;
        transfer_write_iov = c"virgl_renderer_transfer_write_iov":
            fn(u32, u32, c_int, u32, u32, *mut VirglBox, u64, *mut Iovec, u32) -> c_int;
        submit_cmd = c"virgl_renderer_submit_cmd": fn(*mut c_void, c_int, c_int) -> c_int;
        create_fence = c"virgl_renderer_create_fence": fn(c_int, u32) -> c_int;
        set_log_callback = c"virgl_set_log_callback":
            fn(unsafe extern "C" fn(c_int, *const c_char, *mut c_void), *mut c_void, *const c_void);
    }
}

fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Loads virglrenderer from the executable's directory, then from the standard search path.
fn load_virgl_dll() -> Result<HMODULE, String> {
    let beside_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(VIRGL_DLL)))
        .filter(|p| p.is_file());
    let mut errors = String::new();
    // Never show the loader's "missing DLL" dialog.
    let mut old_mode = 0;
    // SAFETY: all strings are NUL-terminated and outlive the calls.
    unsafe {
        SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old_mode);
        let candidates = [
            // The altered search path also resolves libepoxy & co. from the DLL's directory.
            beside_exe
                .as_deref()
                .map(|p| (p, LOAD_WITH_ALTERED_SEARCH_PATH)),
            Some((Path::new(VIRGL_DLL), 0)),
        ];
        let mut module: HMODULE = null_mut();
        for (path, flags) in candidates.into_iter().flatten() {
            module = LoadLibraryExW(to_wide(path.as_os_str()).as_ptr(), null_mut(), flags);
            if !module.is_null() {
                break;
            }
            let code = GetLastError();
            errors += &format!(" [{}: Win32 error {code}]", path.display());
        }
        SetThreadErrorMode(old_mode, null_mut());
        if module.is_null() {
            return Err(format!("cannot load {VIRGL_DLL}{errors}"));
        }
        Ok(module)
    }
}

fn module_symbol(module: HMODULE, name: &CStr) -> *const c_void {
    // SAFETY: `module` is a loaded library that is never unloaded.
    unsafe { GetProcAddress(module, name.as_ptr().cast()) }
        .map_or(null(), |f| f as usize as *const c_void)
}

unsafe extern "C" fn cb_log(level: c_int, message: *const c_char, _user: *mut c_void) {
    const LEVEL_WARNING: c_int = 2;
    const MAX_MESSAGES: u32 = 200;
    static PRINTED: AtomicU32 = AtomicU32::new(0);
    // The guest controls how many errors it provokes, so the total is capped.
    if level < LEVEL_WARNING || message.is_null() {
        return;
    }
    let n = PRINTED.fetch_add(1, Ordering::Relaxed);
    if n < MAX_MESSAGES {
        // SAFETY: virglrenderer passes a NUL-terminated string valid for this call.
        let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        eprintln!("[virgl] {}", text.trim_end());
    } else if n == MAX_MESSAGES {
        eprintln!("[virgl] further messages suppressed");
    }
}

// ---------------------------------------------------------------------------------------------
// WGL host

dll_api! {
    struct WglApi("system") {
        create_context = c"wglCreateContext": fn(HDC) -> HGLRC;
        delete_context = c"wglDeleteContext": fn(HGLRC) -> i32;
        make_current = c"wglMakeCurrent": fn(HDC, HGLRC) -> i32;
        get_current = c"wglGetCurrentContext": fn() -> HGLRC;
        get_proc_address = c"wglGetProcAddress": fn(*const c_char) -> *const c_void;
    }
}

dll_api! {
    struct GlApi("system") {
        create_context_attribs = c"wglCreateContextAttribsARB":
            fn(HDC, HGLRC, *const c_int) -> HGLRC;
        get_string = c"glGetString": fn(u32) -> *const c_char;
        flush = c"glFlush": fn();
        pixel_store_i = c"glPixelStorei": fn(u32, c_int);
        read_pixels = c"glReadPixels": fn(c_int, c_int, c_int, c_int, u32, u32, *mut c_void);
        gen_framebuffers = c"glGenFramebuffers": fn(c_int, *mut u32);
        bind_framebuffer = c"glBindFramebuffer": fn(u32, u32);
        framebuffer_texture_2d = c"glFramebufferTexture2D": fn(u32, u32, u32, u32, c_int);
        check_framebuffer_status = c"glCheckFramebufferStatus": fn(u32) -> u32;
        gen_buffers = c"glGenBuffers": fn(c_int, *mut u32);
        bind_buffer = c"glBindBuffer": fn(u32, u32);
        buffer_data = c"glBufferData": fn(u32, isize, *const c_void, u32);
        map_buffer_range = c"glMapBufferRange": fn(u32, isize, isize, u32) -> *mut c_void;
        unmap_buffer = c"glUnmapBuffer": fn(u32) -> u8;
        fence_sync = c"glFenceSync": fn(u32, u32) -> *mut c_void;
        client_wait_sync = c"glClientWaitSync": fn(*mut c_void, u32, u64) -> u32;
        wait_sync = c"glWaitSync": fn(*mut c_void, u32, u64);
        delete_sync = c"glDeleteSync": fn(*mut c_void);
    }
}

const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_PIXEL_PACK_BUFFER: u32 = 0x88EB;
const GL_STREAM_READ: u32 = 0x88E1;
const GL_MAP_READ_BIT: u32 = 0x0001;
const GL_SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
const GL_TIMEOUT_EXPIRED: u32 = 0x911B;
const GL_TIMEOUT_IGNORED: u64 = u64::MAX;

const WGL_CONTEXT_MAJOR_VERSION: c_int = 0x2091;
const WGL_CONTEXT_MINOR_VERSION: c_int = 0x2092;
const WGL_CONTEXT_PROFILE_MASK: c_int = 0x9126;
const WGL_CONTEXT_CORE_PROFILE_BIT: c_int = 1;
const WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT: c_int = 2;

/// Hidden window plus the base context every other context shares with.
struct WglHost {
    hwnd: HWND,
    hdc: HDC,
    wgl: WglApi,
    base: HGLRC,
    contexts: RefCell<Vec<HGLRC>>,
}

impl WglHost {
    fn new() -> Result<(Self, GlApi), String> {
        // SAFETY: plain Win32/WGL calls on handles created here and owned by this thread.
        unsafe {
            // Not a link-time import: hosts without OpenGL must still run the 2D backend.
            let opengl32 = LoadLibraryExW(
                to_wide("opengl32.dll".as_ref()).as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if opengl32.is_null() {
                return Err("cannot load opengl32.dll".to_owned());
            }
            let wgl = WglApi::load(|name| module_symbol(opengl32, name))?;

            let class = to_wide("ReimsVmmGlHost".as_ref());
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                style: CS_OWNDC,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly when an earlier backend instance already registered the class.
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                16,
                16,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(format!(
                    "cannot create GL window: Win32 error {}",
                    GetLastError()
                ));
            }
            // From here on `Drop` releases whatever has been created.
            let mut host = Self {
                hwnd,
                hdc: GetDC(hwnd),
                wgl,
                base: null_mut(),
                contexts: RefCell::new(Vec::new()),
            };
            let pfd = PIXELFORMATDESCRIPTOR {
                nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                iPixelType: PFD_TYPE_RGBA,
                cColorBits: 32,
                cAlphaBits: 8,
                iLayerType: PFD_MAIN_PLANE as u8,
                ..std::mem::zeroed()
            };
            let format = ChoosePixelFormat(host.hdc, &pfd);
            if format == 0 || SetPixelFormat(host.hdc, format, &pfd) == 0 {
                return Err(format!(
                    "no OpenGL pixel format: Win32 error {}",
                    GetLastError()
                ));
            }
            host.base = (host.wgl.create_context)(host.hdc);
            if host.base.is_null() || !host.make_current(host.base) {
                return Err(format!(
                    "cannot create base GL context: Win32 error {}",
                    GetLastError()
                ));
            }
            let gl = GlApi::load(|name| {
                let p = (host.wgl.get_proc_address)(name.as_ptr());
                // Failure is reported as 0, 1, 2, 3 or -1; core 1.1 functions only exist as exports.
                match p as isize {
                    -1..=3 => module_symbol(opengl32, name),
                    _ => p,
                }
            })
            .map_err(|e| format!("host OpenGL driver is too old: {e}"))?;
            Ok((host, gl))
        }
    }

    fn make_current(&self, ctx: HGLRC) -> bool {
        // SAFETY: `ctx` is a live context created for `self.hdc` on this thread.
        unsafe { (self.wgl.make_current)(self.hdc, ctx) != 0 }
    }

    fn pump_messages(&self) {
        // SAFETY: the window belongs to this thread and `msg` is valid storage.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for WglHost {
    fn drop(&mut self) {
        // SAFETY: releases handles owned by `self`; null handles are skipped.
        unsafe {
            (self.wgl.make_current)(null_mut(), null_mut());
            for ctx in self.contexts.take() {
                (self.wgl.delete_context)(ctx);
            }
            if !self.base.is_null() {
                (self.wgl.delete_context)(self.base);
            }
            ReleaseDC(self.hwnd, self.hdc);
            DestroyWindow(self.hwnd);
        }
    }
}

/// State reached from virglrenderer callbacks through the cookie pointer.
struct HostState {
    host: WglHost,
    gl: GlApi,
    retired: RefCell<Vec<u32>>,
}

unsafe extern "C" fn cb_write_fence(cookie: *mut c_void, fence: u32) {
    // SAFETY: the cookie is the boxed `HostState`, which outlives the renderer.
    let state = unsafe { &*cookie.cast::<HostState>() };
    state.retired.borrow_mut().push(fence);
}

unsafe extern "C" fn cb_create_gl_context(
    cookie: *mut c_void,
    _scanout: c_int,
    param: *mut GlCtxParam,
) -> GlContext {
    // SAFETY: see `cb_write_fence`; `param` is valid for this call.
    let (state, param) = unsafe { (&*cookie.cast::<HostState>(), &*param) };
    let profile = if param.compat_ctx != 0 {
        WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT
    } else {
        WGL_CONTEXT_CORE_PROFILE_BIT
    };
    let attribs = [
        WGL_CONTEXT_MAJOR_VERSION,
        param.major_ver,
        WGL_CONTEXT_MINOR_VERSION,
        param.minor_ver,
        WGL_CONTEXT_PROFILE_MASK,
        profile,
        0,
    ];
    // SAFETY: `base` is alive for the whole lifetime of `HostState`. Sharing with the *current*
    // context instead would break as soon as the guest destroys that one.
    let ctx = unsafe {
        (state.gl.create_context_attribs)(state.host.hdc, state.host.base, attribs.as_ptr())
    };
    if !ctx.is_null() {
        state.host.contexts.borrow_mut().push(ctx);
    }
    ctx
}

unsafe extern "C" fn cb_destroy_gl_context(cookie: *mut c_void, ctx: GlContext) {
    // SAFETY: see `cb_write_fence`.
    let state = unsafe { &*cookie.cast::<HostState>() };
    let mut contexts = state.host.contexts.borrow_mut();
    let Some(pos) = contexts.iter().position(|&c| c == ctx) else {
        return;
    };
    contexts.swap_remove(pos);
    // SAFETY: `ctx` was created by `cb_create_gl_context` and is deleted exactly once. A context
    // is always left current so that later GL calls never run without one.
    unsafe {
        if (state.host.wgl.get_current)() == ctx {
            state.host.make_current(state.host.base);
        }
        (state.host.wgl.delete_context)(ctx);
    }
}

unsafe extern "C" fn cb_make_current(
    cookie: *mut c_void,
    _scanout: c_int,
    ctx: GlContext,
) -> c_int {
    const EINVAL: c_int = 22;
    // SAFETY: see `cb_write_fence`.
    let state = unsafe { &*cookie.cast::<HostState>() };
    let ctx = if ctx.is_null() { state.host.base } else { ctx };
    if state.host.make_current(ctx) {
        0
    } else {
        -EINVAL
    }
}

// ---------------------------------------------------------------------------------------------
// Backend

#[derive(Clone, Copy)]
struct Scanout {
    resource: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// One asynchronous scanout readback into a pixel buffer object.
struct Readback {
    pbo: u32,
    sync: *mut c_void,
    width: u32,
    height: u32,
    /// GL returned the bottom guest row first.
    bottom_up: bool,
}

/// Pixel buffers in rotation; when all are in flight, a flush waits for the oldest.
const READBACK_SLOTS: usize = 3;

/// virglrenderer keeps process-global state, so only one backend may exist at a time.
static RENDERER_IN_USE: AtomicBool = AtomicBool::new(false);

struct RendererClaim;

impl RendererClaim {
    fn take() -> Result<Self, String> {
        if RENDERER_IN_USE.swap(true, Ordering::AcqRel) {
            return Err("virglrenderer is already in use in this process".to_owned());
        }
        Ok(Self)
    }
}

impl Drop for RendererClaim {
    fn drop(&mut self) {
        RENDERER_IN_USE.store(false, Ordering::Release);
    }
}

pub(super) struct VirglBackend {
    api: VirglApi,
    /// Boxed: virglrenderer holds its address as callback cookie until `cleanup`.
    state: Box<HostState>,
    display_width: u32,
    display_height: u32,
    capsets: Vec<Capset>,
    contexts: HashSet<u32>,
    /// Guest resources and the scatter list virglrenderer reads through while backing is attached.
    resources: HashMap<u32, Option<Box<[Iovec]>>>,
    /// Keeps guest RAM referenced by scatter lists alive.
    mem: Option<Arc<GuestRam>>,
    scanout: Option<Scanout>,
    fbo: u32,
    free_pbos: Vec<u32>,
    readbacks: VecDeque<Readback>,
    /// Flushes whose frame was superseded by a newer one before being published.
    skipped_flushes: u64,
    /// Totals reported on shutdown: proof of whether the guest actually rendered in 3D.
    contexts_created: u64,
    submits: u64,
    display: FramePublisher,
    // Declared last: released only after the GL host is gone.
    _claim: RendererClaim,
}

struct Capset {
    id: u32,
    max_version: u32,
    max_size: u32,
}

/// Successful command outcome: response type plus payload after the header.
type CmdResult = Result<(u32, Vec<u8>), u32>;

const OK_NODATA: CmdResult = Ok((VIRTIO_GPU_RESP_OK_NODATA, Vec::new()));

impl VirglBackend {
    pub(super) fn new(
        width: u32,
        height: u32,
        shared: Arc<Mutex<DisplayState>>,
    ) -> Result<Self, String> {
        let claim = RendererClaim::take()?;
        let dll = load_virgl_dll()?;
        // SAFETY: signatures follow virglrenderer.h.
        let api = unsafe { VirglApi::load(|name| module_symbol(dll, name)) }
            .map_err(|e| format!("incompatible {VIRGL_DLL}: {e}"))?;
        let (host, gl) = WglHost::new()?;
        let state = Box::new(HostState {
            host,
            gl,
            retired: RefCell::new(Vec::new()),
        });
        let cookie = (&raw const *state).cast_mut().cast::<c_void>();
        // SAFETY: the base context is current on this thread, `CALLBACKS` is static, and `state`
        // lives until `virgl_renderer_cleanup` has run in `Drop`.
        let capsets = unsafe {
            (api.set_log_callback)(cb_log, null_mut(), null());
            let rc = (api.init)(cookie, 0, &CALLBACKS);
            if rc != 0 {
                return Err(format!("virgl_renderer_init failed ({rc})"));
            }
            [CAPSET_VIRGL, CAPSET_VIRGL2]
                .into_iter()
                .filter_map(|id| {
                    let (mut max_version, mut max_size) = (0, 0);
                    (api.get_cap_set)(id, &mut max_version, &mut max_size);
                    (max_size > 0).then_some(Capset {
                        id,
                        max_version,
                        max_size,
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut backend = Self {
            api,
            state,
            display_width: width,
            display_height: height,
            capsets,
            contexts: HashSet::new(),
            resources: HashMap::new(),
            mem: None,
            scanout: None,
            fbo: 0,
            free_pbos: vec![0; READBACK_SLOTS],
            readbacks: VecDeque::new(),
            skipped_flushes: 0,
            contexts_created: 0,
            submits: 0,
            display: FramePublisher::new(shared),
            _claim: claim,
        };
        if backend.capsets.is_empty() {
            return Err("virglrenderer offers no capability sets".to_owned());
        }
        backend.state.host.make_current(backend.state.host.base);
        // SAFETY: the base context is current; pointers reference valid storage.
        unsafe {
            let gl = &backend.state.gl;
            (gl.gen_framebuffers)(1, &mut backend.fbo);
            (gl.gen_buffers)(READBACK_SLOTS as c_int, backend.free_pbos.as_mut_ptr());
            (gl.pixel_store_i)(GL_PACK_ALIGNMENT, 4);
            let text = |name| {
                let p = (gl.get_string)(name);
                if p.is_null() {
                    "?".into()
                } else {
                    CStr::from_ptr(p).to_string_lossy()
                }
            };
            eprintln!(
                "[reims-vmm] virgl: host GPU {} / {} (OpenGL {})",
                text(GL_VENDOR),
                text(GL_RENDERER),
                text(GL_VERSION)
            );
        }
        backend.leave_base_context();
        Ok(backend)
    }

    /// Hands the thread's GL context back to virglrenderer after using the base context.
    fn leave_base_context(&self) {
        // SAFETY: the renderer is initialized and called on its own thread.
        unsafe { (self.api.force_ctx_0)() };
    }

    fn dispatch(&mut self, req: &[u8], mem: &Arc<GuestRam>) -> CmdResult {
        if req.len() < CTRL_HDR_LEN {
            return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        let need = |len: usize| {
            if req.len() >= len {
                Ok(())
            } else {
                Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)
            }
        };
        let u = |offset| req_u32(req, offset);
        let ctx_id = u(16);
        match u(0) {
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                need(32)?;
                let capset = self
                    .capsets
                    .get(u(24) as usize)
                    .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
                let mut body = Vec::with_capacity(16);
                for v in [capset.id, capset.max_version, capset.max_size, 0] {
                    body.extend_from_slice(&v.to_le_bytes());
                }
                Ok((VIRTIO_GPU_RESP_OK_CAPSET_INFO, body))
            }
            VIRTIO_GPU_CMD_GET_CAPSET => {
                need(32)?;
                let (id, version) = (u(24), u(28));
                let capset = self
                    .capsets
                    .iter()
                    .find(|c| c.id == id && version <= c.max_version)
                    .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
                let size = capset.max_size as usize;
                let mut caps = vec![0u64; size.div_ceil(8)];
                // SAFETY: the buffer holds at least `max_size` bytes, 8-byte aligned.
                unsafe { (self.api.fill_caps)(id, version, caps.as_mut_ptr().cast()) };
                let mut body: Vec<u8> = caps.iter().flat_map(|v| v.to_ne_bytes()).collect();
                body.truncate(size);
                Ok((VIRTIO_GPU_RESP_OK_CAPSET, body))
            }
            VIRTIO_GPU_CMD_CTX_CREATE => {
                need(96)?;
                if ctx_id == 0 || self.contexts.contains(&ctx_id) {
                    return Err(VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
                }
                let name_len = u(24).min(63);
                let mut name = [0u8; 64];
                name[..name_len as usize].copy_from_slice(&req[32..32 + name_len as usize]);
                // SAFETY: `name` is NUL-terminated and at least `name_len` bytes long.
                let rc =
                    unsafe { (self.api.context_create)(ctx_id, name_len, name.as_ptr().cast()) };
                check(rc, "context_create", VIRTIO_GPU_RESP_ERR_UNSPEC)?;
                self.contexts.insert(ctx_id);
                self.contexts_created += 1;
                OK_NODATA
            }
            VIRTIO_GPU_CMD_CTX_DESTROY => {
                self.require_context(ctx_id)?;
                self.contexts.remove(&ctx_id);
                // SAFETY: the context exists.
                unsafe { (self.api.context_destroy)(ctx_id) };
                OK_NODATA
            }
            cmd @ (VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE | VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE) => {
                need(28)?;
                let res_id = u(24);
                self.require_context(ctx_id)?;
                self.require_resource(res_id)?;
                let f = if cmd == VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE {
                    self.api.ctx_attach_resource
                } else {
                    self.api.ctx_detach_resource
                };
                // SAFETY: both IDs were validated above.
                unsafe { f(ctx_id as c_int, res_id as c_int) };
                OK_NODATA
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                need(40)?;
                let (width, height) = (u(32), u(36));
                if width == 0
                    || height == 0
                    || width > MAX_RESOURCE_DIM
                    || height > MAX_RESOURCE_DIM
                {
                    return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                }
                // virtio 2D format codes are virgl format codes.
                self.create_resource(ResourceCreateArgs {
                    handle: u(24),
                    target: PIPE_TEXTURE_2D,
                    format: u(28),
                    bind: BIND_RENDER_TARGET,
                    width,
                    height,
                    depth: 1,
                    array_size: 1,
                    last_level: 0,
                    nr_samples: 0,
                    flags: RESOURCE_FLAG_Y_0_TOP,
                })
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => {
                need(72)?;
                self.create_resource(ResourceCreateArgs {
                    handle: u(24),
                    target: u(28),
                    format: u(32),
                    bind: u(36),
                    width: u(40),
                    height: u(44),
                    depth: u(48),
                    array_size: u(52),
                    last_level: u(56),
                    nr_samples: u(60),
                    flags: u(64),
                })
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                need(28)?;
                let res_id = u(24);
                self.require_resource(res_id)?;
                if self.scanout.is_some_and(|s| s.resource == res_id) {
                    self.disable_scanout();
                }
                self.destroy_resource(res_id);
                OK_NODATA
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                need(32)?;
                self.attach_backing(u(24), u(28) as usize, &req[32..], mem)
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                need(28)?;
                self.require_resource(u(24))?;
                self.detach_backing(u(24));
                OK_NODATA
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                need(56)?;
                let res_id = u(48);
                self.require_resource(res_id)?;
                let mut region = VirglBox {
                    x: u(24),
                    y: u(28),
                    z: 0,
                    w: u(32),
                    h: u(36),
                    d: 1,
                };
                // SAFETY: a null iovec selects the attached backing, which virglrenderer
                // bounds-checks together with the box.
                let rc = unsafe {
                    (self.api.transfer_write_iov)(
                        res_id,
                        0,
                        0,
                        0,
                        0,
                        &mut region,
                        req_u64(req, 40),
                        null_mut(),
                        0,
                    )
                };
                check(
                    rc,
                    "transfer_to_host_2d",
                    VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
                )?;
                OK_NODATA
            }
            cmd @ (VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D | VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D) => {
                need(72)?;
                let (res_id, level, stride, layer_stride) = (u(56), u(60), u(64), u(68));
                self.require_resource(res_id)?;
                let mut region = VirglBox {
                    x: u(24),
                    y: u(28),
                    z: u(32),
                    w: u(36),
                    h: u(40),
                    d: u(44),
                };
                let offset = req_u64(req, 48);
                // SAFETY: as for TRANSFER_TO_HOST_2D.
                let rc = unsafe {
                    if cmd == VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D {
                        (self.api.transfer_write_iov)(
                            res_id,
                            ctx_id,
                            level as c_int,
                            stride,
                            layer_stride,
                            &mut region,
                            offset,
                            null_mut(),
                            0,
                        )
                    } else {
                        (self.api.transfer_read_iov)(
                            res_id,
                            ctx_id,
                            level,
                            stride,
                            layer_stride,
                            &mut region,
                            offset,
                            null_mut(),
                            0,
                        )
                    }
                };
                check(rc, "transfer_3d", VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
                OK_NODATA
            }
            VIRTIO_GPU_CMD_SUBMIT_3D => {
                need(32)?;
                self.require_context(ctx_id)?;
                let size = u(24) as usize;
                if !size.is_multiple_of(4) || size > req.len() - 32 {
                    return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                }
                // The request buffer has no alignment guarantee; virglrenderer wants 8 bytes.
                let mut cmds = vec![0u64; size.div_ceil(8)];
                // SAFETY: `cmds` holds at least `size` bytes and `size` bytes follow offset 32.
                let rc = unsafe {
                    std::ptr::copy_nonoverlapping(
                        req[32..].as_ptr(),
                        cmds.as_mut_ptr().cast::<u8>(),
                        size,
                    );
                    (self.api.submit_cmd)(
                        cmds.as_mut_ptr().cast(),
                        ctx_id as c_int,
                        (size / 4) as c_int,
                    )
                };
                check(rc, "submit_cmd", VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
                self.submits += 1;
                OK_NODATA
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                need(48)?;
                if u(40) != 0 {
                    return Err(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
                }
                let scanout = Scanout {
                    resource: u(44),
                    x: u(24),
                    y: u(28),
                    width: u(32),
                    height: u(36),
                };
                if scanout.resource == 0 {
                    self.disable_scanout();
                    return OK_NODATA;
                }
                self.require_resource(scanout.resource)?;
                if scanout.width == 0 || scanout.height == 0 {
                    return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                }
                self.scanout = Some(scanout);
                self.display.set_active(true);
                OK_NODATA
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                need(48)?;
                let res_id = u(40);
                self.require_resource(res_id)?;
                if let Some(scanout) = self.scanout
                    && scanout.resource == res_id
                    && let Err(e) = self.start_readback(scanout)
                {
                    eprintln!("[reims-vmm] virgl: cannot present resource {res_id}: {e}");
                    return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
                }
                OK_NODATA
            }
            // Like the 2D backend, accept cursor updates without drawing a host cursor.
            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => OK_NODATA,
            _ => Err(VIRTIO_GPU_RESP_ERR_UNSPEC),
        }
    }

    fn require_context(&self, ctx_id: u32) -> Result<(), u32> {
        if self.contexts.contains(&ctx_id) {
            Ok(())
        } else {
            Err(VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID)
        }
    }

    fn require_resource(&self, res_id: u32) -> Result<(), u32> {
        if self.resources.contains_key(&res_id) {
            Ok(())
        } else {
            Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)
        }
    }

    fn create_resource(&mut self, mut args: ResourceCreateArgs) -> CmdResult {
        if args.handle == 0 || self.resources.contains_key(&args.handle) {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        // SAFETY: `args` is valid; backing is attached separately.
        let rc = unsafe { (self.api.resource_create)(&mut args, null_mut(), 0) };
        check(rc, "resource_create", VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        self.resources.insert(args.handle, None);
        OK_NODATA
    }

    fn destroy_resource(&mut self, res_id: u32) {
        self.detach_backing(res_id);
        // SAFETY: the resource exists and no longer references guest memory.
        unsafe { (self.api.resource_unref)(res_id) };
        self.resources.remove(&res_id);
    }

    fn attach_backing(
        &mut self,
        res_id: u32,
        entries: usize,
        table: &[u8],
        mem: &Arc<GuestRam>,
    ) -> CmdResult {
        let slot = self
            .resources
            .get_mut(&res_id)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)?;
        if slot.is_some() || entries == 0 || table.len() / 16 < entries {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let mut iov: Vec<Iovec> = Vec::new();
        for entry in table.as_chunks::<16>().0.iter().take(entries) {
            let len = req_u32(entry, 8) as usize;
            let base = mem
                .host_ptr(req_u64(entry, 0), len)
                .map_err(|_| VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
            // Guests list single pages; merging adjacent ones keeps transfers cheap.
            match iov.last_mut() {
                Some(last) if last.base.cast::<u8>().wrapping_add(last.len) == base => {
                    last.len += len;
                }
                _ => iov.push(Iovec {
                    base: base.cast(),
                    len,
                }),
            }
        }
        let mut iov = iov.into_boxed_slice();
        // SAFETY: every range lies in guest RAM, kept alive by `self.mem`. The list itself stays
        // in `self.resources` until `detach_backing`.
        let rc = unsafe {
            (self.api.resource_attach_iov)(res_id as c_int, iov.as_mut_ptr(), iov.len() as c_int)
        };
        check(
            rc,
            "resource_attach_iov",
            VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
        )?;
        *slot = Some(iov);
        self.mem.get_or_insert_with(|| Arc::clone(mem));
        OK_NODATA
    }

    fn detach_backing(&mut self, res_id: u32) {
        if let Some(slot) = self.resources.get_mut(&res_id)
            && slot.is_some()
        {
            let (mut iov, mut count) = (null_mut(), 0);
            // SAFETY: returns the pointer passed to `attach_iov`; `slot` still owns and frees it.
            unsafe { (self.api.resource_detach_iov)(res_id as c_int, &mut iov, &mut count) };
            *slot = None;
        }
    }

    fn disable_scanout(&mut self) {
        self.scanout = None;
        self.discard_readbacks();
        self.display.set_active(false);
    }

    fn discard_readbacks(&mut self) {
        while let Some(r) = self.readbacks.pop_front() {
            // SAFETY: `sync` is a live sync object from this share group. Overwriting or
            // re-filling the buffer later is ordered by GL itself.
            unsafe { (self.state.gl.delete_sync)(r.sync) };
            self.free_pbos.push(r.pbo);
        }
        self.skipped_flushes = 0;
    }

    /// Queues an asynchronous copy of the scanout rectangle. It is ordered in the GL stream after
    /// all rendering submitted so far, so the guest may reuse the buffer once its fence retires.
    fn start_readback(&mut self, scanout: Scanout) -> Result<(), String> {
        let mut info = ResourceInfo::default();
        // SAFETY: `info` matches the C structure.
        let rc = unsafe { (self.api.resource_get_info)(scanout.resource as c_int, &mut info) };
        if rc != 0 || info.tex_id == 0 {
            return Err(format!("resource has no texture ({rc})"));
        }
        if scanout.x >= info.width || scanout.y >= info.height {
            return Err("scanout rectangle is outside the resource".to_owned());
        }
        let width = scanout.width.min(info.width - scanout.x);
        let height = scanout.height.min(info.height - scanout.y);
        let bottom_up = (info.flags & RESOURCE_FLAG_Y_0_TOP) != 0;
        let gl_y = if bottom_up {
            info.height - scanout.y - height
        } else {
            scanout.y
        };
        let size = (width as usize) * (height as usize) * 4;
        if size > (MAX_RESOURCE_DIM as usize) * (MAX_RESOURCE_DIM as usize) * 4 {
            return Err(format!("scanout {width}x{height} is too large"));
        }

        if self.free_pbos.is_empty() {
            self.finish_readbacks(true);
        }
        let Some(pbo) = self.free_pbos.pop() else {
            return Err("host GPU does not finish readbacks".to_owned());
        };

        let gl = &self.state.gl;
        // SAFETY: GL calls on this thread with a current context; the base context shares the
        // texture, and all pointers are buffer offsets or valid storage.
        let sync = unsafe {
            // Make rendering from virglrenderer's context visible to the base context.
            let rendered = (gl.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            (gl.flush)();
            self.state.host.make_current(self.state.host.base);
            if !rendered.is_null() {
                (gl.wait_sync)(rendered, 0, GL_TIMEOUT_IGNORED);
                (gl.delete_sync)(rendered);
            }

            (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, self.fbo);
            (gl.framebuffer_texture_2d)(
                GL_READ_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                info.tex_id,
                0,
            );
            let complete =
                (gl.check_framebuffer_status)(GL_READ_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            let mut sync = null_mut();
            if complete {
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, pbo);
                // Orphans the previous storage, so no wait for older readers is needed.
                (gl.buffer_data)(GL_PIXEL_PACK_BUFFER, size as isize, null(), GL_STREAM_READ);
                (gl.read_pixels)(
                    scanout.x as c_int,
                    gl_y as c_int,
                    width as c_int,
                    height as c_int,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    null_mut(),
                );
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
                sync = (gl.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            }
            // Do not keep the guest's texture alive through the attachment.
            (gl.framebuffer_texture_2d)(
                GL_READ_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                0,
                0,
            );
            (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
            (gl.flush)();
            sync
        };
        self.leave_base_context();
        if sync.is_null() {
            self.free_pbos.push(pbo);
            return Err("texture is not readable as a framebuffer".to_owned());
        }
        self.readbacks.push_back(Readback {
            pbo,
            sync,
            width,
            height,
            bottom_up,
        });
        Ok(())
    }

    /// Publishes the newest completed readback. With `wait`, blocks until the oldest is complete.
    fn finish_readbacks(&mut self, wait: bool) {
        const WAIT_NS: u64 = 2_000_000_000;
        let mut newest: Option<Readback> = None;
        let mut timeout = if wait { WAIT_NS } else { 0 };
        while let Some(r) = self.readbacks.front() {
            // SAFETY: sync objects are shared, so any current context of the group may wait.
            let status = unsafe { (self.state.gl.client_wait_sync)(r.sync, 0, timeout) };
            if status == GL_TIMEOUT_EXPIRED {
                break;
            }
            timeout = 0;
            let r = self.readbacks.pop_front().expect("front exists");
            // SAFETY: deleted exactly once.
            unsafe { (self.state.gl.delete_sync)(r.sync) };
            if let Some(old) = newest.replace(r) {
                self.free_pbos.push(old.pbo);
                self.skipped_flushes += 1;
            }
        }
        let Some(r) = newest else { return };

        let (w, h) = (r.width as usize, r.height as usize);
        let gl = &self.state.gl;
        // SAFETY: the buffer holds `w * h * 4` bytes written by the completed readback and stays
        // mapped while `pixels` is in use.
        unsafe {
            self.state.host.make_current(self.state.host.base);
            (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, r.pbo);
            let ptr = (gl.map_buffer_range)(
                GL_PIXEL_PACK_BUFFER,
                0,
                (w * h * 4) as isize,
                GL_MAP_READ_BIT,
            );
            if !ptr.is_null() {
                let pixels = std::slice::from_raw_parts(ptr.cast::<u8>(), w * h * 4);
                let flushes = 1 + std::mem::take(&mut self.skipped_flushes);
                self.display.publish(r.width, r.height, flushes, |rgba| {
                    copy_opaque_rows(pixels, rgba, w * 4, r.bottom_up);
                });
                (gl.unmap_buffer)(GL_PIXEL_PACK_BUFFER);
            }
            (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
        }
        self.free_pbos.push(r.pbo);
        self.leave_base_context();
    }

    /// Destroys all guest contexts and resources, releasing every reference to guest memory.
    fn destroy_guest_state(&mut self) {
        self.scanout = None;
        self.discard_readbacks();
        for ctx in std::mem::take(&mut self.contexts) {
            // SAFETY: the context exists.
            unsafe { (self.api.context_destroy)(ctx) };
        }
        let ids: Vec<u32> = self.resources.keys().copied().collect();
        for id in ids {
            self.destroy_resource(id);
        }
        self.mem = None;
    }
}

/// Copies RGBA rows top-down. A scanout has no meaningful alpha, so it is forced opaque.
fn copy_opaque_rows(src: &[u8], dst: &mut [u8], stride: usize, bottom_up: bool) {
    let rows = src.len() / stride;
    for (i, out) in dst.chunks_exact_mut(stride).enumerate() {
        let row = if bottom_up { rows - 1 - i } else { i };
        let line = &src[row * stride..(row + 1) * stride];
        for (s, d) in line
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            *d = [s[0], s[1], s[2], 0xFF];
        }
    }
}

/// Maps a virglrenderer return code to a VirtIO error response, logging the first few failures.
fn check(rc: c_int, what: &str, error: u32) -> Result<(), u32> {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    if rc == 0 {
        return Ok(());
    }
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 50 {
        eprintln!("[reims-vmm] virgl: {what} failed ({rc})");
    }
    Err(error)
}

impl GpuBackend for VirglBackend {
    fn name(&self) -> &'static str {
        "virgl"
    }

    fn features(&self) -> u64 {
        VIRTIO_GPU_F_VIRGL
    }

    fn num_capsets(&self) -> u32 {
        self.capsets.len() as u32
    }

    fn execute(&mut self, req: &[u8], mem: &Arc<GuestRam>) -> Vec<u8> {
        if req_u32(req, 0) == VIRTIO_GPU_CMD_GET_DISPLAY_INFO {
            return display_info_resp(req, self.display_width, self.display_height);
        }
        match self.dispatch(req, mem) {
            Ok((resp_type, body)) => {
                let mut resp = make_resp_hdr(resp_type, req).to_vec();
                resp.extend_from_slice(&body);
                resp
            }
            Err(code) => make_resp_hdr(code, req).to_vec(),
        }
    }

    fn create_fence(&mut self, token: u32) -> bool {
        // SAFETY: context 0 always exists. The token round-trips through `int` bit for bit.
        unsafe { (self.api.create_fence)(token as c_int, 0) == 0 }
    }

    fn poll(&mut self, retired: &mut Vec<u32>) {
        self.state.host.pump_messages();
        // SAFETY: runs on the renderer's thread; `cb_write_fence` only touches `state.retired`,
        // which is not borrowed here.
        unsafe { (self.api.poll)() };
        retired.append(&mut self.state.retired.borrow_mut());
        if !self.readbacks.is_empty() {
            self.finish_readbacks(false);
        }
    }

    fn busy(&self) -> bool {
        !self.readbacks.is_empty()
    }

    fn idle_poll(&self) -> Option<Duration> {
        // Query results are only written back from `poll`, so keep polling while contexts exist.
        Some(Duration::from_millis(if self.contexts.is_empty() {
            100
        } else {
            10
        }))
    }

    fn reset(&mut self) {
        self.destroy_guest_state();
        // SAFETY: runs on the renderer's thread; no guest resource references remain.
        unsafe { (self.api.reset)() };
        self.leave_base_context();
        self.state.retired.borrow_mut().clear();
        self.display.set_active(false);
    }
}

impl Drop for VirglBackend {
    fn drop(&mut self) {
        eprintln!(
            "[reims-vmm] virgl: guest created {} 3D contexts and submitted {} command buffers",
            self.contexts_created, self.submits
        );
        self.destroy_guest_state();
        // SAFETY: last use of the renderer; `state` (contexts, window) is dropped afterwards.
        unsafe { (self.api.cleanup)((&raw const *self.state).cast_mut().cast()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::gpu::test_rig::{Rig, cmd, cmd_with_payload};

    const W: u32 = 64;
    const H: u32 = 48;
    const BACKING: u64 = 0x20_0000;
    const PIPE_FORMAT_B8G8R8A8: u32 = 1;
    /// RENDER_TARGET | SAMPLER_VIEW | SCANOUT
    const BIND: u32 = (1 << 1) | (1 << 3) | (1 << 18);

    fn attach_scattered_backing(rig: &mut Rig, res: u32) {
        // Two segments with a gap, split in the middle of a row.
        let first = 1000 * 4;
        let total = u64::from(W * H * 4);
        let second = BACKING + 0x10_0000;
        let mut table = Vec::new();
        for (addr, len) in [(BACKING, first), (second, total - first)] {
            table.extend_from_slice(&addr.to_le_bytes());
            table.extend_from_slice(&len.to_le_bytes());
        }
        let attach = cmd_with_payload(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, 0, &[res, 2], &table);
        rig.expect(&attach, VIRTIO_GPU_RESP_OK_NODATA);
    }

    fn backing_pixel(x: u32, y: u32) -> u64 {
        let off = u64::from((y * W + x) * 4);
        if off < 4000 {
            BACKING + off
        } else {
            BACKING + 0x10_0000 + off - 4000
        }
    }

    /// Command stream clearing `res` to RGB (0, 0.5, 1) from sub-context 1, as Mesa does.
    fn clear_stream(res: u32) -> Vec<u8> {
        let op = |code: u32, obj: u32, len: u32| code | (obj << 8) | (len << 16);
        let words = [
            op(29, 0, 1), // CREATE_SUB_CTX
            1,
            op(28, 0, 1), // SET_SUB_CTX
            1,
            op(1, 8, 5), // CREATE_OBJECT(SURFACE): handle, resource, format, level, layers
            7,
            res,
            PIPE_FORMAT_B8G8R8A8,
            0,
            0,
            op(5, 0, 3), // SET_FRAMEBUFFER_STATE: nr_cbufs, zsurf, cbuf0
            1,
            0,
            7,
            op(7, 0, 8), // CLEAR: COLOR0, rgba, depth (f64), stencil
            1 << 2,
            0f32.to_bits(),
            0.5f32.to_bits(),
            1f32.to_bits(),
            0f32.to_bits(),
            0,
            0,
            0,
        ];
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn assert_rgb(frame: &DisplayState, x: u32, y: u32, rgb: [u8; 3], what: &str) {
        let off = ((y * frame.width + x) * 4) as usize;
        let px = &frame.rgba[off..off + 4];
        let close = px.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 1);
        assert!(close && px[3] == 0xFF, "{what}: pixel ({x},{y}) is {px:?}");
    }

    /// Renders with SUBMIT_3D, uploads a red block to the guest's top-left corner and checks that
    /// scanout and transfers agree on orientation.
    fn render_and_check(rig: &mut Rig, ctx: u32, res: u32, flags: u32) {
        const RED: [u8; 3] = [255, 0, 0];
        const CLEAR: [u8; 3] = [0, 128, 255];
        let ok = VIRTIO_GPU_RESP_OK_NODATA;
        let create = [
            res,
            2,
            PIPE_FORMAT_B8G8R8A8,
            BIND,
            W,
            H,
            1,
            1,
            0,
            0,
            flags,
            0,
        ];
        rig.expect(&cmd(VIRTIO_GPU_CMD_RESOURCE_CREATE_3D, 0, &create), ok);
        attach_scattered_backing(rig, res);
        rig.expect(&cmd(VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, ctx, &[res, 0]), ok);

        let stream = clear_stream(res);
        let submit = cmd_with_payload(
            VIRTIO_GPU_CMD_SUBMIT_3D,
            ctx,
            &[stream.len() as u32, 0],
            &stream,
        );
        rig.expect_fenced(&submit, 0xAABB_CCDD_0000_0000 | u64::from(res), ok);

        for y in 0..H {
            for x in 0..W {
                rig.mem
                    .write_gpa(backing_pixel(x, y), &[0, 0, 0xFF, 0xFF])
                    .unwrap();
            }
        }
        // box (0,0,0) 8x4x1, offset 0, resource, level 0, row stride, layer stride
        let upload = [0, 0, 0, 8, 4, 1, 0, 0, res, 0, W * 4, 0];
        rig.expect(&cmd(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, ctx, &upload), ok);

        rig.expect(
            &cmd(VIRTIO_GPU_CMD_SET_SCANOUT, 0, &[0, 0, W, H, 0, res]),
            ok,
        );
        let flush = cmd(VIRTIO_GPU_CMD_RESOURCE_FLUSH, 0, &[0, 0, W, H, res, 0]);
        let frames = rig.frame_count();
        rig.expect_fenced(&flush, 1 << 40, ok);
        let frame = rig.wait_frame(frames + 1);
        assert_eq!((frame.width, frame.height), (W, H));
        let what = format!("flags {flags}");
        assert_rgb(&frame, 0, 0, RED, &what);
        assert_rgb(&frame, 7, 3, RED, &what);
        assert_rgb(&frame, 8, 0, CLEAR, &what);
        assert_rgb(&frame, 0, 4, CLEAR, &what);
        assert_rgb(&frame, 0, H - 1, CLEAR, &what);

        // A sub-rectangle scanout starting inside the red block.
        let part = [4, 2, 16, 8, 0, res];
        rig.expect(&cmd(VIRTIO_GPU_CMD_SET_SCANOUT, 0, &part), ok);
        rig.expect(&flush, ok);
        let frame = rig.wait_frame(frames + 2);
        assert_eq!((frame.width, frame.height), (16, 8));
        assert_rgb(&frame, 0, 0, RED, &what);
        assert_rgb(&frame, 3, 1, RED, &what);
        assert_rgb(&frame, 0, 2, CLEAR, &what);
        assert_rgb(&frame, 4, 0, CLEAR, &what);

        // Read the texture back into guest memory.
        let whole = [0, 0, 0, W, H, 1, 0, 0, res, 0, W * 4, 0];
        rig.expect(&cmd(VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D, ctx, &whole), ok);
        let mut px = [0u8; 4];
        rig.mem.read_gpa(backing_pixel(0, 0), &mut px).unwrap();
        assert_eq!(px[..3], [0, 0, 255], "{what}: read back BGRA");
        rig.mem.read_gpa(backing_pixel(0, H - 1), &mut px).unwrap();
        assert!(px[0] == 255 && px[1].abs_diff(128) <= 1 && px[2] == 0);
    }

    #[test]
    fn virgl_renders_3d_scanout_through_the_pci_transport() {
        let mut rig = match Rig::new(640, 480, GpuBackendKind::Virgl) {
            Ok(rig) => rig,
            Err(e) if e.contains("cannot load") => {
                eprintln!("SKIPPED: {e}");
                return;
            }
            Err(e) => panic!("{VIRGL_DLL} is present but unusable: {e}"),
        };
        let ok = VIRTIO_GPU_RESP_OK_NODATA;
        assert_eq!(rig.device_features() & VIRTIO_GPU_F_VIRGL, 1);
        assert_eq!(rig.read_config_u32(12), 2, "num_capsets");

        for (index, id) in [(0, CAPSET_VIRGL), (1, CAPSET_VIRGL2)] {
            let info = rig.expect(
                &cmd(VIRTIO_GPU_CMD_GET_CAPSET_INFO, 0, &[index, 0]),
                VIRTIO_GPU_RESP_OK_CAPSET_INFO,
            );
            assert_eq!(req_u32(&info, 24), id);
            let (version, size) = (req_u32(&info, 28), req_u32(&info, 32));
            let caps = rig.expect(
                &cmd(VIRTIO_GPU_CMD_GET_CAPSET, 0, &[id, version]),
                VIRTIO_GPU_RESP_OK_CAPSET,
            );
            assert_eq!(caps.len(), 24 + size as usize);
            assert!(caps[24..].iter().any(|&b| b != 0));
        }

        let create_ctx = |id| cmd(VIRTIO_GPU_CMD_CTX_CREATE, id, &[0; 18]);
        // Destroying the first context must not break the share group of later ones.
        rig.expect(&create_ctx(1), ok);
        rig.expect(&cmd(VIRTIO_GPU_CMD_CTX_DESTROY, 1, &[]), ok);
        rig.expect(&create_ctx(2), ok);
        render_and_check(&mut rig, 2, 10, 0);
        rig.expect(&create_ctx(3), ok);
        rig.expect(&cmd(VIRTIO_GPU_CMD_CTX_DESTROY, 2, &[]), ok);
        render_and_check(&mut rig, 3, 11, RESOURCE_FLAG_Y_0_TOP);

        // Errors are reported and leave the device usable.
        rig.expect(
            &cmd(VIRTIO_GPU_CMD_SUBMIT_3D, 9, &[0, 0]),
            VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID,
        );
        rig.expect(
            &cmd(VIRTIO_GPU_CMD_RESOURCE_FLUSH, 0, &[0, 0, W, H, 99, 0]),
            VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID,
        );

        // After a device reset all IDs are free again. 2D resources share the 3D path.
        rig.reset_and_reactivate();
        rig.expect(
            &cmd(
                VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
                0,
                &[10, PIPE_FORMAT_B8G8R8A8, W, H],
            ),
            ok,
        );
        attach_scattered_backing(&mut rig, 10);
        rig.mem
            .write_gpa(backing_pixel(5, 0), &[0x10, 0x20, 0x30, 0])
            .unwrap();
        rig.expect(
            &cmd(VIRTIO_GPU_CMD_SET_SCANOUT, 0, &[0, 0, W, H, 0, 10]),
            ok,
        );
        rig.expect(
            &cmd(
                VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D,
                0,
                &[0, 0, W, H, 0, 0, 10, 0],
            ),
            ok,
        );
        let frames = rig.frame_count();
        rig.expect(
            &cmd(VIRTIO_GPU_CMD_RESOURCE_FLUSH, 0, &[0, 0, W, H, 10, 0]),
            ok,
        );
        let frame = rig.wait_frame(frames + 1);
        assert_rgb(&frame, 5, 0, [0x30, 0x20, 0x10], "2D");
        rig.expect(&create_ctx(1), ok);
        render_and_check(&mut rig, 1, 12, 0);
        rig.expect(&cmd(VIRTIO_GPU_CMD_RESOURCE_UNREF, 0, &[12, 0]), ok);
        drop(rig);

        // The process-global renderer can be started again on another thread.
        let mut rig = Rig::new(640, 480, GpuBackendKind::Virgl).expect("second instance");
        rig.expect(&create_ctx(1), ok);
        render_and_check(&mut rig, 1, 1, 0);
    }
}
