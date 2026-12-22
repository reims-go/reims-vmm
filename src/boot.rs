//! x86_64 Linux bzImage direct-boot loader (Linux x86 Boot Protocol 2.06+ / 64-bit entry).

use crate::acpi::write_acpi_tables;
use crate::devices::pci::{PCI_ECAM_BASE, PCI_ECAM_SIZE};
use crate::devices::virtio::VirtioSlotLayout;
pub use crate::memory::{GuestMemory, HIGH_RAM_START, MMIO_HOLE_START};

/// Guest physical addresses for low-memory boot structures.
pub const GDT_GPA: u64 = 0x0000_0500;
pub const PML4_GPA: u64 = 0x0000_1000;
const PDPT_GPA: u64 = 0x0000_2000;
const PD0_GPA: u64 = 0x0000_3000; // 4 consecutive 4 KiB PDs (0x3000..0x7000) cover 4 GiB
pub const BOOT_PARAMS_GPA: u64 = 0x0000_7000;
pub const CMDLINE_GPA: u64 = 0x0002_0000;
pub const INITIAL_STACK_GPA: u64 = 0x0008_F000;

/// Protected-mode/64-bit kernel load base (16 MiB, aligned for relocatable kernels).
pub const KERNEL_LOAD_GPA: u64 = 0x0100_0000;

/// GDT selectors configured for 64-bit direct entry (`startup_64`).
pub const CODE64_SELECTOR: u16 = 0x08;
pub const DATA_SELECTOR: u16 = 0x10;

// Linux boot_params offsets (from Documentation/arch/x86/boot.rst & bootparam.h).
const OFF_ACPI_RSDP_ADDR: u64 = 0x070;
const OFF_EXT_RAMDISK_IMAGE: u64 = 0x0C0;
const OFF_EXT_CMD_LINE_PTR: u64 = 0x0C4;
const OFF_EXT_RAMDISK_SIZE: u64 = 0x0C8;
const OFF_E820_ENTRIES: u64 = 0x1E8;
const OFF_SETUP_HEADER: usize = 0x1F1;
const OFF_TYPE_OF_LOADER: u64 = 0x210;
const OFF_LOADFLAGS: u64 = 0x211;
const OFF_CODE32_START: u64 = 0x214;
const OFF_RAMDISK_IMAGE: u64 = 0x218;
const OFF_RAMDISK_SIZE: u64 = 0x21C;
const OFF_CMD_LINE_PTR: u64 = 0x228;
const OFF_INITRD_ADDR_MAX: usize = 0x22C;
const OFF_KERNEL_ALIGNMENT: usize = 0x230;
const OFF_RELOCATABLE_KERNEL: usize = 0x234;
const OFF_XLOADFLAGS: usize = 0x236;
const OFF_CMDLINE_SIZE: usize = 0x238;
const OFF_INIT_SIZE: usize = 0x260;
const OFF_E820_TABLE: u64 = 0x2D0;

const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

const XLF_KERNEL_64: u16 = 1 << 0;
const LOADED_HIGH: u8 = 1 << 0;

/// Parsed metadata from a bzImage setup header.
#[derive(Debug, Clone)]
pub struct BzImageInfo {
    pub protocol_version: u16,
    pub payload_offset: usize,
    pub header_end: usize,
    pub kernel_alignment: u32,
    pub relocatable: bool,
    pub xloadflags: u16,
    pub cmdline_size: u32,
    pub initrd_addr_max: u32,
    pub init_size: u32,
    pub code32_start: u32,
}

/// Summary of the loaded Linux guest layout needed to initialize vCPU 0.
#[derive(Debug, Clone)]
pub struct BootLayout {
    pub entry_rip: u64,
    pub boot_params_gpa: u64,
    pub pml4_gpa: u64,
    pub gdt_gpa: u64,
    pub gdt_limit: u16,
    pub stack_gpa: u64,
    pub kernel_gpa: u64,
    pub kernel_payload_len: usize,
    pub initrd_gpa: u64,
    pub initrd_len: usize,
    pub rsdp_gpa: u64,
    pub protocol_version: u16,
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let bytes: [u8; 2] = buf
        .get(off..off + 2)
        .ok_or_else(|| format!("bzImage truncated at offset {off:#x}"))?
        .try_into()
        .unwrap();
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or_else(|| format!("bzImage truncated at offset {off:#x}"))?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes))
}

