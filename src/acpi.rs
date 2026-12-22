//! Minimal ACPI 2.0/3.0 tables for direct-boot x86_64 Linux guests:
//! RSDP -> XSDT -> { FADT (+ minimal DSDT with \_S5_), MADT }.

use crate::devices::pci::{
    PCI_ECAM_BASE, PCI_ECAM_SIZE, PCI_MMIO_BASE, PCI_MMIO_SIZE, PCI_SLOT_GSIS,
};
use crate::devices::virtio::VirtioSlotLayout;
use crate::memory::GuestMemory;

/// Standard BIOS ROM area where Linux also scans for RSDP (and passed via boot_params).
pub const RSDP_GPA: u64 = 0x000E_0000;
pub const LAPIC_GPA: u64 = 0xFEE0_0000;
pub const IOAPIC_GPA: u64 = 0xFEC0_0000;
/// IOAPIC APIC ID (distinct from CPU Local APIC IDs 0..=7).
pub const IOAPIC_ID: u8 = 8;

/// ACPI PM I/O block addresses exposed to the guest via FADT.
pub const PM1A_EVT_BLK: u16 = 0x0600;
pub const PM1A_CNT_BLK: u16 = 0x0604;
pub const PM_TMR_BLK: u16 = 0x0608;
pub const RESET_REG_PORT: u16 = 0x0CF9;
pub const RESET_VALUE: u8 = 0x06;
pub const ACPI_SCI_IRQ: u16 = 9;

const OEM_ID: &[u8; 6] = b"REIMS ";
const OEM_TABLE_ID: &[u8; 8] = b"REIMSVMM";
const CREATOR_ID: &[u8; 4] = b"RMSV";

fn acpi_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn fill_sdt_header(buf: &mut [u8], signature: &[u8; 4], revision: u8) {
    let len = buf.len() as u32;
    buf[0..4].copy_from_slice(signature);
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[8] = revision;
    buf[9] = 0; // Checksum filled at the end.
    buf[10..16].copy_from_slice(OEM_ID);
    buf[16..24].copy_from_slice(OEM_TABLE_ID);
    buf[24..28].copy_from_slice(&1u32.to_le_bytes()); // OEM revision
    buf[28..32].copy_from_slice(CREATOR_ID);
    buf[32..36].copy_from_slice(&1u32.to_le_bytes()); // Creator revision
}

fn finalize_sdt(buf: &mut [u8]) {
    buf[9] = 0;
    buf[9] = acpi_checksum(buf);
}

fn write_gas_io(dst: &mut [u8], bit_width: u8, access_size: u8, addr: u64) {
    dst[0] = 1; // AddressSpaceId = System I/O
    dst[1] = bit_width;
    dst[2] = 0; // RegisterBitOffset
    dst[3] = access_size;
    dst[4..12].copy_from_slice(&addr.to_le_bytes());
}

fn encode_pkg_length(body_len: usize) -> Vec<u8> {
    if body_len + 1 < 0x40 {
        vec![(body_len + 1) as u8]
    } else if body_len + 2 < 0x1000 {
        let len = body_len + 2;
        vec![0x40 | ((len & 0x0F) as u8), ((len >> 4) & 0xFF) as u8]
    } else if body_len + 3 < 0x10_0000 {
        let len = body_len + 3;
        vec![
            0x80 | ((len & 0x0F) as u8),
            ((len >> 4) & 0xFF) as u8,
            ((len >> 12) & 0xFF) as u8,
        ]
    } else {
        let len = body_len + 4;
        vec![
            0xC0 | ((len & 0x0F) as u8),
            ((len >> 4) & 0xFF) as u8,
            ((len >> 12) & 0xFF) as u8,
            ((len >> 20) & 0xFF) as u8,
        ]
    }
}

fn push_aml_int(out: &mut Vec<u8>, val: u32) {
    match val {
        0 => out.push(0x00), // ZeroOp
        1 => out.push(0x01), // OneOp
        2..=0xFF => {
            out.push(0x0A); // BytePrefix
            out.push(val as u8);
        }
        0x100..=0xFFFF => {
            out.push(0x0B); // WordPrefix
            out.extend_from_slice(&(val as u16).to_le_bytes());
        }
        _ => {
            out.push(0x0C); // DWordPrefix
            out.extend_from_slice(&val.to_le_bytes());
        }
    }
}

