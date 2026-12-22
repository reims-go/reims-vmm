//! Minimal QEMU `fw_cfg` device (I/O ports `0x510`, `0x511`, `0x514..=0x51B`) with DMA support
//! so stock Debian TianoCore EDK II OVMF (`OVMF_CODE_4M.fd`) boots unmodified on `reims-vmm`.

use std::sync::Arc;

use crate::memory::GuestRam;

pub const FW_CFG_PORT_SEL: u16 = 0x510;
pub const FW_CFG_PORT_DATA: u16 = 0x511;
pub const FW_CFG_PORT_DMA_HI: u16 = 0x514;
pub const FW_CFG_PORT_DMA_LO: u16 = 0x518;

// Standard fw_cfg selector IDs (QEMU docs/specs/fw_cfg.txt)
const FW_CFG_SIGNATURE: u16 = 0x0000;
const FW_CFG_ID: u16 = 0x0001;
const FW_CFG_NOGRAPHIC: u16 = 0x0004;
const FW_CFG_NB_CPUS: u16 = 0x0005;
const FW_CFG_MAX_CPUS: u16 = 0x000F;
const FW_CFG_FILE_DIR: u16 = 0x0019;
const FW_CFG_FILE_FIRST: u16 = 0x0020;

const FW_CFG_VERSION_DMA: u32 = 0x03;

// DMA control bitmask (big-endian in guest memory)
const FW_CFG_DMA_CTL_ERROR: u32 = 0x01;
const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SKIP: u32 = 0x04;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;

/// One named file entry exposed through `FW_CFG_FILE_DIR` (`0x0019`).
struct FwCfgFile {
    selector: u16,
    name: String,
    data: Vec<u8>,
}

/// QEMU `fw_cfg` I/O + DMA device state.
pub struct FwCfg {
    mem: Arc<GuestRam>,
    selector: u16,
    offset: usize,
    dma_addr_hi: u32,
    nographic: bool,
    vcpu_count: u16,
    files: Vec<FwCfgFile>,
}

impl FwCfg {
    pub fn new(mem: Arc<GuestRam>, vcpu_count: u8, nographic: bool) -> Self {
        Self {
            mem,
            selector: 0,
            offset: 0,
            dma_addr_hi: 0,
            nographic,
            vcpu_count: u16::from(vcpu_count),
            files: Vec::new(),
        }
    }

    /// Registers a named `fw_cfg` file (e.g. `etc/e820`, `etc/acpi/tables`, `etc/table-loader`).
    pub fn add_file(&mut self, name: impl Into<String>, data: Vec<u8>) {
        let selector = FW_CFG_FILE_FIRST + (self.files.len() as u16);
        self.files.push(FwCfgFile {
            selector,
            name: name.into(),
            data,
        });
    }

    /// Encodes `etc/e820` entries (`(addr, size, kind)` -> 20-byte LE structs).
    pub fn add_e820(&mut self, entries: &[(u64, u64, u32)]) {
        let mut buf = Vec::with_capacity(entries.len() * 20);
        for &(addr, size, kind) in entries {
            buf.extend_from_slice(&addr.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&kind.to_le_bytes());
        }
        self.add_file("etc/e820", buf);
    }

    fn build_file_dir(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.files.len() * 64);
        out.extend_from_slice(&(self.files.len() as u32).to_be_bytes());
        for f in &self.files {
            out.extend_from_slice(&(f.data.len() as u32).to_be_bytes());
            out.extend_from_slice(&f.selector.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // reserved
            let mut name_buf = [0u8; 56];
            let raw = f.name.as_bytes();
            let copy_len = raw.len().min(55);
            name_buf[..copy_len].copy_from_slice(&raw[..copy_len]);
            out.extend_from_slice(&name_buf);
        }
        out
    }

    fn current_bytes(&self) -> Vec<u8> {
        let sel = self.selector & 0x3FFF;
        match sel {
            FW_CFG_SIGNATURE => b"QEMU".to_vec(),
            FW_CFG_ID => FW_CFG_VERSION_DMA.to_le_bytes().to_vec(),
            FW_CFG_NOGRAPHIC => u16::from(self.nographic).to_le_bytes().to_vec(),
            FW_CFG_NB_CPUS | FW_CFG_MAX_CPUS => self.vcpu_count.to_le_bytes().to_vec(),
            FW_CFG_FILE_DIR => self.build_file_dir(),
            other => self
                .files
                .iter()
                .find(|f| f.selector == other)
                .map_or_else(Vec::new, |f| f.data.clone()),
        }
    }

