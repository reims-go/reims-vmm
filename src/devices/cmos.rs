//! Minimal CMOS/RTC (ports 0x70..0x71) returning sane BCD calendar values so
//! Linux `rtc_cmos` probes quickly without errors.

use std::time::{SystemTime, UNIX_EPOCH};

pub struct CmosRtc {
    index: u8,
    reg_a: u8,
    reg_b: u8,
    low_ram_bytes: u64,
    high_ram_bytes: u64,
}

impl CmosRtc {
    pub fn new_with_memory(low_ram_bytes: u64, high_ram_bytes: u64) -> Self {
        Self {
            index: 0,
            reg_a: 0x26, // 32.768 kHz time base, 1024 Hz rate
            reg_b: 0x02, // 24-hour mode, BCD format
            low_ram_bytes,
            high_ram_bytes,
        }
    }

    pub fn write_port(&mut self, port: u16, value: u8) {
        match port {
            0x70 => self.index = value & 0x7F,
            0x71 => match self.index {
                0x0A => self.reg_a = value & 0x7F,
                0x0B => self.reg_b = value,
                _ => {}
            },
            _ => {}
        }
    }

    pub fn read_port(&self, port: u16) -> u8 {
        if port != 0x71 {
            return 0xFF;
        }
        let (year, month, day, dow, hour, min, sec) = utc_now_ymd_hms();
        let encode = |v: u8| -> u8 {
            if (self.reg_b & 0x04) != 0 {
                v
            } else {
                ((v / 10) << 4) | (v % 10)
            }
        };
        match self.index {
            0x00 => encode(sec),
            0x02 => encode(min),
            0x04 => encode(hour),
            0x06 => encode(dow),
            0x07 => encode(day),
            0x08 => encode(month),
            0x09 => encode((year % 100) as u8),
            0x32 => encode((year / 100) as u8), // Century (matches FADT CENTURY=0x32)
            0x0A => self.reg_a & 0x7F,          // UIP=0 (never mid-update)
            0x0B => self.reg_b,
            0x0C => 0x00,
            0x0D => 0x80, // Valid RAM & time
            // Base memory (640 KiB = 0x0280)
            0x15 => 0x80,
            0x16 => 0x02,
            // Extended memory up to 64 MiB in KiB (1 MiB .. min(low_ram, 64 MiB))
            0x17 | 0x30 => {
                let ext_kib = (self.low_ram_bytes.min(64 << 20).saturating_sub(1 << 20) >> 10)
                    .min(0xFFFF) as u16;
                (ext_kib & 0xFF) as u8
            }
            0x18 | 0x31 => {
                let ext_kib = (self.low_ram_bytes.min(64 << 20).saturating_sub(1 << 20) >> 10)
                    .min(0xFFFF) as u16;
                (ext_kib >> 8) as u8
            }
            // Extended memory above 16 MiB below 4 GiB in 64 KiB blocks (used by OVMF)
            0x34 => {
                let blocks = (self.low_ram_bytes.saturating_sub(16 << 20) >> 16).min(0xFFFF) as u16;
                (blocks & 0xFF) as u8
            }
            0x35 => {
                let blocks = (self.low_ram_bytes.saturating_sub(16 << 20) >> 16).min(0xFFFF) as u16;
                (blocks >> 8) as u8
            }
            // Memory above 4 GiB in 64 KiB blocks (24-bit, used by OVMF)
            0x5B => ((self.high_ram_bytes >> 16) & 0xFF) as u8,
            0x5C => ((self.high_ram_bytes >> 24) & 0xFF) as u8,
            0x5D => ((self.high_ram_bytes >> 32) & 0xFF) as u8,
            _ => 0x00,
        }
    }
}

impl Default for CmosRtc {
    fn default() -> Self {
        Self::new_with_memory(0, 0)
    }
}

/// Converts current `SystemTime` to `(year, month 1..12, day 1..31, dow 1..7, hour, min, sec)` UTC.
fn utc_now_ymd_hms() -> (u32, u8, u8, u8, u8, u8, u8) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hour = (rem / 3600) as u8;
    let min = ((rem % 3600) / 60) as u8;
    let sec = (rem % 60) as u8;
    // 1970-01-01 was Thursday (dow=5 in 1=Sun..7=Sat).
    let dow = (((days + 4).rem_euclid(7)) + 1) as u8;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = (y + i64::from(m <= 2)) as u32;
    (year, m, d, dow, hour, min, sec)
}
