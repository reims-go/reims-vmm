//! VirtIO 1.0+ Modern PCI transport (VirtIO specification section 4.1).

use std::sync::{Arc, Mutex};

use crate::devices::ioapic::IoApic;
use crate::devices::pci::{PciDevice, read_config_bytes, write_config_bytes};
use crate::devices::virtio::queue::VirtQueue;
use crate::devices::virtio::{
    ChainToken, DeferredCompletion, VIRTIO_F_VERSION_1, VIRTIO_ID_BLOCK, VIRTIO_ID_GPU,
    VIRTIO_ID_INPUT, VIRTIO_ID_NET, VIRTIO_ID_RNG, VirtioCompletionSink, VirtioDevice,
    VirtioRxSink, write_chain_bytes,
};
use crate::memory::GuestRam;

const VIRTIO_PCI_VENDOR_ID: u16 = 0x1AF4;
const VIRTIO_PCI_MODERN_DEVICE_ID_BASE: u16 = 0x1040;
const VIRTIO_PCI_CAP_VENDOR: u8 = 0x09;

// VirtIO PCI capability cfg_type values (spec 4.1.4)
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

/// Total size of the single 64-bit MMIO BAR0 aperture (16 KiB: 4 × 4 KiB regions).
pub const VIRTIO_PCI_BAR0_SIZE: u64 = 0x4000;
const COMMON_CFG_OFFSET: u64 = 0x0000;
pub(super) const ISR_CFG_OFFSET: u64 = 0x1000;
pub(super) const DEVICE_CFG_OFFSET: u64 = 0x2000;
pub(super) const NOTIFY_CFG_OFFSET: u64 = 0x3000;
const NOTIFY_OFF_MULTIPLIER: u32 = 4;

// VirtIO 1.0 common_cfg register offsets (spec 4.1.4.3)
pub(super) const COMMON_DEVICE_FEATURE_SELECT: u64 = 0x00;
pub(super) const COMMON_DEVICE_FEATURE: u64 = 0x04;
pub(super) const COMMON_DRIVER_FEATURE_SELECT: u64 = 0x08;
pub(super) const COMMON_DRIVER_FEATURE: u64 = 0x0C;
const COMMON_MSIX_CONFIG: u64 = 0x10;
const COMMON_NUM_QUEUES: u64 = 0x12;
pub(super) const COMMON_DEVICE_STATUS: u64 = 0x14;
const COMMON_CONFIG_GENERATION: u64 = 0x15;
pub(super) const COMMON_QUEUE_SELECT: u64 = 0x16;
pub(super) const COMMON_QUEUE_SIZE: u64 = 0x18;
const COMMON_QUEUE_MSIX_VECTOR: u64 = 0x1A;
pub(super) const COMMON_QUEUE_ENABLE: u64 = 0x1C;
const COMMON_QUEUE_NOTIFY_OFF: u64 = 0x1E;
pub(super) const COMMON_QUEUE_DESC_LOW: u64 = 0x20;
const COMMON_QUEUE_DESC_HIGH: u64 = 0x24;
pub(super) const COMMON_QUEUE_DRIVER_LOW: u64 = 0x28;
const COMMON_QUEUE_DRIVER_HIGH: u64 = 0x2C;
pub(super) const COMMON_QUEUE_DEVICE_LOW: u64 = 0x30;
const COMMON_QUEUE_DEVICE_HIGH: u64 = 0x34;

// Device status bits
const STATUS_DRIVER_OK: u8 = 0x04;
const STATUS_FEATURES_OK: u8 = 0x08;
const STATUS_FAILED: u8 = 0x80;

// Interrupt status bits (ISR register)
const INT_USED_RING: u8 = 1 << 0;

// PCI config command bits
const PCI_CMD_MEMORY_ENABLE: u16 = 1 << 1;

