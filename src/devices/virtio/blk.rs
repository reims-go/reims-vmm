//! VirtIO block device (`virtio-blk`, Device ID 2) backed by a RAW host file or in-memory image.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::devices::virtio::queue::Descriptor;
use crate::devices::virtio::{VIRTIO_F_VERSION_1, VIRTIO_ID_BLOCK, VirtioDevice};
use crate::memory::GuestRam;

const SECTOR_SIZE: u64 = 512;
const QUEUE_SIZE: u16 = 256;
const SIZE_MAX: u32 = 1 << 20; // 1 MiB max segment size
const SEG_MAX: u32 = 128;

// VirtIO block feature bits (spec section 5.2.3)
const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

// Request types (spec section 5.2.6)
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

// Status codes (spec section 5.2.6)
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const VIRTIO_BLK_ID_BYTES: usize = 20;

/// User-facing specification of a RAW block disk attachment (`--disk <path>[,ro]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSpec {
    pub path: PathBuf,
    pub read_only: bool,
}

impl DiskSpec {
    /// Parses `<path>[,ro|,rw]` into a `DiskSpec`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let (path_str, read_only) = if let Some(stripped) = spec.strip_suffix(",ro") {
            (stripped, true)
        } else if let Some(stripped) = spec.strip_suffix(",rw") {
            (stripped, false)
        } else {
            (spec, false)
        };
        if path_str.is_empty() {
            return Err(format!("invalid --disk specification (empty path): {spec}"));
        }
        Ok(Self {
            path: PathBuf::from(path_str),
            read_only,
        })
    }
}

/// Backing storage abstraction for `VirtioBlk` (host file or in-memory read-only image).
trait BlockBackend: Send {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn sync_all(&mut self) -> io::Result<()>;
}

impl BlockBackend for File {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.write_all(buf)
    }

    fn sync_all(&mut self) -> io::Result<()> {
        File::sync_all(self)
    }
}

struct MemoryBlockBackend {
    data: Vec<u8>,
}

