//! Thread-safe device bus dispatching x86 I/O ports and MMIO accesses across vCPUs.

pub mod acpi_pm;
pub mod cmos;
pub mod fw_cfg;
pub mod ioapic;
pub mod pci;
pub mod pit;
pub mod serial;
pub mod virtio;

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::acpi::{ACPI_SCI_IRQ, PM_TMR_BLK, PM1A_CNT_BLK, PM1A_EVT_BLK, RESET_REG_PORT};
use crate::memory::GuestRam;
use acpi_pm::AcpiPm;
use cmos::CmosRtc;
use fw_cfg::{FW_CFG_PORT_DATA, FW_CFG_PORT_DMA_HI, FW_CFG_PORT_DMA_LO, FW_CFG_PORT_SEL, FwCfg};
use ioapic::{IOAPIC_BASE, IOAPIC_SIZE, IoApic};
use pci::{PCI_ECAM_BASE, PCI_ECAM_SIZE, PciBus, PciDevice};
use pit::Pit8254;
use serial::{COM1_BASE, COM1_END, COM1_IRQ, Serial16550};
use virtio::mmio::VirtioMmioTransport;
use virtio::pci::{VIRTIO_PCI_BAR0_SIZE, VirtioPciTransport};
use virtio::{VirtioDevice, VirtioRxSink, VirtioSlotLayout};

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
    pci_bus: Mutex<PciBus>,
    pci_enabled: bool,
    fw_cfg: Option<Mutex<FwCfg>>,
    debugcon_line: Mutex<Vec<u8>>,
    verbose: bool,
    virtio_slots: Vec<VirtioMmioSlot>,
    action: AtomicU8,
}

impl DeviceBus {
    pub fn new_with_options(
        serial: Arc<Mutex<Serial16550>>,
        ioapic: Arc<Mutex<IoApic>>,
        pci_enabled: bool,
        low_ram_bytes: u64,
        high_ram_bytes: u64,
        fw_cfg: Option<FwCfg>,
        verbose: bool,
    ) -> Self {
        Self {
            serial,
            ioapic,
            pit: Mutex::new(Pit8254::new()),
            acpi_pm: Mutex::new(AcpiPm::new()),
            cmos: Mutex::new(CmosRtc::new_with_memory(low_ram_bytes, high_ram_bytes)),
            pci_bus: Mutex::new(PciBus::new()),
            pci_enabled,
            fw_cfg: fw_cfg.map(Mutex::new),
            debugcon_line: Mutex::new(Vec::with_capacity(128)),
            verbose,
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
    ) -> Arc<dyn VirtioRxSink> {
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

    /// Attaches a VirtIO 1.0+ Modern PCI device onto Bus 0 and returns `(slot, gsi, bar0, rx_sink)`.
    pub fn add_virtio_pci_device(
        &mut self,
        device: Box<dyn VirtioDevice>,
        mem: Arc<GuestRam>,
    ) -> Result<(u8, u8, u64, Arc<dyn VirtioRxSink>), String> {
        let mut pci = self.pci_bus.lock().unwrap();
        let (slot, gsi, bar0) = pci.allocate_slot(VIRTIO_PCI_BAR0_SIZE)?;
        let transport = Arc::new(Mutex::new(VirtioPciTransport::new(
            device,
            mem,
            Arc::clone(&self.ioapic),
            gsi,
            bar0,
        )));
        let pci_dev: Arc<Mutex<dyn PciDevice>> = transport.clone();
        pci.attach_device(slot, pci_dev);
        let sink: Arc<dyn VirtioRxSink> = transport;
        Ok((slot, gsi, bar0, sink))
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
            0x80 => 0,                              // POST delay port
            0x402 if self.fw_cfg.is_some() => 0xE9, // OVMF QEMU debugcon presence byte
            FW_CFG_PORT_SEL | FW_CFG_PORT_DATA | FW_CFG_PORT_DMA_HI | FW_CFG_PORT_DMA_LO
                if self.fw_cfg.is_some() =>
            {
                self.fw_cfg
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .io_read(port, size)
            }
            0xCF8 if self.pci_enabled && size == 4 => self.pci_bus.lock().unwrap().io_read_cf8(),
            0xCFC..=0xCFF if self.pci_enabled => self
                .pci_bus
                .lock()
                .unwrap()
                .io_read_cfc(port - 0xCFC, size as u8),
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

    pub fn io_write(&self, port: u16, size: u16, value: u32) {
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
            0x402 if self.fw_cfg.is_some() => {
                if self.verbose {
                    let b = value as u8;
                    let mut line = self.debugcon_line.lock().unwrap();
                    if b == b'\n' {
                        let s = String::from_utf8_lossy(&line);
                        eprintln!("[ovmf] {}", s.trim_end_matches('\r'));
                        line.clear();
                    } else if line.len() < 512 {
                        line.push(b);
                    }
                }
            }
            FW_CFG_PORT_SEL | FW_CFG_PORT_DATA | FW_CFG_PORT_DMA_HI | FW_CFG_PORT_DMA_LO
                if self.fw_cfg.is_some() =>
            {
                self.fw_cfg
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .io_write(port, size, value);
            }
            0xCF8 if self.pci_enabled && size == 4 => {
                self.pci_bus.lock().unwrap().io_write_cf8(value);
            }
            0xCFC..=0xCFF if self.pci_enabled => {
                self.pci_bus
                    .lock()
                    .unwrap()
                    .io_write_cfc(port - 0xCFC, size as u8, value);
            }
            RESET_REG_PORT if size == 1 && (value & 0x04) != 0 => {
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
        if self.pci_enabled {
            if (PCI_ECAM_BASE..PCI_ECAM_BASE + PCI_ECAM_SIZE).contains(&gpa) {
                return self
                    .pci_bus
                    .lock()
                    .unwrap()
                    .ecam_read(gpa - PCI_ECAM_BASE, size);
            }
            if let Some(val) = self.pci_bus.lock().unwrap().mmio_read(gpa, size) {
                return val;
            }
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
        if self.pci_enabled {
            if (PCI_ECAM_BASE..PCI_ECAM_BASE + PCI_ECAM_SIZE).contains(&gpa) {
                self.pci_bus
                    .lock()
                    .unwrap()
                    .ecam_write(gpa - PCI_ECAM_BASE, size, value);
                return;
            }
            if self.pci_bus.lock().unwrap().mmio_write(gpa, size, value) {
                return;
            }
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