fn pci_class_for_virtio(device_id: u32) -> (u8, u8) {
    match device_id {
        VIRTIO_ID_NET => (0x02, 0x00),   // Network / Ethernet
        VIRTIO_ID_BLOCK => (0x01, 0x00), // Mass Storage / SCSI
        VIRTIO_ID_RNG => (0x00, 0xFF),   // Unclassified entropy device
        VIRTIO_ID_GPU => (0x03, 0x80),   // Display controller (virtio-gpu)
        VIRTIO_ID_INPUT => (0x09, 0x80), // Input controller (virtio-input)
        _ => (0xFF, 0x00),
    }
}

/// VirtIO 1.0+ Modern PCI transport wrapping one concrete [`VirtioDevice`].
pub struct VirtioPciTransport {
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    mem: Arc<GuestRam>,
    ioapic: Arc<Mutex<IoApic>>,
    gsi: u8,
    config: [u8; 256],
    bar0_base: u64,
    bar0_sizing_low: bool,
    bar0_sizing_high: bool,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u16,
    isr_status: u8,
    status: u8,
    /// Status value before the last reset, reported while an asynchronous reset is running.
    status_before_reset: u8,
    config_generation: u8,
    /// Advanced on every device reset; completions carrying an older epoch are discarded.
    device_epoch: u64,
    /// Chains per queue handed to the device but not completed yet.
    in_flight: Vec<u16>,
}

