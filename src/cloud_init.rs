//! Pure-Rust NoCloud ISO-9660 (`CIDATA`) seed image generator for cloud-init.
//!
//! Produces a valid ECMA-119 ISO-9660 filesystem with volume label `CIDATA` and Rock Ridge
//! (`SP` + `NM`) alternate names so Linux `isofs` and `cloud-init` read exact lowercase
//! `meta-data`, `user-data`, and optional `network-config` directly from a read-only
//! `virtio-blk` device with zero external tools.

const ISO_SECTOR_SIZE: usize = 2048;

const SECTOR_PVD: u32 = 16;
const SECTOR_TERMINATOR: u32 = 17;
const SECTOR_PATH_TABLE_L: u32 = 18;
const SECTOR_PATH_TABLE_M: u32 = 19;
const SECTOR_ROOT_DIR: u32 = 20;
const SECTOR_DATA_START: u32 = 21;

/// Default `meta-data` emitted when `--cloud-init-meta-data` is omitted.
pub const DEFAULT_META_DATA: &str = "instance-id: reims-vmm-1\nlocal-hostname: reims-vm\n";

fn write_both_u16(dst: &mut [u8], v: u16) {
    dst[0..2].copy_from_slice(&v.to_le_bytes());
    dst[2..4].copy_from_slice(&v.to_be_bytes());
}

fn write_both_u32(dst: &mut [u8], v: u32) {
    dst[0..4].copy_from_slice(&v.to_le_bytes());
    dst[4..8].copy_from_slice(&v.to_be_bytes());
}

