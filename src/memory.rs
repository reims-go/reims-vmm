//! Page-aligned guest physical memory backed by Windows `VirtualAlloc` on Windows
//! (or a boxed aligned buffer on non-Windows targets for unit testing).
//!
//! Separated into:
//! - [`GuestMemory`]: exclusive mutable view used during boot loading before vCPUs start.
//! - [`GuestRam`]: shared `Sync` view (`Arc<GuestRam>`) used by VirtIO DMA while vCPUs run;
//!   exposes only raw-pointer bounds-checked GPA helpers and atomic ring accessors so no
//!   aliasing `&mut [u8]` reference ever exists over live WHP-mapped RAM.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering, fence};

#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

/// 4 KiB hardware page size.
pub const PAGE_SIZE: usize = 4096;
/// 32-bit PCI/MMIO hole starts at 3 GiB (leaves room for VirtIO-MMIO, IOAPIC, LAPIC below 4 GiB).
pub const MMIO_HOLE_START: u64 = 0xC000_0000;
/// High guest RAM above 4 GiB when total guest RAM exceeds `MMIO_HOLE_START`.
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;
/// Size of the 3 GiB..4 GiB MMIO hole (`HIGH_RAM_START - MMIO_HOLE_START`).
pub const MMIO_HOLE_SIZE: u64 = HIGH_RAM_START - MMIO_HOLE_START;

/// Pure GPA -> host buffer offset translator (tested independently of allocation size).
pub fn translate_gpa_offset(ram_size: usize, gpa: u64, len: usize) -> Result<usize, String> {
    let len_u64 = len as u64;
    let gpa_end = gpa
        .checked_add(len_u64)
        .ok_or_else(|| format!("guest GPA range overflow at {gpa:#x} + {len:#x}"))?;

    let total = ram_size as u64;
    let low_end = total.min(MMIO_HOLE_START);

    // Reject anything touching the [MMIO_HOLE_START..HIGH_RAM_START) MMIO hole.
    if gpa < low_end || (len == 0 && gpa == low_end) {
        if gpa_end > low_end {
            return Err(format!(
                "guest range [{gpa:#x}..{gpa_end:#x}) exceeds low RAM {low_end:#x}"
            ));
        }
        return usize::try_from(gpa).map_err(|_| format!("guest GPA {gpa:#x} exceeds host usize"));
    }

    if total > MMIO_HOLE_START && gpa >= HIGH_RAM_START {
        let host_off = gpa - MMIO_HOLE_SIZE;
        let host_end = host_off
            .checked_add(len_u64)
            .ok_or_else(|| format!("high guest GPA overflow at {gpa:#x} + {len:#x}"))?;
        if host_end <= total {
            return usize::try_from(host_off)
                .map_err(|_| format!("host offset {host_off:#x} exceeds host usize"));
        }
    }

    Err(format!(
        "guest GPA range [{gpa:#x}..{gpa_end:#x}) is unmapped or inside MMIO hole (RAM size {total:#x})"
    ))
}

/// Shared, thread-safe backing RAM used for DMA while vCPUs are executing.
pub struct GuestRam {
    ptr: NonNull<u8>,
    size: usize,
}

// SAFETY: `GuestRam` owns a pinned `VirtualAlloc` (or heap) allocation for its entire lifetime.
// Concurrent accesses from vCPU threads and VirtIO DMA use raw-pointer copy / atomic helpers
// and never form `&mut [u8]` references over live guest RAM.
unsafe impl Send for GuestRam {}
unsafe impl Sync for GuestRam {}

