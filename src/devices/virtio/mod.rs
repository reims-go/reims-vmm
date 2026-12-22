//! VirtIO 1.1+ MMIO v2 & Modern PCI transports and devices (`virtio-net`, `virtio-blk`, `virtio-rng`, `virtio-gpu`, `virtio-input`).

pub mod blk;
pub mod gpu;
pub mod input;
pub mod mmio;
pub mod net;
pub mod pci;
pub mod queue;
pub mod rng;

use crate::memory::GuestRam;
use queue::Descriptor;

/// First VirtIO-MMIO device slot GPA (inside the 3..4 GiB MMIO hole).
pub const VIRTIO_MMIO_BASE: u64 = 0xD000_0000;
/// Size / stride of each VirtIO-MMIO register aperture (4 KiB).
pub const VIRTIO_MMIO_STRIDE: u64 = 0x1000;

/// Safe IOAPIC GSIs for VirtIO-MMIO devices:
/// excludes GSI 2 (PIT), 4 (COM1), 8 (CMOS RTC), and 9 (ACPI SCI).
pub const VIRTIO_MMIO_SAFE_GSIS: &[u8] = &[5, 6, 7, 10, 11, 12, 13, 14, 15];

/// VirtIO 1.0+ compliance feature bit (mandatory for MMIO version 2).
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Device IDs from VirtIO specification section 5.
pub const VIRTIO_ID_NET: u32 = 1;
pub const VIRTIO_ID_BLOCK: u32 = 2;
pub const VIRTIO_ID_RNG: u32 = 4;
pub const VIRTIO_ID_GPU: u32 = 16;
pub const VIRTIO_ID_INPUT: u32 = 18;

/// Transport selected for VirtIO devices (`mmio` for M3 direct boot, `pci` for M4+ PCIe/UEFI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VirtioTransportKind {
    #[default]
    Mmio,
    Pci,
}

/// Transport-agnostic handle allowing async device workers (e.g. `virtio-net` RX thread)
/// to trigger RX virtqueue draining regardless of whether MMIO or PCI transport is active.
pub trait VirtioRxSink: Send + Sync {
    fn drain_rx_queue(&self, queue_idx: usize);
}

/// Transport-independent backend interface implemented by concrete VirtIO devices
/// (`virtio-net`, `virtio-blk`, `virtio-rng`, ...), reusable across MMIO and future PCI transports.
pub trait VirtioDevice: Send {
    fn device_id(&self) -> u32;
    fn device_features(&self) -> u64;
    fn queue_max_sizes(&self) -> &[u16];
    fn read_config(&self, offset: u64, data: &mut [u8]);
    fn write_config(&mut self, offset: u64, data: &[u8]);
    /// Processes one popped descriptor chain on `queue_idx`, returning the total number of bytes
    /// written into device-writable descriptors.
    fn process_chain(&mut self, queue_idx: usize, chain: &[Descriptor], mem: &GuestRam) -> u32;
    /// Returns `true` if `queue_idx` is a device-to-driver RX queue whose descriptors must remain
    /// parked in the available ring until host data arrives (e.g. `virtio-net` queue 0).
    fn is_rx_queue(&self, _queue_idx: usize) -> bool {
        false
    }
    /// Returns `true` if at least one host-to-guest payload is queued for delivery on `queue_idx`.
    fn has_pending_rx(&self, _queue_idx: usize) -> bool {
        false
    }
    /// Pops the next host-to-guest payload ready for delivery into a popped RX descriptor chain.
    fn pop_pending_rx(&mut self, _queue_idx: usize) -> Option<Vec<u8>> {
        None
    }
    /// Writes a host-to-guest payload into the writable descriptors of `chain` and returns the
    /// total number of bytes written (including any VirtIO device header).
    fn write_rx_chain(
        &mut self,
        _queue_idx: usize,
        _payload: &[u8],
        _chain: &[Descriptor],
        _mem: &GuestRam,
    ) -> u32 {
        0
    }
    fn reset(&mut self);
}

/// Allocated GPA aperture and IOAPIC GSI for one VirtIO-MMIO device slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioSlotLayout {
    pub base_gpa: u64,
    pub size: u64,
    pub gsi: u8,
}

impl VirtioSlotLayout {
    /// Computes the `(base_gpa, size, gsi)` for the `slot_index`-th VirtIO device,
    /// using only [`VIRTIO_MMIO_SAFE_GSIS`] (never colliding with RTC GSI 8 or ACPI SCI GSI 9).
    pub fn for_slot(slot_index: usize) -> Result<Self, String> {
        let &gsi = VIRTIO_MMIO_SAFE_GSIS.get(slot_index).ok_or_else(|| {
            format!(
                "too many VirtIO devices ({} max supported)",
                VIRTIO_MMIO_SAFE_GSIS.len()
            )
        })?;
        let base_gpa = VIRTIO_MMIO_BASE
            .checked_add((slot_index as u64) * VIRTIO_MMIO_STRIDE)
            .ok_or_else(|| "VirtIO MMIO address overflow".to_owned())?;

        Ok(Self {
            base_gpa,
            size: VIRTIO_MMIO_STRIDE,
            gsi,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_safe_gsis_excluding_rtc_and_acpi_sci() {
        let gsis: Vec<u8> = (0..VIRTIO_MMIO_SAFE_GSIS.len())
            .map(|i| VirtioSlotLayout::for_slot(i).unwrap().gsi)
            .collect();
        assert_eq!(gsis, vec![5, 6, 7, 10, 11, 12, 13, 14, 15]);
        assert!(!gsis.contains(&8));
        assert!(!gsis.contains(&9));
        assert_eq!(VirtioSlotLayout::for_slot(0).unwrap().base_gpa, 0xD000_0000);
        assert_eq!(VirtioSlotLayout::for_slot(1).unwrap().base_gpa, 0xD000_1000);
        assert!(VirtioSlotLayout::for_slot(VIRTIO_MMIO_SAFE_GSIS.len()).is_err());
    }
}
