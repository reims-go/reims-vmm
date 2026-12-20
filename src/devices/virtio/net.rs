//! VirtIO network device (`virtio-net`, Device ID 1, MMIO v2) backed by the user-mode stack.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::devices::virtio::mmio::VirtioMmioTransport;
use crate::devices::virtio::queue::Descriptor;
use crate::devices::virtio::{VIRTIO_F_VERSION_1, VIRTIO_ID_NET, VirtioDevice};
use crate::memory::GuestRam;

const QUEUE_RX: usize = 0;
const QUEUE_TX: usize = 1;
const QUEUE_SIZE: u16 = 256;

/// VirtIO-net feature bits (spec section 5.1.3).
pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;
pub const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

/// VirtIO-net link status bit (spec section 5.1.4).
const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// Standard `virtio_net_hdr_v1` length in bytes (mandatory under `VIRTIO_F_VERSION_1`).
pub const VIRTIO_NET_HDR_V1_LEN: usize = 12;

/// Maximum Ethernet frame size accepted on TX (including VLAN margin).
const MAX_FRAME_BYTES: usize = 2048;

/// Bounded host-to-guest RX buffer depth (applied with backpressure).
const MAX_RX_PENDING: usize = 256;

/// Bounded guest-to-host TX channel depth.
const TX_CHANNEL_CAPACITY: usize = 256;

/// Shared bounded queue holding host-to-guest Ethernet frames pending RX delivery.
pub type RxPendingQueue = Arc<Mutex<VecDeque<Vec<u8>>>>;

/// Handle used by the background network worker thread to deliver incoming Ethernet frames
/// into the guest RX virtqueue with backpressure and IOAPIC IRQ signaling.
pub struct VirtioNetRxDeliverer {
    rx_pending: RxPendingQueue,
    transport: Arc<Mutex<VirtioMmioTransport>>,
    stop: Arc<AtomicBool>,
}

impl VirtioNetRxDeliverer {
    pub fn new(
        rx_pending: RxPendingQueue,
        transport: Arc<Mutex<VirtioMmioTransport>>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            rx_pending,
            transport,
            stop,
        }
    }

    /// Buffers an Ethernet frame for delivery to the guest and triggers `drain_rx_queue(0)`.
    /// Applies bounded backpressure if `rx_pending` is temporarily full.
    pub fn deliver(&self, frame: Vec<u8>) {
        let mut attempts = 0u32;
        loop {
            {
                let mut q = self.rx_pending.lock().unwrap();
                if q.len() < MAX_RX_PENDING {
                    q.push_back(frame);
                    break;
                }
            }
            // Ask transport to drain any descriptors the guest may have posted.
            self.transport.lock().unwrap().drain_rx_queue(QUEUE_RX);
            if self.stop.load(Ordering::Acquire) || attempts >= 50 {
                // Bounded backpressure window elapsed without guest draining RX ring.
                return;
            }
            attempts += 1;
            std::thread::sleep(Duration::from_millis(1));
        }

        self.transport.lock().unwrap().drain_rx_queue(QUEUE_RX);
    }
}

/// VirtIO 1.1+ network device (`virtio-net`, Device ID 1) with 2 queues (RX=0, TX=1).
pub struct VirtioNet {
    config: [u8; 8],
    tx_sender: SyncSender<Vec<u8>>,
    rx_pending: RxPendingQueue,
    tx_scratch: Vec<u8>,
}

impl VirtioNet {
    /// Creates a `VirtioNet` device along with:
    /// - the guest-TX `Receiver<Vec<u8>>` consumed by the network worker thread, and
    /// - the shared `rx_pending` queue used by [`VirtioNetRxDeliverer`].
    pub fn new(mac: [u8; 6]) -> (Self, Receiver<Vec<u8>>, RxPendingQueue) {
        let (tx_sender, tx_receiver) = mpsc::sync_channel(TX_CHANNEL_CAPACITY);
        let rx_pending = Arc::new(Mutex::new(VecDeque::with_capacity(64)));

        let mut config = [0u8; 8];
        config[0..6].copy_from_slice(&mac);
        config[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());

        let dev = Self {
            config,
            tx_sender,
            rx_pending: Arc::clone(&rx_pending),
            tx_scratch: Vec::with_capacity(VIRTIO_NET_HDR_V1_LEN + MAX_FRAME_BYTES),
        };
        (dev, tx_receiver, rx_pending)
    }
}

impl VirtioDevice for VirtioNet {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = self.config.get(idx).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn process_chain(&mut self, queue_idx: usize, chain: &[Descriptor], mem: &GuestRam) -> u32 {
        if queue_idx != QUEUE_TX {
            return 0;
        }

        self.tx_scratch.clear();
        let cap = VIRTIO_NET_HDR_V1_LEN + MAX_FRAME_BYTES;
        for desc in chain {
            if desc.is_write || desc.len == 0 {
                continue;
            }
            let remaining = cap.saturating_sub(self.tx_scratch.len());
            if remaining == 0 {
                break;
            }
            let take = (desc.len as usize).min(remaining);
            let old_len = self.tx_scratch.len();
            self.tx_scratch.resize(old_len + take, 0);
            if mem
                .read_gpa(desc.addr, &mut self.tx_scratch[old_len..old_len + take])
                .is_err()
            {
                self.tx_scratch.clear();
                return 0;
            }
        }

