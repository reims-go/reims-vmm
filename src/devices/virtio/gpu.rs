//! VirtIO GPU device (`virtio-gpu`, Device ID 16, VirtIO spec section 5.7).
//!
//! The PCI-facing [`VirtioGpu`] only forwards popped chains to one dedicated worker thread. The
//! worker owns a [`GpuBackend`] (the built-in software [`Soft2D`] or VirGL 3D), executes commands
//! in order, and completes chains through the transport's `VirtioCompletionSink`, holding fenced
//! commands back until the backend reports their fence as retired. vCPUs therefore never wait for
//! rendering while holding the PCI bus lock.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::devices::virtio::queue::Descriptor;
use crate::devices::virtio::{
    ChainToken, DeferredCompletion, VIRTIO_F_INDIRECT_DESC, VIRTIO_F_VERSION_1, VIRTIO_ID_GPU,
    VirtioCompletionSink, VirtioDevice, write_chain_bytes,
};
use crate::memory::GuestRam;

const QUEUE_CONTROL: usize = 0;
const QUEUE_CURSOR: usize = 1;
const CONTROL_QUEUE_SIZE: u16 = 64;
/// VirGL command buffers span many pages, so the 3D control queue is larger (as in QEMU).
const CONTROL_QUEUE_SIZE_3D: u16 = 256;
const CURSOR_QUEUE_SIZE: u16 = 16;

/// Feature bit 0: 3D (VirGL) command support.
pub(super) const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
/// `virtio_gpu_ctrl_hdr.flags` bit 0: respond only when the command has completed on the GPU.
const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;

// VirtIO GPU command types (spec 5.7.6.7)
pub(super) const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub(super) const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub(super) const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub(super) const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub(super) const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub(super) const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub(super) const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub(super) const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub(super) const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub(super) const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;
pub(super) const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
pub(super) const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
pub(super) const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
pub(super) const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
pub(super) const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
pub(super) const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
pub(super) const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
pub(super) const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;
pub(super) const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
pub(super) const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU response types
pub(super) const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub(super) const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub(super) const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub(super) const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub(super) const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub(super) const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
pub(super) const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub(super) const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
pub(super) const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Pixel formats
const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
const VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM: u32 = 3;
const VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM: u32 = 4;
const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
const VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM: u32 = 68;
const VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM: u32 = 121;
const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134;

pub(super) const MAX_RESOURCE_DIM: u32 = 4096;
pub(super) const CTRL_HDR_LEN: usize = 24;
/// Largest request accepted from the guest; real drivers stay far below this.
const MAX_REQUEST_LEN: usize = 64 * 1024 * 1024;

/// Shared host-side framebuffer updated whenever the guest flushes scanout 0.
///
/// `rgba` is an immutable, reference-counted frame: cloning a `DisplayState` under its mutex is
/// O(1), so readers (screenshot, window) never copy or encode pixels while holding the lock.
#[derive(Debug, Clone)]
pub struct DisplayState {
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub frame_count: u64,
    pub rgba: Arc<Vec<u8>>,
}

impl DisplayState {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            active: false,
            frame_count: 0,
            rgba: Arc::new(vec![0u8; (width as usize) * (height as usize) * 4]),
        }
    }

    /// Encodes the current RGBA8 framebuffer into a standard valid PNG byte vector
    /// using stored (uncompressed) DEFLATE blocks — zero external crate dependencies.
    pub fn encode_png(&self) -> Vec<u8> {
        encode_rgba_png(self.width, self.height, &self.rgba)
    }
}

/// Publishes finished frames into the shared [`DisplayState`], recycling retired buffers.
pub(super) struct FramePublisher {
    shared: Arc<Mutex<DisplayState>>,
    spare: Vec<u8>,
}

impl FramePublisher {
    pub(super) fn new(shared: Arc<Mutex<DisplayState>>) -> Self {
        Self {
            shared,
            spare: Vec::new(),
        }
    }

    pub(super) fn set_active(&self, active: bool) {
        self.shared.lock().unwrap().active = active;
    }

    /// Lets `fill` write a `width * height` RGBA8 frame, then swaps it in. `flushes` is how many
    /// guest flushes this frame stands for.
    pub(super) fn publish(
        &mut self,
        width: u32,
        height: u32,
        flushes: u64,
        fill: impl FnOnce(&mut [u8]),
    ) {
        let mut frame = std::mem::take(&mut self.spare);
        frame.resize((width as usize) * (height as usize) * 4, 0);
        fill(&mut frame);
        let previous = {
            let mut st = self.shared.lock().unwrap();
            st.width = width;
            st.height = height;
            st.active = true;
            st.frame_count = st.frame_count.saturating_add(flushes);
            std::mem::replace(&mut st.rgba, Arc::new(frame))
        };
        // Reuse the old allocation unless a reader still holds that frame.
        self.spare = Arc::try_unwrap(previous).unwrap_or_default();
    }
}

/// Backend selected with `--gpu-backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuBackendKind {
    /// VirGL when it initializes, otherwise the software backend.
    #[default]
    Auto,
    Soft2D,
    Virgl,
}

impl GpuBackendKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "auto" => Ok(Self::Auto),
            "2d" => Ok(Self::Soft2D),
            "virgl" => Ok(Self::Virgl),
            other => Err(format!(
                "invalid --gpu-backend {other:?} (expected 'auto', '2d' or 'virgl')"
            )),
        }
    }
}

/// Command executor owned by the GPU worker thread. Implementations may be thread-bound (GL), so
/// they are created, used and dropped on that thread.
pub(super) trait GpuBackend {
    fn name(&self) -> &'static str;
    /// Device-specific feature bits offered in addition to the generic VirtIO ones.
    fn features(&self) -> u64 {
        0
    }
    fn num_capsets(&self) -> u32 {
        0
    }
    /// Executes one control or cursor command and returns the complete response.
    fn execute(&mut self, req: &[u8], mem: &Arc<GuestRam>) -> Vec<u8>;
    /// Inserts a fence after all work executed so far. Returns `false` if that work has already
    /// completed; otherwise [`GpuBackend::poll`] reports `token` (or a later one) once it has.
    fn create_fence(&mut self, _token: u32) -> bool {
        false
    }
    /// Advances asynchronous work and appends retired fence tokens.
    fn poll(&mut self, _retired: &mut Vec<u32>) {}
    /// `true` while asynchronous work other than guest fences needs frequent polling.
    fn busy(&self) -> bool {
        false
    }
    /// How often `poll` must run while nothing is pending; `None` for never.
    fn idle_poll(&self) -> Option<Duration> {
        None
    }
    /// Destroys all guest-created state and drops every reference to guest memory.
    fn reset(&mut self);
}