impl VirtioPciTransport {
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: Arc<GuestRam>,
        ioapic: Arc<Mutex<IoApic>>,
        gsi: u8,
        initial_bar0: u64,
    ) -> Self {
        let dev_id = device.device_id();
        let queues: Vec<VirtQueue> = device
            .queue_max_sizes()
            .iter()
            .map(|&max_size| VirtQueue::new(max_size))
            .collect();

        let mut config = [0u8; 256];
        // Vendor ID (0x1AF4) & Modern Device ID (0x1040 + virtio_id)
        config[0x00..0x02].copy_from_slice(&VIRTIO_PCI_VENDOR_ID.to_le_bytes());
        let pci_dev_id = VIRTIO_PCI_MODERN_DEVICE_ID_BASE + (dev_id as u16);
        config[0x02..0x04].copy_from_slice(&pci_dev_id.to_le_bytes());
        // Command: Memory Space + Bus Master enabled by default (OS/OVMF can toggle)
        config[0x04..0x06].copy_from_slice(&0x0006u16.to_le_bytes());
        // Status: Capabilities List present (bit 4)
        config[0x06..0x08].copy_from_slice(&0x0010u16.to_le_bytes());
        // Revision ID >= 1 required for VirtIO 1.0+ modern devices
        config[0x08] = 0x01;
        let (class, subclass) = pci_class_for_virtio(dev_id);
        config[0x0A] = subclass;
        config[0x0B] = class;
        // Header Type 0x00
        config[0x0E] = 0x00;
        // BAR0+BAR1: 64-bit non-prefetchable MMIO (type = 0b10 -> bits 2:1 = 0x04)
        let aligned_bar = initial_bar0 & !(VIRTIO_PCI_BAR0_SIZE - 1);
        let bar0_low = (aligned_bar as u32) | 0x04;
        let bar0_high = (aligned_bar >> 32) as u32;
        config[0x10..0x14].copy_from_slice(&bar0_low.to_le_bytes());
        config[0x14..0x18].copy_from_slice(&bar0_high.to_le_bytes());
        // Subsystem Vendor & Device ID (modern >= 0x40)
        config[0x2C..0x2E].copy_from_slice(&VIRTIO_PCI_VENDOR_ID.to_le_bytes());
        let subsys_id = 0x0040u16 + (dev_id as u16);
        config[0x2E..0x30].copy_from_slice(&subsys_id.to_le_bytes());
        // Capabilities Pointer = 0x40
        config[0x34] = 0x40;
        // Interrupt Line = gsi, Interrupt Pin = 1 (INTA#)
        config[0x3C] = gsi;
        config[0x3D] = 1;

        // Capability 1 @ 0x40: COMMON_CFG (16 bytes, next = 0x50)
        write_virtio_cap(
            &mut config[0x40..0x50],
            0x50,
            16,
            VIRTIO_PCI_CAP_COMMON_CFG,
            0,
            COMMON_CFG_OFFSET as u32,
            0x1000,
        );
        // Capability 2 @ 0x50: ISR_CFG (16 bytes, next = 0x60)
        write_virtio_cap(
            &mut config[0x50..0x60],
            0x60,
            16,
            VIRTIO_PCI_CAP_ISR_CFG,
            0,
            ISR_CFG_OFFSET as u32,
            0x1000,
        );
        // Capability 3 @ 0x60: DEVICE_CFG (16 bytes, next = 0x70)
        write_virtio_cap(
            &mut config[0x60..0x70],
            0x70,
            16,
            VIRTIO_PCI_CAP_DEVICE_CFG,
            0,
            DEVICE_CFG_OFFSET as u32,
            0x1000,
        );
        // Capability 4 @ 0x70: NOTIFY_CFG (20 bytes, next = 0x00, multiplier = 4)
        write_virtio_cap(
            &mut config[0x70..0x80],
            0x00,
            20,
            VIRTIO_PCI_CAP_NOTIFY_CFG,
            0,
            NOTIFY_CFG_OFFSET as u32,
            0x1000,
        );
        config[0x80..0x84].copy_from_slice(&NOTIFY_OFF_MULTIPLIER.to_le_bytes());

        Self {
            in_flight: vec![0; queues.len()],
            device,
            queues,
            mem,
            ioapic,
            gsi,
            config,
            bar0_base: aligned_bar,
            bar0_sizing_low: false,
            bar0_sizing_high: false,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            isr_status: 0,
            status: 0,
            status_before_reset: 0,
            config_generation: 0,
            device_epoch: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn chains_in_flight(&self, queue_idx: usize) -> u16 {
        self.in_flight[queue_idx]
    }

    /// Wraps the transport for sharing and gives the device its deferred-completion sink.
    pub fn into_shared(self) -> Arc<Mutex<Self>> {
        let shared = Arc::new(Mutex::new(self));
        let weak = Arc::downgrade(&shared);
        shared.lock().unwrap().device.attach_completion_sink(weak);
        shared
    }

    fn command_reg(&self) -> u16 {
        u16::from_le_bytes([self.config[0x04], self.config[0x05]])
    }

    fn memory_enabled(&self) -> bool {
        (self.command_reg() & PCI_CMD_MEMORY_ENABLE) != 0
    }

    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        if self.isr_status != 0 {
            self.isr_status = 0;
            self.ioapic.lock().unwrap().set_level(self.gsi, false);
        }
        if self.status != 0 {
            self.status_before_reset = self.status;
        }
        self.status = 0;
        self.device_epoch += 1;
        self.in_flight.fill(0);
        for q in &mut self.queues {
            q.reset();
        }
        self.device.reset();
    }

    fn current_queue(&self) -> Option<&VirtQueue> {
        self.queues.get(usize::from(self.queue_sel))
    }

    fn current_queue_mut(&mut self) -> Option<&mut VirtQueue> {
        self.queues.get_mut(usize::from(self.queue_sel))
    }

    fn raise_used_irq(&mut self) {
        self.isr_status |= INT_USED_RING;
        // Signal IOAPIC level-triggered PCI INTx line.
        self.ioapic.lock().unwrap().set_level(self.gsi, true);
    }

    fn read_common_cfg(&self, off: u64, size: u8) -> u64 {
        match off {
            COMMON_DEVICE_FEATURE_SELECT => u64::from(self.device_features_sel),
            COMMON_DEVICE_FEATURE => {
                let features = self.device.device_features() | VIRTIO_F_VERSION_1;
                let v = match self.device_features_sel {
                    0 => features as u32,
                    1 => (features >> 32) as u32,
                    _ => 0,
                };
                u64::from(v)
            }
            COMMON_DRIVER_FEATURE_SELECT => u64::from(self.driver_features_sel),
            COMMON_DRIVER_FEATURE => {
                let v = match self.driver_features_sel {
                    0 => self.driver_features as u32,
                    1 => (self.driver_features >> 32) as u32,
                    _ => 0,
                };
                u64::from(v)
            }
            COMMON_MSIX_CONFIG => 0xFFFF,
            COMMON_NUM_QUEUES => self.queues.len() as u64,
            COMMON_DEVICE_STATUS => {
                let status = if self.status == 0 && self.device.reset_pending() {
                    self.status_before_reset
                } else {
                    self.status
                };
                if size == 1 {
                    u64::from(status)
                } else {
                    u64::from(status) | (u64::from(self.config_generation) << 8)
                }
            }
            COMMON_CONFIG_GENERATION => u64::from(self.config_generation),
            COMMON_QUEUE_SELECT => u64::from(self.queue_sel),
            COMMON_QUEUE_SIZE => self.current_queue().map_or(0, |q| u64::from(q.size)),
            COMMON_QUEUE_MSIX_VECTOR => 0xFFFF,
            COMMON_QUEUE_ENABLE => self.current_queue().map_or(0, |q| u64::from(q.ready)),
            COMMON_QUEUE_NOTIFY_OFF => u64::from(self.queue_sel),
            COMMON_QUEUE_DESC_LOW => {
                let d = self.current_queue().map_or(0, |q| q.desc_table);
                if size == 8 { d } else { d & 0xFFFF_FFFF }
            }
            COMMON_QUEUE_DESC_HIGH => self.current_queue().map_or(0, |q| q.desc_table >> 32),
            COMMON_QUEUE_DRIVER_LOW => {
                let d = self.current_queue().map_or(0, |q| q.avail_ring);
                if size == 8 { d } else { d & 0xFFFF_FFFF }
            }
            COMMON_QUEUE_DRIVER_HIGH => self.current_queue().map_or(0, |q| q.avail_ring >> 32),
            COMMON_QUEUE_DEVICE_LOW => {
                let d = self.current_queue().map_or(0, |q| q.used_ring);
                if size == 8 { d } else { d & 0xFFFF_FFFF }
            }
            COMMON_QUEUE_DEVICE_HIGH => self.current_queue().map_or(0, |q| q.used_ring >> 32),
            _ => 0,
        }
    }

    fn write_common_cfg(&mut self, off: u64, size: u8, value: u64) {
        let val32 = value as u32;
        match off {
            COMMON_DEVICE_FEATURE_SELECT => self.device_features_sel = val32,
            COMMON_DRIVER_FEATURE_SELECT => self.driver_features_sel = val32,
            COMMON_DRIVER_FEATURE => match self.driver_features_sel {
                0 => {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF_0000_0000) | u64::from(val32);
                }
                1 => {
                    self.driver_features =
                        (self.driver_features & 0x0000_0000_FFFF_FFFF) | (u64::from(val32) << 32);
                }
                _ => {}
            },
            COMMON_DEVICE_STATUS => {
                let next = (value & 0xFF) as u8;
                if next == 0 {
                    self.reset();
                } else {
                    let mut next_status = next;
                    if (next_status & STATUS_FEATURES_OK) != 0
                        && (self.status & STATUS_FEATURES_OK) == 0
                    {
                        let offered = self.device.device_features() | VIRTIO_F_VERSION_1;
                        let valid_subset = (self.driver_features & !offered) == 0;
                        let has_v1 = (self.driver_features & VIRTIO_F_VERSION_1) != 0;
                        if !valid_subset || !has_v1 {
                            next_status &= !STATUS_FEATURES_OK;
                        }
                    }
                    self.status = next_status;
                    if (self.status & STATUS_DRIVER_OK) != 0 && (self.status & STATUS_FAILED) == 0 {
                        for qi in 0..self.queues.len() {
                            if self.device.is_rx_queue(qi) {
                                self.drain_rx_queue(qi);
                            }
                        }
                    }
                }
            }
            COMMON_QUEUE_SELECT => self.queue_sel = value as u16,
            COMMON_QUEUE_SIZE => {
                if let Some(q) = self.current_queue_mut() {
                    let req = (value as u16).min(q.max_size);
                    if req > 0 {
                        q.size = req;
                    }
                }
            }
            COMMON_QUEUE_ENABLE => {
                if let Some(q) = self.current_queue_mut() {
                    q.ready = (value & 0xFFFF) == 1;
                }
            }
            COMMON_QUEUE_DESC_LOW => {
                if let Some(q) = self.current_queue_mut() {
                    if size == 8 {
                        q.desc_table = value;
                    } else {
                        q.desc_table = (q.desc_table & 0xFFFF_FFFF_0000_0000) | u64::from(val32);
                    }
                }
            }
            COMMON_QUEUE_DESC_HIGH => {
                if let Some(q) = self.current_queue_mut() {
                    q.desc_table =
                        (q.desc_table & 0x0000_0000_FFFF_FFFF) | (u64::from(val32) << 32);
                }
            }
            COMMON_QUEUE_DRIVER_LOW => {
                if let Some(q) = self.current_queue_mut() {
                    if size == 8 {
                        q.avail_ring = value;
                    } else {
                        q.avail_ring = (q.avail_ring & 0xFFFF_FFFF_0000_0000) | u64::from(val32);
                    }
                }
            }
            COMMON_QUEUE_DRIVER_HIGH => {
                if let Some(q) = self.current_queue_mut() {
                    q.avail_ring =
                        (q.avail_ring & 0x0000_0000_FFFF_FFFF) | (u64::from(val32) << 32);
                }
            }
            COMMON_QUEUE_DEVICE_LOW => {
                if let Some(q) = self.current_queue_mut() {
                    if size == 8 {
                        q.used_ring = value;
                    } else {
                        q.used_ring = (q.used_ring & 0xFFFF_FFFF_0000_0000) | u64::from(val32);
                    }
                }
            }
            COMMON_QUEUE_DEVICE_HIGH => {
                if let Some(q) = self.current_queue_mut() {
                    q.used_ring = (q.used_ring & 0x0000_0000_FFFF_FFFF) | (u64::from(val32) << 32);
                }
            }
            _ => {}
        }
    }

    fn handle_queue_notify(&mut self, queue_idx: usize) {
        if (self.status & STATUS_DRIVER_OK) == 0 || (self.status & STATUS_FAILED) != 0 {
            return;
        }
        if queue_idx >= self.queues.len() {
            return;
        }
        if self.device.is_rx_queue(queue_idx) {
            self.drain_rx_queue(queue_idx);
            return;
        }

        let q = &mut self.queues[queue_idx];
        if !q.is_valid() {
            return;
        }
        let mut processed_any = false;
        // A driver can never have more than `size` chains outstanding; enforcing that bounds the
        // work queued to asynchronous devices. `complete_chains` resumes a queue stopped here.
        while self.in_flight[queue_idx] < q.size {
            let Some((head_idx, chain)) = q.pop_chain(&self.mem) else {
                break;
            };
            let token = ChainToken {
                queue_idx,
                head: head_idx,
                epoch: self.device_epoch,
            };
            match self.device.submit_chain(token, chain, &self.mem) {
                Some(written) => {
                    if q.add_used(&self.mem, head_idx, written).is_ok() {
                        processed_any = true;
                    }
                }
                None => self.in_flight[queue_idx] += 1,
            }
        }

        if processed_any {
            let notify = q.should_notify(&self.mem);
            if notify {
                self.raise_used_irq();
            }
        }
    }

    pub fn drain_rx_queue(&mut self, queue_idx: usize) {
        if (self.status & STATUS_DRIVER_OK) == 0 || (self.status & STATUS_FAILED) != 0 {
            return;
        }
        if queue_idx >= self.queues.len() {
            return;
        }
        let q = &mut self.queues[queue_idx];
        if !q.is_valid() {
            return;
        }

        let mut delivered_any = false;
        while self.device.has_pending_rx(queue_idx) {
            let Some((head_idx, chain)) = q.pop_chain(&self.mem) else {
                break;
            };
            let Some(payload) = self.device.pop_pending_rx(queue_idx) else {
                let _ = q.add_used(&self.mem, head_idx, 0);
                delivered_any = true;
                break;
            };
            let written = self
                .device
                .write_rx_chain(queue_idx, &payload, &chain, &self.mem);
            if q.add_used(&self.mem, head_idx, written).is_ok() {
                delivered_any = true;
            }
        }

        if delivered_any {
            let notify = q.should_notify(&self.mem);
            if notify {
                self.raise_used_irq();
            }
        }
    }
}