/// Builds an ACPI DSDT `Device (VRTn)` node with `_HID = "LNRO0005"` and `_CRS`
/// so stock Linux kernels (including Debian with `CONFIG_VIRTIO_MMIO_CMDLINE_DEVICES=n`)
/// automatically probe VirtIO-MMIO devices via ACPI.
fn build_virtio_mmio_aml_device(index: usize, slot: &VirtioSlotLayout) -> Vec<u8> {
    let tag_char = if index < 10 {
        b'0' + (index as u8)
    } else {
        b'A' + ((index - 10) as u8).min(25)
    };
    let mut body = Vec::with_capacity(64);
    // NameSeg: VRT0, VRT1, ...
    body.extend_from_slice(&[b'V', b'R', b'T', tag_char]);

    // Name (_HID, "LNRO0005")
    body.push(0x08); // NameOp
    body.extend_from_slice(b"_HID");
    body.push(0x0D); // StringPrefix
    body.extend_from_slice(b"LNRO0005\0");

    // Name (_UID, index)
    body.push(0x08);
    body.extend_from_slice(b"_UID");
    push_aml_int(&mut body, index as u32);

    // Name (_CCA, 1) — DMA cache-coherent
    body.push(0x08);
    body.extend_from_slice(b"_CCA");
    body.push(0x01);

    // _CRS ResourceTemplate: Memory32Fixed + Extended Interrupt + EndTag
    let mut crs = Vec::with_capacity(23);
    // Memory32Fixed (ReadWrite, base_gpa, size)
    crs.push(0x86); // Large item: 32-bit Fixed Memory Range Descriptor
    crs.extend_from_slice(&9u16.to_le_bytes());
    crs.push(0x01); // ReadWrite
    crs.extend_from_slice(&(slot.base_gpa as u32).to_le_bytes());
    crs.extend_from_slice(&(slot.size as u32).to_le_bytes());
    // Interrupt (ResourceConsumer, Edge, ActiveHigh, Exclusive) { gsi }
    crs.push(0x89); // Large item: Extended Interrupt Descriptor
    crs.extend_from_slice(&6u16.to_le_bytes());
    crs.push(0x03); // Consumer(1) | Edge(2) | ActiveHigh(0) | Exclusive(0)
    crs.push(0x01); // Interrupt table length = 1
    crs.extend_from_slice(&u32::from(slot.gsi).to_le_bytes());
    // EndTag
    crs.push(0x79);
    crs.push(0x00);

    // Name (_CRS, Buffer (len) { crs... })
    let mut buf_inner = Vec::with_capacity(2 + crs.len());
    push_aml_int(&mut buf_inner, crs.len() as u32);
    buf_inner.extend_from_slice(&crs);

    body.push(0x08);
    body.extend_from_slice(b"_CRS");
    body.push(0x11); // BufferOp
    body.extend_from_slice(&encode_pkg_length(buf_inner.len()));
    body.extend_from_slice(&buf_inner);

    // Wrap in DeviceOp (0x5B 0x82) + PkgLength + body
    let mut dev = Vec::with_capacity(2 + 2 + body.len());
    dev.extend_from_slice(&[0x5B, 0x82]);
    dev.extend_from_slice(&encode_pkg_length(body.len()));
    dev.extend_from_slice(&body);
    dev
}

/// Encodes an ACPI `Name (_CRS, Buffer () { ... })` from raw resource template bytes.
fn wrap_crs_buffer(crs: &[u8]) -> Vec<u8> {
    let mut buf_inner = Vec::with_capacity(2 + crs.len());
    push_aml_int(&mut buf_inner, crs.len() as u32);
    buf_inner.extend_from_slice(crs);

    let mut out = Vec::with_capacity(8 + buf_inner.len());
    out.push(0x08); // NameOp
    out.extend_from_slice(b"_CRS");
    out.push(0x11); // BufferOp
    out.extend_from_slice(&encode_pkg_length(buf_inner.len()));
    out.extend_from_slice(&buf_inner);
    out
}

