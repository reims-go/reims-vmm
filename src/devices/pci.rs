//! Minimal PCIe ECAM + legacy 0xCF8/0xCFC bus and Q35-compatible Host Bridge (00:00.0).

use std::sync::{Arc, Mutex};

use crate::acpi::PM1A_EVT_BLK;

/// PCIe Enhanced Configuration Access Mechanism (ECAM) physical base (256 MiB window).
pub const PCI_ECAM_BASE: u64 = 0xE000_0000;
pub const PCI_ECAM_SIZE: u64 = 0x1000_0000;

/// 32-bit PCI MMIO BAR allocation window (256 MiB inside the 3..4 GiB MMIO hole).
pub const PCI_MMIO_BASE: u64 = 0xC000_0000;
pub const PCI_MMIO_SIZE: u64 = 0x1000_0000;
pub const PCI_MMIO_END: u64 = PCI_MMIO_BASE + PCI_MMIO_SIZE;

/// Dedicated unshared PCI IOAPIC GSIs assigned to PCI device slots 1..=8 (INTA#),
/// matching ACPI DSDT `\_SB.PCI0._PRT`. Using GSIs 16..=23 avoids all legacy ISA IRQ 0..=15
/// edge/level trigger conflicts in Linux's `acpi_register_gsi`.
pub const PCI_SLOT_GSIS: &[u8] = &[16, 17, 18, 19, 20, 21, 22, 23];

/// Stride used when statically pre-allocating BAR apertures for PCI devices (64 KiB).
const PCI_BAR_ALLOC_STRIDE: u64 = 0x0001_0000;

/// Device interface implemented by PCI functions attached to [`PciBus`].
pub trait PciDevice: Send {
    fn config_read(&self, offset: u16, size: u8) -> u32;
    fn config_write(&mut self, offset: u16, size: u8, value: u32);
    fn mmio_read(&mut self, _gpa: u64, _size: u8) -> Option<u64> {
        None
    }
    fn mmio_write(&mut self, _gpa: u64, _size: u8, _value: u64) -> bool {
        false
    }
}

/// Helper to read `size` bytes (1, 2, or 4) from a 256/4096-byte little-endian PCI config array.
pub fn read_config_bytes(cfg: &[u8], offset: u16, size: u8) -> u32 {
    let off = usize::from(offset);
    let n = usize::from(size).min(4);
    let mut val = 0u32;
    for i in 0..n {
        let byte = cfg.get(off + i).copied().unwrap_or(0);
        val |= u32::from(byte) << (i * 8);
    }
    val
}

/// Helper to write `size` bytes (1, 2, or 4) into a PCI config byte slice.
pub fn write_config_bytes(cfg: &mut [u8], offset: u16, size: u8, value: u32) {
    let off = usize::from(offset);
    let n = usize::from(size).min(4);
    for i in 0..n {
        if let Some(slot) = cfg.get_mut(off + i) {
            *slot = ((value >> (i * 8)) & 0xFF) as u8;
        }
    }
}

/// Q35-compatible PCIe Host Bridge at Bus 0, Device 0, Function 0 (`8086:29c0`).
pub struct PciHostBridge {
    config: [u8; 256],
}

impl PciHostBridge {
    pub fn new() -> Self {
        let mut config = [0u8; 256];
        // Vendor ID: Intel (0x8086), Device ID: Q35 MCH (0x29C0)
        config[0x00..0x02].copy_from_slice(&0x8086u16.to_le_bytes());
        config[0x02..0x04].copy_from_slice(&0x29C0u16.to_le_bytes());
        // Command: I/O + Memory + Bus Master enabled
        config[0x04..0x06].copy_from_slice(&0x0007u16.to_le_bytes());
        // Class Code: 0x06 (Bridge), Subclass: 0x00 (Host Bridge), ProgIF: 0x00
        config[0x0B] = 0x06;
        config[0x0A] = 0x00;
        // Header Type: 0x00 (single-function general device)
        config[0x0E] = 0x00;
        // Subsystem Vendor/Device ID
        config[0x2C..0x2E].copy_from_slice(&0x1AF4u16.to_le_bytes());
        config[0x2E..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        // Q35 PCIEXBAR (0x60..0x68): ECAM base | Enable(1) for 256 MiB window
        let pciexbar = PCI_ECAM_BASE | 1;
        config[0x60..0x68].copy_from_slice(&pciexbar.to_le_bytes());
        Self { config }
    }
}

impl Default for PciHostBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PciDevice for PciHostBridge {
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        if usize::from(offset) >= self.config.len() {
            return 0;
        }
        read_config_bytes(&self.config, offset, size)
    }

    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        // Allow command register (0x04..0x06) and scratch writes above 0x40; protect IDs/class.
        if (0x04..0x06).contains(&offset) || (0x40..0x100).contains(&offset) {
            write_config_bytes(&mut self.config, offset, size, value);
        }
    }
}

