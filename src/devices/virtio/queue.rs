//! Split virtqueue implementation (VirtIO specification section 2.7).

use std::sync::atomic::{Ordering, fence};

use crate::memory::GuestRam;

/// Descriptor flag: buffer continues via the `next` field.
pub const VIRTQ_DESC_F_NEXT: u16 = 1 << 0;
/// Descriptor flag: buffer is device-writable (otherwise device-readable).
pub const VIRTQ_DESC_F_WRITE: u16 = 1 << 1;
/// Descriptor flag: buffer holds a table of descriptors (`VIRTIO_F_INDIRECT_DESC`).
pub const VIRTQ_DESC_F_INDIRECT: u16 = 1 << 2;
/// Available ring flag: driver suppresses device used-buffer notifications.
pub const VIRTQ_AVAIL_F_NO_INTERRUPT: u16 = 1 << 0;

const DESC_ENTRY_SIZE: u64 = 16;
/// Upper bound on entries accepted in one indirect table (64 KiB of descriptors). Linux
/// `virtio-gpu` emits one entry per page for vmalloc-backed command buffers, so this must be
/// allowed to exceed the queue size.
const MAX_INDIRECT_ENTRIES: u32 = 4096;

/// One parsed descriptor from a guest split virtqueue descriptor chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub is_write: bool,
}

