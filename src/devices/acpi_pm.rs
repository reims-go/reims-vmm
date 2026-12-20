//! Minimal ACPI Power Management I/O block:
//! - PM1a_EVT (0x600..0x603): supports fixed-hardware Power Button SCI (bit 8)
//! - PM1a_CNT (0x604..0x605): detects SLP_EN (bit 13) for clean guest poweroff
//! - PM_TMR   (0x608..0x60B): 3,579,545 Hz 32-bit monotonic counter

use std::time::Instant;

use crate::acpi::{PM_TMR_BLK, PM1A_CNT_BLK, PM1A_EVT_BLK};

const PM_TMR_FREQ_HZ: u128 = 3_579_545;
const PM1_CNT_SLP_EN: u32 = 1 << 13;
const PM1_PWRBTN_BIT: u16 = 1 << 8;

pub struct AcpiPm {
    epoch: Instant,
    pm1_sts: u16,
    pm1_en: u16,
    pm1_cnt: u16,
    pub poweroff_requested: bool,
}

impl AcpiPm {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            pm1_sts: 0,
            pm1_en: 0,
            pm1_cnt: 0,
            poweroff_requested: false,
        }
    }

    /// Returns `true` if ACPI SCI (GSI 9, level-triggered) should currently be asserted.
    pub fn sci_asserted(&self) -> bool {
        (self.pm1_sts & self.pm1_en) != 0
    }

    /// Triggers the ACPI fixed-hardware Power Button event (`PM1_STS` bit 8).
    /// Returns the resulting SCI line state (`true` if guest enabled `PM1_EN` bit 8).
    #[allow(dead_code)]
    pub fn press_power_button(&mut self) -> bool {
        self.pm1_sts |= PM1_PWRBTN_BIT;
        self.sci_asserted()
    }

    pub fn read(&self, port: u16) -> u32 {
        if port == PM1A_EVT_BLK {
            u32::from(self.pm1_sts)
        } else if port == PM1A_EVT_BLK + 2 {
            u32::from(self.pm1_en)
        } else if port == PM1A_CNT_BLK {
            u32::from(self.pm1_cnt)
        } else if port == PM_TMR_BLK {
            let nanos = self.epoch.elapsed().as_nanos();
            ((nanos * PM_TMR_FREQ_HZ) / 1_000_000_000) as u32
        } else {
            0
        }
    }

    /// Writes an ACPI PM register and returns the updated SCI line state.
    pub fn write(&mut self, port: u16, value: u32) -> bool {
        if port == PM1A_EVT_BLK {
            // Write-1-to-clear status bits
            self.pm1_sts &= !(value as u16);
        } else if port == PM1A_EVT_BLK + 2 {
            self.pm1_en = value as u16;
        } else if port == PM1A_CNT_BLK {
            self.pm1_cnt = value as u16;
            if (value & PM1_CNT_SLP_EN) != 0 {
                self.poweroff_requested = true;
            }
        }
        self.sci_asserted()
    }
}

impl Default for AcpiPm {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_button_sets_status_and_drives_sci_level() {
        let mut pm = AcpiPm::new();
        assert!(!pm.sci_asserted());

        // Pressing power button before PM1_EN bit 8 is enabled latches status without SCI.
        assert!(!pm.press_power_button());
        assert_eq!(pm.read(PM1A_EVT_BLK), u32::from(PM1_PWRBTN_BIT));

        // Enabling PM1_EN bit 8 asserts SCI immediately.
        assert!(pm.write(PM1A_EVT_BLK + 2, u32::from(PM1_PWRBTN_BIT)));
        assert!(pm.sci_asserted());

        // W1C to PM1_STS clears status and de-asserts SCI.
        assert!(!pm.write(PM1A_EVT_BLK, u32::from(PM1_PWRBTN_BIT)));
        assert!(!pm.sci_asserted());
    }
}