pub(super) fn req_u32(req: &[u8], offset: usize) -> u32 {
    req.get(offset..offset + 4)
        .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

pub(super) fn req_u64(req: &[u8], offset: usize) -> u64 {
    u64::from(req_u32(req, offset)) | (u64::from(req_u32(req, offset + 4)) << 32)
}

/// Builds a response header, echoing fence and context IDs for fenced requests.
pub(super) fn make_resp_hdr(resp_type: u32, req: &[u8]) -> [u8; CTRL_HDR_LEN] {
    let mut hdr = [0u8; CTRL_HDR_LEN];
    hdr[0..4].copy_from_slice(&resp_type.to_le_bytes());
    if req.len() >= CTRL_HDR_LEN && (req_u32(req, 4) & VIRTIO_GPU_FLAG_FENCE) != 0 {
        hdr[4..8].copy_from_slice(&VIRTIO_GPU_FLAG_FENCE.to_le_bytes());
        hdr[8..20].copy_from_slice(&req[8..20]);
    }
    hdr
}

/// `GET_DISPLAY_INFO` response with scanout 0 enabled at `width` x `height`.
pub(super) fn display_info_resp(req: &[u8], width: u32, height: u32) -> Vec<u8> {
    // Header (24B) + 16 * virtio_gpu_display_one (24B each = 384B) = 408B
    let mut resp = vec![0u8; CTRL_HDR_LEN + 16 * 24];
    resp[..CTRL_HDR_LEN].copy_from_slice(&make_resp_hdr(VIRTIO_GPU_RESP_OK_DISPLAY_INFO, req));
    // pmodes[0]: rect { x=0, y=0, width, height }, enabled=1, flags=0
    let base = CTRL_HDR_LEN;
    resp[base + 8..base + 12].copy_from_slice(&width.to_le_bytes());
    resp[base + 12..base + 16].copy_from_slice(&height.to_le_bytes());
    resp[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());
    resp
}

struct GpuResource2D {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>, // width * height * 4 raw guest pixel format
    backing: Vec<(u64, u32)>,
}

/// Zero-dependency software backend: 2D resources in host memory, scanout 0 only.
struct Soft2D {
    display_width: u32,
    display_height: u32,
    scanout0_resource: u32,
    resources: HashMap<u32, GpuResource2D>,
    display: FramePublisher,
}

impl Soft2D {
    fn new(width: u32, height: u32, shared: Arc<Mutex<DisplayState>>) -> Self {
        Self {
            display_width: width,
            display_height: height,
            scanout0_resource: 0,
            resources: HashMap::new(),
            display: FramePublisher::new(shared),
        }
    }

    fn handle_control_cmd(&mut self, req: &[u8], mem: &GuestRam) -> Vec<u8> {
        if req.len() < CTRL_HDR_LEN {
            return make_resp_hdr(VIRTIO_GPU_RESP_ERR_UNSPEC, req).to_vec();
        }
        let cmd_type = u32::from_le_bytes(req[0..4].try_into().unwrap());
        match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                display_info_resp(req, self.display_width, self.display_height)
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                if req.len() < 40 {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let width = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let height = u32::from_le_bytes(req[36..40].try_into().unwrap());
                if res_id == 0
                    || width == 0
                    || height == 0
                    || width > MAX_RESOURCE_DIM
                    || height > MAX_RESOURCE_DIM
                {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let byte_len = (width as usize) * (height as usize) * 4;
                self.resources.insert(
                    res_id,
                    GpuResource2D {
                        width,
                        height,
                        format,
                        pixels: vec![0u8; byte_len],
                        backing: Vec::new(),
                    },
                );
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                if req.len() >= 28 {
                    let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                    self.resources.remove(&res_id);
                    if self.scanout0_resource == res_id {
                        self.scanout0_resource = 0;
                    }
                }
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                if req.len() < 48 {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let scanout_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[44..48].try_into().unwrap());
                if scanout_id != 0 {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID, req).to_vec();
                }
                if res_id != 0 && !self.resources.contains_key(&res_id) {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, req).to_vec();
                }
                self.scanout0_resource = res_id;
                self.display.set_active(res_id != 0);
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                if req.len() < 32 {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let nr_entries = u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize;
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, req).to_vec();
                };
                if req.len() < 32 + nr_entries.saturating_mul(16) {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let mut backing = Vec::with_capacity(nr_entries);
                for idx in 0..nr_entries {
                    let off = 32 + idx * 16;
                    let addr = u64::from_le_bytes(req[off..off + 8].try_into().unwrap());
                    let length = u32::from_le_bytes(req[off + 8..off + 12].try_into().unwrap());
                    backing.push((addr, length));
                }
                res.backing = backing;
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                if req.len() >= 28 {
                    let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                    if let Some(res) = self.resources.get_mut(&res_id) {
                        res.backing.clear();
                    }
                }
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < 56 {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let rx = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let ry = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let rw = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let rh = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let offset = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());

                let Some(res) = self.resources.get_mut(&res_id) else {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, req).to_vec();
                };
                transfer_rect_from_backing(res, mem, rx, ry, rw, rh, offset);
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                if req.len() < 48 {
                    return make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req).to_vec();
                }
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                if res_id == self.scanout0_resource
                    && let Some(res) = self.resources.get(&res_id)
                {
                    self.display.publish(res.width, res.height, 1, |rgba| {
                        convert_pixels_to_rgba(res.format, &res.pixels, rgba);
                    });
                }
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => {
                make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            _ => make_resp_hdr(VIRTIO_GPU_RESP_ERR_UNSPEC, req).to_vec(),
        }
    }
}

fn read_backing_slice(backing: &[(u64, u32)], mem: &GuestRam, mut src_off: u64, dst: &mut [u8]) {
    let mut dst_pos = 0usize;
    for &(seg_gpa, seg_len) in backing {
        let seg_len_u64 = u64::from(seg_len);
        if src_off >= seg_len_u64 {
            src_off -= seg_len_u64;
            continue;
        }
        let avail = (seg_len_u64 - src_off) as usize;
        let copy_len = avail.min(dst.len() - dst_pos);
        let _ = mem.read_gpa(seg_gpa + src_off, &mut dst[dst_pos..dst_pos + copy_len]);
        dst_pos += copy_len;
        src_off = 0;
        if dst_pos >= dst.len() {
            break;
        }
    }
}