impl VirtioCompletionSink for Mutex<VirtioPciTransport> {
    fn complete_chains(&self, completions: Vec<DeferredCompletion>) {
        let mut guard = self.lock().unwrap();
        let t = &mut *guard;
        let mut notify = false;
        let mut resume = Vec::new();
        for c in completions {
            let ChainToken {
                queue_idx,
                head,
                epoch,
            } = c.token;
            if epoch != t.device_epoch || queue_idx >= t.queues.len() {
                continue;
            }
            let q = &mut t.queues[queue_idx];
            if t.in_flight[queue_idx] >= q.size && !resume.contains(&queue_idx) {
                resume.push(queue_idx);
            }
            t.in_flight[queue_idx] = t.in_flight[queue_idx].saturating_sub(1);
            if !q.is_valid() {
                continue;
            }
            let written = write_chain_bytes(&c.chain, &t.mem, &c.response);
            if q.add_used(&t.mem, head, written).is_ok() {
                notify |= q.should_notify(&t.mem);
            }
        }
        if notify {
            t.raise_used_irq();
        }
        for queue_idx in resume {
            t.handle_queue_notify(queue_idx);
        }
    }
}

impl VirtioRxSink for Mutex<VirtioPciTransport> {
    fn drain_rx_queue(&self, queue_idx: usize) {
        self.lock().unwrap().drain_rx_queue(queue_idx);
    }
}