impl GuestRam {
    fn allocate(size: usize) -> Result<Self, String> {
        if size == 0 {
            return Err("guest memory size must be non-zero".to_owned());
        }
        let aligned = size
            .checked_add(PAGE_SIZE - 1)
            .map(|v| v & !(PAGE_SIZE - 1))
            .ok_or_else(|| "guest memory size overflow".to_owned())?;

        #[cfg(windows)]
        let ptr = {
            // SAFETY: Requesting a fresh private RW reservation+commit from the OS.
            let raw = unsafe {
                VirtualAlloc(
                    std::ptr::null(),
                    aligned,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            NonNull::new(raw.cast::<u8>())
                .ok_or_else(|| format!("VirtualAlloc({aligned} bytes) failed"))?
        };

        #[cfg(not(windows))]
        let ptr = {
            let layout = std::alloc::Layout::from_size_align(aligned, PAGE_SIZE)
                .map_err(|e| format!("invalid layout: {e}"))?;
            // SAFETY: layout has non-zero page-aligned size.
            let raw = unsafe { std::alloc::alloc_zeroed(layout) };
            NonNull::new(raw).ok_or_else(|| format!("alloc_zeroed({aligned} bytes) failed"))?
        };

        Ok(Self { ptr, size: aligned })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub fn gpa_to_host_offset(&self, gpa: u64, len: usize) -> Result<usize, String> {
        translate_gpa_offset(self.size, gpa, len)
    }

    /// Host pointer to a bounds-checked guest range, for libraries that access guest RAM directly
    /// (scatter-gather backing of GPU resources). The caller must keep this `GuestRam` alive for
    /// as long as the pointer is in use and must never form references through it.
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn host_ptr(&self, gpa: u64, len: usize) -> Result<*mut u8, String> {
        let offset = self.gpa_to_host_offset(gpa, len)?;
        // SAFETY: `gpa_to_host_offset` verified `[offset..offset+len]` is within the allocation.
        Ok(unsafe { self.ptr.as_ptr().add(offset) })
    }

    /// Reads `dst.len()` bytes from guest physical address `gpa` using raw-pointer copy.
    pub fn read_gpa(&self, gpa: u64, dst: &mut [u8]) -> Result<(), String> {
        if dst.is_empty() {
            return Ok(());
        }
        let offset = self.gpa_to_host_offset(gpa, dst.len())?;
        // SAFETY: `gpa_to_host_offset` verified `[offset..offset+dst.len()]` is within `self.size`,
        // and `dst` is a disjoint host buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr.as_ptr().add(offset),
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
        Ok(())
    }

    /// Writes `src` bytes to guest physical address `gpa` using raw-pointer copy.
    pub fn write_gpa(&self, gpa: u64, src: &[u8]) -> Result<(), String> {
        if src.is_empty() {
            return Ok(());
        }
        let offset = self.gpa_to_host_offset(gpa, src.len())?;
        // SAFETY: `gpa_to_host_offset` verified `[offset..offset+src.len()]` is within `self.size`,
        // and `src` is a disjoint host buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.as_ptr().add(offset), src.len());
        }
        Ok(())
    }

    pub fn read_u16_gpa(&self, gpa: u64) -> Result<u16, String> {
        let mut buf = [0u8; 2];
        self.read_gpa(gpa, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    #[cfg(test)]
    pub fn read_u32_gpa(&self, gpa: u64) -> Result<u32, String> {
        let mut buf = [0u8; 4];
        self.read_gpa(gpa, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub fn write_u16_gpa(&self, gpa: u64, value: u16) -> Result<(), String> {
        self.write_gpa(gpa, &value.to_le_bytes())
    }

    pub fn write_u32_gpa(&self, gpa: u64, value: u32) -> Result<(), String> {
        self.write_gpa(gpa, &value.to_le_bytes())
    }

    pub fn write_u64_gpa(&self, gpa: u64, value: u64) -> Result<(), String> {
        self.write_gpa(gpa, &value.to_le_bytes())
    }

    /// Atomically loads a little-endian `u16` with `Acquire` memory ordering (for virtqueue rings).
    pub fn load_u16_acquire(&self, gpa: u64) -> Result<u16, String> {
        let offset = self.gpa_to_host_offset(gpa, 2)?;
        if (offset & 1) == 0 {
            // SAFETY: `offset` is 2-byte aligned and `[offset..offset+2)` is inside `self.ptr`.
            let raw = unsafe {
                let ptr = self.ptr.as_ptr().add(offset).cast::<u16>();
                AtomicU16::from_ptr(ptr).load(Ordering::Acquire)
            };
            Ok(u16::from_le(raw))
        } else {
            let val = self.read_u16_gpa(gpa)?;
            fence(Ordering::Acquire);
            Ok(val)
        }
    }

    /// Atomically stores a little-endian `u16` with `Release` memory ordering (for virtqueue rings).
    pub fn store_u16_release(&self, gpa: u64, value: u16) -> Result<(), String> {
        let offset = self.gpa_to_host_offset(gpa, 2)?;
        if (offset & 1) == 0 {
            // SAFETY: `offset` is 2-byte aligned and `[offset..offset+2)` is inside `self.ptr`.
            unsafe {
                let ptr = self.ptr.as_ptr().add(offset).cast::<u16>();
                AtomicU16::from_ptr(ptr).store(value.to_le(), Ordering::Release);
            }
            Ok(())
        } else {
            fence(Ordering::Release);
            self.write_u16_gpa(gpa, value)
        }
    }
}

impl Drop for GuestRam {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            // SAFETY: `self.ptr` came from `VirtualAlloc(..., MEM_COMMIT | MEM_RESERVE, ...)`.
            let _ = VirtualFree(self.ptr.as_ptr().cast(), 0, MEM_RELEASE);
        }
        #[cfg(not(windows))]
        unsafe {
            if let Ok(layout) = std::alloc::Layout::from_size_align(self.size, PAGE_SIZE) {
                std::alloc::dealloc(self.ptr.as_ptr(), layout);
            }
        }
    }
}

/// Exclusive boot-loader view of guest memory before vCPUs are started.
/// Call [`GuestMemory::into_ram`] to seal into a shared [`Arc<GuestRam>`].
pub struct GuestMemory(GuestRam);

impl GuestMemory {
    /// Allocates `size` bytes (rounded up to a 4 KiB page boundary) of zero-initialized
    /// page-aligned host memory suitable for `WHvMapGpaRange`.
    pub fn new(size: usize) -> Result<Self, String> {
        Ok(Self(GuestRam::allocate(size)?))
    }

    /// Seals this boot-loader memory into a shared `Arc<GuestRam>` for live vCPU + DMA execution.
    pub fn into_ram(self) -> Arc<GuestRam> {
        Arc::new(self.0)
    }

    pub fn size(&self) -> usize {
        self.0.size()
    }

    #[cfg(test)]
    pub fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }

    pub fn write_bytes(&mut self, offset: u64, data: &[u8]) -> Result<(), String> {
        self.0.write_gpa(offset, data)
    }

    #[cfg(test)]
    pub fn read_bytes(&self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; len];
        self.0.read_gpa(offset, &mut out)?;
        Ok(out)
    }

    pub fn write_u32(&mut self, offset: u64, value: u32) -> Result<(), String> {
        self.0.write_u32_gpa(offset, value)
    }

    pub fn write_u64(&mut self, offset: u64, value: u64) -> Result<(), String> {
        self.0.write_u64_gpa(offset, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_zeroed_aligned_memory_and_checks_bounds() {
        let mut mem = GuestMemory::new(6000).unwrap();
        assert_eq!(mem.size(), 8192);
        assert_eq!((mem.as_ptr() as usize) % PAGE_SIZE, 0);
        assert_eq!(mem.read_bytes(0, 4).unwrap(), vec![0, 0, 0, 0]);

        mem.write_u64(0x100, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(
            mem.read_bytes(0x100, 8).unwrap(),
            0x1122_3344_5566_7788u64.to_le_bytes().to_vec()
        );
        assert!(mem.write_bytes(8190, &[1, 2, 3, 4]).is_err());
    }

    #[test]
    fn shared_guest_ram_dma_and_high_gpa_translation_work() {
        let ram = GuestMemory::new(8192).unwrap().into_ram();
        ram.write_gpa(0x200, b"hello-virtio").unwrap();
        let mut buf = [0u8; 12];
        ram.read_gpa(0x200, &mut buf).unwrap();
        assert_eq!(&buf, b"hello-virtio");

        ram.store_u16_release(0x302, 0xBEEF).unwrap();
        assert_eq!(ram.load_u16_acquire(0x302).unwrap(), 0xBEEF);

        ram.store_u16_release(0x305, 0x1234).unwrap();
        assert_eq!(ram.load_u16_acquire(0x305).unwrap(), 0x1234);

        // Verify 4 GiB RAM translation around [0xC000_0000..0x1_0000_0000) MMIO hole
        let ram_4gib = 4usize * 1024 * 1024 * 1024;
        assert_eq!(
            translate_gpa_offset(ram_4gib, 0x1000, 4096).unwrap(),
            0x1000
        );
        assert!(translate_gpa_offset(ram_4gib, MMIO_HOLE_START - 4, 8).is_err());
        assert!(translate_gpa_offset(ram_4gib, MMIO_HOLE_START, 4).is_err());
        assert!(translate_gpa_offset(ram_4gib, 0xD000_0000, 4).is_err());
        assert!(translate_gpa_offset(ram_4gib, HIGH_RAM_START - 4, 8).is_err());
        assert_eq!(
            translate_gpa_offset(ram_4gib, HIGH_RAM_START, 4096).unwrap(),
            MMIO_HOLE_START as usize
        );
        assert_eq!(
            translate_gpa_offset(ram_4gib, HIGH_RAM_START + 0x2000, 16).unwrap(),
            (HIGH_RAM_START + 0x2000 - MMIO_HOLE_SIZE) as usize
        );
        // Past 4 GiB total RAM -> rejected
        assert!(translate_gpa_offset(ram_4gib, HIGH_RAM_START + 0x4000_0000, 4).is_err());
    }
}
