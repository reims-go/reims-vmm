//! VirtIO entropy device (`virtio-rng`, Device ID 4) backed by Windows `BCryptGenRandom`.

use crate::devices::virtio::queue::Descriptor;
use crate::devices::virtio::{VIRTIO_F_VERSION_1, VIRTIO_ID_RNG, VirtioDevice};
use crate::memory::GuestRam;

const QUEUE_SIZE: u16 = 64;
const CHUNK_SIZE: usize = 4096;

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> Result<(), String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };

    if buf.is_empty() {
        return Ok(());
    }
    let len = u32::try_from(buf.len()).map_err(|_| "random buffer too large".to_owned())?;
    // SAFETY: `buf` is a valid mutable byte slice of length `len`, and passing a null algorithm
    // handle with `BCRYPT_USE_SYSTEM_PREFERRED_RNG` is the documented Windows CNG API.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        Err(format!("BCryptGenRandom failed NTSTATUS=0x{status:08x}"))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn fill_os_random(buf: &mut [u8]) -> Result<(), String> {
    use std::fs::File;
    use std::io::Read;
    let mut f = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))
}

/// VirtIO-rng device providing host cryptographic entropy to the guest.
pub struct VirtioRng {
    scratch: [u8; CHUNK_SIZE],
}

impl VirtioRng {
    pub fn new() -> Self {
        Self {
            scratch: [0u8; CHUNK_SIZE],
        }
    }
}

impl Default for VirtioRng {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioRng {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_RNG
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn process_chain(&mut self, queue_idx: usize, chain: &[Descriptor], mem: &GuestRam) -> u32 {
        if queue_idx != 0 {
            return 0;
        }
        let mut total_written = 0u32;
        for desc in chain {
            if !desc.is_write || desc.len == 0 {
                continue;
            }
            let mut rem = desc.len as usize;
            let mut gpa = desc.addr;
            while rem > 0 {
                let take = rem.min(CHUNK_SIZE);
                if fill_os_random(&mut self.scratch[..take]).is_err() {
                    return total_written;
                }
                if mem.write_gpa(gpa, &self.scratch[..take]).is_err() {
                    return total_written;
                }
                gpa = gpa.saturating_add(take as u64);
                rem -= take;
                total_written = total_written.saturating_add(take as u32);
            }
        }
        total_written
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn virtio_rng_fills_guest_descriptors_with_entropy() {
        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let mut rng = VirtioRng::new();
        assert_eq!(rng.device_id(), VIRTIO_ID_RNG);
        assert_eq!(rng.device_features(), VIRTIO_F_VERSION_1);

        let chain = [
            Descriptor {
                addr: 0x1000,
                len: 64,
                is_write: true,
            },
            Descriptor {
                addr: 0x2000,
                len: 32,
                is_write: true,
            },
        ];
        let written = rng.process_chain(0, &chain, &mem);
        assert_eq!(written, 96);

        let mut buf1 = [0u8; 64];
        let mut buf2 = [0u8; 32];
        mem.read_gpa(0x1000, &mut buf1).unwrap();
        mem.read_gpa(0x2000, &mut buf2).unwrap();
        assert!(buf1.iter().any(|&b| b != 0));
        assert!(buf2.iter().any(|&b| b != 0));
        assert_ne!(&buf1[..32], &buf2[..]);
    }
}
