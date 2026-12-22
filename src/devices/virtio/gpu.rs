//! VirtIO 1.0+ 2D GPU device (`virtio-gpu`, Device ID 16, VirtIO spec section 5.7).
//! Supports 2D scanout, resource creation, scatter-gather backing, host transfers,
//! flush to a shared RGBA8 framebuffer, and zero-dependency PNG capture.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::devices::virtio::queue::Descriptor;
use crate::devices::virtio::{VIRTIO_F_VERSION_1, VIRTIO_ID_GPU, VirtioDevice};
use crate::memory::GuestRam;

const QUEUE_CONTROL: usize = 0;
const QUEUE_CURSOR: usize = 1;
const CONTROL_QUEUE_SIZE: u16 = 64;
const CURSOR_QUEUE_SIZE: u16 = 16;

// VirtIO GPU command types (spec 5.7.6.7)
const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU response types
const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Pixel formats
const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
const VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM: u32 = 3;
const VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM: u32 = 4;
const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
const VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM: u32 = 68;
const VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM: u32 = 121;
const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134;

const MAX_RESOURCE_DIM: u32 = 4096;
const CTRL_HDR_LEN: usize = 24;

/// Shared host-side framebuffer updated whenever the guest flushes scanout 0.
#[derive(Debug, Clone)]
pub struct DisplayState {
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub frame_count: u64,
    pub rgba: Vec<u8>,
}

impl DisplayState {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            active: false,
            frame_count: 0,
            rgba: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    /// Encodes the current RGBA8 framebuffer into a standard valid PNG byte vector
    /// using stored (uncompressed) DEFLATE blocks — zero external crate dependencies.
    pub fn encode_png(&self) -> Vec<u8> {
        encode_rgba_png(self.width, self.height, &self.rgba)
    }
}

struct GpuResource2D {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>, // width * height * 4 raw guest pixel format
    backing: Vec<(u64, u32)>,
}

/// VirtIO-GPU 2D device implementation (scanout 0).
pub struct VirtioGpu {
    display_width: u32,
    display_height: u32,
    events_read: u32,
    scanout0_resource: u32,
    resources: HashMap<u32, GpuResource2D>,
    shared: Arc<Mutex<DisplayState>>,
}

impl VirtioGpu {
    pub fn new(width: u32, height: u32) -> (Self, Arc<Mutex<DisplayState>>) {
        let w = width.clamp(320, MAX_RESOURCE_DIM);
        let h = height.clamp(240, MAX_RESOURCE_DIM);
        let shared = Arc::new(Mutex::new(DisplayState::new(w, h)));
        let gpu = Self {
            display_width: w,
            display_height: h,
            events_read: 0,
            scanout0_resource: 0,
            resources: HashMap::new(),
            shared: Arc::clone(&shared),
        };
        (gpu, shared)
    }

    fn read_chain_bytes(chain: &[Descriptor], mem: &GuestRam) -> Vec<u8> {
        let mut out = Vec::new();
        for d in chain {
            if d.is_write {
                continue;
            }
            let len = d.len as usize;
            let start = out.len();
            out.resize(start + len, 0);
            if mem.read_gpa(d.addr, &mut out[start..]).is_err() {
                out.truncate(start);
                break;
            }
        }
        out
    }

    fn write_chain_bytes(chain: &[Descriptor], mem: &GuestRam, data: &[u8]) -> u32 {
        let mut written = 0usize;
        for d in chain {
            if !d.is_write || written >= data.len() {
                continue;
            }
            let n = (d.len as usize).min(data.len() - written);
            if mem.write_gpa(d.addr, &data[written..written + n]).is_err() {
                break;
            }
            written += n;
        }
        written as u32
    }

    fn make_resp_hdr(resp_type: u32, req: &[u8]) -> [u8; CTRL_HDR_LEN] {
        let mut hdr = [0u8; CTRL_HDR_LEN];
        hdr[0..4].copy_from_slice(&resp_type.to_le_bytes());
        // Preserve flags (4..8) and fence_id (8..16) if fence bit is set
        if req.len() >= 16 {
            let flags = u32::from_le_bytes(req[4..8].try_into().unwrap());
            if (flags & 1) != 0 {
                hdr[4..8].copy_from_slice(&1u32.to_le_bytes());
                hdr[8..16].copy_from_slice(&req[8..16]);
            }
        }
        hdr
    }

