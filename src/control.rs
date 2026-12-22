//! Control Plane RPC v1 (newline-delimited JSON) over `stdio` or Windows Named Pipes.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::net::BoundPortForward;

/// Protocol version advertised in `ready` and `hello` responses.
pub const CONTROL_PROTOCOL_VERSION: u32 = 1;

/// Maximum accepted JSON-line request length (64 KiB) to bound memory use.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Parsed `--control <spec>` transport selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlSpec {
    Stdio,
    NamedPipe(String),
}

impl ControlSpec {
    /// Parses `stdio` or `pipe:\\.\pipe\<name>`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw == "stdio" {
            return Ok(Self::Stdio);
        }
        if let Some(pipe_path) = raw.strip_prefix("pipe:") {
            let Some(name) = pipe_path.strip_prefix(r"\\.\pipe\") else {
                return Err(format!(
                    "invalid --control pipe path {raw:?}: expected pipe:\\\\.\\pipe\\<name>"
                ));
            };
            if name.is_empty() || name.contains('\\') || name.contains('\0') {
                return Err(format!(
                    "invalid --control pipe name {name:?}: must be a non-empty single path segment"
                ));
            }
            return Ok(Self::NamedPipe(pipe_path.to_owned()));
        }
        Err(format!(
            "invalid --control {raw:?}: expected 'stdio' or 'pipe:\\\\.\\pipe\\<name>'"
        ))
    }
}

/// Snapshot of live VM telemetry returned by the `status` RPC method.
#[derive(Debug, Clone, Serialize)]
pub struct StatusSnapshot {
    pub state: &'static str,
    pub cpus: u8,
    pub memory_mib: usize,
    pub elapsed_ms: u64,
    pub vm_exits: u64,
    pub forwards: Vec<BoundPortForward>,
}

/// Snapshot of live display telemetry returned by `display.info`.
#[derive(Debug, Clone, Serialize)]
pub struct DisplayInfoSnapshot {
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub frame_count: u64,
}

/// VM callbacks invoked by the Control Plane dispatcher.
pub trait ControlHandler: Send + Sync {
    fn status(&self) -> StatusSnapshot;
    fn forwards(&self) -> Vec<BoundPortForward>;
    fn shutdown_acpi(&self);
    fn shutdown_force(&self);
    fn serial_write(&self, data: &[u8]);
    fn stop_reason(&self) -> Option<&'static str>;
    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        None
    }
    fn display_screenshot_png(&self) -> Result<Vec<u8>, String> {
        Err("display device not enabled".to_owned())
    }
    fn input_key(&self, _code: u16, _pressed: bool) -> Result<(), String> {
        Err("keyboard input device not enabled".to_owned())
    }
    fn input_pointer(&self, _x: u32, _y: u32, _buttons: u8, _scroll: i32) -> Result<(), String> {
        Err("pointer input device not enabled".to_owned())
    }
}

#[derive(Deserialize)]
struct ScreenshotParams {
    path: String,
}

#[derive(Deserialize)]
struct InputKeyParams {
    code: u16,
    pressed: bool,
}

#[derive(Deserialize)]
struct InputPointerParams {
    x: u32,
    y: u32,
    #[serde(default)]
    buttons: u8,
    #[serde(default)]
    scroll: i32,
}

