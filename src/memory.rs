//! Page-aligned guest physical memory backed by Windows `VirtualAlloc` on Windows
//! (or a boxed aligned buffer on non-Windows targets for unit testing).

use std::ptr::NonNull;

#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

/// 4 KiB hardware page size.
pub const PAGE_SIZE: usize = 4096;

/// Contiguous, page-aligned host allocation backing guest RAM.
pub struct GuestMemory {
    ptr: NonNull<u8>,
    size: usize,
}

// SAFETY: `GuestMemory` exclusively owns its `VirtualAlloc` allocation and exposes
// safe mutation only through `&mut self`.
unsafe impl Send for GuestMemory {}

impl GuestMemory {
    /// Allocates `size` bytes (rounded up to a 4 KiB page boundary) of zero-initialized
    /// page-aligned host memory suitable for `WHvMapGpaRange`.
    pub fn new(size: usize) -> Result<Self, String> {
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

    #[cfg(test)]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is valid for `self.size` initialized bytes for `&self`'s lifetime.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.size) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is valid for `self.size` initialized bytes and exclusively borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.size) }
    }

    pub fn write_bytes(&mut self, offset: u64, data: &[u8]) -> Result<(), String> {
        let start = usize::try_from(offset)
            .map_err(|_| format!("guest memory offset {offset:#x} exceeds host usize"))?;
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| format!("guest write overflow at {offset:#x}"))?;
        if end > self.size {
            return Err(format!(
                "guest write [{start:#x}..{end:#x}) exceeds memory size {:#x}",
                self.size
            ));
        }
        self.as_mut_slice()[start..end].copy_from_slice(data);
        Ok(())
    }

    #[cfg(test)]
    pub fn read_bytes(&self, offset: u64, len: usize) -> Result<&[u8], String> {
        let start = usize::try_from(offset)
            .map_err(|_| format!("guest memory offset {offset:#x} exceeds host usize"))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| format!("guest read overflow at {offset:#x}"))?;
        if end > self.size {
            return Err(format!(
                "guest read [{start:#x}..{end:#x}) exceeds memory size {:#x}",
                self.size
            ));
        }
        Ok(&self.as_slice()[start..end])
    }

    pub fn write_u32(&mut self, offset: u64, value: u32) -> Result<(), String> {
        self.write_bytes(offset, &value.to_le_bytes())
    }

    pub fn write_u64(&mut self, offset: u64, value: u64) -> Result<(), String> {
        self.write_bytes(offset, &value.to_le_bytes())
    }
}

impl Drop for GuestMemory {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_zeroed_aligned_memory_and_checks_bounds() {
        let mut mem = GuestMemory::new(6000).unwrap();
        assert_eq!(mem.size(), 8192);
        assert_eq!((mem.as_ptr() as usize) % PAGE_SIZE, 0);
        assert_eq!(mem.read_bytes(0, 4).unwrap(), &[0, 0, 0, 0]);

        mem.write_u64(0x100, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(
            mem.read_bytes(0x100, 8).unwrap(),
            &0x1122_3344_5566_7788u64.to_le_bytes()
        );
        assert!(mem.write_bytes(8190, &[1, 2, 3, 4]).is_err());
    }
}