/// Builds ACPI DSDT `Device (PCI0)` (`PNP0A08` / `PNP0A03`) with Bus 0 / I/O / 32-bit MMIO `_CRS`
/// and `_PRT` routing PCI device slots `1..=9` INTA# to `PCI_SLOT_GSIS`, plus `Device (RES0)`
/// (`PNP0C02`) reserving the PCIe ECAM window so Linux accepts `MCFG`.
fn build_pci0_and_ecam_aml() -> Vec<u8> {
    let mut out = Vec::with_capacity(512);

    // --- Device (PCI0) ---
    let mut body = Vec::with_capacity(384);
    body.extend_from_slice(b"PCI0");

    // Name (_HID, EISAID("PNP0A08")) = 0x080AD041
    body.push(0x08);
    body.extend_from_slice(b"_HID");
    push_aml_int(&mut body, 0x080A_D041);

    // Name (_CID, EISAID("PNP0A03")) = 0x030AD041
    body.push(0x08);
    body.extend_from_slice(b"_CID");
    push_aml_int(&mut body, 0x030A_D041);

    // Name (_UID, 0), Name (_SEG, 0), Name (_BBN, 0)
    for name in [b"_UID", b"_SEG", b"_BBN"] {
        body.push(0x08);
        body.extend_from_slice(name);
        body.push(0x00);
    }

    // _CRS: WordBusNumber(0..0) + WordIO(0..0xCF7) + WordIO(0xD00..0xFFFF) + DWordMemory(PCI_MMIO)
    let mut crs = Vec::with_capacity(80);
    // WordBusNumber: Bus 0..=0 (len=1)
    crs.push(0x88);
    crs.extend_from_slice(&13u16.to_le_bytes());
    crs.push(0x02); // ResourceType = Bus Number Range
    crs.push(0x0C); // MinFixed | MaxFixed
    crs.push(0x00); // Type-specific flags
    crs.extend_from_slice(&0u16.to_le_bytes()); // Granularity
    crs.extend_from_slice(&0u16.to_le_bytes()); // Min
    crs.extend_from_slice(&0u16.to_le_bytes()); // Max
    crs.extend_from_slice(&0u16.to_le_bytes()); // Translation
    crs.extend_from_slice(&1u16.to_le_bytes()); // Length

    // WordIO: 0x0000..=0x0CF7 (len=0x0CF8)
    crs.push(0x88);
    crs.extend_from_slice(&13u16.to_le_bytes());
    crs.push(0x01); // ResourceType = I/O Range
    crs.push(0x0C);
    crs.push(0x03); // EntireRange
    crs.extend_from_slice(&0u16.to_le_bytes());
    crs.extend_from_slice(&0x0000u16.to_le_bytes());
    crs.extend_from_slice(&0x0CF7u16.to_le_bytes());
    crs.extend_from_slice(&0u16.to_le_bytes());
    crs.extend_from_slice(&0x0CF8u16.to_le_bytes());

    // WordIO: 0x0D00..=0xFFFF (len=0xF300)
    crs.push(0x88);
    crs.extend_from_slice(&13u16.to_le_bytes());
    crs.push(0x01);
    crs.push(0x0C);
    crs.push(0x03);
    crs.extend_from_slice(&0u16.to_le_bytes());
    crs.extend_from_slice(&0x0D00u16.to_le_bytes());
    crs.extend_from_slice(&0xFFFFu16.to_le_bytes());
    crs.extend_from_slice(&0u16.to_le_bytes());
    crs.extend_from_slice(&0xF300u16.to_le_bytes());

    // DWordMemory: PCI 32-bit MMIO window [PCI_MMIO_BASE .. PCI_MMIO_BASE + PCI_MMIO_SIZE - 1]
    let mmio_min = PCI_MMIO_BASE as u32;
    let mmio_len = PCI_MMIO_SIZE as u32;
    let mmio_max = mmio_min + mmio_len - 1;
    crs.push(0x87);
    crs.extend_from_slice(&23u16.to_le_bytes());
    crs.push(0x00); // ResourceType = Memory Range
    crs.push(0x0C); // MinFixed | MaxFixed
    crs.push(0x01); // ReadWrite, non-cacheable
    crs.extend_from_slice(&0u32.to_le_bytes()); // Granularity
    crs.extend_from_slice(&mmio_min.to_le_bytes());
    crs.extend_from_slice(&mmio_max.to_le_bytes());
    crs.extend_from_slice(&0u32.to_le_bytes()); // Translation
    crs.extend_from_slice(&mmio_len.to_le_bytes());

    // EndTag
    crs.push(0x79);
    crs.push(0x00);
    body.extend_from_slice(&wrap_crs_buffer(&crs));

    // Name (_PRT, Package (N) { Package (4) { (dev<<16)|0xFFFF, 0, 0, gsi }, ... })
    let mut prt_elems = Vec::new();
    prt_elems.push(PCI_SLOT_GSIS.len() as u8);
    for (idx, &gsi) in PCI_SLOT_GSIS.iter().enumerate() {
        let dev = (idx + 1) as u32;
        let addr = (dev << 16) | 0xFFFF;
        let mut entry = Vec::with_capacity(16);
        entry.push(4); // NumElements = 4
        push_aml_int(&mut entry, addr);
        push_aml_int(&mut entry, 0); // INTA#
        push_aml_int(&mut entry, 0); // hardwired GSI
        push_aml_int(&mut entry, u32::from(gsi));
        prt_elems.push(0x12); // PackageOp
        prt_elems.extend_from_slice(&encode_pkg_length(entry.len()));
        prt_elems.extend_from_slice(&entry);
    }
    body.push(0x08); // NameOp
    body.extend_from_slice(b"_PRT");
    body.push(0x12); // PackageOp
    body.extend_from_slice(&encode_pkg_length(prt_elems.len()));
    body.extend_from_slice(&prt_elems);

    out.extend_from_slice(&[0x5B, 0x82]); // DeviceOp
    out.extend_from_slice(&encode_pkg_length(body.len()));
    out.extend_from_slice(&body);

    // --- Device (RES0): Motherboard resource reserving ECAM [0xE000_0000 .. 0xEFFF_FFFF] ---
    let mut res_body = Vec::with_capacity(64);
    res_body.extend_from_slice(b"RES0");
    res_body.push(0x08);
    res_body.extend_from_slice(b"_HID");
    push_aml_int(&mut res_body, 0x020C_D041); // EISAID("PNP0C02")
    res_body.push(0x08);
    res_body.extend_from_slice(b"_UID");
    res_body.push(0x00);

    let mut res_crs = Vec::with_capacity(16);
    res_crs.push(0x86); // Memory32Fixed
    res_crs.extend_from_slice(&9u16.to_le_bytes());
    res_crs.push(0x01); // ReadWrite
    res_crs.extend_from_slice(&(PCI_ECAM_BASE as u32).to_le_bytes());
    res_crs.extend_from_slice(&(PCI_ECAM_SIZE as u32).to_le_bytes());
    res_crs.push(0x79);
    res_crs.push(0x00);
    res_body.extend_from_slice(&wrap_crs_buffer(&res_crs));

    out.extend_from_slice(&[0x5B, 0x82]);
    out.extend_from_slice(&encode_pkg_length(res_body.len()));
    out.extend_from_slice(&res_body);

    out
}