fn transfer_rect_from_backing(
    res: &mut GpuResource2D,
    mem: &GuestRam,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    base_offset: u64,
) {
    if res.backing.is_empty() || rx >= res.width || ry >= res.height {
        return;
    }
    let copy_w = rw.min(res.width - rx) as usize;
    let copy_h = rh.min(res.height - ry) as usize;
    let stride = (res.width as usize) * 4;
    let row_bytes = copy_w * 4;

    for row in 0..copy_h {
        let dst_off = ((ry as usize) + row) * stride + (rx as usize) * 4;
        let src_off = if base_offset == 0 {
            dst_off as u64
        } else {
            base_offset + (row * stride) as u64
        };
        if dst_off + row_bytes <= res.pixels.len() {
            read_backing_slice(
                &res.backing,
                mem,
                src_off,
                &mut res.pixels[dst_off..dst_off + row_bytes],
            );
        }
    }
}

fn convert_pixels_to_rgba(format: u32, src: &[u8], dst: &mut [u8]) {
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        match format {
            VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM => {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xFF;
            }
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM | VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM => {
                d.copy_from_slice(s);
            }
            VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM | VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM => {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 0xFF;
            }
            VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM => {
                d[0] = s[1];
                d[1] = s[2];
                d[2] = s[3];
                d[3] = s[0];
            }
            VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM => {
                d[0] = s[1];
                d[1] = s[2];
                d[2] = s[3];
                d[3] = 0xFF;
            }
            _ => {
                // Default BGRA -> RGBA with opaque alpha
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xFF;
            }
        }
    }
}

impl GpuBackend for Soft2D {
    fn name(&self) -> &'static str {
        "2d"
    }

    fn execute(&mut self, req: &[u8], mem: &Arc<GuestRam>) -> Vec<u8> {
        self.handle_control_cmd(req, mem)
    }

    fn reset(&mut self) {
        self.scanout0_resource = 0;
        self.resources.clear();
        self.display.set_active(false);
    }
}

fn create_backend(
    kind: GpuBackendKind,
    width: u32,
    height: u32,
    shared: Arc<Mutex<DisplayState>>,
) -> Result<Box<dyn GpuBackend>, String> {
    if kind != GpuBackendKind::Soft2D {
        #[cfg(all(windows, target_arch = "x86_64"))]
        let virgl = crate::devices::virtio::gpu_virgl::VirglBackend::new(
            width,
            height,
            Arc::clone(&shared),
        )
        .map(|b| Box::new(b) as Box<dyn GpuBackend>);
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        let virgl = Err::<Box<dyn GpuBackend>, _>("requires Windows x64".to_owned());
        match virgl {
            Ok(backend) => return Ok(backend),
            Err(e) if kind == GpuBackendKind::Virgl => {
                return Err(format!("--gpu-backend virgl is unavailable: {e}"));
            }
            Err(e) => {
                eprintln!("[reims-vmm] VirGL 3D unavailable, using the 2D software backend: {e}");
            }
        }
    }
    Ok(Box::new(Soft2D::new(width, height, shared)))
}

// --- Worker thread ---

/// How long the worker busy-polls after a command before it falls back to millisecond waits.
/// Most guest-visible fences (texture reads, small submissions) retire within this window.
const FENCE_SPIN: Duration = Duration::from_micros(300);
const FENCE_POLL: Duration = Duration::from_millis(1);

enum GpuMsg {
    AttachSink(Weak<dyn VirtioCompletionSink>),
    Chain(GpuJob),
    Reset,
    Shutdown,
}

struct GpuJob {
    token: ChainToken,
    chain: Vec<Descriptor>,
    mem: Arc<GuestRam>,
    /// Value of `ResetSync::requested` at submission; the job is stale if a reset followed.
    generation: u64,
}

/// Counts device resets requested by the driver and finished by the worker.
#[derive(Default)]
struct ResetSync {
    requested: AtomicU64,
    completed: AtomicU64,
}

/// Marks every reset as finished once the worker is gone, so a guest never waits on a dead thread.
struct WorkerExitGuard(Arc<ResetSync>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.0.completed.store(u64::MAX, Ordering::Release);
    }
}

struct PendingFence {
    token: u32,
    signaled: bool,
    completion: DeferredCompletion,
}

/// Fenced commands in submission order.
///
/// Backends only carry 32-bit fence tokens while guests use 64-bit fence IDs, so each fenced
/// command gets a locally allocated token and the guest ID stays in the stored response. Tokens
/// are compared by signed distance, which stays correct across `u32` wraparound because far fewer
/// than 2^31 commands can be in flight.
#[derive(Default)]
struct FenceQueue {
    next_token: u32,
    pending: VecDeque<PendingFence>,
}

impl FenceQueue {
    fn allocate_token(&mut self) -> u32 {
        let token = self.next_token;
        self.next_token = token.wrapping_add(1);
        token
    }

    fn push(&mut self, token: u32, signaled: bool, completion: DeferredCompletion) {
        self.pending.push_back(PendingFence {
            token,
            signaled,
            completion,
        });
    }

    /// Marks all commands up to and including `token` as finished.
    fn signal(&mut self, token: u32) {
        for f in &mut self.pending {
            if (token.wrapping_sub(f.token) as i32) < 0 {
                break;
            }
            f.signaled = true;
        }
    }

    /// Removes the next finished command. Fence order is preserved: Linux treats a completed
    /// fence as completing every earlier fence of the same context.
    fn pop_signaled(&mut self) -> Option<DeferredCompletion> {
        if !self.pending.front()?.signaled {
            return None;
        }
        self.pending.pop_front().map(|f| f.completion)
    }
}

/// Raises the system timer resolution while fences are pending; the default 15.6 ms tick would
/// otherwise cap guest frame rates.
#[derive(Default)]
struct HighResTimer(bool);

