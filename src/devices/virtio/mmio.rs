//! VirtIO 1.1+ MMIO v2 register interface (VirtIO specification section 4.2.2).

use std::sync::{Arc, Mutex};

use crate::devices::ioapic::IoApic;
use crate::devices::virtio::queue::VirtQueue;
use crate::devices::virtio::{VIRTIO_F_VERSION_1, VirtioDevice, VirtioRxSink};
use crate::memory::GuestRam;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt" little-endian
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_MMIO_VENDOR_ID: u32 = 0x5245_494D; // "REIM"

// MMIO v2 register offsets
const REG_MAGIC_VALUE: u64 = 0x000;
const REG_VERSION: u64 = 0x004;
const REG_DEVICE_ID: u64 = 0x008;
const REG_VENDOR_ID: u64 = 0x00C;
const REG_DEVICE_FEATURES: u64 = 0x010;
const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
const REG_DRIVER_FEATURES: u64 = 0x020;
const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
const REG_QUEUE_SEL: u64 = 0x030;
const REG_QUEUE_NUM_MAX: u64 = 0x034;
const REG_QUEUE_NUM: u64 = 0x038;
const REG_QUEUE_READY: u64 = 0x044;
const REG_QUEUE_NOTIFY: u64 = 0x050;
const REG_INTERRUPT_STATUS: u64 = 0x060;
const REG_INTERRUPT_ACK: u64 = 0x064;
const REG_STATUS: u64 = 0x070;
const REG_QUEUE_DESC_LOW: u64 = 0x080;
const REG_QUEUE_DESC_HIGH: u64 = 0x084;
const REG_QUEUE_DRIVER_LOW: u64 = 0x090;
const REG_QUEUE_DRIVER_HIGH: u64 = 0x094;
const REG_QUEUE_DEVICE_LOW: u64 = 0x0A0;
const REG_QUEUE_DEVICE_HIGH: u64 = 0x0A4;
const REG_CONFIG_GENERATION: u64 = 0x0FC;
const REG_CONFIG_SPACE: u64 = 0x100;

// Device status bits
const STATUS_DRIVER_OK: u32 = 0x04;
const STATUS_FEATURES_OK: u32 = 0x08;
const STATUS_FAILED: u32 = 0x80;

// InterruptStatus bits
const INT_USED_RING: u32 = 1 << 0;

/// VirtIO-MMIO v2 transport wrapping one concrete `VirtioDevice`.
pub struct VirtioMmioTransport {
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    mem: Arc<GuestRam>,
    ioapic: Arc<Mutex<IoApic>>,
    gsi: u8,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    status: u32,
    config_generation: u32,
}