#[derive(Deserialize)]
struct RpcRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Deserialize)]
struct ShutdownParams {
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
struct SerialWriteParams {
    data: String,
}

/// Formats the initial `ready` event emitted once the VM is ready to run.
pub fn format_ready_event(pid: u32, forwards: &[BoundPortForward]) -> String {
    json!({
        "event": "ready",
        "protocol": CONTROL_PROTOCOL_VERSION,
        "pid": pid,
        "forwards": forwards,
    })
    .to_string()
}

/// Formats the terminal `state=stopped` event emitted when the VM stops.
pub fn format_stopped_event(reason: &str) -> String {
    json!({
        "event": "state",
        "state": "stopped",
        "reason": reason,
    })
    .to_string()
}

fn error_response(id: Value, code: &str, message: impl Into<String>) -> String {
    json!({
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
    .to_string()
}

fn result_response(id: Value, result: Value) -> String {
    json!({
        "id": id,
        "result": result,
    })
    .to_string()
}

/// Dispatches one JSON-lines RPC request line and returns the serialized JSON response line.
pub fn handle_request_line(line: &str, handler: &dyn ControlHandler) -> String {
    if line.len() > MAX_LINE_BYTES {
        return error_response(
            Value::Null,
            "E_LINE_TOO_LONG",
            format!("request line exceeds {MAX_LINE_BYTES} bytes"),
        );
    }

    let req: RpcRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return error_response(
                Value::Null,
                "E_INVALID_JSON",
                format!("malformed JSON request: {e}"),
            );
        }
    };

    let id = req.id.unwrap_or(Value::Null);
    match req.method.as_str() {
        "hello" => result_response(
            id,
            json!({
                "protocol": CONTROL_PROTOCOL_VERSION,
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
            }),
        ),
        "status" => {
            let snap = handler.status();
            result_response(id, serde_json::to_value(snap).unwrap_or(Value::Null))
        }
        "shutdown" => {
            let mode = match req.params {
                None | Some(Value::Null) => "acpi".to_owned(),
                Some(v) => match serde_json::from_value::<ShutdownParams>(v) {
                    Ok(p) => p.mode.unwrap_or_else(|| "acpi".to_owned()),
                    Err(e) => {
                        return error_response(
                            id,
                            "E_INVALID_PARAMS",
                            format!("invalid shutdown params: {e}"),
                        );
                    }
                },
            };
            match mode.as_str() {
                "acpi" => {
                    handler.shutdown_acpi();
                    result_response(id, json!({ "ok": true, "mode": "acpi" }))
                }
                "force" => {
                    handler.shutdown_force();
                    result_response(id, json!({ "ok": true, "mode": "force" }))
                }
                other => error_response(
                    id,
                    "E_INVALID_PARAMS",
                    format!("invalid shutdown mode {other:?}: expected 'acpi' or 'force'"),
                ),
            }
        }
        "serial.write" => {
            let params_val = match req.params {
                Some(v) => v,
                None => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        "serial.write requires params.data",
                    );
                }
            };
            let params: SerialWriteParams = match serde_json::from_value(params_val) {
                Ok(p) => p,
                Err(e) => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        format!("invalid serial.write params: {e}"),
                    );
                }
            };
            let bytes = params.data.as_bytes();
            handler.serial_write(bytes);
            result_response(id, json!({ "ok": true, "bytes": bytes.len() }))
        }
        "forward.list" => {
            let forwards = handler.forwards();
            result_response(id, json!({ "forwards": forwards }))
        }
        "display.info" => match handler.display_info() {
            Some(info) => result_response(id, serde_json::to_value(info).unwrap_or(Value::Null)),
            None => error_response(id, "E_NO_DISPLAY", "display device not enabled"),
        },
        "display.screenshot" => {
            let params_val = match req.params {
                Some(v) => v,
                None => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        "display.screenshot requires params.path",
                    );
                }
            };
            let params: ScreenshotParams = match serde_json::from_value(params_val) {
                Ok(p) => p,
                Err(e) => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        format!("invalid display.screenshot params: {e}"),
                    );
                }
            };
            match handler.display_screenshot_png() {
                Ok(png) => {
                    let path = std::path::Path::new(&params.path);
                    if let Some(parent) = path.parent()
                        && !parent.as_os_str().is_empty()
                        && let Err(e) = std::fs::create_dir_all(parent)
                    {
                        return error_response(
                            id,
                            "E_IO",
                            format!("failed to create screenshot dir: {e}"),
                        );
                    }
                    if let Err(e) = std::fs::write(path, &png) {
                        return error_response(
                            id,
                            "E_IO",
                            format!("failed to write screenshot: {e}"),
                        );
                    }
                    result_response(
                        id,
                        json!({ "ok": true, "path": params.path, "bytes": png.len() }),
                    )
                }
                Err(msg) => error_response(id, "E_NO_DISPLAY", msg),
            }
        }
        "input.key" => {
            let params_val = match req.params {
                Some(v) => v,
                None => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        "input.key requires params.code and params.pressed",
                    );
                }
            };
            let params: InputKeyParams = match serde_json::from_value(params_val) {
                Ok(p) => p,
                Err(e) => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        format!("invalid input.key params: {e}"),
                    );
                }
            };
            match handler.input_key(params.code, params.pressed) {
                Ok(()) => result_response(id, json!({ "ok": true })),
                Err(msg) => error_response(id, "E_NO_INPUT", msg),
            }
        }
        "input.pointer" => {
            let params_val = match req.params {
                Some(v) => v,
                None => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        "input.pointer requires params.x and params.y",
                    );
                }
            };
            let params: InputPointerParams = match serde_json::from_value(params_val) {
                Ok(p) => p,
                Err(e) => {
                    return error_response(
                        id,
                        "E_INVALID_PARAMS",
                        format!("invalid input.pointer params: {e}"),
                    );
                }
            };
            match handler.input_pointer(params.x, params.y, params.buttons, params.scroll) {
                Ok(()) => result_response(id, json!({ "ok": true })),
                Err(msg) => error_response(id, "E_NO_INPUT", msg),
            }
        }
        other => error_response(id, "E_UNKNOWN_METHOD", format!("unknown method: {other}")),
    }
}