pub fn parse_bzimage(bzimage: &[u8]) -> Result<BzImageInfo, String> {
    if bzimage.len() < 0x268 {
        return Err(format!(
            "bzImage too small ({} bytes, need at least 0x268)",
            bzimage.len()
        ));
    }
    if &bzimage[0x202..0x206] != b"HdrS" {
        return Err("invalid Linux bzImage: missing HdrS magic at 0x202".to_owned());
    }
    let protocol_version = read_u16_le(bzimage, 0x206)?;
    if protocol_version < 0x0206 {
        return Err(format!(
            "unsupported Linux boot protocol {protocol_version:#06x} (need >= 0x0206)"
        ));
    }

    let raw_sects = bzimage[OFF_SETUP_HEADER];
    let setup_sects = if raw_sects == 0 {
        4
    } else {
        usize::from(raw_sects)
    };
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= bzimage.len() {
        return Err(format!(
            "bzImage payload offset {payload_offset:#x} exceeds file size {:#x}",
            bzimage.len()
        ));
    }

    // Per boot.rst: header ends at 0x202 + byte at 0x201.
    let header_end = (0x202 + usize::from(bzimage[0x201])).min(payload_offset);
    if header_end <= OFF_SETUP_HEADER || header_end > 0x1000 {
        return Err(format!("invalid bzImage header end {header_end:#x}"));
    }

    let code32_start = read_u32_le(bzimage, 0x214)?;
    let initrd_addr_max = read_u32_le(bzimage, OFF_INITRD_ADDR_MAX)?;
    let kernel_alignment = read_u32_le(bzimage, OFF_KERNEL_ALIGNMENT)?;
    let relocatable = bzimage[OFF_RELOCATABLE_KERNEL] != 0;
    let xloadflags = if protocol_version >= 0x020C {
        read_u16_le(bzimage, OFF_XLOADFLAGS)?
    } else {
        0
    };
    let cmdline_size = read_u32_le(bzimage, OFF_CMDLINE_SIZE)?;
    let init_size = if protocol_version >= 0x020A {
        read_u32_le(bzimage, OFF_INIT_SIZE)?
    } else {
        (bzimage.len() - payload_offset) as u32
    };

    Ok(BzImageInfo {
        protocol_version,
        payload_offset,
        header_end,
        kernel_alignment,
        relocatable,
        xloadflags,
        cmdline_size,
        initrd_addr_max,
        init_size,
        code32_start,
    })
}

fn align_up_u64(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    (val + align - 1) & !(align - 1)
}

fn align_down_u64(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    val & !(align - 1)
}

fn write_gdt(mem: &mut GuestMemory) -> Result<u16, String> {
    // 0x00: null descriptor
    // 0x08: 64-bit kernel code (L=1, P=1, S=1, Type=0xA/0xB)
    // 0x10: 64-bit/flat data   (P=1, S=1, Type=0x2/0x3, D/B=1, G=1)
    let entries: [u64; 3] = [
        0x0000_0000_0000_0000,
        0x00AF_9A00_0000_FFFF,
        0x00CF_9200_0000_FFFF,
    ];
    for (idx, desc) in entries.iter().enumerate() {
        mem.write_u64(GDT_GPA + (idx as u64) * 8, *desc)?;
    }
    Ok((entries.len() * 8 - 1) as u16)
}