/// Builds ACPI `MCFG` table advertising the PCIe ECAM region at `PCI_ECAM_BASE` (Bus 0).
fn build_mcfg() -> Vec<u8> {
    let mut mcfg = vec![0u8; 60];
    fill_sdt_header(&mut mcfg, b"MCFG", 1);
    // Offset 36..44: Reserved (0)
    // Offset 44..60: PCIe Configuration Space Base Address Allocation Structure
    mcfg[44..52].copy_from_slice(&PCI_ECAM_BASE.to_le_bytes());
    mcfg[52..54].copy_from_slice(&0u16.to_le_bytes()); // PCI Segment Group 0
    mcfg[54] = 0; // Start PCI Bus Number
    mcfg[55] = 0; // End PCI Bus Number
    finalize_sdt(&mut mcfg);
    mcfg
}

/// Builds a minimal DSDT containing `Name (\_S5, Package (4) { 5, 5, 0, 0 })`,
/// optional `Scope (\_SB)` VirtIO-MMIO (`LNRO0005`) device descriptors, and optional
/// `Device (PCI0)` + `Device (RES0)` for PCIe ECAM.
fn build_dsdt(virtio_slots: &[VirtioSlotLayout], enable_pci: bool) -> Vec<u8> {
    // AML: NameOp(0x08) "_S5_" PackageOp(0x12) PkgLen(0x08) NumElems(0x04)
    //      BytePrefix(0x0A) 0x05, BytePrefix(0x0A) 0x05, ZeroOp(0x00), ZeroOp(0x00)
    const S5_AML: &[u8] = &[
        0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0A, 0x05, 0x0A, 0x05, 0x00, 0x00,
    ];
    let mut aml = Vec::from(S5_AML);

    if !virtio_slots.is_empty() || enable_pci {
        // Scope (\_SB) { Device (PCI0) ... Device (VRT0) ... }
        let mut sb_body = Vec::new();
        sb_body.extend_from_slice(&[0x5C, b'_', b'S', b'B', b'_']); // \_SB_
        if enable_pci {
            sb_body.extend_from_slice(&build_pci0_and_ecam_aml());
        }
        for (idx, slot) in virtio_slots.iter().enumerate() {
            sb_body.extend_from_slice(&build_virtio_mmio_aml_device(idx, slot));
        }
        aml.push(0x10); // ScopeOp
        aml.extend_from_slice(&encode_pkg_length(sb_body.len()));
        aml.extend_from_slice(&sb_body);
    }

    let mut dsdt = vec![0u8; 36 + aml.len()];
    fill_sdt_header(&mut dsdt, b"DSDT", 2);
    dsdt[36..].copy_from_slice(&aml);
    finalize_sdt(&mut dsdt);
    dsdt
}