/// ICH9-compatible LPC/ISA Bridge at Bus 0, Device 31 (0x1F), Function 0 (`8086:2918`).
/// Required by OVMF Q35 `PlatformPei` to locate the ACPI PM base (`0x40`) and ACPI enable (`0x44`).
pub struct PciIch9Lpc {
    config: [u8; 256],
}

impl PciIch9Lpc {
    pub fn new() -> Self {
        let mut config = [0u8; 256];
        config[0x00..0x02].copy_from_slice(&0x8086u16.to_le_bytes());
        config[0x02..0x04].copy_from_slice(&0x2918u16.to_le_bytes());
        config[0x04..0x06].copy_from_slice(&0x0007u16.to_le_bytes());
        // Class 0x06 (Bridge), Subclass 0x01 (ISA Bridge)
        config[0x0B] = 0x06;
        config[0x0A] = 0x01;
        config[0x0E] = 0x00;
        // PMBASE (0x40): PM1A_EVT_BLK | I/O space indicator bit 0
        let pmbase = u32::from(PM1A_EVT_BLK) | 1;
        config[0x40..0x44].copy_from_slice(&pmbase.to_le_bytes());
        // ACPI_CNTL (0x44): ACPI_EN = 0x80
        config[0x44] = 0x80;
        Self { config }
    }
}

impl PciDevice for PciIch9Lpc {
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        if usize::from(offset) >= self.config.len() {
            return 0;
        }
        read_config_bytes(&self.config, offset, size)
    }

    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        if (0x04..0x06).contains(&offset) || (0x40..0x100).contains(&offset) {
            write_config_bytes(&mut self.config, offset, size, value);
        }
    }
}

struct PciSlot {
    device_num: u8,
    device: Arc<Mutex<dyn PciDevice>>,
}

/// Bus 0 PCIe configuration and MMIO BAR router.
pub struct PciBus {
    config_address: u32,
    slots: Vec<PciSlot>,
    next_slot: u8,
    next_bar_gpa: u64,
}

impl PciBus {
    pub fn new() -> Self {
        let host_bridge: Arc<Mutex<dyn PciDevice>> = Arc::new(Mutex::new(PciHostBridge::new()));
        let lpc_bridge: Arc<Mutex<dyn PciDevice>> = Arc::new(Mutex::new(PciIch9Lpc::new()));
        Self {
            config_address: 0,
            slots: vec![
                PciSlot {
                    device_num: 0,
                    device: host_bridge,
                },
                PciSlot {
                    device_num: 0x1F,
                    device: lpc_bridge,
                },
            ],
            next_slot: 1,
            next_bar_gpa: PCI_MMIO_BASE,
        }
    }

    /// Allocates the next PCI slot (`1..=9`), its dedicated IOAPIC GSI, and an aligned
    /// initial 32-bit MMIO BAR base address inside `[PCI_MMIO_BASE, PCI_MMIO_END)`.
    pub fn allocate_slot(&mut self, bar_size: u64) -> Result<(u8, u8, u64), String> {
        let idx = usize::from(self.next_slot.saturating_sub(1));
        let &gsi = PCI_SLOT_GSIS.get(idx).ok_or_else(|| {
            format!(
                "too many PCI devices ({} max supported)",
                PCI_SLOT_GSIS.len()
            )
        })?;
        let align = bar_size.max(PCI_BAR_ALLOC_STRIDE).next_power_of_two();
        let bar_gpa = (self.next_bar_gpa + align - 1) & !(align - 1);
        let bar_end = bar_gpa
            .checked_add(align)
            .ok_or_else(|| "PCI MMIO BAR address overflow".to_owned())?;
        if bar_end > PCI_MMIO_END {
            return Err("PCI MMIO BAR window exhausted".to_owned());
        }
        let dev_num = self.next_slot;
        self.next_slot += 1;
        self.next_bar_gpa = bar_end;
        Ok((dev_num, gsi, bar_gpa))
    }

    /// Registers a PCI device at the given Bus 0 device number (`1..=31`).
    pub fn attach_device(&mut self, device_num: u8, device: Arc<Mutex<dyn PciDevice>>) {
        self.slots.push(PciSlot { device_num, device });
    }

    fn find_slot(&self, bus: u8, dev: u8, func: u8) -> Option<&Arc<Mutex<dyn PciDevice>>> {
        if bus != 0 || func != 0 {
            return None;
        }
        self.slots
            .iter()
            .find(|s| s.device_num == dev)
            .map(|s| &s.device)
    }

    fn all_ones(size: u8) -> u32 {
        match size {
            1 => 0xFF,
            2 => 0xFFFF,
            _ => 0xFFFF_FFFF,
        }
    }

    /// Legacy PCI CONFIG_ADDRESS (0xCF8) read.
    pub fn io_read_cf8(&self) -> u32 {
        self.config_address
    }

    /// Legacy PCI CONFIG_ADDRESS (0xCF8) write.
    pub fn io_write_cf8(&mut self, value: u32) {
        self.config_address = value & 0x80FF_FFFC;
    }