/// Builds 4-level identity page tables mapping GPA 0..4 GiB using 2 MiB pages.
fn write_identity_page_tables(mem: &mut GuestMemory) -> Result<(), String> {
    const PTE_PRESENT: u64 = 1 << 0;
    const PTE_WRITABLE: u64 = 1 << 1;
    const PTE_PS_2M: u64 = 1 << 7;

    // PML4[0] -> PDPT
    mem.write_u64(PML4_GPA, PDPT_GPA | PTE_PRESENT | PTE_WRITABLE)?;

    // PDPT[0..4] -> 4 Page Directories (1 GiB each = 4 GiB total)
    for gi in 0u64..4 {
        let pd_gpa = PD0_GPA + gi * 0x1000;
        mem.write_u64(PDPT_GPA + gi * 8, pd_gpa | PTE_PRESENT | PTE_WRITABLE)?;
        for entry in 0u64..512 {
            let phys = (gi << 30) | (entry << 21);
            mem.write_u64(
                pd_gpa + entry * 8,
                phys | PTE_PRESENT | PTE_WRITABLE | PTE_PS_2M,
            )?;
        }
    }
    Ok(())
}

fn write_e820_entry(
    mem: &mut GuestMemory,
    index: usize,
    addr: u64,
    size: u64,
    kind: u32,
) -> Result<(), String> {
    let base = BOOT_PARAMS_GPA + OFF_E820_TABLE + (index as u64) * 20;
    mem.write_u64(base, addr)?;
    mem.write_u64(base + 8, size)?;
    mem.write_u32(base + 16, kind)?;
    Ok(())
}

