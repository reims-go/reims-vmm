//! Minimal x86 I/O APIC (MMIO at 0xFEC0_0000, 24 redirection entries) with
//! edge-triggered and level-triggered (Remote IRR + EOI re-delivery) support.

use std::sync::Arc;

use crate::acpi::IOAPIC_ID;

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
pub const NUM_IOAPIC_PINS: usize = 24;

const REG_ID: u32 = 0x00;
const REG_VER: u32 = 0x01;
const REG_ARB: u32 = 0x02;
const REG_REDTBL_BASE: u32 = 0x10;

const REDIR_MASKED: u64 = 1 << 16;
const REDIR_TRIGGER_LEVEL: u64 = 1 << 15;
const REDIR_REMOTE_IRR: u64 = 1 << 14;
const REDIR_DEST_LOGICAL: u64 = 1 << 11;

/// Callback injecting an interrupt into the hypervisor's Local APIC.
/// Arguments: `(dest_apic_id, vector, is_logical, is_level)`.
pub type IrqInjector = Arc<dyn Fn(u32, u8, bool, bool) + Send + Sync>;

pub struct IoApic {
    id: u32,
    ioregsel: u32,
    redtbl: [u64; NUM_IOAPIC_PINS],
    line: [bool; NUM_IOAPIC_PINS],
    injector: IrqInjector,
}

impl IoApic {
    pub fn new(injector: IrqInjector) -> Self {
        Self {
            id: u32::from(IOAPIC_ID),
            ioregsel: 0,
            redtbl: [REDIR_MASKED; NUM_IOAPIC_PINS],
            line: [false; NUM_IOAPIC_PINS],
            injector,
        }
    }

    pub fn mmio_read(&self, offset: u64) -> u32 {
        match offset {
            0x00 => self.ioregsel,
            0x10 => self.read_reg(self.ioregsel),
            _ => 0,
        }
    }

    pub fn mmio_write(&mut self, offset: u64, value: u32) {
        match offset {
            0x00 => self.ioregsel = value & 0xFF,
            0x10 => self.write_reg(self.ioregsel, value),
            0x40 => self.eoi((value & 0xFF) as u8),
            _ => {}
        }
    }