/// Builds ACPI 3.0 FADT (244 bytes) pointing to `dsdt_gpa`.
fn build_fadt(dsdt_gpa: u64) -> Vec<u8> {
    let mut fadt = vec![0u8; 244];
    fill_sdt_header(&mut fadt, b"FACP", 4);

    // 32-bit DSDT pointer (offset 40)
    fadt[40..44].copy_from_slice(&(dsdt_gpa as u32).to_le_bytes());
    // Preferred_PM_Profile (offset 45) = 0 (Unspecified)
    // SCI_INT (offset 46)
    fadt[46..48].copy_from_slice(&ACPI_SCI_IRQ.to_le_bytes());
    // PM1a_EVT_BLK (offset 56), PM1a_CNT_BLK (offset 64), PM_TMR_BLK (offset 76)
    fadt[56..60].copy_from_slice(&u32::from(PM1A_EVT_BLK).to_le_bytes());
    fadt[64..68].copy_from_slice(&u32::from(PM1A_CNT_BLK).to_le_bytes());
    fadt[76..80].copy_from_slice(&u32::from(PM_TMR_BLK).to_le_bytes());
    // PM1_EVT_LEN (offset 88) = 4, PM1_CNT_LEN (offset 89) = 2, PM_TMR_LEN (offset 91) = 4
    fadt[88] = 4;
    fadt[89] = 2;
    fadt[91] = 4;
    // CENTURY (offset 108) = 0x32 (standard RTC century register)
    fadt[108] = 0x32;
    // IAPC_BOOT_ARCH (offset 109..111) = 0 (no 8042 keyboard, no VGA, no legacy probe delays)
    // Flags (offset 112..116):
    // bit 0: WBINVD | bit 4: PWR_BUTTON=0 (fixed-hardware power button present)
    // bit 5: SLP_BUTTON | bit 6: FIX_RTC | bit 8: TMR_VAL_EXT (32-bit PM timer)
    // bit 10: RESET_REG_SUP
    let flags: u32 = (1 << 0) | (1 << 5) | (1 << 6) | (1 << 8) | (1 << 10);
    fadt[112..116].copy_from_slice(&flags.to_le_bytes());
    // RESET_REG (offset 116..128) + RESET_VALUE (offset 128)
    write_gas_io(&mut fadt[116..128], 8, 1, u64::from(RESET_REG_PORT));
    fadt[128] = RESET_VALUE;
    // X_DSDT (offset 140..148)
    fadt[140..148].copy_from_slice(&dsdt_gpa.to_le_bytes());
    // X_PM1a_EVT_BLK (offset 148..160)
    write_gas_io(&mut fadt[148..160], 32, 2, u64::from(PM1A_EVT_BLK));
    // X_PM1a_CNT_BLK (offset 172..184)
    write_gas_io(&mut fadt[172..184], 16, 2, u64::from(PM1A_CNT_BLK));
    // X_PM_TMR_BLK (offset 208..220)
    write_gas_io(&mut fadt[208..220], 32, 3, u64::from(PM_TMR_BLK));

    finalize_sdt(&mut fadt);
    fadt
}

/// Builds ACPI MADT ("APIC") describing `vcpu_count` Local APICs and 1 IOAPIC.
fn build_madt(vcpu_count: u8) -> Vec<u8> {
    let mut madt = vec![0u8; 44];
    // Local Interrupt Controller Address (offset 36..40)
    madt[36..40].copy_from_slice(&(LAPIC_GPA as u32).to_le_bytes());
    // Flags (offset 40..44) = 0 (no dual-8259 legacy PIC)
    madt[40..44].copy_from_slice(&0u32.to_le_bytes());

    // Type 0: Processor Local APIC entries
    for apic_id in 0..vcpu_count {
        madt.extend_from_slice(&[
            0,       // Type: Processor Local APIC
            8,       // Length
            apic_id, // ACPI Processor UID
            apic_id, // APIC ID
            1, 0, 0, 0, // Flags: Enabled
        ]);
    }

    // Type 1: I/O APIC (ID=IOAPIC_ID, address=0xFEC0_0000, GSI base=0)
    let mut ioapic = [0u8; 12];
    ioapic[0] = 1;
    ioapic[1] = 12;
    ioapic[2] = IOAPIC_ID;
    ioapic[4..8].copy_from_slice(&(IOAPIC_GPA as u32).to_le_bytes());
    ioapic[8..12].copy_from_slice(&0u32.to_le_bytes());
    madt.extend_from_slice(&ioapic);

    // Type 2: Interrupt Source Override (ISA IRQ 0 -> GSI 2, standard PC/PIT routing)
    let mut iso_pit = [0u8; 10];
    iso_pit[0] = 2;
    iso_pit[1] = 10;
    iso_pit[2] = 0; // Bus: ISA
    iso_pit[3] = 0; // Source IRQ 0
    iso_pit[4..8].copy_from_slice(&2u32.to_le_bytes()); // GSI 2
    iso_pit[8..10].copy_from_slice(&0u16.to_le_bytes()); // Conforms to bus
    madt.extend_from_slice(&iso_pit);

    // Type 2: Interrupt Source Override (ISA IRQ 9 ACPI SCI -> GSI 9, level active-high)
    let mut iso_sci = [0u8; 10];
    iso_sci[0] = 2;
    iso_sci[1] = 10;
    iso_sci[2] = 0; // Bus: ISA
    iso_sci[3] = ACPI_SCI_IRQ as u8;
    iso_sci[4..8].copy_from_slice(&u32::from(ACPI_SCI_IRQ).to_le_bytes());
    iso_sci[8..10].copy_from_slice(&0x000Du16.to_le_bytes()); // Active high (1) | Level triggered (3 << 2)
    madt.extend_from_slice(&iso_sci);

    // Type 4: Local APIC NMI (all processors, LINT1, edge active-high)
    madt.extend_from_slice(&[
        4,    // Type: Local APIC NMI
        6,    // Length
        0xFF, // All processors
        0x05, 0x00, // Flags: Active high (1), Edge triggered (1 << 2)
        1,    // LINT1
    ]);

    fill_sdt_header(&mut madt, b"APIC", 3);
    finalize_sdt(&mut madt);
    madt
}

