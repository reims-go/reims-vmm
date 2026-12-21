//! Linux / Android `bootconfig` initrd trailer encoder & verifier
//! (matches Linux kernel `include/linux/bootconfig.h` and `lib/bootconfig.c`).

/// 12-byte trailing magic recognized by Linux `init/main.c` (`#BOOTCONFIG\n`).
pub const BOOTCONFIG_MAGIC: &[u8; 12] = b"#BOOTCONFIG\n";
/// Trailer length: `size (le32) + checksum (le32) + magic (12 bytes)`.
pub const BOOTCONFIG_TRAILER_LEN: usize = 20;
/// Kernel hard limit (`BOOTCONFIG_MAX_LEN` = 32 KiB in Linux `bootconfig.h`).
pub const BOOTCONFIG_MAX_LEN: usize = 32 * 1024;

/// Computes Linux `xbc_calc_checksum`: unsigned 32-bit byte-wise wrapping sum.
pub fn bootconfig_checksum(data: &[u8]) -> u32 {
    data.iter()
        .fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)))
}

/// Appends a Linux/Android `bootconfig` text block and its 20-byte trailer
/// (`size`, `checksum`, `#BOOTCONFIG\n`) to `initrd`, padding the bootconfig
/// payload with NUL bytes so the resulting buffer is 4-byte aligned.
pub fn append_bootconfig(initrd: &[u8], bootconfig_text: &str) -> Result<Vec<u8>, String> {
    if bootconfig_text.trim().is_empty() {
        return Err("bootconfig content must not be empty".to_owned());
    }
    if bootconfig_text.as_bytes().contains(&0) {
        return Err("bootconfig text must not contain embedded NUL bytes".to_owned());
    }

    let mut bc = bootconfig_text.as_bytes().to_vec();
    if !bc.ends_with(b"\n") {
        bc.push(b'\n');
    }

    // Pad with trailing NUL bytes so (initrd.len() + bc.len()) is 4-byte aligned
    // (Linux bootconfig requires 4-byte alignment of the combined initrd+bootconfig image).
    let combined = initrd
        .len()
        .checked_add(bc.len())
        .ok_or_else(|| "initrd + bootconfig size overflow".to_owned())?;
    let pad = (4 - (combined % 4)) % 4;
    bc.resize(bc.len() + pad, 0);

    if bc.len() > BOOTCONFIG_MAX_LEN {
        return Err(format!(
            "bootconfig padded length {} exceeds kernel limit {}",
            bc.len(),
            BOOTCONFIG_MAX_LEN
        ));
    }

    let size = bc.len() as u32;
    let checksum = bootconfig_checksum(&bc);

    let mut out = Vec::with_capacity(initrd.len() + bc.len() + BOOTCONFIG_TRAILER_LEN);
    out.extend_from_slice(initrd);
    out.extend_from_slice(&bc);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(BOOTCONFIG_MAGIC);
    Ok(out)
}

/// Ensures the kernel command line contains the standalone `bootconfig` token.
pub fn ensure_cmdline_bootconfig(cmdline: &str) -> String {
    if cmdline.split_whitespace().any(|tok| tok == "bootconfig") {
        cmdline.to_owned()
    } else if cmdline.trim().is_empty() {
        "bootconfig".to_owned()
    } else {
        format!("{cmdline} bootconfig")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors Linux kernel `get_boot_config_from_initrd()` validation.
    fn parse_trailer(buf: &[u8]) -> Result<&[u8], String> {
        if buf.len() < BOOTCONFIG_TRAILER_LEN {
            return Err("buffer too short".to_owned());
        }
        if !buf.len().is_multiple_of(4) {
            return Err("combined image is not 4-byte aligned".to_owned());
        }
        let magic_off = buf.len() - BOOTCONFIG_MAGIC.len();
        if &buf[magic_off..] != BOOTCONFIG_MAGIC {
            return Err("missing #BOOTCONFIG\\n magic".to_owned());
        }
        let size_off = buf.len() - BOOTCONFIG_TRAILER_LEN;
        let size = u32::from_le_bytes(buf[size_off..size_off + 4].try_into().unwrap()) as usize;
        let checksum = u32::from_le_bytes(buf[size_off + 4..size_off + 8].try_into().unwrap());
        if size == 0 || size > size_off || size > BOOTCONFIG_MAX_LEN {
            return Err("invalid bootconfig size".to_owned());
        }
        let data = &buf[size_off - size..size_off];
        if bootconfig_checksum(data) != checksum {
            return Err("checksum mismatch".to_owned());
        }
        Ok(data)
    }

    #[test]
    fn appends_valid_aligned_bootconfig_trailer_for_all_initrd_alignments() {
        let cfg = "androidboot.hardware = \"ranchu\"\nandroidboot.serialno = \"REIMS001\"";
        for initrd_len in [0usize, 1, 2, 3, 4, 17, 4096] {
            let initrd = vec![0x5Au8; initrd_len];
            let combined = append_bootconfig(&initrd, cfg).unwrap();
            assert_eq!(combined.len() % 4, 0);
            assert_eq!(&combined[..initrd_len], initrd.as_slice());

            let parsed = parse_trailer(&combined).unwrap();
            let trimmed = parsed
                .iter()
                .copied()
                .take_while(|&b| b != 0)
                .collect::<Vec<_>>();
            let text = String::from_utf8(trimmed).unwrap();
            assert_eq!(text, format!("{cfg}\n"));
        }
    }

    #[test]
    fn rejects_empty_nul_or_oversized_bootconfig() {
        assert!(append_bootconfig(&[], "   ").is_err());
        assert!(append_bootconfig(&[], "a = 1\0b = 2").is_err());
        let huge = "a = 1\n".repeat(7000);
        assert!(append_bootconfig(&[], &huge).is_err());
    }

    #[test]
    fn ensures_bootconfig_cmdline_flag_without_duplication() {
        assert_eq!(
            ensure_cmdline_bootconfig("console=ttyS0"),
            "console=ttyS0 bootconfig"
        );
        assert_eq!(
            ensure_cmdline_bootconfig("console=ttyS0 bootconfig"),
            "console=ttyS0 bootconfig"
        );
        assert_eq!(ensure_cmdline_bootconfig(""), "bootconfig");
    }
}