/// Loads a Linux bzImage, optional initrd, command line, identity page tables, GDT,
/// boot_params (zero page), and ACPI tables into `mem`.
pub fn load_linux(
    mem: &mut GuestMemory,
    bzimage: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    vcpu_count: u8,
    virtio_slots: &[VirtioSlotLayout],
    enable_pci: bool,
) -> Result<BootLayout, String> {
    let info = parse_bzimage(bzimage)?;
    if info.xloadflags & XLF_KERNEL_64 == 0 {
        return Err("bzImage does not advertise XLF_KERNEL_64 (64-bit entry)".to_owned());
    }

    let ram_size = mem.size() as u64;
    if ram_size < 64 * 1024 * 1024 {
        return Err("guest RAM must be at least 64 MiB for Linux".to_owned());
    }
    let low_ram_end = ram_size.min(MMIO_HOLE_START);

    // 1. GDT + 4-level identity page tables + ACPI tables
    let gdt_limit = write_gdt(mem)?;
    write_identity_page_tables(mem)?;
    let rsdp_gpa = write_acpi_tables(mem, vcpu_count, virtio_slots, enable_pci)?;

    // 2. Command line (null-terminated)
    let cmdline_bytes = cmdline.as_bytes();
    let max_cmdline = (info.cmdline_size as usize).min(4095);
    if cmdline_bytes.len() > max_cmdline {
        return Err(format!(
            "cmdline length {} exceeds limit {max_cmdline}",
            cmdline_bytes.len()
        ));
    }
    mem.write_bytes(CMDLINE_GPA, cmdline_bytes)?;
    mem.write_bytes(CMDLINE_GPA + cmdline_bytes.len() as u64, &[0])?;

    // 3. Load protected-mode / 64-bit kernel payload
    let payload = &bzimage[info.payload_offset..];
    let kernel_gpa = if info.relocatable {
        let align = u64::from(info.kernel_alignment.max(0x20_0000));
        align_up_u64(KERNEL_LOAD_GPA, align)
    } else {
        u64::from(info.code32_start)
    };
    let kernel_span = u64::from(info.init_size).max(payload.len() as u64);
    let kernel_end = kernel_gpa
        .checked_add(kernel_span)
        .ok_or_else(|| "kernel memory range overflow".to_owned())?;
    if kernel_end > low_ram_end {
        return Err(format!(
            "kernel footprint [{kernel_gpa:#x}..{kernel_end:#x}) exceeds low RAM {low_ram_end:#x}"
        ));
    }
    mem.write_bytes(kernel_gpa, payload)?;

    // 4. Load optional initrd near the top of low RAM (below initrd_addr_max & low_ram_end)
    let (initrd_gpa, initrd_len) = if let Some(initrd_bytes) = initrd {
        if initrd_bytes.is_empty() {
            (0u64, 0usize)
        } else {
            let max_top = low_ram_end.min(u64::from(info.initrd_addr_max) + 1);
            let len = initrd_bytes.len() as u64;
            if max_top <= len {
                return Err(format!(
                    "initrd ({len} bytes) does not fit below {max_top:#x}"
                ));
            }
            let gpa = align_down_u64(max_top - len, 4096);
            let min_gpa = align_up_u64(kernel_end, 0x20_0000);
            if gpa < min_gpa {
                return Err(format!(
                    "insufficient low RAM ({low_ram_end:#x}) for kernel end {min_gpa:#x} + initrd ({len} bytes)"
                ));
            }
            mem.write_bytes(gpa, initrd_bytes)?;
            (gpa, initrd_bytes.len())
        }
    } else {
        (0u64, 0usize)
    };

    // 5. Populate boot_params (zero page) at BOOT_PARAMS_GPA
    // Copy setup header bytes [0x1f1 .. header_end] verbatim first.
    mem.write_bytes(
        BOOT_PARAMS_GPA + OFF_SETUP_HEADER as u64,
        &bzimage[OFF_SETUP_HEADER..info.header_end],
    )?;
    // Bootloader metadata
    mem.write_bytes(BOOT_PARAMS_GPA + OFF_TYPE_OF_LOADER, &[0xFF])?;
    let mut loadflags = bzimage[OFF_LOADFLAGS as usize];
    loadflags |= LOADED_HIGH;
    mem.write_bytes(BOOT_PARAMS_GPA + OFF_LOADFLAGS, &[loadflags])?;
    mem.write_u32(BOOT_PARAMS_GPA + OFF_CODE32_START, kernel_gpa as u32)?;
    mem.write_u32(BOOT_PARAMS_GPA + OFF_CMD_LINE_PTR, CMDLINE_GPA as u32)?;
    mem.write_u32(
        BOOT_PARAMS_GPA + OFF_EXT_CMD_LINE_PTR,
        (CMDLINE_GPA >> 32) as u32,
    )?;
    mem.write_u32(BOOT_PARAMS_GPA + OFF_RAMDISK_IMAGE, initrd_gpa as u32)?;
    mem.write_u32(
        BOOT_PARAMS_GPA + OFF_EXT_RAMDISK_IMAGE,
        (initrd_gpa >> 32) as u32,
    )?;
    mem.write_u32(BOOT_PARAMS_GPA + OFF_RAMDISK_SIZE, initrd_len as u32)?;
    mem.write_u32(
        BOOT_PARAMS_GPA + OFF_EXT_RAMDISK_SIZE,
        (initrd_len as u64 >> 32) as u32,
    )?;
    mem.write_u64(BOOT_PARAMS_GPA + OFF_ACPI_RSDP_ADDR, rsdp_gpa)?;

    // 6. E820 memory map
    let mut e820_count = 0usize;
    // Conventional low RAM below EBDA
    write_e820_entry(mem, e820_count, 0x0000_0000, 0x0009_FC00, E820_RAM)?;
    e820_count += 1;
    // EBDA
    write_e820_entry(mem, e820_count, 0x0009_FC00, 0x0000_0400, E820_RESERVED)?;
    e820_count += 1;
    // BIOS / ACPI area (0xE0000..0x100000)
    write_e820_entry(mem, e820_count, 0x000E_0000, 0x0002_0000, E820_RESERVED)?;
    e820_count += 1;
    // Main low RAM (1 MiB .. low_ram_end)
    write_e820_entry(
        mem,
        e820_count,
        0x0010_0000,
        low_ram_end - 0x0010_0000,
        E820_RAM,
    )?;
    e820_count += 1;
    // PCIe ECAM window (required RESERVED in E820 so Linux accepts ACPI MCFG)
    if enable_pci {
        write_e820_entry(mem, e820_count, PCI_ECAM_BASE, PCI_ECAM_SIZE, E820_RESERVED)?;
        e820_count += 1;
    }
    // High RAM above 4 GiB if guest RAM > 3 GiB
    if ram_size > MMIO_HOLE_START {
        write_e820_entry(
            mem,
            e820_count,
            HIGH_RAM_START,
            ram_size - MMIO_HOLE_START,
            E820_RAM,
        )?;
        e820_count += 1;
    }
    mem.write_bytes(BOOT_PARAMS_GPA + OFF_E820_ENTRIES, &[e820_count as u8])?;

    Ok(BootLayout {
        entry_rip: kernel_gpa + 0x200,
        boot_params_gpa: BOOT_PARAMS_GPA,
        pml4_gpa: PML4_GPA,
        gdt_gpa: GDT_GPA,
        gdt_limit,
        stack_gpa: INITIAL_STACK_GPA,
        kernel_gpa,
        kernel_payload_len: payload.len(),
        initrd_gpa,
        initrd_len,
        rsdp_gpa,
        protocol_version: info.protocol_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_bzimage() -> Vec<u8> {
        let setup_sects: usize = 4;
        let payload_off = (setup_sects + 1) * 512;
        let mut img = vec![0u8; payload_off + 4096];
        img[OFF_SETUP_HEADER] = setup_sects as u8;
        img[0x201] = 0x70; // header_end = 0x272
        img[0x202..0x206].copy_from_slice(b"HdrS");
        img[0x206..0x208].copy_from_slice(&0x020Fu16.to_le_bytes());
        img[0x211] = LOADED_HIGH;
        img[0x214..0x218].copy_from_slice(&0x10_0000u32.to_le_bytes());
        img[OFF_INITRD_ADDR_MAX..OFF_INITRD_ADDR_MAX + 4]
            .copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        img[OFF_KERNEL_ALIGNMENT..OFF_KERNEL_ALIGNMENT + 4]
            .copy_from_slice(&0x20_0000u32.to_le_bytes());
        img[OFF_RELOCATABLE_KERNEL] = 1;
        img[OFF_XLOADFLAGS..OFF_XLOADFLAGS + 2].copy_from_slice(&XLF_KERNEL_64.to_le_bytes());
        img[OFF_CMDLINE_SIZE..OFF_CMDLINE_SIZE + 4].copy_from_slice(&2048u32.to_le_bytes());
        img[OFF_INIT_SIZE..OFF_INIT_SIZE + 4].copy_from_slice(&0x10_0000u32.to_le_bytes());
        img[payload_off + 0x200] = 0x90; // NOP at startup_64
        img
    }

    #[test]
    fn loads_synthetic_bzimage_and_initrd() {
        let mut mem = GuestMemory::new(128 * 1024 * 1024).unwrap();
        let img = synthetic_bzimage();
        let initrd = vec![0xABu8; 8192];
        let layout = load_linux(
            &mut mem,
            &img,
            Some(&initrd),
            "console=ttyS0",
            1,
            &[],
            false,
        )
        .unwrap();

        assert_eq!(layout.entry_rip, KERNEL_LOAD_GPA + 0x200);
        assert_eq!(layout.boot_params_gpa, BOOT_PARAMS_GPA);
        assert_eq!(layout.initrd_len, 8192);
        assert_eq!(mem.read_bytes(layout.entry_rip, 1).unwrap(), &[0x90]);
        assert_eq!(
            mem.read_bytes(CMDLINE_GPA, b"console=ttyS0\0".len())
                .unwrap(),
            b"console=ttyS0\0"
        );
        assert_eq!(mem.read_bytes(layout.initrd_gpa, 4).unwrap(), &[0xAB; 4]);
    }

    #[test]
    fn rejects_invalid_magic() {
        let bad = vec![0u8; 4096];
        assert!(parse_bzimage(&bad).is_err());
    }
}