impl BlockBackend for MemoryBlockBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        if end > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read beyond memory disk capacity",
            ));
        }
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "in-memory block device is read-only",
        ))
    }

    fn sync_all(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// VirtIO-blk device backed by a host RAW disk file or in-memory read-only image.
pub struct VirtioBlk {
    backend: Box<dyn BlockBackend>,
    capacity_sectors: u64,
    read_only: bool,
    device_id_bytes: [u8; VIRTIO_BLK_ID_BYTES],
    config: [u8; 24],
    scratch: Vec<u8>,
}

impl VirtioBlk {
    fn from_backend(
        backend: Box<dyn BlockBackend>,
        byte_len: u64,
        read_only: bool,
        id_str: &str,
        label: &str,
    ) -> Result<Self, String> {
        if byte_len < SECTOR_SIZE || !byte_len.is_multiple_of(SECTOR_SIZE) {
            return Err(format!(
                "disk {label} size ({byte_len} bytes) must be a non-zero multiple of {SECTOR_SIZE} bytes"
            ));
        }

        let capacity_sectors = byte_len / SECTOR_SIZE;
        let mut config = [0u8; 24];
        config[0..8].copy_from_slice(&capacity_sectors.to_le_bytes());
        config[8..12].copy_from_slice(&SIZE_MAX.to_le_bytes());
        config[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        // 16..20: geometry = 0
        config[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());

        let mut device_id_bytes = [0u8; VIRTIO_BLK_ID_BYTES];
        let copy_len = id_str.len().min(VIRTIO_BLK_ID_BYTES);
        device_id_bytes[..copy_len].copy_from_slice(&id_str.as_bytes()[..copy_len]);

        Ok(Self {
            backend,
            capacity_sectors,
            read_only,
            device_id_bytes,
            config,
            scratch: Vec::new(),
        })
    }

    pub fn open(path: &Path, read_only: bool, disk_index: usize) -> Result<Self, String> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(!read_only);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Exclusive access for RW disks prevents concurrent VM corruption;
            // allow FILE_SHARE_READ (1) for read-only seed disks.
            opts.share_mode(if read_only { 1 } else { 0 });
        }

        let file = opts.open(path).map_err(|e| {
            format!(
                "failed to open disk {} ({}): {e}",
                path.display(),
                if read_only { "ro" } else { "rw" }
            )
        })?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("failed to stat disk {}: {e}", path.display()))?
            .len();
        let id_str = format!("reims-blk-{disk_index}");
        Self::from_backend(
            Box::new(file),
            file_len,
            read_only,
            &id_str,
            &path.display().to_string(),
        )
    }

    /// Creates a read-only `VirtioBlk` backed by an in-memory sector-aligned buffer
    /// (used for NoCloud `CIDATA` ISO-9660 seed images).
    pub fn from_bytes(data: Vec<u8>, label: &str) -> Result<Self, String> {
        let byte_len = data.len() as u64;
        Self::from_backend(
            Box::new(MemoryBlockBackend { data }),
            byte_len,
            true,
            label,
            label,
        )
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    fn capacity_bytes(&self) -> u64 {
        self.capacity_sectors.saturating_mul(SECTOR_SIZE)
    }

    fn handle_read_req(
        &mut self,
        sector: u64,
        data_slices: &[(u64, u32)],
        mem: &GuestRam,
    ) -> (u8, u32) {
        let Some(mut file_off) = sector.checked_mul(SECTOR_SIZE) else {
            return (VIRTIO_BLK_S_IOERR, 0);
        };
        let total_len: u64 = data_slices.iter().map(|&(_, l)| u64::from(l)).sum();
        let Some(end_off) = file_off.checked_add(total_len) else {
            return (VIRTIO_BLK_S_IOERR, 0);
        };
        if end_off > self.capacity_bytes() {
            return (VIRTIO_BLK_S_IOERR, 0);
        }

        let mut written_total = 0u32;
        for &(gpa, len) in data_slices {
            let n = len as usize;
            if n == 0 {
                continue;
            }
            if self.scratch.len() < n {
                self.scratch.resize(n, 0);
            }
            if self
                .backend
                .read_at(file_off, &mut self.scratch[..n])
                .is_err()
            {
                return (VIRTIO_BLK_S_IOERR, written_total);
            }
            if mem.write_gpa(gpa, &self.scratch[..n]).is_err() {
                return (VIRTIO_BLK_S_IOERR, written_total);
            }
            file_off += u64::from(len);
            written_total = written_total.saturating_add(len);
        }
        (VIRTIO_BLK_S_OK, written_total)
    }

    fn handle_write_req(&mut self, sector: u64, data_slices: &[(u64, u32)], mem: &GuestRam) -> u8 {
        if self.read_only {
            return VIRTIO_BLK_S_UNSUPP;
        }
        let Some(mut file_off) = sector.checked_mul(SECTOR_SIZE) else {
            return VIRTIO_BLK_S_IOERR;
        };
        let total_len: u64 = data_slices.iter().map(|&(_, l)| u64::from(l)).sum();
        let Some(end_off) = file_off.checked_add(total_len) else {
            return VIRTIO_BLK_S_IOERR;
        };
        if end_off > self.capacity_bytes() {
            return VIRTIO_BLK_S_IOERR;
        }

        for &(gpa, len) in data_slices {
            let n = len as usize;
            if n == 0 {
                continue;
            }
            if self.scratch.len() < n {
                self.scratch.resize(n, 0);
            }
            if mem.read_gpa(gpa, &mut self.scratch[..n]).is_err() {
                return VIRTIO_BLK_S_IOERR;
            }
            if self.backend.write_at(file_off, &self.scratch[..n]).is_err() {
                return VIRTIO_BLK_S_IOERR;
            }
            file_off += u64::from(len);
        }
        VIRTIO_BLK_S_OK
    }

    fn handle_get_id(&self, data_slices: &[(u64, u32)], mem: &GuestRam) -> (u8, u32) {
        let mut src_off = 0usize;
        let mut written_total = 0u32;
        for &(gpa, len) in data_slices {
            if src_off >= self.device_id_bytes.len() {
                break;
            }
            let take = (len as usize).min(self.device_id_bytes.len() - src_off);
            if take == 0 {
                continue;
            }
            if mem
                .write_gpa(gpa, &self.device_id_bytes[src_off..src_off + take])
                .is_err()
            {
                return (VIRTIO_BLK_S_IOERR, written_total);
            }
            src_off += take;
            written_total = written_total.saturating_add(take as u32);
        }
        (VIRTIO_BLK_S_OK, written_total)
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn device_features(&self) -> u64 {
        let mut f = VIRTIO_F_VERSION_1
            | VIRTIO_BLK_F_SIZE_MAX
            | VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            f |= VIRTIO_BLK_F_RO;
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = self.config.get(idx).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn process_chain(&mut self, queue_idx: usize, chain: &[Descriptor], mem: &GuestRam) -> u32 {
        if queue_idx != 0 || chain.is_empty() {
            return 0;
        }

        let mut hdr = [0u8; 16];
        let mut hdr_filled = 0usize;
        let mut readable_data: Vec<(u64, u32)> = Vec::new();
        let mut writable_all: Vec<(u64, u32)> = Vec::new();

        for desc in chain {
            if desc.len == 0 {
                continue;
            }
            if !desc.is_write {
                if hdr_filled < 16 {
                    let take = (16 - hdr_filled).min(desc.len as usize);
                    if mem
                        .read_gpa(desc.addr, &mut hdr[hdr_filled..hdr_filled + take])
                        .is_err()
                    {
                        return 0;
                    }
                    hdr_filled += take;
                    let rem = desc.len - take as u32;
                    if rem > 0 {
                        readable_data.push((desc.addr + take as u64, rem));
                    }
                } else {
                    readable_data.push((desc.addr, desc.len));
                }
            } else {
                writable_all.push((desc.addr, desc.len));
            }
        }

        let Some(&(last_addr, last_len)) = writable_all.last() else {
            return 0;
        };
        let status_gpa = last_addr + u64::from(last_len - 1);
        if last_len == 1 {
            writable_all.pop();
        } else if let Some(last) = writable_all.last_mut() {
            last.1 -= 1;
        }

        if hdr_filled < 16 {
            let _ = mem.write_gpa(status_gpa, &[VIRTIO_BLK_S_IOERR]);
            return 1;
        }

        let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        let (status, data_written) = match req_type {
            VIRTIO_BLK_T_IN => self.handle_read_req(sector, &writable_all, mem),
            VIRTIO_BLK_T_OUT => (self.handle_write_req(sector, &readable_data, mem), 0),
            VIRTIO_BLK_T_FLUSH => {
                // `sync_all` invokes FlushFileBuffers on Windows.
                let st = if self.read_only || self.backend.sync_all().is_ok() {
                    VIRTIO_BLK_S_OK
                } else {
                    VIRTIO_BLK_S_IOERR
                };
                (st, 0)
            }
            VIRTIO_BLK_T_GET_ID => self.handle_get_id(&writable_all, mem),
            _ => (VIRTIO_BLK_S_UNSUPP, 0),
        };

        if mem.write_gpa(status_gpa, &[status]).is_err() {
            return data_written;
        }
        data_written.saturating_add(1)
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_disk_path(tag: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "reims-vmm-blk-test-{}-{n}-{tag}.raw",
            std::process::id()
        ))
    }

    fn make_req_header(mem: &GuestRam, gpa: u64, req_type: u32, sector: u64) {
        mem.write_u32_gpa(gpa, req_type).unwrap();
        mem.write_u32_gpa(gpa + 4, 0).unwrap();
        mem.write_u64_gpa(gpa + 8, sector).unwrap();
    }

    #[test]
    fn parses_disk_specs() {
        let rw = DiskSpec::parse("C:\\vm\\disk.raw").unwrap();
        assert_eq!(rw.path, PathBuf::from("C:\\vm\\disk.raw"));
        assert!(!rw.read_only);

        let ro = DiskSpec::parse("D:\\tmp\\seed.raw,ro").unwrap();
        assert_eq!(ro.path, PathBuf::from("D:\\tmp\\seed.raw"));
        assert!(ro.read_only);

        assert!(DiskSpec::parse(",ro").is_err());
    }

    #[test]
    fn rejects_non_sector_aligned_disk_file() {
        let path = temp_disk_path("unaligned");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&[0u8; 700]).unwrap();
        }
        assert!(VirtioBlk::open(&path, false, 0).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn virtio_blk_read_write_flush_get_id_and_ro_enforcement() {
        let path = temp_disk_path("rw");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&vec![0u8; 4096]).unwrap(); // 8 sectors
            f.flush().unwrap();
        }

        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let mut blk = VirtioBlk::open(&path, false, 0).unwrap();
        assert_eq!(blk.capacity_sectors(), 8);
        assert_eq!(blk.device_features() & VIRTIO_BLK_F_RO, 0);

        // On Windows, exclusive RW share_mode(0) prevents a second concurrent open.
        #[cfg(windows)]
        assert!(VirtioBlk::open(&path, false, 1).is_err());

        let mut cfg = [0u8; 24];
        blk.read_config(0, &mut cfg);
        assert_eq!(u64::from_le_bytes(cfg[0..8].try_into().unwrap()), 8);
        assert_eq!(u32::from_le_bytes(cfg[20..24].try_into().unwrap()), 512);

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_OUT, 2);
        let mut payload = [0u8; 512];
        payload[..14].copy_from_slice(b"REIMS-BLK-TEST");
        payload[511] = 0xEE;
        mem.write_gpa(0x2000, &payload[..256]).unwrap();
        mem.write_gpa(0x2200, &payload[256..]).unwrap();

        let write_chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                is_write: false,
            },
            Descriptor {
                addr: 0x2000,
                len: 256,
                is_write: false,
            },
            Descriptor {
                addr: 0x2200,
                len: 256,
                is_write: false,
            },
            Descriptor {
                addr: 0x3000,
                len: 1,
                is_write: true,
            },
        ];
        assert_eq!(blk.process_chain(0, &write_chain, &mem), 1);
        let mut status = [0xFFu8; 1];
        mem.read_gpa(0x3000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_FLUSH, 0);
        let flush_chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                is_write: false,
            },
            Descriptor {
                addr: 0x3000,
                len: 1,
                is_write: true,
            },
        ];
        assert_eq!(blk.process_chain(0, &flush_chain, &mem), 1);
        mem.read_gpa(0x3000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_IN, 2);
        let read_chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                is_write: false,
            },
            Descriptor {
                addr: 0x4000,
                len: 512,
                is_write: true,
            },
            Descriptor {
                addr: 0x3000,
                len: 1,
                is_write: true,
            },
        ];
        assert_eq!(blk.process_chain(0, &read_chain, &mem), 513);
        mem.read_gpa(0x3000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);
        let mut got = [0u8; 512];
        mem.read_gpa(0x4000, &mut got).unwrap();
        assert_eq!(got, payload);

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_GET_ID, 0);
        let id_chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                is_write: false,
            },
            Descriptor {
                addr: 0x5000,
                len: 20,
                is_write: true,
            },
            Descriptor {
                addr: 0x3000,
                len: 1,
                is_write: true,
            },
        ];
        assert_eq!(blk.process_chain(0, &id_chain, &mem), 21);
        let mut id_buf = [0u8; 20];
        mem.read_gpa(0x5000, &mut id_buf).unwrap();
        assert!(id_buf.starts_with(b"reims-blk-0"));

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_IN, 10);
        blk.process_chain(0, &read_chain, &mem);
        mem.read_gpa(0x3000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_IOERR);

        drop(blk);

        let mut blk_ro = VirtioBlk::open(&path, true, 1).unwrap();
        assert_ne!(blk_ro.device_features() & VIRTIO_BLK_F_RO, 0);
        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_OUT, 0);
        assert_eq!(blk_ro.process_chain(0, &write_chain, &mem), 1);
        mem.read_gpa(0x3000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_UNSUPP);
        drop(blk_ro);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn in_memory_cidata_block_device_reads_and_rejects_writes() {
        let mut img = vec![0u8; 2048];
        img[0..6].copy_from_slice(b"CIDATA");
        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let mut blk = VirtioBlk::from_bytes(img, "cidata").unwrap();
        assert_eq!(blk.capacity_sectors(), 4);
        assert_ne!(blk.device_features() & VIRTIO_BLK_F_RO, 0);

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_IN, 0);
        let read_chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                is_write: false,
            },
            Descriptor {
                addr: 0x4000,
                len: 512,
                is_write: true,
            },
            Descriptor {
                addr: 0x3000,
                len: 1,
                is_write: true,
            },
        ];
        assert_eq!(blk.process_chain(0, &read_chain, &mem), 513);
        let mut got = [0u8; 6];
        mem.read_gpa(0x4000, &mut got).unwrap();
        assert_eq!(&got, b"CIDATA");

        make_req_header(&mem, 0x1000, VIRTIO_BLK_T_OUT, 0);
        let write_chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                is_write: false,
            },
            Descriptor {
                addr: 0x4000,
                len: 512,
                is_write: false,
            },
            Descriptor {
                addr: 0x3000,
                len: 1,
                is_write: true,
            },
        ];
        assert_eq!(blk.process_chain(0, &write_chain, &mem), 1);
        let mut status = [0xFFu8; 1];
        mem.read_gpa(0x3000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_UNSUPP);
    }
}