impl HighResTimer {
    fn set(&mut self, on: bool) {
        if self.0 == on {
            return;
        }
        self.0 = on;
        #[cfg(windows)]
        // SAFETY: plain system calls; begin/end are balanced by the state flag and `Drop`.
        unsafe {
            if on {
                windows_sys::Win32::Media::timeBeginPeriod(1);
            } else {
                windows_sys::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        self.set(false);
    }
}

struct GpuWorker {
    backend: Box<dyn GpuBackend>,
    resets: Arc<ResetSync>,
    sink: Option<Weak<dyn VirtioCompletionSink>>,
    fences: FenceQueue,
    done: Vec<DeferredCompletion>,
    retired: Vec<u32>,
    timer: HighResTimer,
}

impl GpuWorker {
    fn new(backend: Box<dyn GpuBackend>, resets: Arc<ResetSync>) -> Self {
        Self {
            backend,
            resets,
            sink: None,
            fences: FenceQueue::default(),
            done: Vec::new(),
            retired: Vec::new(),
            timer: HighResTimer::default(),
        }
    }

    fn run(mut self, rx: &Receiver<GpuMsg>) {
        let mut spin_until = Instant::now();
        loop {
            let waiting = !self.fences.pending.is_empty() || self.backend.busy();
            let next = if waiting && Instant::now() < spin_until {
                std::thread::yield_now();
                rx.try_recv()
            } else {
                let timeout = if waiting {
                    Some(FENCE_POLL)
                } else {
                    self.backend.idle_poll()
                };
                match timeout {
                    Some(t) => {
                        if waiting {
                            self.timer.set(true);
                        }
                        rx.recv_timeout(t).map_err(|e| match e {
                            RecvTimeoutError::Timeout => {
                                if !waiting {
                                    self.timer.set(false);
                                }
                                TryRecvError::Empty
                            }
                            RecvTimeoutError::Disconnected => TryRecvError::Disconnected,
                        })
                    }
                    None => rx.recv().map_err(|_| TryRecvError::Disconnected),
                }
            };
            match next {
                Ok(msg) => {
                    // Execute everything already queued before publishing completions together.
                    let mut msg = Some(msg);
                    while let Some(m) = msg {
                        if !self.handle(m) {
                            return;
                        }
                        msg = rx.try_recv().ok();
                    }
                    spin_until = Instant::now() + FENCE_SPIN;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return,
            }
            self.poll_backend();
            self.deliver();
        }
    }

    /// Returns `false` when the worker must exit.
    fn handle(&mut self, msg: GpuMsg) -> bool {
        match msg {
            GpuMsg::AttachSink(sink) => self.sink = Some(sink),
            GpuMsg::Chain(job) => {
                // A reset is queued behind this job: its buffers no longer belong to the device.
                if job.generation == self.resets.requested.load(Ordering::Acquire) {
                    self.execute(job);
                }
            }
            GpuMsg::Reset => {
                self.fences.pending.clear();
                self.done.clear();
                self.backend.reset();
                self.resets.completed.fetch_add(1, Ordering::Release);
            }
            GpuMsg::Shutdown => return false,
        }
        true
    }

    fn execute(&mut self, job: GpuJob) {
        let req = read_chain_bytes(&job.chain, &job.mem);
        let response = match req {
            Some(ref req) => self.backend.execute(req, &job.mem),
            None => make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, &[]).to_vec(),
        };
        let completion = DeferredCompletion {
            token: job.token,
            chain: job.chain,
            response,
        };
        let fenced = (req_u32(&completion.response, 4) & VIRTIO_GPU_FLAG_FENCE) != 0;
        if fenced {
            let token = self.fences.allocate_token();
            let pending = self.backend.create_fence(token);
            self.fences.push(token, !pending, completion);
        } else {
            self.done.push(completion);
        }
    }

    fn poll_backend(&mut self) {
        self.backend.poll(&mut self.retired);
        for token in self.retired.drain(..) {
            self.fences.signal(token);
        }
        while let Some(completion) = self.fences.pop_signaled() {
            self.done.push(completion);
        }
    }

    fn deliver(&mut self) {
        if self.done.is_empty() {
            return;
        }
        let done = std::mem::take(&mut self.done);
        if let Some(sink) = self.sink.as_ref().and_then(Weak::upgrade) {
            sink.complete_chains(done);
        }
    }
}

/// Gathers the device-readable part of a chain; `None` if it is oversized or not in guest RAM.
fn read_chain_bytes(chain: &[Descriptor], mem: &GuestRam) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for d in chain.iter().filter(|d| !d.is_write) {
        let len = d.len as usize;
        let start = out.len();
        if start + len > MAX_REQUEST_LEN {
            return None;
        }
        out.resize(start + len, 0);
        mem.read_gpa(d.addr, &mut out[start..]).ok()?;
    }
    Some(out)
}

/// Owns the worker thread. Dropping it stops and joins the worker, so it must not be dropped
/// while holding the transport lock.
pub struct GpuWorkerHandle {
    tx: Sender<GpuMsg>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for GpuWorkerHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(GpuMsg::Shutdown);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("[reims-vmm] warning: GPU worker thread panicked");
        }
    }
}

/// PCI-facing `virtio-gpu` device; see the module documentation.
pub struct VirtioGpu {
    events_read: u32,
    backend_name: &'static str,
    features: u64,
    num_capsets: u32,
    queue_sizes: [u16; 2],
    resets: Arc<ResetSync>,
    tx: Sender<GpuMsg>,
}

impl VirtioGpu {
    /// Starts the GPU worker and waits until its backend is ready, so that feature bits are final
    /// before the guest can see the device.
    pub fn new(
        width: u32,
        height: u32,
        kind: GpuBackendKind,
    ) -> Result<(Self, Arc<Mutex<DisplayState>>, GpuWorkerHandle), String> {
        let w = width.clamp(320, MAX_RESOURCE_DIM);
        let h = height.clamp(240, MAX_RESOURCE_DIM);
        let shared = Arc::new(Mutex::new(DisplayState::new(w, h)));
        let backend_shared = Arc::clone(&shared);
        let (gpu, worker) = Self::with_backend(move || create_backend(kind, w, h, backend_shared))?;
        Ok((gpu, shared, worker))
    }

