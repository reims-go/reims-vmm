//! Device bus dispatching x86 I/O ports and MMIO accesses.

pub mod acpi_pm;
pub mod cmos;
pub mod ioapic;
pub mod pit;
pub mod serial;

use std::sync::{Arc, Mutex};

use crate::acpi::{PM_TMR_BLK, PM1A_CNT_BLK, PM1A_EVT_BLK, RESET_REG_PORT};
use acpi_pm::AcpiPm;
use cmos::CmosRtc;
use ioapic::{IOAPIC_BASE, IOAPIC_SIZE, IoApic};
use pit::Pit8254;
use serial::{COM1_BASE, COM1_END, COM1_IRQ, Serial16550};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestAction {
    Continue,
    PowerOff,
    Reboot,
}

pub struct DeviceBus {
    pub serial: Arc<Mutex<Serial16550>>,
    pub ioapic: Arc<Mutex<IoApic>>,
    pit: Pit8254,
    acpi_pm: AcpiPm,
    cmos: CmosRtc,
    action: GuestAction,
}

impl DeviceBus {
    pub fn new(serial: Arc<Mutex<Serial16550>>, ioapic: Arc<Mutex<IoApic>>) -> Self {
        Self {
            serial,
            ioapic,
            pit: Pit8254::new(),
            acpi_pm: AcpiPm::new(),
            cmos: CmosRtc::new(),
            action: GuestAction::Continue,
        }
    }

    pub fn action(&self) -> GuestAction {
        if self.acpi_pm.poweroff_requested {
            GuestAction::PowerOff
        } else {
            self.action
        }
    }

    pub fn io_read(&mut self, port: u16, size: u16) -> u32 {
        match port {
            COM1_BASE..=COM1_END => {
                let mut serial = self.serial.lock().unwrap();
                u32::from(serial.read(port - COM1_BASE))
            }
            0x40..=0x43 | 0x61 => u32::from(self.pit.read_port(port)),
            0x70..=0x71 => u32::from(self.cmos.read_port(port)),
            p if p == PM1A_EVT_BLK
                || p == PM1A_EVT_BLK + 2
                || p == PM1A_CNT_BLK
                || p == PM_TMR_BLK =>
            {
                self.acpi_pm.read(p)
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

    pub fn io_write(&mut self, port: u16, _size: u16, value: u32) {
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
            0x40..=0x43 | 0x61 => self.pit.write_port(port, value as u8),
            0x70..=0x71 => self.cmos.write_port(port, value as u8),
            p if p == PM1A_EVT_BLK || p == PM1A_EVT_BLK + 2 || p == PM1A_CNT_BLK => {
                self.acpi_pm.write(p, value);
            }
            RESET_REG_PORT if (value & 0x04) != 0 => {
                self.action = GuestAction::Reboot;
            }
            0x64 if (value as u8) == 0xFE => {
                self.action = GuestAction::Reboot;
            }
            _ => {}
        }
    }

    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> u64 {
        if (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE).contains(&gpa) {
            return u64::from(self.ioapic.lock().unwrap().mmio_read(gpa - IOAPIC_BASE));
        }
        match size {
            1 => 0xFF,
            2 => 0xFFFF,
            4 => 0xFFFF_FFFF,
            _ => u64::MAX,
        }
    }

    pub fn mmio_write(&mut self, gpa: u64, _size: u8, value: u64) {
        if (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE).contains(&gpa) {
            self.ioapic
                .lock()
                .unwrap()
                .mmio_write(gpa - IOAPIC_BASE, value as u32);
        }
    }
}