/// Incremental newline-delimited frame accumulator that enforces [`MAX_LINE_BYTES`]
/// without ever allocating unbounded buffers on overlong lines.
struct LineAccumulator {
    buf: Vec<u8>,
    oversized: bool,
}

impl LineAccumulator {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
            oversized: false,
        }
    }

    /// Feeds raw bytes and invokes `on_line` for each completed line (`Ok(str)` or `Err(())` for > 64 KiB).
    fn push<F>(&mut self, chunk: &[u8], mut on_line: F)
    where
        F: FnMut(Result<&str, ()>),
    {
        for &b in chunk {
            if b == b'\n' {
                if self.oversized {
                    on_line(Err(()));
                    self.oversized = false;
                    self.buf.clear();
                } else {
                    if self.buf.last() == Some(&b'\r') {
                        self.buf.pop();
                    }
                    let line = String::from_utf8_lossy(&self.buf);
                    if !line.trim().is_empty() {
                        on_line(Ok(line.as_ref()));
                    }
                    self.buf.clear();
                }
            } else if !self.oversized {
                if self.buf.len() >= MAX_LINE_BYTES {
                    self.oversized = true;
                    self.buf.clear();
                } else {
                    self.buf.push(b);
                }
            }
        }
    }
}

/// Runs the cancellable `stdio` JSON-lines control loop on Windows until `stop` becomes `true`
/// or stdin reaches EOF.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn run_stdio_control_loop(handler: &dyn ControlHandler, stop: &AtomicBool) {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType, ReadFile,
    };
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let h_in: HANDLE = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if h_in.is_null() || h_in == INVALID_HANDLE_VALUE {
        return;
    }

    let file_type = unsafe { GetFileType(h_in) };
    let mut acc = LineAccumulator::new();
    let mut buf = [0u8; 4096];

    while !stop.load(Ordering::Acquire) {
        let to_read: u32 = match file_type {
            FILE_TYPE_PIPE => {
                let mut avail = 0u32;
                // SAFETY: `h_in` is a valid pipe handle.
                let ok = unsafe {
                    PeekNamedPipe(
                        h_in,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut avail,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    // Broken pipe / EOF on stdin.
                    break;
                }
                if avail == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                avail.min(buf.len() as u32)
            }
            FILE_TYPE_DISK => buf.len() as u32,
            FILE_TYPE_CHAR => {
                // SAFETY: Wait briefly on console input handle so we can notice `stop`.
                let w = unsafe { WaitForSingleObject(h_in, 25) };
                if w != WAIT_OBJECT_0 {
                    continue;
                }
                buf.len() as u32
            }
            _ => {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
        };

        let mut bytes_read = 0u32;
        // SAFETY: `buf` is valid for `to_read` bytes.
        let ok = unsafe {
            ReadFile(
                h_in,
                buf.as_mut_ptr(),
                to_read,
                &mut bytes_read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || bytes_read == 0 {
            break;
        }

        acc.push(&buf[..bytes_read as usize], |item| {
            let resp = match item {
                Ok(line) => handle_request_line(line, handler),
                Err(()) => error_response(
                    Value::Null,
                    "E_LINE_TOO_LONG",
                    format!("request line exceeds {MAX_LINE_BYTES} bytes"),
                ),
            };
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "{resp}");
            let _ = out.flush();
        });
    }
}

/// Owned Windows Named Pipe server (`PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE`,
/// `PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS`) with overlapped I/O
/// cancellation so the server thread stops immediately when the VM exits.
#[cfg(all(windows, target_arch = "x86_64"))]
pub struct NamedPipeServer {
    pipe: usize,
    stop_event: usize,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl NamedPipeServer {
    /// Creates the Windows Named Pipe instance before the VM starts running.
    pub fn create(pipe_path: &str) -> Result<Self, String> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
        };
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
        };
        use windows_sys::Win32::System::Threading::CreateEventW;

        let wide: Vec<u16> = OsStr::new(pipe_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is null-terminated UTF-16; all flags match Win32 `CreateNamedPipeW` spec.
        let pipe = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65_536,
                65_536,
                0,
                std::ptr::null(),
            )
        };
        if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "CreateNamedPipeW({pipe_path}) failed (Win32 error {err})"
            ));
        }

        // Manual-reset event signaled to wake overlapped waits immediately on VM stop.
        // SAFETY: Standard manual-reset anonymous event creation.
        let stop_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if stop_event.is_null() {
            let err = unsafe { GetLastError() };
            unsafe {
                CloseHandle(pipe);
            }
            return Err(format!("CreateEventW failed (Win32 error {err})"));
        }

        Ok(Self {
            pipe: pipe as usize,
            stop_event: stop_event as usize,
        })
    }

    /// Returns a lightweight thread-safe stopper handle that wakes the pipe server thread.
    pub fn stopper(&self) -> NamedPipeStopper {
        NamedPipeStopper {
            stop_event: self.stop_event,
        }
    }

    /// Serves sequential client connections until `stop` is signaled.
    pub fn serve(&self, handler: &dyn ControlHandler, stop: &AtomicBool) {
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
            WAIT_OBJECT_0,
        };
        use windows_sys::Win32::Storage::FileSystem::{FlushFileBuffers, ReadFile, WriteFile};
        use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
        use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};
        use windows_sys::Win32::System::Threading::{
            CreateEventW, INFINITE, ResetEvent, WaitForMultipleObjects,
        };

        let pipe = self.pipe as HANDLE;
        let stop_event = self.stop_event as HANDLE;

        // SAFETY: Manual-reset event for overlapped I/O completions.
        let io_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if io_event.is_null() {
            return;
        }

        let write_all_overlapped = |data: &[u8]| -> bool {
            let mut offset = 0usize;
            while offset < data.len() {
                unsafe {
                    ResetEvent(io_event);
                }
                let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
                ov.hEvent = io_event;
                let mut written = 0u32;
                let rem = &data[offset..];
                let ok = unsafe {
                    WriteFile(pipe, rem.as_ptr(), rem.len() as u32, &mut written, &mut ov)
                };
                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    if err != ERROR_IO_PENDING {
                        return false;
                    }
                    let handles = [io_event, stop_event];
                    let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 2000) };
                    if w != WAIT_OBJECT_0 {
                        unsafe {
                            CancelIoEx(pipe, &ov);
                            let _ = GetOverlappedResult(pipe, &ov, &mut written, 1);
                        }
                        return false;
                    }
                    if unsafe { GetOverlappedResult(pipe, &ov, &mut written, 0) } == 0 {
                        return false;
                    }
                }
                if written == 0 {
                    return false;
                }
                offset += written as usize;
            }
            true
        };

        while !stop.load(Ordering::Acquire) {
            unsafe {
                ResetEvent(io_event);
            }
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = io_event;

            let connected = if unsafe { ConnectNamedPipe(pipe, &mut ov) } != 0 {
                true
            } else {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_CONNECTED {
                    true
                } else if err == ERROR_IO_PENDING {
                    let handles = [io_event, stop_event];
                    let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if w == WAIT_OBJECT_0 {
                        let mut dummy = 0u32;
                        unsafe { GetOverlappedResult(pipe, &ov, &mut dummy, 0) != 0 }
                    } else {
                        unsafe {
                            CancelIoEx(pipe, &ov);
                            let mut dummy = 0u32;
                            let _ = GetOverlappedResult(pipe, &ov, &mut dummy, 1);
                        }
                        false
                    }
                } else {
                    false
                }
            };

            if !connected || stop.load(Ordering::Acquire) {
                if connected {
                    unsafe {
                        DisconnectNamedPipe(pipe);
                    }
                }
                break;
            }

            // Emit initial `ready` event to connected pipe client.
            let ready_line = format!(
                "{}\n",
                format_ready_event(std::process::id(), &handler.forwards())
            );
            if !write_all_overlapped(ready_line.as_bytes()) {
                unsafe {
                    DisconnectNamedPipe(pipe);
                }
                continue;
            }

            let mut acc = LineAccumulator::new();
            let mut read_buf = [0u8; 4096];

            while !stop.load(Ordering::Acquire) {
                unsafe {
                    ResetEvent(io_event);
                }
                let mut rov: OVERLAPPED = unsafe { std::mem::zeroed() };
                rov.hEvent = io_event;
                let mut got = 0u32;
                let ok = unsafe {
                    ReadFile(
                        pipe,
                        read_buf.as_mut_ptr(),
                        read_buf.len() as u32,
                        &mut got,
                        &mut rov,
                    )
                };
                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    if err != ERROR_IO_PENDING {
                        break;
                    }
                    let handles = [io_event, stop_event];
                    let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if w == WAIT_OBJECT_0 {
                        if unsafe { GetOverlappedResult(pipe, &rov, &mut got, 0) } == 0 || got == 0
                        {
                            break;
                        }
                    } else {
                        unsafe {
                            CancelIoEx(pipe, &rov);
                            let _ = GetOverlappedResult(pipe, &rov, &mut got, 1);
                        }
                        break;
                    }
                } else if got == 0 {
                    break;
                }

                let mut write_failed = false;
                acc.push(&read_buf[..got as usize], |item| {
                    if write_failed {
                        return;
                    }
                    let resp = match item {
                        Ok(line) => handle_request_line(line, handler),
                        Err(()) => error_response(
                            Value::Null,
                            "E_LINE_TOO_LONG",
                            format!("request line exceeds {MAX_LINE_BYTES} bytes"),
                        ),
                    };
                    let mut out = resp;
                    out.push('\n');
                    if !write_all_overlapped(out.as_bytes()) {
                        write_failed = true;
                    }
                });
                if write_failed {
                    break;
                }
            }

            if stop.load(Ordering::Acquire) {
                let reason = handler.stop_reason().unwrap_or("halted");
                let stopped = format!("{}\n", format_stopped_event(reason));
                let _ = write_all_overlapped(stopped.as_bytes());
            }

            unsafe {
                let _ = FlushFileBuffers(pipe);
                let _ = DisconnectNamedPipe(pipe);
            }
        }

        unsafe {
            CloseHandle(io_event);
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl Drop for NamedPipeServer {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        unsafe {
            if self.pipe != 0 {
                CloseHandle(self.pipe as HANDLE);
            }
            if self.stop_event != 0 {
                CloseHandle(self.stop_event as HANDLE);
            }
        }
    }
}