impl PciDevice for VirtioPciTransport {
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        if usize::from(offset) >= self.config.len() {
            return 0;
        }
        if offset == 0x10 && size == 4 && self.bar0_sizing_low {
            return !((VIRTIO_PCI_BAR0_SIZE as u32) - 1) | 0x04;
        }
        if offset == 0x14 && size == 4 && self.bar0_sizing_high {
            return 0xFFFF_FFFF;
        }
        read_config_bytes(&self.config, offset, size)
    }

    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        match offset {
            0x04..=0x05 => {
                // Allow Memory Space (bit 1), Bus Master (bit 2), Interrupt Disable (bit 10)
                let cur = self.command_reg();
                let next = if size == 1 && offset == 0x04 {
                    (cur & 0xFF00) | (value as u16 & 0x0007)
                } else if size == 1 && offset == 0x05 {
                    (cur & 0x00FF) | ((value as u16 & 0x04) << 8)
                } else {
                    (value as u16) & 0x0407
                };
                self.config[0x04..0x06].copy_from_slice(&next.to_le_bytes());
            }
            0x10 if size == 4 => {
                if value == 0xFFFF_FFFF {
                    self.bar0_sizing_low = true;
                } else {
                    self.bar0_sizing_low = false;
                    let low = u64::from(value & !((VIRTIO_PCI_BAR0_SIZE as u32) - 1));
                    self.bar0_base = (self.bar0_base & 0xFFFF_FFFF_0000_0000) | low;
                    let encoded = (low as u32) | 0x04;
                    self.config[0x10..0x14].copy_from_slice(&encoded.to_le_bytes());
                }
            }
            0x14 if size == 4 => {
                if value == 0xFFFF_FFFF {
                    self.bar0_sizing_high = true;
                } else {
                    self.bar0_sizing_high = false;
                    self.bar0_base =
                        (self.bar0_base & 0x0000_0000_FFFF_FFFF) | (u64::from(value) << 32);
                    self.config[0x14..0x18].copy_from_slice(&value.to_le_bytes());
                }
            }
            0x3C if size == 1 => {
                self.config[0x3C] = value as u8;
            }
            _ => {
                // Ignore read-only header/capability/unused-BAR writes.
                let _ = write_config_bytes;
            }
        }
    }

    fn mmio_read(&mut self, gpa: u64, size: u8) -> Option<u64> {
        if !self.memory_enabled() || self.bar0_base == 0 {
            return None;
        }
        if !(self.bar0_base..self.bar0_base + VIRTIO_PCI_BAR0_SIZE).contains(&gpa) {
            return None;
        }
        let rel = gpa - self.bar0_base;
        let val = if rel < ISR_CFG_OFFSET {
            self.read_common_cfg(rel - COMMON_CFG_OFFSET, size)
        } else if rel < DEVICE_CFG_OFFSET {
            // Reading ISR status clears it to 0 and deasserts the PCI INTx level line.
            let isr = self.isr_status;
            if isr != 0 {
                self.isr_status = 0;
                self.ioapic.lock().unwrap().set_level(self.gsi, false);
            }
            u64::from(isr)
        } else if rel < NOTIFY_CFG_OFFSET {
            let mut buf = [0u8; 8];
            let n = usize::from(size.min(8));
            self.device
                .read_config(rel - DEVICE_CFG_OFFSET, &mut buf[..n]);
            u64::from_le_bytes(buf)
        } else {
            0
        };
        Some(val)
    }

    fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        if !self.memory_enabled() || self.bar0_base == 0 {
            return false;
        }
        if !(self.bar0_base..self.bar0_base + VIRTIO_PCI_BAR0_SIZE).contains(&gpa) {
            return false;
        }
        let rel = gpa - self.bar0_base;
        if rel < ISR_CFG_OFFSET {
            self.write_common_cfg(rel - COMMON_CFG_OFFSET, size, value);
        } else if rel < DEVICE_CFG_OFFSET {
            // ISR is read-only.
        } else if rel < NOTIFY_CFG_OFFSET {
            let bytes = value.to_le_bytes();
            let n = usize::from(size.min(8));
            self.device
                .write_config(rel - DEVICE_CFG_OFFSET, &bytes[..n]);
        } else {
            // NOTIFY_CFG: queue index is encoded either in the offset or written value.
            let notify_off = rel - NOTIFY_CFG_OFFSET;
            let q_idx = if notify_off == 0 && (value as usize) < self.queues.len() {
                value as usize
            } else {
                (notify_off / u64::from(NOTIFY_OFF_MULTIPLIER)) as usize
            };
            self.handle_queue_notify(q_idx);
        }
        true
    }
}