    fn with_backend(
        create: impl FnOnce() -> Result<Box<dyn GpuBackend>, String> + Send + 'static,
    ) -> Result<(Self, GpuWorkerHandle), String> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let resets = Arc::new(ResetSync::default());
        let worker_resets = Arc::clone(&resets);
        let thread = std::thread::Builder::new()
            .name("virtio-gpu".to_owned())
            .spawn(move || {
                let _exit = WorkerExitGuard(Arc::clone(&worker_resets));
                let backend = match create() {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok((
                    backend.name(),
                    backend.features(),
                    backend.num_capsets(),
                )));
                GpuWorker::new(backend, worker_resets).run(&rx);
            })
            .map_err(|e| format!("failed to start GPU worker thread: {e}"))?;
        let worker = GpuWorkerHandle {
            tx: tx.clone(),
            thread: Some(thread),
        };
        let (backend_name, features, num_capsets) = ready_rx
            .recv()
            .map_err(|_| "GPU worker thread died during initialization".to_owned())??;
        let control_size = if (features & VIRTIO_GPU_F_VIRGL) != 0 {
            CONTROL_QUEUE_SIZE_3D
        } else {
            CONTROL_QUEUE_SIZE
        };
        let gpu = Self {
            events_read: 0,
            backend_name,
            features,
            num_capsets,
            queue_sizes: [control_size, CURSOR_QUEUE_SIZE],
            resets,
            tx,
        };
        Ok((gpu, worker))
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_GPU
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_F_INDIRECT_DESC | self.features
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts = 1
        cfg[12..16].copy_from_slice(&self.num_capsets.to_le_bytes());
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.len() >= 4 {
            let clear = u32::from_le_bytes(data[0..4].try_into().unwrap());
            self.events_read &= !clear;
        }
    }

    /// Synchronous path, reached only without deferred completion (or with a dead worker):
    /// commands need the worker thread, so report failure to the driver.
    fn process_chain(&mut self, _queue_idx: usize, chain: &[Descriptor], mem: &GuestRam) -> u32 {
        write_chain_bytes(chain, mem, &make_resp_hdr(VIRTIO_GPU_RESP_ERR_UNSPEC, &[]))
    }

    fn submit_chain(
        &mut self,
        token: ChainToken,
        chain: Vec<Descriptor>,
        mem: &Arc<GuestRam>,
    ) -> Option<u32> {
        debug_assert!(token.queue_idx == QUEUE_CONTROL || token.queue_idx == QUEUE_CURSOR);
        let job = GpuJob {
            token,
            chain,
            mem: Arc::clone(mem),
            generation: self.resets.requested.load(Ordering::Relaxed),
        };
        match self.tx.send(GpuMsg::Chain(job)) {
            Ok(()) => None,
            Err(e) => match e.0 {
                GpuMsg::Chain(job) => Some(self.process_chain(token.queue_idx, &job.chain, mem)),
                _ => Some(0),
            },
        }
    }

    fn attach_completion_sink(&mut self, sink: Weak<dyn VirtioCompletionSink>) {
        let _ = self.tx.send(GpuMsg::AttachSink(sink));
    }

    fn reset_pending(&self) -> bool {
        self.resets.completed.load(Ordering::Acquire)
            < self.resets.requested.load(Ordering::Acquire)
    }

    fn reset(&mut self) {
        self.events_read = 0;
        self.resets.requested.fetch_add(1, Ordering::AcqRel);
        let _ = self.tx.send(GpuMsg::Reset);
    }
}