/// Thread-safe handle signaling a [`NamedPipeServer`] to wake and exit cleanly.
#[cfg(all(windows, target_arch = "x86_64"))]
#[derive(Clone, Copy)]
pub struct NamedPipeStopper {
    stop_event: usize,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl NamedPipeStopper {
    pub fn signal(&self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::Threading::SetEvent;
        if self.stop_event != 0 {
            // SAFETY: `stop_event` remains alive for the lifetime of `NamedPipeServer` within `thread::scope`.
            unsafe {
                let _ = SetEvent(self.stop_event as HANDLE);
            }
        }
    }
}

/// Convenience helper for emitting a single JSON event line to stdout atomically.
pub fn emit_stdout_line(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Shared holder used when wiring a `NamedPipeServer` into `std::thread::scope`.
#[cfg(all(windows, target_arch = "x86_64"))]
pub type SharedNamedPipeServer = Arc<NamedPipeServer>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    struct MockHandler {
        acpi_calls: AtomicUsize,
        force_calls: AtomicUsize,
        serial_written: Mutex<Vec<u8>>,
        forwards: Vec<BoundPortForward>,
    }

    impl MockHandler {
        fn new() -> Self {
            Self {
                acpi_calls: AtomicUsize::new(0),
                force_calls: AtomicUsize::new(0),
                serial_written: Mutex::new(Vec::new()),
                forwards: vec![BoundPortForward::tcp(51234, 8080)],
            }
        }
    }

    impl ControlHandler for MockHandler {
        fn status(&self) -> StatusSnapshot {
            StatusSnapshot {
                state: "running",
                cpus: 2,
                memory_mib: 1024,
                elapsed_ms: 420,
                vm_exits: 9001,
                forwards: self.forwards.clone(),
            }
        }

        fn forwards(&self) -> Vec<BoundPortForward> {
            self.forwards.clone()
        }

        fn shutdown_acpi(&self) {
            self.acpi_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn shutdown_force(&self) {
            self.force_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn serial_write(&self, data: &[u8]) {
            self.serial_written.lock().unwrap().extend_from_slice(data);
        }

        fn stop_reason(&self) -> Option<&'static str> {
            Some("force")
        }
    }

    #[test]
    fn parses_control_specs() {
        assert_eq!(ControlSpec::parse("stdio").unwrap(), ControlSpec::Stdio);
        assert_eq!(
            ControlSpec::parse(r"pipe:\\.\pipe\reims-vm-1").unwrap(),
            ControlSpec::NamedPipe(r"\\.\pipe\reims-vm-1".to_owned())
        );
        assert!(ControlSpec::parse(r"pipe:\\.\pipe\").is_err());
        assert!(ControlSpec::parse(r"pipe:\\.\pipe\a\b").is_err());
        assert!(ControlSpec::parse("tcp:127.0.0.1:9000").is_err());
    }

    #[test]
    fn handles_rpc_v1_methods_unknown_fields_and_errors() {
        let h = MockHandler::new();

        // hello (with extra unknown field ignored)
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":1,"method":"hello","unknown_field":true}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocol"], 1);
        assert_eq!(r["result"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(r["result"]["pid"], std::process::id());

        // status
        let r: Value =
            serde_json::from_str(&handle_request_line(r#"{"id":2,"method":"status"}"#, &h))
                .unwrap();
        assert_eq!(r["result"]["state"], "running");
        assert_eq!(r["result"]["cpus"], 2);
        assert_eq!(r["result"]["vm_exits"], 9001);
        assert_eq!(r["result"]["forwards"][0]["host"], "127.0.0.1:51234");
        assert_eq!(r["result"]["forwards"][0]["guest"], 8080);

        // forward.list
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":3,"method":"forward.list"}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["result"]["forwards"][0]["proto"], "tcp");

        // serial.write
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":4,"method":"serial.write","params":{"data":"uname -a\n"}}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["result"]["ok"], true);
        assert_eq!(r["result"]["bytes"], 9);
        assert_eq!(&*h.serial_written.lock().unwrap(), b"uname -a\n");

        // shutdown default (acpi) & force
        let r: Value =
            serde_json::from_str(&handle_request_line(r#"{"id":5,"method":"shutdown"}"#, &h))
                .unwrap();
        assert_eq!(r["result"]["mode"], "acpi");
        assert_eq!(h.acpi_calls.load(Ordering::SeqCst), 1);

        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":6,"method":"shutdown","params":{"mode":"force"}}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["result"]["mode"], "force");
        assert_eq!(h.force_calls.load(Ordering::SeqCst), 1);

        // unknown method -> E_UNKNOWN_METHOD
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":7,"method":"bogus.method"}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["id"], 7);
        assert_eq!(r["error"]["code"], "E_UNKNOWN_METHOD");

        // overlong line > 64 KiB -> E_LINE_TOO_LONG
        let huge = "a".repeat(MAX_LINE_BYTES + 1);
        let r: Value = serde_json::from_str(&handle_request_line(&huge, &h)).unwrap();
        assert_eq!(r["error"]["code"], "E_LINE_TOO_LONG");

        // display & input disabled defaults -> structured error codes
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":8,"method":"display.info"}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["error"]["code"], "E_NO_DISPLAY");
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":9,"method":"input.key","params":{"code":28,"pressed":true}}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["error"]["code"], "E_NO_INPUT");
        let r: Value = serde_json::from_str(&handle_request_line(
            r#"{"id":10,"method":"input.pointer","params":{"x":100,"y":200,"buttons":1}}"#,
            &h,
        ))
        .unwrap();
        assert_eq!(r["error"]["code"], "E_NO_INPUT");
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn named_pipe_server_roundtrip_and_clean_shutdown() {
        use std::fs::OpenOptions;
        use std::io::{BufRead, BufReader};

        let pipe_name = format!(r"\\.\pipe\reims-vmm-unit-test-{}", std::process::id());
        let server = Arc::new(NamedPipeServer::create(&pipe_name).unwrap());
        let stopper = server.stopper();
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(MockHandler::new());

        let s_srv = Arc::clone(&server);
        let s_stop = Arc::clone(&stop);
        let s_h = Arc::clone(&handler);
        let thread = std::thread::spawn(move || {
            s_srv.serve(s_h.as_ref(), &s_stop);
        });

        let mut client = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe_name)
            .unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());

        let mut ready_line = String::new();
        reader.read_line(&mut ready_line).unwrap();
        let ready: Value = serde_json::from_str(&ready_line).unwrap();
        assert_eq!(ready["event"], "ready");
        assert_eq!(ready["protocol"], 1);

        writeln!(client, r#"{{"id":42,"method":"hello"}}"#).unwrap();
        client.flush().unwrap();
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).unwrap();
        let resp: Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(resp["id"], 42);
        assert_eq!(resp["result"]["protocol"], 1);

        stop.store(true, Ordering::SeqCst);
        stopper.signal();

        let mut stopped_line = String::new();
        reader.read_line(&mut stopped_line).unwrap();
        let stopped: Value = serde_json::from_str(&stopped_line).unwrap();
        assert_eq!(stopped["event"], "state");
        assert_eq!(stopped["state"], "stopped");
        assert_eq!(stopped["reason"], "force");

        drop(reader);
        drop(client);
        thread.join().unwrap();
    }
}