impl VirtioMmioTransport {
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: Arc<GuestRam>,
        ioapic: Arc<Mutex<IoApic>>,
        gsi: u8,
    ) -> Self {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max_size| VirtQueue::new(max_size))
            .collect();
        Self {
            device,
            queues,
            mem,
            ioapic,
            gsi,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            status: 0,
            config_generation: 0,
        }
    }

    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.status = 0;
        for q in &mut self.queues {
            q.reset();
        }
        self.device.reset();
    }

    fn current_queue(&self) -> Option<&VirtQueue> {
        self.queues.get(self.queue_sel as usize)
    }

    fn current_queue_mut(&mut self) -> Option<&mut VirtQueue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    pub fn mmio_read(&mut self, offset: u64, size: u8) -> u64 {
        if offset >= REG_CONFIG_SPACE {
            let mut buf = [0u8; 8];
            let n = usize::from(size.min(8));
            self.device
                .read_config(offset - REG_CONFIG_SPACE, &mut buf[..n]);
            return u64::from_le_bytes(buf);
        }

        let val: u32 = match offset {
            REG_MAGIC_VALUE => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => self.device.device_id(),
            REG_VENDOR_ID => VIRTIO_MMIO_VENDOR_ID,
            REG_DEVICE_FEATURES => {
                let features = self.device.device_features() | VIRTIO_F_VERSION_1;
                match self.device_features_sel {
                    0 => features as u32,
                    1 => (features >> 32) as u32,
                    _ => 0,
                }
            }
            REG_QUEUE_NUM_MAX => self.current_queue().map_or(0, |q| u32::from(q.max_size)),
            REG_QUEUE_READY => self.current_queue().map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_CONFIG_GENERATION => self.config_generation,
            _ => 0,
        };
        u64::from(val)
    }

    pub fn mmio_write(&mut self, offset: u64, size: u8, value: u64) {
        if offset >= REG_CONFIG_SPACE {
            let bytes = value.to_le_bytes();
            let n = usize::from(size.min(8));
            self.device
                .write_config(offset - REG_CONFIG_SPACE, &bytes[..n]);
            return;
        }

        let val = value as u32;
        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = val,
            REG_DRIVER_FEATURES => match self.driver_features_sel {
                0 => {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF_0000_0000) | u64::from(val);
                }
                1 => {
                    self.driver_features =
                        (self.driver_features & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
                }
                _ => {}
            },
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = val,
            REG_QUEUE_SEL => self.queue_sel = val,
            REG_QUEUE_NUM => {
                if let Some(q) = self.current_queue_mut() {
                    let req = val.min(u32::from(q.max_size)) as u16;
                    if req > 0 {
                        q.size = req;
                    }
                }
            }
            REG_QUEUE_READY => {
                if let Some(q) = self.current_queue_mut() {
                    q.ready = val == 1;
                }
            }
            REG_QUEUE_DESC_LOW => {
                if let Some(q) = self.current_queue_mut() {
                    q.desc_table = (q.desc_table & 0xFFFF_FFFF_0000_0000) | u64::from(val);
                }
            }
            REG_QUEUE_DESC_HIGH => {
                if let Some(q) = self.current_queue_mut() {
                    q.desc_table = (q.desc_table & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
                }
            }
            REG_QUEUE_DRIVER_LOW => {
                if let Some(q) = self.current_queue_mut() {
                    q.avail_ring = (q.avail_ring & 0xFFFF_FFFF_0000_0000) | u64::from(val);
                }
            }
            REG_QUEUE_DRIVER_HIGH => {
                if let Some(q) = self.current_queue_mut() {
                    q.avail_ring = (q.avail_ring & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
                }
            }
            REG_QUEUE_DEVICE_LOW => {
                if let Some(q) = self.current_queue_mut() {
                    q.used_ring = (q.used_ring & 0xFFFF_FFFF_0000_0000) | u64::from(val);
                }
            }
            REG_QUEUE_DEVICE_HIGH => {
                if let Some(q) = self.current_queue_mut() {
                    q.used_ring = (q.used_ring & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
                }
            }
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !val;
            }
            REG_STATUS => {
                if val == 0 {
                    self.reset();
                } else {
                    let mut next_status = val;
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
            REG_QUEUE_NOTIFY => {
                self.handle_queue_notify(val as usize);
            }
            _ => {}
        }
    }

    fn handle_queue_notify(&mut self, queue_idx: usize) {
        if (self.status & STATUS_DRIVER_OK) == 0 || (self.status & STATUS_FAILED) != 0 {
            return;
        }
        if self.device.is_rx_queue(queue_idx) {
            self.drain_rx_queue(queue_idx);
            return;
        }
        let Some(q) = self.queues.get_mut(queue_idx) else {
            return;
        };
        if !q.is_valid() {
            return;
        }

        let mut produced_any = false;
        while let Some((head, chain)) = q.pop_chain(&self.mem) {
            let written = self.device.process_chain(queue_idx, &chain, &self.mem);
            if q.add_used(&self.mem, head, written).is_ok() {
                produced_any = true;
            }
        }

        if produced_any {
            self.interrupt_status |= INT_USED_RING;
            if q.should_notify(&self.mem) {
                self.ioapic.lock().unwrap().assert_irq(self.gsi);
            }
        }
    }

    /// Delivers queued host-to-guest payloads on an async RX virtqueue (e.g. `virtio-net` queue 0)
    /// into guest-posted available descriptors and raises the device's IOAPIC IRQ.
    ///
    /// If no RX descriptor is currently available in the guest ring, remaining payloads stay
    /// buffered in the device and are drained automatically on the next guest RX kick.
    pub fn drain_rx_queue(&mut self, queue_idx: usize) {
        if (self.status & STATUS_DRIVER_OK) == 0 || (self.status & STATUS_FAILED) != 0 {
            return;
        }
        let Some(q) = self.queues.get_mut(queue_idx) else {
            return;
        };
        if !q.is_valid() {
            return;
        }

        let mut produced_any = false;
        while self.device.has_pending_rx(queue_idx) {
            let Some((head, chain)) = q.pop_chain(&self.mem) else {
                break;
            };
            let Some(payload) = self.device.pop_pending_rx(queue_idx) else {
                // Should not happen since we checked `has_pending_rx`, return zero-len buffer safely.
                let _ = q.add_used(&self.mem, head, 0);
                produced_any = true;
                break;
            };
            let written = self
                .device
                .write_rx_chain(queue_idx, &payload, &chain, &self.mem);
            if q.add_used(&self.mem, head, written).is_ok() {
                produced_any = true;
            }
        }

        if produced_any {
            self.interrupt_status |= INT_USED_RING;
            if q.should_notify(&self.mem) {
                self.ioapic.lock().unwrap().assert_irq(self.gsi);
            }
        }
    }
}

impl VirtioRxSink for Mutex<VirtioMmioTransport> {
    fn drain_rx_queue(&self, queue_idx: usize) {
        self.lock().unwrap().drain_rx_queue(queue_idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::queue::{Descriptor, VIRTQ_DESC_F_WRITE};
    use crate::memory::GuestMemory;

    struct DummyDevice {
        config: [u8; 8],
        resets: u32,
    }

    impl VirtioDevice for DummyDevice {
        fn device_id(&self) -> u32 {
            42
        }

        fn device_features(&self) -> u64 {
            VIRTIO_F_VERSION_1 | (1 << 5)
        }

        fn queue_max_sizes(&self) -> &[u16] {
            &[16]
        }

        fn read_config(&self, offset: u64, data: &mut [u8]) {
            for (i, byte) in data.iter_mut().enumerate() {
                *byte = self.config.get(offset as usize + i).copied().unwrap_or(0);
            }
        }

        fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

        fn process_chain(&mut self, _q: usize, chain: &[Descriptor], mem: &GuestRam) -> u32 {
            let mut written = 0u32;
            for d in chain {
                if d.is_write {
                    let payload = vec![0x5Au8; d.len as usize];
                    mem.write_gpa(d.addr, &payload).unwrap();
                    written += d.len;
                }
            }
            written
        }

        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    #[test]
    fn mmio_v2_registers_negotiation_notify_and_irq_work() {
        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let irqs = Arc::new(Mutex::new(Vec::<(u32, u8)>::new()));
        let irqs_clone = Arc::clone(&irqs);
        let ioapic = Arc::new(Mutex::new(IoApic::new(Arc::new(move |dest, vec, _, _| {
            irqs_clone.lock().unwrap().push((dest, vec));
        }))));

        // Unmask GSI 5 -> vector 0x45 on APIC 0
        {
            let mut apic = ioapic.lock().unwrap();
            apic.mmio_write(0x00, 0x10 + 5 * 2);
            apic.mmio_write(0x10, 0x45);
            apic.mmio_write(0x00, 0x10 + 5 * 2 + 1);
            apic.mmio_write(0x10, 0);
        }

        let dev = Box::new(DummyDevice {
            config: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
            resets: 0,
        });
        let mut mmio = VirtioMmioTransport::new(dev, Arc::clone(&mem), Arc::clone(&ioapic), 5);

        assert_eq!(
            mmio.mmio_read(REG_MAGIC_VALUE, 4),
            u64::from(VIRTIO_MMIO_MAGIC)
        );
        assert_eq!(mmio.mmio_read(REG_VERSION, 4), 2);
        assert_eq!(mmio.mmio_read(REG_DEVICE_ID, 4), 42);
        assert_eq!(
            mmio.mmio_read(REG_VENDOR_ID, 4),
            u64::from(VIRTIO_MMIO_VENDOR_ID)
        );

        mmio.mmio_write(REG_DEVICE_FEATURES_SEL, 4, 0);
        assert_eq!(mmio.mmio_read(REG_DEVICE_FEATURES, 4), 1 << 5);
        mmio.mmio_write(REG_DEVICE_FEATURES_SEL, 4, 1);
        assert_eq!(mmio.mmio_read(REG_DEVICE_FEATURES, 4), 1);

        mmio.mmio_write(REG_DRIVER_FEATURES_SEL, 4, 0);
        mmio.mmio_write(REG_DRIVER_FEATURES, 4, 1 << 5);
        mmio.mmio_write(REG_DRIVER_FEATURES_SEL, 4, 1);
        mmio.mmio_write(REG_DRIVER_FEATURES, 4, 1);
        mmio.mmio_write(REG_STATUS, 4, 0x0B); // ACK | DRIVER | FEATURES_OK
        assert_eq!(mmio.mmio_read(REG_STATUS, 4), 0x0B);

        assert_eq!(mmio.mmio_read(REG_CONFIG_SPACE, 4), 0x4433_2211);
        assert_eq!(mmio.mmio_read(REG_CONFIG_SPACE, 8), 0x8877_6655_4433_2211);

        mmio.mmio_write(REG_QUEUE_SEL, 4, 0);
        assert_eq!(mmio.mmio_read(REG_QUEUE_NUM_MAX, 4), 16);
        mmio.mmio_write(REG_QUEUE_NUM, 4, 8);
        mmio.mmio_write(REG_QUEUE_DESC_LOW, 4, 0x1000);
        mmio.mmio_write(REG_QUEUE_DESC_HIGH, 4, 0);
        mmio.mmio_write(REG_QUEUE_DRIVER_LOW, 4, 0x2000);
        mmio.mmio_write(REG_QUEUE_DRIVER_HIGH, 4, 0);
        mmio.mmio_write(REG_QUEUE_DEVICE_LOW, 4, 0x3000);
        mmio.mmio_write(REG_QUEUE_DEVICE_HIGH, 4, 0);
        mmio.mmio_write(REG_QUEUE_READY, 4, 1);
        assert_eq!(mmio.mmio_read(REG_QUEUE_READY, 4), 1);
        mmio.mmio_write(REG_STATUS, 4, 0x0F); // DRIVER_OK

        mem.write_u64_gpa(0x1000, 0x4000).unwrap();
        mem.write_u32_gpa(0x1008, 4).unwrap();
        mem.write_u16_gpa(0x100C, VIRTQ_DESC_F_WRITE).unwrap();
        mem.write_u16_gpa(0x100E, 0).unwrap();
        mem.write_u16_gpa(0x2004, 0).unwrap();
        mem.store_u16_release(0x2002, 1).unwrap();

        mmio.mmio_write(REG_QUEUE_NOTIFY, 4, 0);

        let mut out = [0u8; 4];
        mem.read_gpa(0x4000, &mut out).unwrap();
        assert_eq!(out, [0x5A; 4]);
        assert_eq!(mem.load_u16_acquire(0x3002).unwrap(), 1);
        assert_eq!(mmio.mmio_read(REG_INTERRUPT_STATUS, 4), 1);
        assert_eq!(*irqs.lock().unwrap(), vec![(0, 0x45)]);

        mmio.mmio_write(REG_INTERRUPT_ACK, 4, 1);
        assert_eq!(mmio.mmio_read(REG_INTERRUPT_STATUS, 4), 0);

        mmio.mmio_write(REG_STATUS, 4, 0);
        assert_eq!(mmio.mmio_read(REG_STATUS, 4), 0);
        assert_eq!(mmio.mmio_read(REG_QUEUE_READY, 4), 0);
    }
}
