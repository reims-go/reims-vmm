//! Thread-safe device bus dispatching x86 I/O ports and MMIO accesses across vCPUs.

pub mod acpi_pm;
pub mod cmos;
pub mod ioapic;
pub mod pit;
pub mod serial;
pub mod virtio;

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::acpi::{ACPI_SCI_IRQ, PM_TMR_BLK, PM1A_CNT_BLK, PM1A_EVT_BLK, RESET_REG_PORT};
use crate::memory::GuestRam;
use acpi_pm::AcpiPm;
use cmos::CmosRtc;
use ioapic::{IOAPIC_BASE, IOAPIC_SIZE, IoApic};
use pit::Pit8254;
use serial::{COM1_BASE, COM1_END, COM1_IRQ, Serial16550};
use virtio::mmio::VirtioMmioTransport;
use virtio::{VirtioDevice, VirtioSlotLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum GuestAction {
    Continue = 0,
    PowerOff = 1,
    Reboot = 2,
}

struct VirtioMmioSlot {
    layout: VirtioSlotLayout,
    transport: Arc<Mutex<VirtioMmioTransport>>,
}

pub struct DeviceBus {
    pub serial: Arc<Mutex<Serial16550>>,
    pub ioapic: Arc<Mutex<IoApic>>,
    pit: Mutex<Pit8254>,
    acpi_pm: Mutex<AcpiPm>,
    cmos: Mutex<CmosRtc>,
    virtio_slots: Vec<VirtioMmioSlot>,
    action: AtomicU8,
}

impl DeviceBus {
    pub fn new(serial: Arc<Mutex<Serial16550>>, ioapic: Arc<Mutex<IoApic>>) -> Self {
        Self {
            serial,
            ioapic,
            pit: Mutex::new(Pit8254::new()),
            acpi_pm: Mutex::new(AcpiPm::new()),
            cmos: Mutex::new(CmosRtc::new()),
            virtio_slots: Vec::new(),
            action: AtomicU8::new(GuestAction::Continue as u8),
        }
    }

    /// Attaches a VirtIO device at a pre-computed MMIO slot layout and returns a shared handle
    /// to its transport (used by async-RX devices such as `virtio-net`).
    pub fn add_virtio_device(
        &mut self,
        layout: VirtioSlotLayout,
        device: Box<dyn VirtioDevice>,
        mem: Arc<GuestRam>,
    ) -> Arc<Mutex<VirtioMmioTransport>> {
        let transport = Arc::new(Mutex::new(VirtioMmioTransport::new(
            device,
            mem,
            Arc::clone(&self.ioapic),
            layout.gsi,
        )));
        self.virtio_slots.push(VirtioMmioSlot {
            layout,
            transport: Arc::clone(&transport),
        });
        transport
    }

    /// Triggers the ACPI fixed-hardware Power Button event and drives ACPI SCI (GSI 9).
    pub fn press_power_button(&self) {
        let sci_high = self.acpi_pm.lock().unwrap().press_power_button();
        self.ioapic
            .lock()
            .unwrap()
            .set_level(ACPI_SCI_IRQ as u8, sci_high);
    }

    pub fn action(&self) -> GuestAction {
        match self.action.load(Ordering::Acquire) {
            1 => GuestAction::PowerOff,
            2 => GuestAction::Reboot,
            _ => GuestAction::Continue,
        }
    }

    fn set_action(&self, action: GuestAction) {
        let _ = self.action.compare_exchange(
            GuestAction::Continue as u8,
            action as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    pub fn io_read(&self, port: u16, size: u16) -> u32 {
        match port {
            COM1_BASE..=COM1_END => {
                let mut serial = self.serial.lock().unwrap();
                u32::from(serial.read(port - COM1_BASE))
            }
            0x40..=0x43 | 0x61 => u32::from(self.pit.lock().unwrap().read_port(port)),
            0x70..=0x71 => u32::from(self.cmos.lock().unwrap().read_port(port)),
            p if p == PM1A_EVT_BLK
                || p == PM1A_EVT_BLK + 2
                || p == PM1A_CNT_BLK
                || p == PM_TMR_BLK =>
            {
                self.acpi_pm.lock().unwrap().read(p)
            }
            0x80 => 0, // POST delay port
            // Legacy PIC / absent COM2-4 / absent i8042 / absent PCI config space
            0x20..=0x21
            | 0xA0..=0xA1
            | 0x4D0..=0x4D1
            | 0x60
            | 0x64
            | 0x2E8..=0x2EF
            | 0x2F8..=0x2FF
            | 0x3E8..=0x3EF
            | 0xCF8..=0xCFF => match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            },
            _ => match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            },
        }
    }

    pub fn io_write(&self, port: u16, _size: u16, value: u32) {
        match port {
            COM1_BASE..=COM1_END => {
                let raise_irq = {
                    let mut serial = self.serial.lock().unwrap();
                    serial.write(port - COM1_BASE, value as u8)
                };
                if raise_irq {
                    self.ioapic.lock().unwrap().assert_irq(COM1_IRQ);
                }
            }
            0x40..=0x43 | 0x61 => self.pit.lock().unwrap().write_port(port, value as u8),
            0x70..=0x71 => self.cmos.lock().unwrap().write_port(port, value as u8),
            p if p == PM1A_EVT_BLK || p == PM1A_EVT_BLK + 2 || p == PM1A_CNT_BLK => {
                let (sci_high, poweroff) = {
                    let mut pm = self.acpi_pm.lock().unwrap();
                    let sci = pm.write(p, value);
                    (sci, pm.poweroff_requested)
                };
                self.ioapic
                    .lock()
                    .unwrap()
                    .set_level(ACPI_SCI_IRQ as u8, sci_high);
                if poweroff {
                    self.set_action(GuestAction::PowerOff);
                }
            }
            RESET_REG_PORT if (value & 0x04) != 0 => {
                self.set_action(GuestAction::Reboot);
            }
            0x64 if (value as u8) == 0xFE => {
                self.set_action(GuestAction::Reboot);
            }
            _ => {}
        }
    }

    pub fn mmio_read(&self, gpa: u64, size: u8) -> u64 {
        if (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE).contains(&gpa) {
            return u64::from(self.ioapic.lock().unwrap().mmio_read(gpa - IOAPIC_BASE));
        }
        for slot in &self.virtio_slots {
            if (slot.layout.base_gpa..slot.layout.base_gpa + slot.layout.size).contains(&gpa) {
                return slot
                    .transport
                    .lock()
                    .unwrap()
                    .mmio_read(gpa - slot.layout.base_gpa, size);
            }
        }
        match size {
            1 => 0xFF,
            2 => 0xFFFF,
            4 => 0xFFFF_FFFF,
            _ => u64::MAX,
        }
    }

    pub fn mmio_write(&self, gpa: u64, size: u8, value: u64) {
        if (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE).contains(&gpa) {
            self.ioapic
                .lock()
                .unwrap()
                .mmio_write(gpa - IOAPIC_BASE, value as u32);
            return;
        }
        for slot in &self.virtio_slots {
            if (slot.layout.base_gpa..slot.layout.base_gpa + slot.layout.size).contains(&gpa) {
                slot.transport
                    .lock()
                    .unwrap()
                    .mmio_write(gpa - slot.layout.base_gpa, size, value);
                return;
            }
        }
    }
}