    fn read_reg(&self, reg: u32) -> u32 {
        match reg {
            REG_ID => self.id << 24,
            REG_VER => (((NUM_IOAPIC_PINS - 1) as u32) << 16) | 0x20,
            REG_ARB => 0,
            r if (REG_REDTBL_BASE..REG_REDTBL_BASE + (NUM_IOAPIC_PINS as u32) * 2).contains(&r) => {
                let idx = ((r - REG_REDTBL_BASE) / 2) as usize;
                if (r & 1) == 0 {
                    self.redtbl[idx] as u32
                } else {
                    (self.redtbl[idx] >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, reg: u32, value: u32) {
        match reg {
            REG_ID => self.id = (value >> 24) & 0x0F,
            r if (REG_REDTBL_BASE..REG_REDTBL_BASE + (NUM_IOAPIC_PINS as u32) * 2).contains(&r) => {
                let idx = ((r - REG_REDTBL_BASE) / 2) as usize;
                if (r & 1) == 0 {
                    let was_masked = (self.redtbl[idx] & REDIR_MASKED) != 0;
                    // Preserve read-only delivery status (bit 12) and remote IRR (bit 14).
                    let ro_mask = (1u64 << 12) | REDIR_REMOTE_IRR;
                    let old_ro = self.redtbl[idx] & ro_mask;
                    let new_lo = (u64::from(value) & !ro_mask) | old_ro;
                    self.redtbl[idx] = (self.redtbl[idx] & 0xFFFF_FFFF_0000_0000) | new_lo;
                    // If pin was just unmasked while a level line is asserted, deliver now.
                    let now_masked = (self.redtbl[idx] & REDIR_MASKED) != 0;
                    let is_level = (self.redtbl[idx] & REDIR_TRIGGER_LEVEL) != 0;
                    if was_masked && !now_masked && is_level && self.line[idx] {
                        self.deliver_pin(idx);
                    }
                } else {
                    self.redtbl[idx] =
                        (self.redtbl[idx] & 0x0000_0000_FFFF_FFFF) | (u64::from(value) << 32);
                }
            }
            _ => {}
        }
    }

    fn deliver_pin(&mut self, idx: usize) {
        let entry = self.redtbl[idx];
        if (entry & REDIR_MASKED) != 0 {
            return;
        }
        let vector = (entry & 0xFF) as u8;
        if vector < 0x10 {
            return;
        }
        let is_logical = (entry & REDIR_DEST_LOGICAL) != 0;
        let is_level = (entry & REDIR_TRIGGER_LEVEL) != 0;
        if is_level && (entry & REDIR_REMOTE_IRR) != 0 {
            return;
        }
        let dest = ((entry >> 56) & 0xFF) as u32;
        if is_level {
            self.redtbl[idx] |= REDIR_REMOTE_IRR;
        }
        (self.injector)(dest, vector, is_logical, is_level);
    }

    /// Updates a pin's input line state (`high == true` asserts level or rising edge).
    pub fn set_level(&mut self, pin: u8, high: bool) {
        let idx = usize::from(pin);
        if idx >= NUM_IOAPIC_PINS {
            return;
        }
        let prev = self.line[idx];
        self.line[idx] = high;
        if !high {
            return;
        }
        let is_level = (self.redtbl[idx] & REDIR_TRIGGER_LEVEL) != 0;
        if is_level || !prev {
            self.deliver_pin(idx);
        }
    }

    /// Clears Remote IRR on any level-triggered entry matching `vector` and re-delivers
    /// if the input line is still asserted.
    pub fn eoi(&mut self, vector: u8) {
        for idx in 0..NUM_IOAPIC_PINS {
            let entry = self.redtbl[idx];
            if ((entry & 0xFF) as u8) == vector && (entry & REDIR_TRIGGER_LEVEL) != 0 {
                self.redtbl[idx] &= !REDIR_REMOTE_IRR;
                if self.line[idx] {
                    self.deliver_pin(idx);
                }
            }
        }
    }

    /// Pulses a GSI pin (edge-triggered or one-shot assertion), delivering an interrupt
    /// to the Local APIC if unmasked.
    pub fn assert_irq(&mut self, pin: u8) {
        let idx = usize::from(pin);
        if idx >= NUM_IOAPIC_PINS {
            return;
        }
        self.deliver_pin(idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn routes_unmasked_pin_and_suppresses_masked() {
        let fired = Arc::new(Mutex::new(Vec::<(u32, u8, bool, bool)>::new()));
        let fired_clone = Arc::clone(&fired);
        let mut ioapic = IoApic::new(Arc::new(move |d, v, l, lvl| {
            fired_clone.lock().unwrap().push((d, v, l, lvl));
        }));

        // Version register reports 24 pins (max redir = 23)
        ioapic.mmio_write(0x00, REG_VER);
        assert_eq!(ioapic.mmio_read(0x10), (23 << 16) | 0x20);

        // Pin 4 starts masked
        ioapic.assert_irq(4);
        assert!(fired.lock().unwrap().is_empty());

        // Program pin 4 -> vector 0x34, dest APIC 0, edge, unmasked
        ioapic.mmio_write(0x00, REG_REDTBL_BASE + 8);
        ioapic.mmio_write(0x10, 0x34);
        ioapic.mmio_write(0x00, REG_REDTBL_BASE + 9);
        ioapic.mmio_write(0x10, 0);

        ioapic.assert_irq(4);
        assert_eq!(*fired.lock().unwrap(), vec![(0, 0x34, false, false)]);
    }

    #[test]
    fn level_irq_tracks_remote_irr_and_redelivers_on_eoi_if_still_high() {
        let fired = Arc::new(Mutex::new(Vec::<(u32, u8, bool, bool)>::new()));
        let fired_clone = Arc::clone(&fired);
        let mut ioapic = IoApic::new(Arc::new(move |d, v, l, lvl| {
            fired_clone.lock().unwrap().push((d, v, l, lvl));
        }));

        // Program pin 9 (ACPI SCI) -> vector 0x49, level-triggered, unmasked, dest APIC 0
        ioapic.mmio_write(0x00, REG_REDTBL_BASE + 9 * 2);
        ioapic.mmio_write(0x10, 0x49 | (REDIR_TRIGGER_LEVEL as u32));
        ioapic.mmio_write(0x00, REG_REDTBL_BASE + 9 * 2 + 1);
        ioapic.mmio_write(0x10, 0);

        // First assertion delivers once; duplicate while Remote IRR is set is suppressed.
        ioapic.set_level(9, true);
        ioapic.set_level(9, true);
        assert_eq!(fired.lock().unwrap().len(), 1);
        assert_eq!(fired.lock().unwrap()[0], (0, 0x49, false, true));

        // EOI while line is still high re-delivers immediately.
        ioapic.eoi(0x49);
        assert_eq!(fired.lock().unwrap().len(), 2);

        // Lower line then EOI -> no further delivery.
        ioapic.set_level(9, false);
        ioapic.eoi(0x49);
        assert_eq!(fired.lock().unwrap().len(), 2);
    }
}