    pub fn io_read(&mut self, port: u16, size: u16) -> u32 {
        match port {
            FW_CFG_PORT_DATA => {
                let data = self.current_bytes();
                let mut val = 0u32;
                let n = usize::from(size).min(4);
                for i in 0..n {
                    let b = data.get(self.offset).copied().unwrap_or(0);
                    self.offset = self.offset.saturating_add(1);
                    val |= u32::from(b) << (i * 8);
                }
                val
            }
            // Reading DMA ports returns big-endian "QEMU CFG" signature (0x51454d55 / 0x20434647)
            FW_CFG_PORT_DMA_HI => 0x5145_4D55u32.swap_bytes(),
            FW_CFG_PORT_DMA_LO => 0x2043_4647u32.swap_bytes(),
            _ => 0,
        }
    }

    pub fn io_write(&mut self, port: u16, size: u16, value: u32) {
        match port {
            FW_CFG_PORT_SEL => {
                self.selector = value as u16;
                self.offset = 0;
            }
            FW_CFG_PORT_DMA_HI if size == 4 => {
                // Guest writes big-endian upper 32 bits of FWCfgDmaAccess GPA.
                self.dma_addr_hi = value.swap_bytes();
            }
            FW_CFG_PORT_DMA_LO if size == 4 => {
                let lo = value.swap_bytes();
                let dma_gpa = (u64::from(self.dma_addr_hi) << 32) | u64::from(lo);
                self.dma_addr_hi = 0;
                self.execute_dma(dma_gpa);
            }
            _ => {}
        }
    }

    fn execute_dma(&mut self, dma_gpa: u64) {
        let mut req = [0u8; 16];
        if self.mem.read_gpa(dma_gpa, &mut req).is_err() {
            return;
        }
        let control = u32::from_be_bytes(req[0..4].try_into().unwrap());
        let length = u32::from_be_bytes(req[4..8].try_into().unwrap()) as usize;
        let address = u64::from_be_bytes(req[8..16].try_into().unwrap());

        if (control & FW_CFG_DMA_CTL_SELECT) != 0 {
            self.selector = ((control >> 16) & 0xFFFF) as u16;
            self.offset = 0;
        }

        let mut status = 0u32;
        if (control & FW_CFG_DMA_CTL_READ) != 0 {
            let data = self.current_bytes();
            let mut buf = vec![0u8; length];
            if self.offset < data.len() {
                let avail = (data.len() - self.offset).min(length);
                buf[..avail].copy_from_slice(&data[self.offset..self.offset + avail]);
            }
            self.offset = self.offset.saturating_add(length);
            if self.mem.write_gpa(address, &buf).is_err() {
                status = FW_CFG_DMA_CTL_ERROR;
            }
        } else if (control & FW_CFG_DMA_CTL_SKIP) != 0 {
            self.offset = self.offset.saturating_add(length);
        } else if (control & FW_CFG_DMA_CTL_WRITE) != 0 {
            // Accept firmware writebacks (e.g. etc/boot-fail-wait) cleanly.
            self.offset = self.offset.saturating_add(length);
        }

        let _ = self.mem.write_gpa(dma_gpa, &status.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn fw_cfg_signature_dir_and_dma_read_work() {
        let mem = GuestMemory::new(0x10_0000).unwrap().into_ram();
        let mut cfg = FwCfg::new(Arc::clone(&mem), 2, true);
        cfg.add_file("opt/test", b"hello-ovmf".to_vec());

        // PIO read of FW_CFG_SIGNATURE ("QEMU")
        cfg.io_write(FW_CFG_PORT_SEL, 2, u32::from(FW_CFG_SIGNATURE));
        let sig: Vec<u8> = (0..4)
            .map(|_| cfg.io_read(FW_CFG_PORT_DATA, 1) as u8)
            .collect();
        assert_eq!(&sig, b"QEMU");

        // PIO read of FW_CFG_ID (DMA supported = 3)
        cfg.io_write(FW_CFG_PORT_SEL, 2, u32::from(FW_CFG_ID));
        let id = cfg.io_read(FW_CFG_PORT_DATA, 4);
        assert_eq!(id, 3);

        // DMA SELECT+READ of file selector 0x0020 ("opt/test")
        let req_gpa = 0x1_0000u64;
        let dst_gpa = 0x1_1000u64;
        let ctl =
            (u32::from(FW_CFG_FILE_FIRST) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&ctl.to_be_bytes());
        req[4..8].copy_from_slice(&10u32.to_be_bytes());
        req[8..16].copy_from_slice(&dst_gpa.to_be_bytes());
        mem.write_gpa(req_gpa, &req).unwrap();

        cfg.io_write(FW_CFG_PORT_DMA_HI, 4, 0);
        cfg.io_write(FW_CFG_PORT_DMA_LO, 4, (req_gpa as u32).swap_bytes());

        let mut status = [0u8; 4];
        mem.read_gpa(req_gpa, &mut status).unwrap();
        assert_eq!(u32::from_be_bytes(status), 0);

        let mut out = [0u8; 10];
        mem.read_gpa(dst_gpa, &mut out).unwrap();
        assert_eq!(&out, b"hello-ovmf");
    }
}