fn build_xsdt(entries: &[u64]) -> Vec<u8> {
    let mut xsdt = vec![0u8; 36 + entries.len() * 8];
    fill_sdt_header(&mut xsdt, b"XSDT", 1);
    for (idx, &gpa) in entries.iter().enumerate() {
        let off = 36 + idx * 8;
        xsdt[off..off + 8].copy_from_slice(&gpa.to_le_bytes());
    }
    finalize_sdt(&mut xsdt);
    xsdt
}

fn build_rsdp(xsdt_gpa: u64) -> [u8; 36] {
    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(OEM_ID);
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    // Length (offset 20..24) = 36
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    // XsdtAddress (offset 24..32)
    rsdp[24..32].copy_from_slice(&xsdt_gpa.to_le_bytes());
    // Checksum of first 20 bytes
    rsdp[8] = acpi_checksum(&rsdp[..20]);
    // Extended checksum of all 36 bytes
    rsdp[32] = acpi_checksum(&rsdp);
    rsdp
}

fn align_up(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

/// ACPI table blobs + QEMU `etc/table-loader` script for OVMF UEFI `AcpiPlatformDxe`.
pub struct AcpiFwCfgBlobs {
    pub tables: Vec<u8>,
    pub rsdp: Vec<u8>,
    pub loader: Vec<u8>,
}

const LOADER_CMD_ALLOCATE: u32 = 1;
const LOADER_CMD_ADD_POINTER: u32 = 2;
const LOADER_CMD_ADD_CHECKSUM: u32 = 3;
const LOADER_ZONE_HIGH: u8 = 1;
const LOADER_ZONE_FSEG: u8 = 2;

fn loader_name(name: &str) -> [u8; 56] {
    let mut out = [0u8; 56];
    let bytes = name.as_bytes();
    let n = bytes.len().min(55);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

fn push_loader_allocate(loader: &mut Vec<u8>, file: &str, align: u32, zone: u8) {
    let mut cmd = [0u8; 128];
    cmd[0..4].copy_from_slice(&LOADER_CMD_ALLOCATE.to_le_bytes());
    cmd[4..60].copy_from_slice(&loader_name(file));
    cmd[60..64].copy_from_slice(&align.to_le_bytes());
    cmd[64] = zone;
    loader.extend_from_slice(&cmd);
}

fn push_loader_add_pointer(
    loader: &mut Vec<u8>,
    dest_file: &str,
    src_file: &str,
    offset: u32,
    size: u8,
) {
    let mut cmd = [0u8; 128];
    cmd[0..4].copy_from_slice(&LOADER_CMD_ADD_POINTER.to_le_bytes());
    cmd[4..60].copy_from_slice(&loader_name(dest_file));
    cmd[60..116].copy_from_slice(&loader_name(src_file));
    cmd[116..120].copy_from_slice(&offset.to_le_bytes());
    cmd[120] = size;
    loader.extend_from_slice(&cmd);
}

fn push_loader_add_checksum(
    loader: &mut Vec<u8>,
    file: &str,
    result_offset: u32,
    start: u32,
    length: u32,
) {
    let mut cmd = [0u8; 128];
    cmd[0..4].copy_from_slice(&LOADER_CMD_ADD_CHECKSUM.to_le_bytes());
    cmd[4..60].copy_from_slice(&loader_name(file));
    cmd[60..64].copy_from_slice(&result_offset.to_le_bytes());
    cmd[64..68].copy_from_slice(&start.to_le_bytes());
    cmd[68..72].copy_from_slice(&length.to_le_bytes());
    loader.extend_from_slice(&cmd);
}

/// Builds a minimal 64-byte ACPI FACS (Firmware ACPI Control Structure) required by
/// OVMF `AcpiTableDxe` when installing a non-HW-reduced FADT via `etc/table-loader`.
fn build_facs() -> [u8; 64] {
    let mut facs = [0u8; 64];
    facs[0..4].copy_from_slice(b"FACS");
    facs[4..8].copy_from_slice(&64u32.to_le_bytes()); // Length = 64
    facs[32] = 1; // Version = 1
    facs
}

fn build_rsdt(entries: &[u32]) -> Vec<u8> {
    let mut rsdt = vec![0u8; 36 + entries.len() * 4];
    fill_sdt_header(&mut rsdt, b"RSDT", 1);
    for (idx, &addr) in entries.iter().enumerate() {
        let off = 36 + idx * 4;
        rsdt[off..off + 4].copy_from_slice(&addr.to_le_bytes());
    }
    finalize_sdt(&mut rsdt);
    rsdt
}

/// Builds QEMU `fw_cfg` blobs (`etc/acpi/tables`, `etc/acpi/rsdp`, `etc/table-loader`) so
/// OVMF's `AcpiPlatformDxe` relocates and installs our FACS/DSDT/FADT/MADT/MCFG/RSDT/XSDT/RSDP.
pub fn build_acpi_fw_cfg_blobs(vcpu_count: u8) -> AcpiFwCfgBlobs {
    const F_TABLES: &str = "etc/acpi/tables";
    const F_RSDP: &str = "etc/acpi/rsdp";

    let mut tables = Vec::new();

    // FACS must be 64-byte aligned (placed first at offset 0).
    let facs_off = 0u32;
    tables.extend_from_slice(&build_facs());

    let dsdt_off = tables.len() as u32;
    let dsdt = build_dsdt(&[], true);
    tables.extend_from_slice(&dsdt);
    while !tables.len().is_multiple_of(16) {
        tables.push(0);
    }

    // FADT stores relative offsets to FACS and DSDT; linker adds base of `etc/acpi/tables`.
    let fadt_off = tables.len() as u32;
    let mut fadt = build_fadt(u64::from(dsdt_off));
    // FIRMWARE_CTRL (offset 36..40) and X_FIRMWARE_CTRL (offset 132..140) -> FACS
    fadt[36..40].copy_from_slice(&facs_off.to_le_bytes());
    fadt[132..140].copy_from_slice(&u64::from(facs_off).to_le_bytes());
    fadt[9] = 0; // checksum filled by ADD_CHECKSUM after pointer patching
    let fadt_len = fadt.len() as u32;
    tables.extend_from_slice(&fadt);
    while !tables.len().is_multiple_of(16) {
        tables.push(0);
    }

    let madt_off = tables.len() as u32;
    let madt = build_madt(vcpu_count);
    tables.extend_from_slice(&madt);
    while !tables.len().is_multiple_of(16) {
        tables.push(0);
    }

    let mcfg_off = tables.len() as u32;
    let mcfg = build_mcfg();
    tables.extend_from_slice(&mcfg);
    while !tables.len().is_multiple_of(16) {
        tables.push(0);
    }

    let rsdt_off = tables.len() as u32;
    let mut rsdt = build_rsdt(&[fadt_off, madt_off, mcfg_off]);
    rsdt[9] = 0;
    let rsdt_len = rsdt.len() as u32;
    tables.extend_from_slice(&rsdt);
    while !tables.len().is_multiple_of(16) {
        tables.push(0);
    }

    let xsdt_off = tables.len() as u32;
    let mut xsdt = build_xsdt(&[
        u64::from(fadt_off),
        u64::from(madt_off),
        u64::from(mcfg_off),
    ]);
    xsdt[9] = 0;
    let xsdt_len = xsdt.len() as u32;
    tables.extend_from_slice(&xsdt);

    // RSDP points both RsdtAddress (+16) and XsdtAddress (+24) into `etc/acpi/tables`.
    let mut rsdp = build_rsdp(u64::from(xsdt_off));
    rsdp[16..20].copy_from_slice(&rsdt_off.to_le_bytes());
    rsdp[8] = 0;
    rsdp[32] = 0;

    let mut loader = Vec::new();
    push_loader_allocate(&mut loader, F_TABLES, 64, LOADER_ZONE_HIGH);
    push_loader_allocate(&mut loader, F_RSDP, 16, LOADER_ZONE_FSEG);

    // Patch FADT->FACS (+36, +132) & FADT->DSDT (+40, +140), then checksum FADT
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, fadt_off + 36, 4);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, fadt_off + 132, 8);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, fadt_off + 40, 4);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, fadt_off + 140, 8);
    push_loader_add_checksum(&mut loader, F_TABLES, fadt_off + 9, fadt_off, fadt_len);

    // Patch RSDT entries (+36, +40, +44) and checksum RSDT
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, rsdt_off + 36, 4);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, rsdt_off + 40, 4);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, rsdt_off + 44, 4);
    push_loader_add_checksum(&mut loader, F_TABLES, rsdt_off + 9, rsdt_off, rsdt_len);

    // Patch XSDT entries (+36, +44, +52) and checksum XSDT
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, xsdt_off + 36, 8);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, xsdt_off + 44, 8);
    push_loader_add_pointer(&mut loader, F_TABLES, F_TABLES, xsdt_off + 52, 8);
    push_loader_add_checksum(&mut loader, F_TABLES, xsdt_off + 9, xsdt_off, xsdt_len);

    // Patch RSDP->RSDT (+16) & RSDP->XSDT (+24), then recompute v1 & v2 checksums
    push_loader_add_pointer(&mut loader, F_RSDP, F_TABLES, 16, 4);
    push_loader_add_pointer(&mut loader, F_RSDP, F_TABLES, 24, 8);
    push_loader_add_checksum(&mut loader, F_RSDP, 8, 0, 20);
    push_loader_add_checksum(&mut loader, F_RSDP, 32, 0, 36);

    AcpiFwCfgBlobs {
        tables,
        rsdp: rsdp.to_vec(),
        loader,
    }
}