        if self.tx_scratch.len() > VIRTIO_NET_HDR_V1_LEN {
            let eth_frame = self.tx_scratch[VIRTIO_NET_HDR_V1_LEN..].to_vec();
            let _ = self.tx_sender.try_send(eth_frame);
        }
        0
    }

    fn is_rx_queue(&self, queue_idx: usize) -> bool {
        queue_idx == QUEUE_RX
    }

    fn has_pending_rx(&self, queue_idx: usize) -> bool {
        if queue_idx != QUEUE_RX {
            return false;
        }
        !self.rx_pending.lock().unwrap().is_empty()
    }

    fn pop_pending_rx(&mut self, queue_idx: usize) -> Option<Vec<u8>> {
        if queue_idx != QUEUE_RX {
            return None;
        }
        self.rx_pending.lock().unwrap().pop_front()
    }

    fn write_rx_chain(
        &mut self,
        queue_idx: usize,
        payload: &[u8],
        chain: &[Descriptor],
        mem: &GuestRam,
    ) -> u32 {
        if queue_idx != QUEUE_RX {
            return 0;
        }
        let hdr = [0u8; VIRTIO_NET_HDR_V1_LEN];
        let mut src_offset = 0usize;
        let total_len = hdr.len() + payload.len();
        let mut written_total = 0u32;

        for desc in chain {
            if !desc.is_write || desc.len == 0 || src_offset >= total_len {
                continue;
            }
            let mut dst_gpa = desc.addr;
            let mut dst_rem = desc.len as usize;

            // Write remaining header bytes first.
            if src_offset < hdr.len() && dst_rem > 0 {
                let take = (hdr.len() - src_offset).min(dst_rem);
                if mem
                    .write_gpa(dst_gpa, &hdr[src_offset..src_offset + take])
                    .is_err()
                {
                    return written_total;
                }
                src_offset += take;
                dst_gpa += take as u64;
                dst_rem -= take;
                written_total = written_total.saturating_add(take as u32);
            }

            // Write remaining Ethernet frame payload bytes.
            if src_offset >= hdr.len() && src_offset < total_len && dst_rem > 0 {
                let p_off = src_offset - hdr.len();
                let take = (payload.len() - p_off).min(dst_rem);
                if mem
                    .write_gpa(dst_gpa, &payload[p_off..p_off + take])
                    .is_err()
                {
                    return written_total;
                }
                src_offset += take;
                written_total = written_total.saturating_add(take as u32);
            }
        }
        written_total
    }

    fn reset(&mut self) {
        self.rx_pending.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn virtio_net_features_config_and_12byte_header_handling() {
        let mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        let (mut dev, tx_rx, rx_pending) = VirtioNet::new(mac);

        assert_eq!(dev.device_id(), VIRTIO_ID_NET);
        assert_eq!(
            dev.device_features(),
            VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS
        );
        assert_eq!(dev.queue_max_sizes(), &[QUEUE_SIZE, QUEUE_SIZE]);
        assert!(dev.is_rx_queue(QUEUE_RX));
        assert!(!dev.is_rx_queue(QUEUE_TX));

        // Verify config space: MAC + LINK_UP status.
        let mut cfg = [0u8; 8];
        dev.read_config(0, &mut cfg);
        assert_eq!(&cfg[0..6], &mac);
        assert_eq!(u16::from_le_bytes([cfg[6], cfg[7]]), VIRTIO_NET_S_LINK_UP);

        let mem = GuestMemory::new(64 * 1024).unwrap().into_ram();

        // TX: 12-byte header + Ethernet frame split across two descriptors.
        let hdr = [0u8; VIRTIO_NET_HDR_V1_LEN];
        let frame = [0xAAu8; 60];
        mem.write_gpa(0x1000, &hdr).unwrap();
        mem.write_gpa(0x1100, &frame).unwrap();
        let tx_chain = [
            Descriptor {
                addr: 0x1000,
                len: VIRTIO_NET_HDR_V1_LEN as u32,
                is_write: false,
            },
            Descriptor {
                addr: 0x1100,
                len: frame.len() as u32,
                is_write: false,
            },
        ];
        assert_eq!(dev.process_chain(QUEUE_TX, &tx_chain, &mem), 0);
        let sent = tx_rx.try_recv().expect("expected TX frame");
        assert_eq!(sent, frame);

        // RX: enqueue frame, verify 12-byte zero header prepended across split writable buffers.
        let incoming = vec![0x55u8; 42];
        rx_pending.lock().unwrap().push_back(incoming.clone());
        assert!(dev.has_pending_rx(QUEUE_RX));
        let popped = dev.pop_pending_rx(QUEUE_RX).unwrap();
        let rx_chain = [
            Descriptor {
                addr: 0x2000,
                len: 8,
                is_write: true,
            },
            Descriptor {
                addr: 0x2100,
                len: 128,
                is_write: true,
            },
        ];
        let written = dev.write_rx_chain(QUEUE_RX, &popped, &rx_chain, &mem);
        assert_eq!(written as usize, VIRTIO_NET_HDR_V1_LEN + incoming.len());

        let mut p1 = [0xFFu8; 8];
        let mut p2 = [0xFFu8; 46];
        mem.read_gpa(0x2000, &mut p1).unwrap();
        mem.read_gpa(0x2100, &mut p2).unwrap();
        assert_eq!(p1, [0u8; 8]);
        assert_eq!(&p2[0..4], &[0u8; 4]);
        assert_eq!(&p2[4..46], &incoming[..]);
    }
}
