//! Minimal 8254 PIT (ports 0x40..0x43) + Port B speaker gate/OUT (0x61).
//! Supports Linux's early TSC and LAPIC timer calibration via PIT Channel 2.

use std::time::Instant;

pub const PIT_FREQ_HZ: u64 = 1_193_182;

#[derive(Default)]
struct PitChannel {
    reload: u16,
    mode: u8,
    access: u8,
    write_hi: bool,
    read_hi: bool,
    latched: Option<u16>,
    loaded_at: Option<Instant>,
    gate: bool,
}

impl PitChannel {
    fn effective_reload(&self) -> u64 {
        if self.reload == 0 {
            65536
        } else {
            u64::from(self.reload)
        }
    }

    fn elapsed_ticks(&self, now: Instant) -> u64 {
        let Some(start) = self.loaded_at else {
            return 0;
        };
        let nanos = now.saturating_duration_since(start).as_nanos();
        ((nanos * u128::from(PIT_FREQ_HZ)) / 1_000_000_000) as u64
    }

    fn current_count(&self, now: Instant) -> u16 {
        let reload = self.effective_reload();
        if !self.gate || self.loaded_at.is_none() {
            return self.reload;
        }
        let ticks = self.elapsed_ticks(now);
        match self.mode {
            0 | 1 => reload.saturating_sub(ticks) as u16,
            _ => (reload - (ticks % reload)) as u16,
        }
    }

    /// Returns the channel OUT pin state (used by Linux on Port 0x61 bit 5 for Ch 2).
    fn out_high(&self, now: Instant) -> bool {
        let Some(_) = self.loaded_at else {
            return false;
        };
        if !self.gate {
            return false;
        }
        let reload = self.effective_reload();
        let ticks = self.elapsed_ticks(now);
        match self.mode {
            0 | 1 => ticks >= reload,
            2 | 3 => (ticks % reload) < (reload / 2),
            _ => ticks >= reload,
        }
    }

    fn write_data(&mut self, value: u8, now: Instant) {
        match self.access {
            1 => {
                // LSB only
                self.reload = (self.reload & 0xFF00) | u16::from(value);
                self.loaded_at = Some(now);
            }
            2 => {
                // MSB only
                self.reload = (self.reload & 0x00FF) | (u16::from(value) << 8);
                self.loaded_at = Some(now);
            }
            3 => {
                // LSB then MSB
                if !self.write_hi {
                    self.reload = (self.reload & 0xFF00) | u16::from(value);
                    self.write_hi = true;
                } else {
                    self.reload = (self.reload & 0x00FF) | (u16::from(value) << 8);
                    self.write_hi = false;
                    self.loaded_at = Some(now);
                }
            }
            _ => {}
        }
    }

    fn read_data(&mut self, now: Instant) -> u8 {
        let val = self.latched.unwrap_or_else(|| self.current_count(now));
        match self.access {
            1 => {
                self.latched = None;
                val as u8
            }
            2 => {
                self.latched = None;
                (val >> 8) as u8
            }
            3 => {
                if !self.read_hi {
                    self.read_hi = true;
                    val as u8
                } else {
                    self.read_hi = false;
                    self.latched = None;
                    (val >> 8) as u8
                }
            }
            _ => 0,
        }
    }
}

pub struct Pit8254 {
    channels: [PitChannel; 3],
    port61: u8,
}

impl Pit8254 {
    pub fn new() -> Self {
        let mut pit = Self {
            channels: [
                PitChannel::default(),
                PitChannel::default(),
                PitChannel::default(),
            ],
            port61: 0,
        };
        pit.channels[0].gate = true;
        pit.channels[1].gate = true;
        pit
    }

    pub fn read_port(&mut self, port: u16) -> u8 {
        let now = Instant::now();
        match port {
            0x40..=0x42 => self.channels[(port - 0x40) as usize].read_data(now),
            0x61 => {
                let mut val = self.port61 & 0x0F;
                // Bit 4 toggles at ~15 us DRAM refresh rate; bit 5 is Channel 2 OUT.
                if self.channels[2].out_high(now) {
                    val |= 1 << 5;
                }
                val
            }
            _ => 0xFF,
        }
    }

    pub fn write_port(&mut self, port: u16, value: u8) {
        let now = Instant::now();
        match port {
            0x40..=0x42 => self.channels[(port - 0x40) as usize].write_data(value, now),
            0x43 => {
                let ch = ((value >> 6) & 0x03) as usize;
                if ch >= 3 {
                    return; // Read-back command ignored
                }
                let access = (value >> 4) & 0x03;
                if access == 0 {
                    // Latch count
                    let count = self.channels[ch].current_count(now);
                    self.channels[ch].latched = Some(count);
                    self.channels[ch].read_hi = false;
                } else {
                    let c = &mut self.channels[ch];
                    c.access = access;
                    c.mode = (value >> 1) & 0x07;
                    c.write_hi = false;
                    c.read_hi = false;
                    c.latched = None;
                    c.loaded_at = None;
                }
            }
            0x61 => {
                let prev_gate = (self.port61 & 0x01) != 0;
                let new_gate = (value & 0x01) != 0;
                self.port61 = value;
                self.channels[2].gate = new_gate;
                if !prev_gate && new_gate {
                    self.channels[2].loaded_at = Some(now);
                }
            }
            _ => {}
        }
    }
}

impl Default for Pit8254 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pit_channel2_reaches_out_high_after_short_count() {
        let mut pit = Pit8254::new();
        // Enable gate on channel 2, program mode 0 LSB+MSB with tiny count (10 ticks ~8 us)
        pit.write_port(0x61, 0x01);
        pit.write_port(0x43, 0xB0);
        pit.write_port(0x42, 10);
        pit.write_port(0x42, 0);
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_ne!(pit.read_port(0x61) & 0x20, 0);
    }
}