/// Writes RSDP, XSDT, FADT, DSDT, MADT, and optional MCFG into guest memory starting at `RSDP_GPA`.
/// Returns `RSDP_GPA`.
pub fn write_acpi_tables(
    mem: &mut GuestMemory,
    vcpu_count: u8,
    virtio_slots: &[VirtioSlotLayout],
    enable_pci: bool,
) -> Result<u64, String> {
    let rsdp_gpa = RSDP_GPA;
    let dsdt_gpa = align_up(rsdp_gpa + 64, 16);
    let dsdt = build_dsdt(virtio_slots, enable_pci);

    let fadt_gpa = align_up(dsdt_gpa + dsdt.len() as u64, 16);
    let fadt = build_fadt(dsdt_gpa);

    let madt_gpa = align_up(fadt_gpa + fadt.len() as u64, 16);
    let madt = build_madt(vcpu_count);

    let mut cursor = align_up(madt_gpa + madt.len() as u64, 16);
    let mut xsdt_entries = vec![fadt_gpa, madt_gpa];
    let mcfg_data = if enable_pci {
        let mcfg = build_mcfg();
        let mcfg_gpa = cursor;
        cursor = align_up(mcfg_gpa + mcfg.len() as u64, 16);
        xsdt_entries.push(mcfg_gpa);
        Some((mcfg_gpa, mcfg))
    } else {
        None
    };

    let xsdt_gpa = cursor;
    let xsdt = build_xsdt(&xsdt_entries);

    let rsdp = build_rsdp(xsdt_gpa);

    mem.write_bytes(rsdp_gpa, &rsdp)?;
    mem.write_bytes(dsdt_gpa, &dsdt)?;
    mem.write_bytes(fadt_gpa, &fadt)?;
    mem.write_bytes(madt_gpa, &madt)?;
    if let Some((mcfg_gpa, mcfg)) = mcfg_data {
        mem.write_bytes(mcfg_gpa, &mcfg)?;
    }
    mem.write_bytes(xsdt_gpa, &xsdt)?;

    Ok(rsdp_gpa)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_have_valid_checksums() {
        let mut mem = GuestMemory::new(0x10_0000).unwrap();
        let slots = [
            VirtioSlotLayout::for_slot(0).unwrap(),
            VirtioSlotLayout::for_slot(1).unwrap(),
        ];
        let rsdp_gpa = write_acpi_tables(&mut mem, 1, &slots, true).unwrap();
        assert_eq!(rsdp_gpa, RSDP_GPA);

        let rsdp = mem.read_bytes(rsdp_gpa, 36).unwrap();
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(rsdp[..20].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(rsdp.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);

        let xsdt_gpa = u64::from_le_bytes(rsdp[24..32].try_into().unwrap());
        let xsdt_hdr = mem.read_bytes(xsdt_gpa, 36).unwrap();
        assert_eq!(&xsdt_hdr[0..4], b"XSDT");
        let xsdt_len = u32::from_le_bytes(xsdt_hdr[4..8].try_into().unwrap()) as usize;
        let xsdt = mem.read_bytes(xsdt_gpa, xsdt_len).unwrap();
        assert_eq!(xsdt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(xsdt_len, 36 + 24);

        let fadt_gpa = u64::from_le_bytes(xsdt[36..44].try_into().unwrap());
        let madt_gpa = u64::from_le_bytes(xsdt[44..52].try_into().unwrap());
        let mcfg_gpa = u64::from_le_bytes(xsdt[52..60].try_into().unwrap());
        for (gpa, sig) in [
            (fadt_gpa, b"FACP"),
            (madt_gpa, b"APIC"),
            (mcfg_gpa, b"MCFG"),
        ] {
            let hdr = mem.read_bytes(gpa, 36).unwrap();
            assert_eq!(&hdr[0..4], sig);
            let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
            let table = mem.read_bytes(gpa, len).unwrap();
            assert_eq!(table.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        }
    }

    #[test]
    fn madt_emits_entry_for_each_vcpu() {
        let madt = build_madt(4);
        assert_eq!(madt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        // Count Type 0 (Processor Local APIC) entries starting at offset 44.
        let mut off = 44;
        let mut lapic_ids = Vec::new();
        while off < madt.len() {
            let entry_type = madt[off];
            let entry_len = usize::from(madt[off + 1]);
            assert!(entry_len >= 2);
            if entry_type == 0 {
                lapic_ids.push(madt[off + 3]);
            }
            off += entry_len;
        }
        assert_eq!(lapic_ids, vec![0, 1, 2, 3]);
    }
}