/// Split virtqueue state managed by a VirtIO transport.
#[derive(Debug, Clone)]
pub struct VirtQueue {
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_table: u64,
    pub avail_ring: u64,
    pub used_ring: u64,
    next_avail: u16,
    used_idx: u16,
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ready: false,
            desc_table: 0,
            avail_ring: 0,
            used_ring: 0,
            next_avail: 0,
            used_idx: 0,
        }
    }

    pub fn reset(&mut self) {
        self.size = self.max_size;
        self.ready = false;
        self.desc_table = 0;
        self.avail_ring = 0;
        self.used_ring = 0;
        self.next_avail = 0;
        self.used_idx = 0;
    }

    pub fn is_valid(&self) -> bool {
        self.ready
            && self.size > 0
            && self.size <= self.max_size
            && self.size.is_power_of_two()
            && self.desc_table != 0
            && self.avail_ring != 0
            && self.used_ring != 0
    }

    /// Pops the next available descriptor chain from the guest's available ring, if any.
    pub fn pop_chain(&mut self, mem: &GuestRam) -> Option<(u16, Vec<Descriptor>)> {
        if !self.is_valid() {
            return None;
        }
        // Acquire load pairs with guest's Release store to `avail.idx`.
        let avail_idx = mem.load_u16_acquire(self.avail_ring.checked_add(2)?).ok()?;
        if self.next_avail == avail_idx {
            return None;
        }

        let ring_slot = u64::from(self.next_avail % self.size);
        let head = mem
            .read_u16_gpa(self.avail_ring.checked_add(4 + ring_slot * 2)?)
            .ok()?;
        self.next_avail = self.next_avail.wrapping_add(1);

        let mut chain = Vec::with_capacity(4);
        let mut table = self.desc_table;
        let mut table_len = u32::from(self.size);
        let mut in_indirect = false;
        let mut idx = head;
        let mut steps = 0u32;
        loop {
            if u32::from(idx) >= table_len || steps >= table_len {
                // Corrupt descriptor index or cycle — drop chain safely.
                return None;
            }
            let desc_gpa = table.checked_add(u64::from(idx) * DESC_ENTRY_SIZE)?;
            let mut raw = [0u8; 16];
            mem.read_gpa(desc_gpa, &mut raw).ok()?;

            let addr = u64::from_le_bytes(raw[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(raw[8..12].try_into().unwrap());
            let flags = u16::from_le_bytes(raw[12..14].try_into().unwrap());
            let next = u16::from_le_bytes(raw[14..16].try_into().unwrap());

            // Reject descriptor ranges that overflow u64.
            addr.checked_add(u64::from(len))?;

            if (flags & VIRTQ_DESC_F_INDIRECT) != 0 {
                // Nested tables and INDIRECT|NEXT are forbidden by the specification.
                if in_indirect
                    || (flags & VIRTQ_DESC_F_NEXT) != 0
                    || !len.is_multiple_of(DESC_ENTRY_SIZE as u32)
                {
                    return None;
                }
                table = addr;
                table_len = len / DESC_ENTRY_SIZE as u32;
                if table_len > MAX_INDIRECT_ENTRIES {
                    return None;
                }
                in_indirect = true;
                idx = 0;
                steps = 0;
                continue;
            }

            chain.push(Descriptor {
                addr,
                len,
                is_write: (flags & VIRTQ_DESC_F_WRITE) != 0,
            });
            steps += 1;

            if (flags & VIRTQ_DESC_F_NEXT) != 0 {
                idx = next;
            } else {
                break;
            }
        }

        Some((head, chain))
    }

    /// Writes a completed descriptor chain head and `written_len` into the guest's used ring
    /// and publishes `used.idx` with `Release` memory ordering.
    pub fn add_used(&mut self, mem: &GuestRam, head: u16, written_len: u32) -> Result<(), String> {
        if !self.is_valid() {
            return Err("cannot add used entry to invalid virtqueue".to_owned());
        }
        let slot = u64::from(self.used_idx % self.size);
        let elem_gpa = self
            .used_ring
            .checked_add(4 + slot * 8)
            .ok_or_else(|| "used ring address overflow".to_owned())?;
        mem.write_u32_gpa(elem_gpa, u32::from(head))?;
        mem.write_u32_gpa(elem_gpa + 4, written_len)?;

        self.used_idx = self.used_idx.wrapping_add(1);
        fence(Ordering::Release);
        mem.store_u16_release(self.used_ring + 2, self.used_idx)?;
        Ok(())
    }

    /// Checks whether the driver requested notifications (after `SeqCst` fence following `used.idx`).
    pub fn should_notify(&self, mem: &GuestRam) -> bool {
        if !self.is_valid() {
            return false;
        }
        fence(Ordering::SeqCst);
        let avail_flags = mem.read_u16_gpa(self.avail_ring).unwrap_or(0);
        (avail_flags & VIRTQ_AVAIL_F_NO_INTERRUPT) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    fn write_desc(
        mem: &GuestRam,
        table: u64,
        idx: u16,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let gpa = table + u64::from(idx) * 16;
        mem.write_u64_gpa(gpa, addr).unwrap();
        mem.write_u32_gpa(gpa + 8, len).unwrap();
        mem.write_u16_gpa(gpa + 12, flags).unwrap();
        mem.write_u16_gpa(gpa + 14, next).unwrap();
    }

    #[test]
    fn traverses_chained_descriptors_and_updates_used_ring() {
        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let mut q = VirtQueue::new(16);
        q.size = 8;
        q.desc_table = 0x1000;
        q.avail_ring = 0x2000;
        q.used_ring = 0x3000;
        q.ready = true;

        // Build 3-descriptor chain: 0 (RO) -> 2 (WO) -> 5 (WO)
        write_desc(&mem, q.desc_table, 0, 0x4000, 16, VIRTQ_DESC_F_NEXT, 2);
        write_desc(
            &mem,
            q.desc_table,
            2,
            0x5000,
            512,
            VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE,
            5,
        );
        write_desc(&mem, q.desc_table, 5, 0x6000, 1, VIRTQ_DESC_F_WRITE, 0);

        mem.write_u16_gpa(q.avail_ring + 4, 0).unwrap();
        mem.store_u16_release(q.avail_ring + 2, 1).unwrap();

        let (head, chain) = q.pop_chain(&mem).expect("expected descriptor chain");
        assert_eq!(head, 0);
        assert_eq!(
            chain,
            vec![
                Descriptor {
                    addr: 0x4000,
                    len: 16,
                    is_write: false,
                },
                Descriptor {
                    addr: 0x5000,
                    len: 512,
                    is_write: true,
                },
                Descriptor {
                    addr: 0x6000,
                    len: 1,
                    is_write: true,
                },
            ]
        );
        assert!(q.pop_chain(&mem).is_none());

        q.add_used(&mem, head, 513).unwrap();
        assert_eq!(mem.load_u16_acquire(q.used_ring + 2).unwrap(), 1);
        assert_eq!(mem.read_u32_gpa(q.used_ring + 4).unwrap(), 0);
        assert_eq!(mem.read_u32_gpa(q.used_ring + 8).unwrap(), 513);
        assert!(q.should_notify(&mem));

        mem.write_u16_gpa(q.avail_ring, VIRTQ_AVAIL_F_NO_INTERRUPT)
            .unwrap();
        assert!(!q.should_notify(&mem));
    }

    #[test]
    fn follows_indirect_tables_longer_than_the_queue_and_rejects_nesting() {
        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let mut q = VirtQueue::new(4);
        q.desc_table = 0x1000;
        q.avail_ring = 0x2000;
        q.used_ring = 0x3000;
        q.ready = true;

        // Head 1 -> indirect table of 10 entries (more than the 4-entry queue).
        let table = 0x4000u64;
        write_desc(&mem, q.desc_table, 1, table, 160, VIRTQ_DESC_F_INDIRECT, 0);
        for i in 0..10u16 {
            let flags = if i < 9 {
                VIRTQ_DESC_F_NEXT
            } else {
                VIRTQ_DESC_F_WRITE
            };
            let addr = 0x8000 + u64::from(i) * 0x100;
            write_desc(&mem, table, i, addr, 16, flags, i + 1);
        }
        mem.write_u16_gpa(q.avail_ring + 4, 1).unwrap();
        mem.store_u16_release(q.avail_ring + 2, 1).unwrap();
        let (head, chain) = q.pop_chain(&mem).expect("indirect chain");
        assert_eq!(head, 1);
        assert_eq!(chain.len(), 10);
        assert_eq!(chain[9].addr, 0x8900);
        assert!(chain[9].is_write && !chain[8].is_write);

        // An indirect descriptor inside an indirect table is rejected.
        write_desc(&mem, table, 0, 0x5000, 16, VIRTQ_DESC_F_INDIRECT, 0);
        mem.write_u16_gpa(q.avail_ring + 6, 1).unwrap();
        mem.store_u16_release(q.avail_ring + 2, 2).unwrap();
        assert!(q.pop_chain(&mem).is_none());
    }

    #[test]
    fn rejects_cyclic_or_overflowing_descriptor_chain() {
        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();
        let mut q = VirtQueue::new(4);
        q.size = 4;
        q.desc_table = 0x1000;
        q.avail_ring = 0x2000;
        q.used_ring = 0x3000;
        q.ready = true;

        write_desc(&mem, q.desc_table, 0, 0x4000, 16, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, q.desc_table, 1, 0x4100, 16, VIRTQ_DESC_F_NEXT, 0);
        mem.write_u16_gpa(q.avail_ring + 4, 0).unwrap();
        mem.store_u16_release(q.avail_ring + 2, 1).unwrap();
        assert!(q.pop_chain(&mem).is_none());

        // Overflowing descriptor addr + len
        write_desc(&mem, q.desc_table, 2, u64::MAX - 8, 32, 0, 0);
        mem.write_u16_gpa(q.avail_ring + 6, 2).unwrap();
        mem.store_u16_release(q.avail_ring + 2, 2).unwrap();
        assert!(q.pop_chain(&mem).is_none());
    }
}