    /// Legacy PCI CONFIG_DATA (0xCFC..=0xCFF) read.
    pub fn io_read_cfc(&self, port_offset: u16, size: u8) -> u32 {
        if (self.config_address & 0x8000_0000) == 0 {
            return Self::all_ones(size);
        }
        let bus = ((self.config_address >> 16) & 0xFF) as u8;
        let dev = ((self.config_address >> 11) & 0x1F) as u8;
        let func = ((self.config_address >> 8) & 0x07) as u8;
        let reg = ((self.config_address & 0xFC) as u16) + (port_offset & 0x03);
        self.config_read_bdf(bus, dev, func, reg, size)
    }

    /// Legacy PCI CONFIG_DATA (0xCFC..=0xCFF) write.
    pub fn io_write_cfc(&mut self, port_offset: u16, size: u8, value: u32) {
        if (self.config_address & 0x8000_0000) == 0 {
            return;
        }
        let bus = ((self.config_address >> 16) & 0xFF) as u8;
        let dev = ((self.config_address >> 11) & 0x1F) as u8;
        let func = ((self.config_address >> 8) & 0x07) as u8;
        let reg = ((self.config_address & 0xFC) as u16) + (port_offset & 0x03);
        self.config_write_bdf(bus, dev, func, reg, size, value);
    }

    /// PCIe ECAM MMIO read at `offset = gpa - PCI_ECAM_BASE`.
    pub fn ecam_read(&self, offset: u64, size: u8) -> u64 {
        let bus = ((offset >> 20) & 0xFF) as u8;
        let dev = ((offset >> 15) & 0x1F) as u8;
        let func = ((offset >> 12) & 0x07) as u8;
        let reg = (offset & 0x0FFF) as u16;
        u64::from(self.config_read_bdf(bus, dev, func, reg, size))
    }

    /// PCIe ECAM MMIO write at `offset = gpa - PCI_ECAM_BASE`.
    pub fn ecam_write(&self, offset: u64, size: u8, value: u64) {
        let bus = ((offset >> 20) & 0xFF) as u8;
        let dev = ((offset >> 15) & 0x1F) as u8;
        let func = ((offset >> 12) & 0x07) as u8;
        let reg = (offset & 0x0FFF) as u16;
        self.config_write_bdf(bus, dev, func, reg, size, value as u32);
    }

    fn config_read_bdf(&self, bus: u8, dev: u8, func: u8, reg: u16, size: u8) -> u32 {
        match self.find_slot(bus, dev, func) {
            Some(slot) => slot.lock().unwrap().config_read(reg, size),
            None => Self::all_ones(size),
        }
    }

    fn config_write_bdf(&self, bus: u8, dev: u8, func: u8, reg: u16, size: u8, value: u32) {
        if let Some(slot) = self.find_slot(bus, dev, func) {
            slot.lock().unwrap().config_write(reg, size, value);
        }
    }

    /// Dispatches a 32-bit PCI BAR MMIO read to the owning PCI device.
    pub fn mmio_read(&self, gpa: u64, size: u8) -> Option<u64> {
        for slot in &self.slots {
            if let Some(val) = slot.device.lock().unwrap().mmio_read(gpa, size) {
                return Some(val);
            }
        }
        None
    }

    /// Dispatches a 32-bit PCI BAR MMIO write to the owning PCI device.
    pub fn mmio_write(&self, gpa: u64, size: u8, value: u64) -> bool {
        for slot in &self.slots {
            if slot.device.lock().unwrap().mmio_write(gpa, size, value) {
                return true;
            }
        }
        false
    }
}

impl Default for PciBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_bridge_visible_via_ecam_and_legacy_cf8() {
        let mut bus = PciBus::new();

        // ECAM read of 00:00.0 vendor/device ID
        assert_eq!(bus.ecam_read(0x00, 4), 0x29C0_8086);
        assert_eq!(bus.ecam_read(0x08, 4) >> 16, 0x0600); // Host Bridge class

        // Legacy 0xCF8 / 0xCFC read of 00:00.0
        bus.io_write_cf8(0x8000_0000);
        assert_eq!(bus.io_read_cfc(0, 4), 0x29C0_8086);

        // Absent slot returns all-ones
        assert_eq!(bus.ecam_read(1 << 15, 4), 0xFFFF_FFFF);
        bus.io_write_cf8(0x8000_0800);
        assert_eq!(bus.io_read_cfc(0, 4), 0xFFFF_FFFF);
    }

    #[test]
    fn allocates_non_overlapping_slots_and_safe_gsis() {
        let mut bus = PciBus::new();
        let (d1, g1, b1) = bus.allocate_slot(0x4000).unwrap();
        let (d2, g2, b2) = bus.allocate_slot(0x4000).unwrap();
        assert_eq!((d1, g1, b1), (1, 16, PCI_MMIO_BASE));
        assert_eq!((d2, g2, b2), (2, 17, PCI_MMIO_BASE + PCI_BAR_ALLOC_STRIDE));
    }
}