// --- Zero-dependency PNG encoder (stored DEFLATE blocks + IEEE CRC32 + Adler32) ---

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len() + 1024);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth = 8
    ihdr[9] = 6; // color type = RGBA
    push_png_chunk(&mut out, b"IHDR", &ihdr);

    // Filtered scanlines: filter type 0 (None) + RGBA row bytes
    let row_len = (width as usize) * 4;
    let mut raw = Vec::with_capacity((height as usize) * (row_len + 1));
    for y in 0..height as usize {
        raw.push(0u8);
        let start = y * row_len;
        if start + row_len <= rgba.len() {
            raw.extend_from_slice(&rgba[start..start + row_len]);
        } else {
            raw.resize(raw.len() + row_len, 0);
        }
    }

    // Wrap raw scanlines in valid zlib stream using uncompressed DEFLATE blocks (max 65535 B each)
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no dict, check bits valid (0x7801 % 31 == 0)
    let mut pos = 0usize;
    while pos < raw.len() || pos == 0 {
        let end = (pos + 65535).min(raw.len());
        let is_final = end >= raw.len();
        let len = (end - pos) as u16;
        zlib.push(u8::from(is_final)); // BFINAL | BTYPE=00 (stored)
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
        if is_final {
            break;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    push_png_chunk(&mut out, b"IDAT", &zlib);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Minimal guest driver for tests: talks to the device through the real PCI transport.
#[cfg(test)]
pub(super) mod test_rig {
    use super::*;
    use crate::devices::ioapic::IoApic;
    use crate::devices::pci::PciDevice;
    use crate::devices::virtio::pci::*;
    use crate::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
    use crate::memory::GuestMemory;

    const BAR: u64 = 0xC000_0000;
    const DESC: u64 = 0x1_0000;
    const AVAIL: u64 = 0x1_4000;
    const USED: u64 = 0x1_8000;
    const REQ: u64 = 0x2_0000;
    const RESP: u64 = 0x4_0000;
    const RESP_LEN: u32 = 0x4000;
    pub const QUEUE_SIZE: u16 = 4;
    const TIMEOUT: Duration = Duration::from_secs(10);

    pub fn cmd(cmd_type: u32, ctx_id: u32, body: &[u32]) -> Vec<u8> {
        cmd_with_payload(cmd_type, ctx_id, body, &[])
    }

    pub fn cmd_with_payload(cmd_type: u32, ctx_id: u32, body: &[u32], payload: &[u8]) -> Vec<u8> {
        let mut req = vec![0u8; CTRL_HDR_LEN];
        req[0..4].copy_from_slice(&cmd_type.to_le_bytes());
        req[16..20].copy_from_slice(&ctx_id.to_le_bytes());
        req.extend(body.iter().flat_map(|w| w.to_le_bytes()));
        req.extend_from_slice(payload);
        req
    }

    pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    pub struct Rig {
        // Dropped first, without the transport lock held.
        _worker: GpuWorkerHandle,
        pub mem: Arc<GuestRam>,
        pub transport: Arc<Mutex<VirtioPciTransport>>,
        shared: Arc<Mutex<DisplayState>>,
        avail: u16,
    }

    impl Rig {
        pub fn new(width: u32, height: u32, kind: GpuBackendKind) -> Result<Self, String> {
            let (gpu, shared, worker) = VirtioGpu::new(width, height, kind)?;
            Ok(Self::attach(gpu, shared, worker))
        }

        pub fn with_backend(
            create: impl FnOnce() -> Result<Box<dyn GpuBackend>, String> + Send + 'static,
        ) -> Self {
            let (gpu, worker) = VirtioGpu::with_backend(create).unwrap();
            let shared = Arc::new(Mutex::new(DisplayState::new(640, 480)));
            Self::attach(gpu, shared, worker)
        }

        fn attach(
            gpu: VirtioGpu,
            shared: Arc<Mutex<DisplayState>>,
            worker: GpuWorkerHandle,
        ) -> Self {
            let mem = GuestMemory::new(16 << 20).unwrap().into_ram();
            let ioapic = Arc::new(Mutex::new(IoApic::new(Arc::new(|_, _, _, _| {}))));
            let transport =
                VirtioPciTransport::new(Box::new(gpu), Arc::clone(&mem), ioapic, 16, BAR)
                    .into_shared();
            let mut rig = Self {
                _worker: worker,
                mem,
                transport,
                shared,
                avail: 0,
            };
            rig.activate();
            rig
        }

        pub fn read(&self, offset: u64, size: u8) -> u64 {
            let mut t = self.transport.lock().unwrap();
            t.mmio_read(BAR + offset, size).unwrap()
        }

        pub fn write(&self, offset: u64, size: u8, value: u64) {
            let mut t = self.transport.lock().unwrap();
            assert!(t.mmio_write(BAR + offset, size, value));
        }

        pub fn activate(&mut self) {
            self.write(COMMON_DEVICE_STATUS, 1, 3);
            self.write(COMMON_DRIVER_FEATURE_SELECT, 4, 1);
            self.write(COMMON_DRIVER_FEATURE, 4, 1);
            self.write(COMMON_DEVICE_STATUS, 1, 0xB);
            assert_eq!(self.read(COMMON_DEVICE_STATUS, 1), 0xB);
            self.mem.write_gpa(AVAIL, &[0; 64]).unwrap();
            self.mem.write_gpa(USED, &[0; 64]).unwrap();
            self.avail = 0;
            self.write(COMMON_QUEUE_SELECT, 2, 0);
            self.write(COMMON_QUEUE_SIZE, 2, u64::from(QUEUE_SIZE));
            self.write(COMMON_QUEUE_DESC_LOW, 8, DESC);
            self.write(COMMON_QUEUE_DRIVER_LOW, 8, AVAIL);
            self.write(COMMON_QUEUE_DEVICE_LOW, 8, USED);
            self.write(COMMON_QUEUE_ENABLE, 2, 1);
            self.write(COMMON_DEVICE_STATUS, 1, 0xF);
        }

        pub fn reset_and_reactivate(&mut self) {
            self.write(COMMON_DEVICE_STATUS, 1, 0);
            wait_until("reset", || self.read(COMMON_DEVICE_STATUS, 1) == 0);
            self.activate();
        }

        pub fn device_features(&self) -> u64 {
            self.write(COMMON_DEVICE_FEATURE_SELECT, 4, 0);
            self.read(COMMON_DEVICE_FEATURE, 4)
        }

        pub fn read_config_u32(&self, offset: u64) -> u32 {
            self.read(DEVICE_CFG_OFFSET + offset, 4) as u32
        }

        /// Places `req` in slot 0 or 1 (own descriptors and buffers) and makes it available.
        pub fn enqueue(&mut self, slot: u16, req: &[u8]) {
            assert!(slot < QUEUE_SIZE / 2 && req.len() <= 0x1_0000);
            let (head, s) = (slot * 2, u64::from(slot));
            self.mem.write_gpa(REQ + s * 0x1_0000, req).unwrap();
            for (i, addr, len, flags) in [
                (
                    head,
                    REQ + s * 0x1_0000,
                    req.len() as u32,
                    VIRTQ_DESC_F_NEXT,
                ),
                (
                    head + 1,
                    RESP + s * u64::from(RESP_LEN),
                    RESP_LEN,
                    VIRTQ_DESC_F_WRITE,
                ),
            ] {
                let d = DESC + u64::from(i) * 16;
                self.mem.write_u64_gpa(d, addr).unwrap();
                self.mem.write_u32_gpa(d + 8, len).unwrap();
                self.mem.write_u16_gpa(d + 12, flags).unwrap();
                self.mem.write_u16_gpa(d + 14, head + 1).unwrap();
            }
            let ring = AVAIL + 4 + u64::from(self.avail % QUEUE_SIZE) * 2;
            self.mem.write_u16_gpa(ring, head).unwrap();
            self.avail = self.avail.wrapping_add(1);
            self.mem.store_u16_release(AVAIL + 2, self.avail).unwrap();
        }

        pub fn notify(&self) {
            self.write(NOTIFY_CFG_OFFSET, 2, 0);
        }

        pub fn used_idx(&self) -> u16 {
            self.mem.load_u16_acquire(USED + 2).unwrap()
        }

        /// Head descriptor and written length of the `n`-th used entry.
        pub fn used_entry(&self, n: u16) -> (u32, u32) {
            let e = USED + 4 + u64::from(n % QUEUE_SIZE) * 8;
            (
                self.mem.read_u32_gpa(e).unwrap(),
                self.mem.read_u32_gpa(e + 4).unwrap(),
            )
        }

        pub fn response(&self, slot: u16, len: u32) -> Vec<u8> {
            let mut out = vec![0u8; len as usize];
            self.mem
                .read_gpa(RESP + u64::from(slot) * u64::from(RESP_LEN), &mut out)
                .unwrap();
            out
        }

        /// Runs one command to completion and returns its response.
        pub fn expect(&mut self, req: &[u8], resp_type: u32) -> Vec<u8> {
            let n = self.used_idx();
            self.enqueue(0, req);
            self.notify();
            wait_until("command completion", || self.used_idx() != n);
            let (_, len) = self.used_entry(n);
            let resp = self.response(0, len);
            let got = req_u32(&resp, 0);
            let cmd_type = req_u32(req, 0);
            assert_eq!(got, resp_type, "command {cmd_type:#x} returned {got:#x}");
            resp
        }

        pub fn expect_fenced(&mut self, req: &[u8], fence_id: u64, resp_type: u32) {
            let resp = self.expect(&fenced(req, fence_id), resp_type);
            assert_eq!((req_u32(&resp, 4), req_u64(&resp, 8)), (1, fence_id));
        }

        pub fn frame_count(&self) -> u64 {
            self.shared.lock().unwrap().frame_count
        }

        pub fn wait_frame(&self, count: u64) -> DisplayState {
            wait_until("frame", || self.frame_count() >= count);
            self.shared.lock().unwrap().clone()
        }
    }

    pub fn fenced(req: &[u8], fence_id: u64) -> Vec<u8> {
        let mut req = req.to_vec();
        req[4..8].copy_from_slice(&VIRTIO_GPU_FLAG_FENCE.to_le_bytes());
        req[8..16].copy_from_slice(&fence_id.to_le_bytes());
        req
    }
}

#[cfg(test)]
mod tests {
    use super::test_rig::{QUEUE_SIZE, Rig, cmd, fenced, wait_until};
    use super::*;
    use crate::devices::virtio::pci::{COMMON_DEVICE_STATUS, ISR_CFG_OFFSET};
    use crate::memory::GuestMemory;

    #[test]
    fn virtio_gpu_2d_create_transfer_flush_and_png() {
        let mem = GuestMemory::new(0x10_0000).unwrap().into_ram();
        let shared = Arc::new(Mutex::new(DisplayState::new(640, 480)));
        let mut gpu = Soft2D::new(640, 480, Arc::clone(&shared));

        // 1. GET_DISPLAY_INFO
        let mut req = vec![0u8; 24];
        req[0..4].copy_from_slice(&VIRTIO_GPU_CMD_GET_DISPLAY_INFO.to_le_bytes());
        let resp = gpu.handle_control_cmd(&req, &mem);
        assert_eq!(
            u32::from_le_bytes(resp[0..4].try_into().unwrap()),
            VIRTIO_GPU_RESP_OK_DISPLAY_INFO
        );
        assert_eq!(u32::from_le_bytes(resp[32..36].try_into().unwrap()), 640);
        assert_eq!(u32::from_le_bytes(resp[36..40].try_into().unwrap()), 480);

        // 2. RESOURCE_CREATE_2D (id=1, 2x2 BGRX)
        let mut create = vec![0u8; 40];
        create[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_CREATE_2D.to_le_bytes());
        create[24..28].copy_from_slice(&1u32.to_le_bytes());
        create[28..32].copy_from_slice(&VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM.to_le_bytes());
        create[32..36].copy_from_slice(&2u32.to_le_bytes());
        create[36..40].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            u32::from_le_bytes(
                gpu.handle_control_cmd(&create, &mem)[0..4]
                    .try_into()
                    .unwrap()
            ),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        // 3. Write 2x2 BGRX red pixel (B=0, G=0, R=0xFF, X=0) at GPA 0x20000 and attach backing
        let fb_gpa = 0x2_0000u64;
        mem.write_gpa(fb_gpa, &[0x00, 0x00, 0xFF, 0x00].repeat(4))
            .unwrap();
        let mut attach = vec![0u8; 48];
        attach[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        attach[24..28].copy_from_slice(&1u32.to_le_bytes());
        attach[28..32].copy_from_slice(&1u32.to_le_bytes());
        attach[32..40].copy_from_slice(&fb_gpa.to_le_bytes());
        attach[40..44].copy_from_slice(&16u32.to_le_bytes());
        gpu.handle_control_cmd(&attach, &mem);

        // 4. SET_SCANOUT + TRANSFER_TO_HOST_2D + RESOURCE_FLUSH
        let mut scanout = vec![0u8; 48];
        scanout[0..4].copy_from_slice(&VIRTIO_GPU_CMD_SET_SCANOUT.to_le_bytes());
        scanout[44..48].copy_from_slice(&1u32.to_le_bytes());
        gpu.handle_control_cmd(&scanout, &mem);

        let mut xfer = vec![0u8; 56];
        xfer[0..4].copy_from_slice(&VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D.to_le_bytes());
        xfer[32..36].copy_from_slice(&2u32.to_le_bytes());
        xfer[36..40].copy_from_slice(&2u32.to_le_bytes());
        xfer[48..52].copy_from_slice(&1u32.to_le_bytes());
        gpu.handle_control_cmd(&xfer, &mem);

        let mut flush = vec![0u8; 48];
        flush[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_FLUSH.to_le_bytes());
        flush[40..44].copy_from_slice(&1u32.to_le_bytes());
        gpu.handle_control_cmd(&flush, &mem);

        let st = shared.lock().unwrap();
        assert!(st.active);
        assert_eq!(st.frame_count, 1);
        assert_eq!(&st.rgba[0..4], &[0xFF, 0x00, 0x00, 0xFF]); // Red RGBA
        let png = st.encode_png();
        assert_eq!(
            &png[0..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        );
    }

    /// Backend whose execution and fences are controlled by the test.
    struct FakeBackend {
        /// `execute` waits for one permit per command.
        gate: Receiver<()>,
        executed: Arc<Mutex<Vec<u32>>>,
        fences: Arc<Mutex<Vec<u32>>>,
        retire: Arc<Mutex<Vec<u32>>>,
    }

    struct FakeControl {
        gate: Sender<()>,
        executed: Arc<Mutex<Vec<u32>>>,
        fences: Arc<Mutex<Vec<u32>>>,
        retire: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn execute(&mut self, req: &[u8], _mem: &Arc<GuestRam>) -> Vec<u8> {
            let _ = self.gate.recv();
            self.executed.lock().unwrap().push(req_u32(req, 0));
            make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
        }
        fn create_fence(&mut self, token: u32) -> bool {
            self.fences.lock().unwrap().push(token);
            true
        }
        fn poll(&mut self, retired: &mut Vec<u32>) {
            retired.append(&mut self.retire.lock().unwrap());
        }
        fn reset(&mut self) {}
    }

    fn fake_rig() -> (Rig, FakeControl) {
        let (gate, gate_rx) = channel();
        let ctl = FakeControl {
            gate,
            executed: Arc::default(),
            fences: Arc::default(),
            retire: Arc::default(),
        };
        let backend = FakeBackend {
            gate: gate_rx,
            executed: Arc::clone(&ctl.executed),
            fences: Arc::clone(&ctl.fences),
            retire: Arc::clone(&ctl.retire),
        };
        let rig = Rig::with_backend(move || Ok(Box::new(backend)));
        (rig, ctl)
    }

    #[test]
    fn notify_returns_while_the_worker_is_busy_and_completes_later() {
        let (mut rig, ctl) = fake_rig();
        rig.enqueue(0, &cmd(VIRTIO_GPU_CMD_MOVE_CURSOR, 0, &[]));
        rig.notify();
        // The backend is blocked inside `execute`, yet the device stays responsive.
        assert_eq!(rig.read(COMMON_DEVICE_STATUS, 1), 0xF);
        assert_eq!(rig.read(ISR_CFG_OFFSET, 1), 0);
        assert_eq!(rig.used_idx(), 0);

        ctl.gate.send(()).unwrap();
        wait_until("completion", || rig.used_idx() == 1);
        assert_eq!(rig.used_entry(0), (0, CTRL_HDR_LEN as u32));
        assert_eq!(req_u32(&rig.response(0, 24), 0), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(rig.read(ISR_CFG_OFFSET, 1), 1);
    }

    #[test]
    fn fenced_commands_wait_for_their_fence_without_further_notifies() {
        let (mut rig, ctl) = fake_rig();
        let guest_fence = 0xDEAD_BEEF_0000_0007u64;
        let req = cmd(VIRTIO_GPU_CMD_MOVE_CURSOR, 5, &[]);
        rig.enqueue(0, &fenced(&req, guest_fence));
        rig.enqueue(1, &req);
        rig.notify();
        ctl.gate.send(()).unwrap();
        ctl.gate.send(()).unwrap();
        // The unfenced command (head 2) completes; the fenced one stays pending.
        wait_until("unfenced completion", || rig.used_idx() == 1);
        assert_eq!(rig.used_entry(0).0, 2);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(rig.used_idx(), 1);

        // Retiring the fence completes it although the guest never notifies again.
        let token = ctl.fences.lock().unwrap()[0];
        ctl.retire.lock().unwrap().push(token);
        wait_until("fence completion", || rig.used_idx() == 2);
        assert_eq!(rig.used_entry(1).0, 0);
        let resp = rig.response(0, 24);
        assert_eq!(req_u32(&resp, 4), VIRTIO_GPU_FLAG_FENCE);
        assert_eq!(req_u64(&resp, 8), guest_fence);
        assert_eq!(req_u32(&resp, 16), 5, "ctx_id is echoed");
    }

    #[test]
    fn reset_discards_stale_chains_and_is_visible_only_when_the_worker_is_idle() {
        let (mut rig, ctl) = fake_rig();
        let req = cmd(VIRTIO_GPU_CMD_MOVE_CURSOR, 0, &[]);
        rig.enqueue(0, &fenced(&req, 1));
        rig.notify();
        ctl.gate.send(()).unwrap();
        wait_until("fence", || ctl.fences.lock().unwrap().len() == 1);
        // One chain is executing and one is queued when the reset arrives.
        rig.enqueue(1, &req);
        rig.enqueue(1, &req);
        rig.notify();
        rig.write(COMMON_DEVICE_STATUS, 1, 0);
        assert_ne!(
            rig.read(COMMON_DEVICE_STATUS, 1),
            0,
            "worker still owns guest buffers"
        );
        ctl.gate.send(()).unwrap();
        ctl.gate.send(()).unwrap();
        wait_until("reset", || rig.read(COMMON_DEVICE_STATUS, 1) == 0);
        assert!(ctl.executed.lock().unwrap().len() <= 2);

        // The old fence retiring now must not complete anything on the new queue.
        rig.activate();
        ctl.retire.lock().unwrap().push(0);
        let stale = DeferredCompletion {
            token: ChainToken {
                queue_idx: 0,
                head: 0,
                epoch: 0,
            },
            chain: Vec::new(),
            response: Vec::new(),
        };
        rig.transport.complete_chains(vec![stale]);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(rig.used_idx(), 0);
        assert_eq!(rig.read(ISR_CFG_OFFSET, 1), 0);

        // The permit left over from the skipped chain, if any, plus one more.
        ctl.gate.send(()).unwrap();
        rig.expect(&req, VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(rig.used_idx(), 1);
    }

    #[test]
    fn in_flight_chains_are_capped_at_the_queue_size_and_resume() {
        let (mut rig, ctl) = fake_rig();
        let total = QUEUE_SIZE + 2;
        for i in 0..total {
            rig.enqueue(i % 2, &cmd(VIRTIO_GPU_CMD_MOVE_CURSOR, 0, &[]));
        }
        rig.notify();
        let in_flight = || rig.transport.lock().unwrap().chains_in_flight(0);
        assert_eq!(in_flight(), QUEUE_SIZE);
        for _ in 0..total {
            ctl.gate.send(()).unwrap();
        }
        wait_until("all chains", || rig.used_idx() == total);
        assert_eq!(in_flight(), 0);
    }

    #[test]
    fn fence_tokens_map_64_bit_ids_across_u32_wraparound() {
        let mut q = FenceQueue {
            next_token: u32::MAX - 1,
            ..FenceQueue::default()
        };
        let guest_ids = [u64::MAX - 1, 1 << 32, (1 << 32) + 1, 7];
        for id in guest_ids {
            let token = q.allocate_token();
            let completion = DeferredCompletion {
                token: ChainToken {
                    queue_idx: 0,
                    head: 0,
                    epoch: 0,
                },
                chain: Vec::new(),
                response: make_resp_hdr(
                    VIRTIO_GPU_RESP_OK_NODATA,
                    &fenced(&cmd(VIRTIO_GPU_CMD_SUBMIT_3D, 1, &[]), id),
                )
                .to_vec(),
            };
            q.push(token, false, completion);
        }
        assert!(q.pop_signaled().is_none());

        // A stale token from before the oldest pending one signals nothing.
        q.signal(u32::MAX - 2);
        assert!(q.pop_signaled().is_none());

        // Tokens are MAX-1, MAX, 0, 1: retiring 0 covers the three oldest, not the last.
        q.signal(0);
        let mut ids = Vec::new();
        while let Some(c) = q.pop_signaled() {
            ids.push(req_u64(&c.response, 8));
        }
        assert_eq!(ids, guest_ids[..3]);
        q.signal(1);
        let last = q.pop_signaled().map(|c| req_u64(&c.response, 8));
        assert_eq!(last, Some(7));
    }

    #[test]
    fn soft_backend_scans_out_through_the_worker() {
        let mut rig = Rig::new(640, 480, GpuBackendKind::Soft2D).unwrap();
        assert_eq!(rig.device_features() & VIRTIO_GPU_F_VIRGL, 0);
        assert_eq!(rig.read_config_u32(12), 0, "num_capsets");
        let ok = VIRTIO_GPU_RESP_OK_NODATA;
        let fmt = VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM;
        rig.expect(
            &cmd(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, 0, &[1, fmt, 2, 2]),
            ok,
        );
        rig.expect(&cmd(VIRTIO_GPU_CMD_SET_SCANOUT, 0, &[0, 0, 2, 2, 0, 1]), ok);
        // Synchronous backends complete fenced commands immediately.
        let flush = cmd(VIRTIO_GPU_CMD_RESOURCE_FLUSH, 0, &[0, 0, 2, 2, 1, 0]);
        rig.expect_fenced(&flush, 42, ok);
        let frame = rig.wait_frame(1);
        assert_eq!((frame.width, frame.height), (2, 2));
        rig.expect(
            &cmd(VIRTIO_GPU_CMD_SUBMIT_3D, 1, &[0, 0]),
            VIRTIO_GPU_RESP_ERR_UNSPEC,
        );
    }

    #[test]
    fn published_frames_do_not_modify_snapshots_held_by_readers() {
        let shared = Arc::new(Mutex::new(DisplayState::new(320, 240)));
        let mut publisher = FramePublisher::new(Arc::clone(&shared));
        publisher.publish(2, 1, 1, |px| px.fill(1));
        let snapshot = shared.lock().unwrap().clone();
        for v in 2..5 {
            publisher.publish(2, 1, 1, |px| px.fill(v));
        }
        assert_eq!(snapshot.rgba[..], [1; 8]);
        let now = shared.lock().unwrap().clone();
        assert_eq!((now.rgba[0], now.frame_count), (4, 4));
    }

    #[test]
    fn parses_gpu_backend_names() {
        assert_eq!(GpuBackendKind::parse("auto"), Ok(GpuBackendKind::Auto));
        assert_eq!(GpuBackendKind::parse("2d"), Ok(GpuBackendKind::Soft2D));
        assert_eq!(GpuBackendKind::parse("virgl"), Ok(GpuBackendKind::Virgl));
        assert!(GpuBackendKind::parse("vulkan").is_err());
    }
}