fn write_virtio_cap(
    dst: &mut [u8],
    next: u8,
    cap_len: u8,
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
) {
    dst[0] = VIRTIO_PCI_CAP_VENDOR;
    dst[1] = next;
    dst[2] = cap_len;
    dst[3] = cfg_type;
    dst[4] = bar;
    dst[8..12].copy_from_slice(&offset.to_le_bytes());
    dst[12..16].copy_from_slice(&length.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::rng::VirtioRng;
    use crate::memory::GuestMemory;

    #[test]
    fn virtio_pci_capabilities_bar_sizing_and_rng_notify() {
        let mem = GuestMemory::new(0x10_0000).unwrap().into_ram();
        let ioapic = Arc::new(Mutex::new(IoApic::new(Arc::new(|_, _, _, _| {}))));
        let mut dev = VirtioPciTransport::new(
            Box::new(VirtioRng::new()),
            Arc::clone(&mem),
            Arc::clone(&ioapic),
            10,
            0xC000_0000,
        );

        // Vendor 0x1AF4, Device 0x1044 (modern virtio-rng), Rev 1
        assert_eq!(dev.config_read(0x00, 4), 0x1044_1AF4);
        assert_eq!(dev.config_read(0x08, 1), 0x01);
        assert_eq!(dev.config_read(0x34, 1), 0x40);
        assert_eq!(dev.config_read(0x3C, 1), 10);
        assert_eq!(dev.config_read(0x3D, 1), 1);

        // BAR0 sizing probe & relocation to 0xC002_0000
        dev.config_write(0x10, 4, 0xFFFF_FFFF);
        assert_eq!(dev.config_read(0x10, 4), 0xFFFF_C004);
        dev.config_write(0x10, 4, 0xC002_0000);
        assert_eq!(dev.config_read(0x10, 4), 0xC002_0004);

        // Negotiate VIRTIO_F_VERSION_1 and DRIVER_OK
        let base = 0xC002_0000u64;
        dev.mmio_write(base + COMMON_DEVICE_FEATURE_SELECT, 4, 1);
        assert_eq!(dev.mmio_read(base + COMMON_DEVICE_FEATURE, 4), Some(1));
        dev.mmio_write(base + COMMON_DRIVER_FEATURE_SELECT, 4, 1);
        dev.mmio_write(base + COMMON_DRIVER_FEATURE, 4, 1);
        dev.mmio_write(
            base + COMMON_DEVICE_STATUS,
            1,
            u64::from(STATUS_FEATURES_OK),
        );
        assert_eq!(
            dev.mmio_read(base + COMMON_DEVICE_STATUS, 1),
            Some(u64::from(STATUS_FEATURES_OK))
        );
        dev.mmio_write(
            base + COMMON_DEVICE_STATUS,
            1,
            u64::from(STATUS_FEATURES_OK | STATUS_DRIVER_OK),
        );

        // Configure queue 0 with 1 descriptor pointing to 16-byte buffer at 0x10000
        let desc = 0x1_0000u64;
        let avail = 0x1_1000u64;
        let used = 0x1_2000u64;
        let buf_gpa = 0x1_3000u64;
        mem.write_u64_gpa(desc, buf_gpa).unwrap();
        mem.write_u32_gpa(desc + 8, 16).unwrap();
        mem.write_u16_gpa(desc + 12, 2).unwrap(); // VIRTQ_DESC_F_WRITE
        mem.write_u16_gpa(avail + 2, 1).unwrap(); // avail.idx = 1
        mem.write_u16_gpa(avail + 4, 0).unwrap(); // ring[0] = 0

        dev.mmio_write(base + COMMON_QUEUE_SELECT, 2, 0);
        dev.mmio_write(base + COMMON_QUEUE_SIZE, 2, 8);
        dev.mmio_write(base + COMMON_QUEUE_DESC_LOW, 8, desc);
        dev.mmio_write(base + COMMON_QUEUE_DRIVER_LOW, 8, avail);
        dev.mmio_write(base + COMMON_QUEUE_DEVICE_LOW, 8, used);
        dev.mmio_write(base + COMMON_QUEUE_ENABLE, 2, 1);

        // Notify queue 0 -> should fill 16 random bytes and raise ISR bit 0
        assert!(dev.mmio_write(base + NOTIFY_CFG_OFFSET, 2, 0));
        assert_eq!(mem.read_u16_gpa(used + 2).unwrap(), 1);
        assert_eq!(mem.read_u32_gpa(used + 8).unwrap(), 16);
        assert_eq!(dev.mmio_read(base + ISR_CFG_OFFSET, 1), Some(1));
        // Second ISR read returns 0 (auto-cleared on first read)
        assert_eq!(dev.mmio_read(base + ISR_CFG_OFFSET, 1), Some(0));
    }
}