fn write_padded_str(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

/// Recording date/time: 2026-01-01 00:00:00 UTC.
const RECORDING_DATE: [u8; 7] = [126, 1, 1, 0, 0, 0, 0];

fn build_dir_record(
    extent: u32,
    data_len: u32,
    flags: u8,
    file_id: &[u8],
    system_use: &[u8],
) -> Vec<u8> {
    let id_len = file_id.len();
    let pad = usize::from(id_len.is_multiple_of(2));
    let mut rec_len = 33 + id_len + pad + system_use.len();
    if !rec_len.is_multiple_of(2) {
        rec_len += 1;
    }
    assert!(
        rec_len <= 254,
        "ISO-9660 directory record exceeds 254 bytes"
    );

    let mut rec = vec![0u8; rec_len];
    rec[0] = rec_len as u8;
    rec[1] = 0; // Extended attribute record length
    write_both_u32(&mut rec[2..10], extent);
    write_both_u32(&mut rec[10..18], data_len);
    rec[18..25].copy_from_slice(&RECORDING_DATE);
    rec[25] = flags;
    rec[26] = 0; // File unit size
    rec[27] = 0; // Interleave gap size
    write_both_u16(&mut rec[28..32], 1); // Volume sequence number
    rec[32] = id_len as u8;
    rec[33..33 + id_len].copy_from_slice(file_id);

    let su_off = 33 + id_len + pad;
    rec[su_off..su_off + system_use.len()].copy_from_slice(system_use);
    rec
}

fn build_rock_ridge_nm(name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let mut su = Vec::with_capacity(5 + bytes.len());
    su.extend_from_slice(b"NM");
    su.push((5 + bytes.len()) as u8);
    su.push(1); // version
    su.push(0); // flags
    su.extend_from_slice(bytes);
    su
}

fn to_iso_file_id(name: &str) -> Vec<u8> {
    let mut id = Vec::with_capacity(name.len() + 2);
    for b in name.bytes() {
        let up = b.to_ascii_uppercase();
        if up.is_ascii_uppercase() || up.is_ascii_digit() || up == b'_' || up == b'-' || up == b'.'
        {
            id.push(up);
        } else {
            id.push(b'_');
        }
    }
    id.extend_from_slice(b";1");
    id
}

/// Builds a read-only ISO-9660 image with volume label `CIDATA` containing the provided
/// `(filename, contents)` entries in the root directory.
///
/// The returned buffer length is always a non-zero multiple of 2048 bytes (and therefore a
/// valid 512-byte sector-aligned `virtio-blk` image).
pub fn build_cidata_iso(files: &[(&str, &[u8])]) -> Result<Vec<u8>, String> {
    let mut sorted: Vec<(&str, &[u8])> = files.to_vec();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    // Allocate extents for each non-empty file starting at SECTOR_DATA_START.
    let mut next_sector = SECTOR_DATA_START;
    let mut placements: Vec<(&str, &[u8], u32)> = Vec::with_capacity(sorted.len());
    for (name, data) in sorted {
        if name.is_empty() || name.len() > 64 || name.contains('/') || name.contains('\\') {
            return Err(format!("invalid CIDATA entry name: {name:?}"));
        }
        if data.len() > u32::MAX as usize {
            return Err(format!("CIDATA entry {name:?} exceeds 4 GiB"));
        }
        let extent = if data.is_empty() { 0 } else { next_sector };
        let sectors = data.len().div_ceil(ISO_SECTOR_SIZE) as u32;
        next_sector = next_sector
            .checked_add(sectors)
            .ok_or_else(|| "CIDATA ISO sector count overflow".to_owned())?;
        placements.push((name, data, extent));
    }

    let total_sectors = next_sector;
    let mut img = vec![0u8; (total_sectors as usize) * ISO_SECTOR_SIZE];

    // Sector 20: Root Directory ('.', '..', plus sorted file entries).
    let mut root_dir = [0u8; ISO_SECTOR_SIZE];
    let mut dir_pos = 0usize;

    // SUSP SP (System Use Sharing Protocol Indicator) in '.' enables Rock Ridge NM parsing in Linux isofs.
    let sp_entry: [u8; 7] = [b'S', b'P', 7, 1, 0xBE, 0xEF, 0];
    let dot_rec = build_dir_record(
        SECTOR_ROOT_DIR,
        ISO_SECTOR_SIZE as u32,
        0x02,
        &[0x00],
        &sp_entry,
    );
    let dotdot_rec = build_dir_record(SECTOR_ROOT_DIR, ISO_SECTOR_SIZE as u32, 0x02, &[0x01], &[]);

    root_dir[dir_pos..dir_pos + dot_rec.len()].copy_from_slice(&dot_rec);
    dir_pos += dot_rec.len();
    root_dir[dir_pos..dir_pos + dotdot_rec.len()].copy_from_slice(&dotdot_rec);
    dir_pos += dotdot_rec.len();

    for &(name, data, extent) in &placements {
        let iso_id = to_iso_file_id(name);
        let nm = build_rock_ridge_nm(name);
        let rec = build_dir_record(extent, data.len() as u32, 0x00, &iso_id, &nm);
        if dir_pos + rec.len() > ISO_SECTOR_SIZE {
            return Err("CIDATA root directory exceeds single 2048-byte sector".to_owned());
        }
        root_dir[dir_pos..dir_pos + rec.len()].copy_from_slice(&rec);
        dir_pos += rec.len();
    }

    let root_off = (SECTOR_ROOT_DIR as usize) * ISO_SECTOR_SIZE;
    img[root_off..root_off + ISO_SECTOR_SIZE].copy_from_slice(&root_dir);

    // Sector 18: Type-L Path Table (little-endian), 10 bytes.
    let mut path_l = [0u8; 10];
    path_l[0] = 1; // dir id length
    path_l[1] = 0; // ext attr len
    path_l[2..6].copy_from_slice(&SECTOR_ROOT_DIR.to_le_bytes());
    path_l[6..8].copy_from_slice(&1u16.to_le_bytes()); // parent = root (1)
    path_l[8] = 0x00;
    path_l[9] = 0x00;
    let pl_off = (SECTOR_PATH_TABLE_L as usize) * ISO_SECTOR_SIZE;
    img[pl_off..pl_off + path_l.len()].copy_from_slice(&path_l);

    // Sector 19: Type-M Path Table (big-endian), 10 bytes.
    let mut path_m = [0u8; 10];
    path_m[0] = 1;
    path_m[1] = 0;
    path_m[2..6].copy_from_slice(&SECTOR_ROOT_DIR.to_be_bytes());
    path_m[6..8].copy_from_slice(&1u16.to_be_bytes());
    path_m[8] = 0x00;
    path_m[9] = 0x00;
    let pm_off = (SECTOR_PATH_TABLE_M as usize) * ISO_SECTOR_SIZE;
    img[pm_off..pm_off + path_m.len()].copy_from_slice(&path_m);

    // Sector 16: Primary Volume Descriptor (PVD).
    let pvd_off = (SECTOR_PVD as usize) * ISO_SECTOR_SIZE;
    let pvd = &mut img[pvd_off..pvd_off + ISO_SECTOR_SIZE];
    pvd[0] = 1; // Primary Volume Descriptor
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1; // Version
    write_padded_str(&mut pvd[8..40], "LINUX");
    write_padded_str(&mut pvd[40..72], "CIDATA");
    write_both_u32(&mut pvd[80..88], total_sectors);
    write_both_u16(&mut pvd[120..124], 1); // Volume Set Size
    write_both_u16(&mut pvd[124..128], 1); // Volume Sequence Number
    write_both_u16(&mut pvd[128..132], ISO_SECTOR_SIZE as u16); // Logical Block Size
    write_both_u32(&mut pvd[132..140], path_l.len() as u32); // Path Table Size
    pvd[140..144].copy_from_slice(&SECTOR_PATH_TABLE_L.to_le_bytes());
    pvd[148..152].copy_from_slice(&SECTOR_PATH_TABLE_M.to_be_bytes());
    // Root Directory Record (34 bytes at offset 156..190, without system use)
    let pvd_root = build_dir_record(SECTOR_ROOT_DIR, ISO_SECTOR_SIZE as u32, 0x02, &[0x00], &[]);
    debug_assert_eq!(pvd_root.len(), 34);
    pvd[156..190].copy_from_slice(&pvd_root);
    write_padded_str(&mut pvd[190..318], ""); // Volume Set Identifier
    write_padded_str(&mut pvd[318..446], "REIMS-VMM"); // Publisher Identifier
    write_padded_str(&mut pvd[446..574], "REIMS-VMM"); // Data Preparer
    write_padded_str(&mut pvd[574..702], "NOCLOUD CIDATA"); // Application
    pvd[881] = 1; // File Structure Version

    // Sector 17: Volume Descriptor Set Terminator.
    let term_off = (SECTOR_TERMINATOR as usize) * ISO_SECTOR_SIZE;
    let term = &mut img[term_off..term_off + ISO_SECTOR_SIZE];
    term[0] = 0xFF;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;

    // Sectors 21..N: File payloads.
    for &(_name, data, extent) in &placements {
        if !data.is_empty() {
            let off = (extent as usize) * ISO_SECTOR_SIZE;
            img[off..off + data.len()].copy_from_slice(data);
        }
    }

    Ok(img)
}

/// Convenience helper building a NoCloud `CIDATA` ISO image from `user-data`, `meta-data`,
/// and optional `network-config`.
pub fn build_nocloud_seed(
    user_data: &[u8],
    meta_data: &[u8],
    network_config: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut entries: Vec<(&str, &[u8])> = vec![("meta-data", meta_data), ("user-data", user_data)];
    if let Some(nc) = network_config {
        entries.push(("network-config", nc));
    }
    build_cidata_iso(&entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_iso9660_cidata_with_meta_and_user_data() {
        let user = b"#cloud-config\nhostname: test-vm\n";
        let meta = b"instance-id: iid-1\nlocal-hostname: test-vm\n";
        let iso = build_nocloud_seed(user, meta, None).unwrap();

        // Sector-aligned to both 2048 and 512 bytes.
        assert_eq!(iso.len() % ISO_SECTOR_SIZE, 0);
        assert_eq!(iso.len() % 512, 0);

        // Verify Primary Volume Descriptor at sector 16.
        let pvd = &iso[16 * ISO_SECTOR_SIZE..17 * ISO_SECTOR_SIZE];
        assert_eq!(pvd[0], 1);
        assert_eq!(&pvd[1..6], b"CD001");
        assert_eq!(&pvd[40..46], b"CIDATA");
        assert!(pvd[46..72].iter().all(|&b| b == b' '));
        let total_sectors = u32::from_le_bytes(pvd[80..84].try_into().unwrap());
        assert_eq!((total_sectors as usize) * ISO_SECTOR_SIZE, iso.len());
        assert_eq!(u16::from_le_bytes(pvd[128..130].try_into().unwrap()), 2048);

        // Verify Terminator at sector 17.
        let term = &iso[17 * ISO_SECTOR_SIZE..18 * ISO_SECTOR_SIZE];
        assert_eq!(term[0], 0xFF);
        assert_eq!(&term[1..6], b"CD001");

        // Parse root directory at sector 20 and verify meta-data and user-data records + payloads.
        let root = &iso[20 * ISO_SECTOR_SIZE..21 * ISO_SECTOR_SIZE];
        let mut off = 0usize;
        let mut found: Vec<(String, String, Vec<u8>)> = Vec::new();
        while off < ISO_SECTOR_SIZE && root[off] != 0 {
            let rec_len = usize::from(root[off]);
            let extent = u32::from_le_bytes(root[off + 2..off + 6].try_into().unwrap());
            let data_len = u32::from_le_bytes(root[off + 10..off + 14].try_into().unwrap());
            let flags = root[off + 25];
            let id_len = usize::from(root[off + 32]);
            let id = &root[off + 33..off + 33 + id_len];
            let pad = usize::from(id_len.is_multiple_of(2));
            let su = &root[off + 33 + id_len + pad..off + rec_len];

            if (flags & 0x02) == 0 {
                // Parse Rock Ridge NM alternate name from system use area.
                assert_eq!(&su[0..2], b"NM");
                let nm_len = usize::from(su[2]);
                let nm_name = std::str::from_utf8(&su[5..nm_len]).unwrap().to_owned();
                let iso_name = std::str::from_utf8(id).unwrap().to_owned();
                let data_off = (extent as usize) * ISO_SECTOR_SIZE;
                let payload = iso[data_off..data_off + data_len as usize].to_vec();
                found.push((iso_name, nm_name, payload));
            }
            off += rec_len;
        }

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, "META-DATA;1");
        assert_eq!(found[0].1, "meta-data");
        assert_eq!(found[0].2, meta);
        assert_eq!(found[1].0, "USER-DATA;1");
        assert_eq!(found[1].1, "user-data");
        assert_eq!(found[1].2, user);
    }
}