    fn handle_control_cmd(&mut self, req: &[u8], mem: &GuestRam) -> Vec<u8> {
        if req.len() < CTRL_HDR_LEN {
            return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_UNSPEC, req).to_vec();
        }
        let cmd_type = u32::from_le_bytes(req[0..4].try_into().unwrap());
        match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                // Header (24B) + 16 * virtio_gpu_display_one (24B each = 384B) = 408B
                let mut resp = vec![0u8; CTRL_HDR_LEN + 16 * 24];
                resp[..CTRL_HDR_LEN]
                    .copy_from_slice(&Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_DISPLAY_INFO, req));
                // pmodes[0]: rect { x=0, y=0, width, height }, enabled=1, flags=0
                let base = CTRL_HDR_LEN;
                resp[base + 8..base + 12].copy_from_slice(&self.display_width.to_le_bytes());
                resp[base + 12..base + 16].copy_from_slice(&self.display_height.to_le_bytes());
                resp[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());
                resp
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                if req.len() < 40 {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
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
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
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
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                if req.len() >= 28 {
                    let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                    self.resources.remove(&res_id);
                    if self.scanout0_resource == res_id {
                        self.scanout0_resource = 0;
                    }
                }
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                if req.len() < 48 {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
                }
                let scanout_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[44..48].try_into().unwrap());
                if scanout_id != 0 {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID, req)
                        .to_vec();
                }
                if res_id != 0 && !self.resources.contains_key(&res_id) {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, req)
                        .to_vec();
                }
                self.scanout0_resource = res_id;
                let mut st = self.shared.lock().unwrap();
                st.active = res_id != 0;
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                if req.len() < 32 {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let nr_entries = u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize;
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, req)
                        .to_vec();
                };
                if req.len() < 32 + nr_entries.saturating_mul(16) {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
                }
                let mut backing = Vec::with_capacity(nr_entries);
                for idx in 0..nr_entries {
                    let off = 32 + idx * 16;
                    let addr = u64::from_le_bytes(req[off..off + 8].try_into().unwrap());
                    let length = u32::from_le_bytes(req[off + 8..off + 12].try_into().unwrap());
                    backing.push((addr, length));
                }
                res.backing = backing;
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                if req.len() >= 28 {
                    let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                    if let Some(res) = self.resources.get_mut(&res_id) {
                        res.backing.clear();
                    }
                }
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < 56 {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
                }
                let rx = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let ry = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let rw = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let rh = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let offset = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());

                let Some(res) = self.resources.get_mut(&res_id) else {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, req)
                        .to_vec();
                };
                transfer_rect_from_backing(res, mem, rx, ry, rw, rh, offset);
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                if req.len() < 48 {
                    return Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, req)
                        .to_vec();
                }
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                if res_id == self.scanout0_resource
                    && let Some(res) = self.resources.get(&res_id)
                {
                    let mut st = self.shared.lock().unwrap();
                    st.width = res.width;
                    st.height = res.height;
                    st.active = true;
                    st.frame_count = st.frame_count.saturating_add(1);
                    let needed = (res.width as usize) * (res.height as usize) * 4;
                    if st.rgba.len() != needed {
                        st.rgba.resize(needed, 0);
                    }
                    convert_pixels_to_rgba(res.format, &res.pixels, &mut st.rgba);
                }
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => {
                Self::make_resp_hdr(VIRTIO_GPU_RESP_OK_NODATA, req).to_vec()
            }
            _ => Self::make_resp_hdr(VIRTIO_GPU_RESP_ERR_UNSPEC, req).to_vec(),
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

impl VirtioDevice for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_GPU
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[CONTROL_QUEUE_SIZE, CURSOR_QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts = 1
        cfg[12..16].copy_from_slice(&0u32.to_le_bytes()); // num_capsets = 0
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

    fn process_chain(&mut self, queue_idx: usize, chain: &[Descriptor], mem: &GuestRam) -> u32 {
        if queue_idx != QUEUE_CONTROL && queue_idx != QUEUE_CURSOR {
            return 0;
        }
        let req = Self::read_chain_bytes(chain, mem);
        let resp = self.handle_control_cmd(&req, mem);
        Self::write_chain_bytes(chain, mem, &resp)
    }

    fn reset(&mut self) {
        self.events_read = 0;
        self.scanout0_resource = 0;
        self.resources.clear();
        let mut st = self.shared.lock().unwrap();
        st.active = false;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn virtio_gpu_2d_create_transfer_flush_and_png() {
        let mem = GuestMemory::new(0x10_0000).unwrap().into_ram();
        let (mut gpu, shared) = VirtioGpu::new(640, 480);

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
}
