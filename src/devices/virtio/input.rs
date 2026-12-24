//! VirtIO 1.0+ Input devices (`virtio-input`, Device ID 18, VirtIO spec section 5.8):
//! provides `virtio-keyboard` (Linux evdev `EV_KEY`) and `virtio-tablet` (absolute `EV_ABS`
//! pointer + buttons) with host-to-guest injection via `VirtioRxSink`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::devices::virtio::queue::Descriptor;
use crate::devices::virtio::{VIRTIO_F_VERSION_1, VIRTIO_ID_INPUT, VirtioDevice, VirtioRxSink};
use crate::memory::GuestRam;

const QUEUE_EVENT: usize = 0;
const QUEUE_STATUS: usize = 1;
const QUEUE_SIZE: u16 = 256;
const MAX_PENDING_EVENTS: usize = 512;

// VirtIO input config selectors (spec 5.8.2)
const VIRTIO_INPUT_CFG_UNSET: u8 = 0x00;
const VIRTIO_INPUT_CFG_ID_NAME: u8 = 0x01;
const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;
const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

// Linux evdev event types
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;
pub const REL_WHEEL: u16 = 0x08;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_TOUCH: u16 = 0x14A;

// Linux evdev input properties
const INPUT_PROP_DIRECT: u8 = 0x01;

/// Maximum coordinate value advertised for `virtio-tablet` (`0..=32767`).
pub const TABLET_ABS_MAX: u32 = 32767;

/// Shared queue of 8-byte serialized `virtio_input_event` structs waiting for guest RX.
pub type InputEventQueue = Arc<Mutex<VecDeque<Vec<u8>>>>;

fn encode_event(ev_type: u16, code: u16, value: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(8);
    b.extend_from_slice(&ev_type.to_le_bytes());
    b.extend_from_slice(&code.to_le_bytes());
    b.extend_from_slice(&value.to_le_bytes());
    b
}

/// Host handle for injecting keyboard/pointer events into a live `VirtioInput` device.
pub struct VirtioInputInjector {
    pending: InputEventQueue,
    transport: Arc<dyn VirtioRxSink>,
    last_buttons: Mutex<u8>,
}

impl VirtioInputInjector {
    pub fn new(pending: InputEventQueue, transport: Arc<dyn VirtioRxSink>) -> Self {
        Self {
            pending,
            transport,
            last_buttons: Mutex::new(0),
        }
    }

    fn push_events(&self, events: &[(u16, u16, u32)]) {
        {
            let mut q = self.pending.lock().unwrap();
            for &(t, c, v) in events {
                if q.len() >= MAX_PENDING_EVENTS {
                    q.pop_front();
                }
                q.push_back(encode_event(t, c, v));
            }
        }
        self.transport.drain_rx_queue(QUEUE_EVENT);
    }

    pub fn send_key(&self, code: u16, pressed: bool) {
        self.push_events(&[(EV_KEY, code, u32::from(pressed)), (EV_SYN, SYN_REPORT, 0)]);
    }

    pub fn send_pointer(&self, x: u32, y: u32, buttons: u8) {
        let cx = x.min(TABLET_ABS_MAX);
        let cy = y.min(TABLET_ABS_MAX);
        let prev = {
            let mut guard = self.last_buttons.lock().unwrap();
            let p = *guard;
            *guard = buttons;
            p
        };
        let mut batch = Vec::with_capacity(7);
        batch.push((EV_ABS, ABS_X, cx));
        batch.push((EV_ABS, ABS_Y, cy));
        let changed = prev ^ buttons;
        if (changed & 1) != 0 {
            let left = u32::from((buttons & 1) != 0);
            batch.push((EV_KEY, BTN_TOUCH, left));
            batch.push((EV_KEY, BTN_LEFT, left));
        }
        if (changed & 2) != 0 {
            batch.push((EV_KEY, BTN_RIGHT, u32::from((buttons & 2) != 0)));
        }
        if (changed & 4) != 0 {
            batch.push((EV_KEY, BTN_MIDDLE, u32::from((buttons & 4) != 0)));
        }
        batch.push((EV_SYN, SYN_REPORT, 0));
        self.push_events(&batch);
    }

    pub fn send_scroll(&self, delta: i32) {
        if delta == 0 {
            return;
        }
        self.push_events(&[(EV_REL, REL_WHEEL, delta as u32), (EV_SYN, SYN_REPORT, 0)]);
    }
}

#[derive(Clone, Copy)]
enum InputKind {
    Keyboard,
    Tablet,
}

/// VirtIO 1.0+ Input device (`virtio-keyboard` or `virtio-tablet`).
pub struct VirtioInput {
    kind: InputKind,
    select: u8,
    subsel: u8,
    pending: InputEventQueue,
}

impl VirtioInput {
    pub fn keyboard() -> (Self, InputEventQueue) {
        let pending = Arc::new(Mutex::new(VecDeque::new()));
        (
            Self {
                kind: InputKind::Keyboard,
                select: VIRTIO_INPUT_CFG_UNSET,
                subsel: 0,
                pending: Arc::clone(&pending),
            },
            pending,
        )
    }

    pub fn tablet() -> (Self, InputEventQueue) {
        let pending = Arc::new(Mutex::new(VecDeque::new()));
        (
            Self {
                kind: InputKind::Tablet,
                select: VIRTIO_INPUT_CFG_UNSET,
                subsel: 0,
                pending: Arc::clone(&pending),
            },
            pending,
        )
    }

    fn build_config_payload(&self) -> Vec<u8> {
        match self.select {
            VIRTIO_INPUT_CFG_ID_NAME => match self.kind {
                InputKind::Keyboard => b"Reims VirtIO Keyboard".to_vec(),
                InputKind::Tablet => b"Reims VirtIO Tablet".to_vec(),
            },
            VIRTIO_INPUT_CFG_ID_SERIAL => match self.kind {
                InputKind::Keyboard => b"reims-kbd-0".to_vec(),
                InputKind::Tablet => b"reims-tablet-0".to_vec(),
            },
            VIRTIO_INPUT_CFG_ID_DEVIDS => {
                // bustype=0x06 (BUS_VIRTUAL), vendor=0x1AF4, product=1/2, version=1
                let product: u16 = match self.kind {
                    InputKind::Keyboard => 1,
                    InputKind::Tablet => 2,
                };
                let mut b = Vec::with_capacity(8);
                b.extend_from_slice(&0x0006u16.to_le_bytes());
                b.extend_from_slice(&0x1AF4u16.to_le_bytes());
                b.extend_from_slice(&product.to_le_bytes());
                b.extend_from_slice(&1u16.to_le_bytes());
                b
            }
            VIRTIO_INPUT_CFG_PROP_BITS => match self.kind {
                InputKind::Keyboard => Vec::new(),
                // Advertise INPUT_PROP_DIRECT so Android InputReader and Linux libinput map
                // ABS_X/ABS_Y (0..32767) directly 1:1 to guest display pixels.
                InputKind::Tablet => vec![1u8 << INPUT_PROP_DIRECT],
            },
            VIRTIO_INPUT_CFG_EV_BITS => match (self.kind, u16::from(self.subsel)) {
                (InputKind::Keyboard, EV_KEY) => {
                    // Enable Linux keycodes 1..=248 (32-byte bitmap)
                    let mut bits = vec![0u8; 32];
                    for code in 1usize..=248 {
                        bits[code / 8] |= 1 << (code % 8);
                    }
                    bits
                }
                (InputKind::Tablet, EV_KEY) => {
                    // Enable BTN_LEFT (0x110), BTN_RIGHT (0x111), BTN_MIDDLE (0x112), BTN_TOUCH (0x14A)
                    let mut bits = vec![0u8; 44];
                    for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_TOUCH] {
                        let c = usize::from(code);
                        bits[c / 8] |= 1 << (c % 8);
                    }
                    bits
                }
                (InputKind::Tablet, EV_REL) => {
                    // Enable REL_WHEEL (0x08 -> byte 1, bit 0)
                    vec![0x00, 0x01]
                }
                (InputKind::Tablet, EV_ABS) => {
                    // Enable ABS_X (0) and ABS_Y (1)
                    vec![0x03]
                }
                _ => Vec::new(),
            },
            VIRTIO_INPUT_CFG_ABS_INFO => match (self.kind, u16::from(self.subsel)) {
                (InputKind::Tablet, ABS_X | ABS_Y) => {
                    // min=0, max=32767, fuzz=0, flat=0, res=0 (5 * u32 = 20 bytes)
                    let mut b = vec![0u8; 20];
                    b[4..8].copy_from_slice(&TABLET_ABS_MAX.to_le_bytes());
                    b
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

impl VirtioDevice for VirtioInput {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let payload = self.build_config_payload();
        let mut cfg = [0u8; 136];
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        cfg[2] = payload.len().min(128) as u8;
        cfg[8..8 + payload.len().min(128)].copy_from_slice(&payload[..payload.len().min(128)]);
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            match offset as usize + i {
                0 => self.select = b,
                1 => self.subsel = b,
                _ => {}
            }
        }
    }

    fn process_chain(&mut self, queue_idx: usize, _chain: &[Descriptor], _mem: &GuestRam) -> u32 {
        // statusq (LED updates from guest) accepted as no-op.
        let _ = queue_idx == QUEUE_STATUS;
        0
    }

    fn is_rx_queue(&self, queue_idx: usize) -> bool {
        queue_idx == QUEUE_EVENT
    }

    fn has_pending_rx(&self, queue_idx: usize) -> bool {
        queue_idx == QUEUE_EVENT && !self.pending.lock().unwrap().is_empty()
    }

    fn pop_pending_rx(&mut self, queue_idx: usize) -> Option<Vec<u8>> {
        if queue_idx != QUEUE_EVENT {
            return None;
        }
        self.pending.lock().unwrap().pop_front()
    }

    fn write_rx_chain(
        &mut self,
        queue_idx: usize,
        payload: &[u8],
        chain: &[Descriptor],
        mem: &GuestRam,
    ) -> u32 {
        if queue_idx != QUEUE_EVENT {
            return 0;
        }
        for d in chain {
            if d.is_write && (d.len as usize) >= payload.len() {
                if mem.write_gpa(d.addr, payload).is_ok() {
                    return payload.len() as u32;
                }
                break;
            }
        }
        0
    }

    fn reset(&mut self) {
        self.select = VIRTIO_INPUT_CFG_UNSET;
        self.subsel = 0;
        self.pending.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_input_config_advertises_keyboard_and_tablet_caps() {
        let (mut kbd, _) = VirtioInput::keyboard();
        kbd.write_config(0, &[VIRTIO_INPUT_CFG_ID_NAME, 0]);
        let mut hdr = [0u8; 32];
        kbd.read_config(0, &mut hdr);
        let len = usize::from(hdr[2]);
        assert_eq!(&hdr[8..8 + len], b"Reims VirtIO Keyboard");

        let (mut tab, _) = VirtioInput::tablet();
        tab.write_config(0, &[VIRTIO_INPUT_CFG_ABS_INFO, ABS_X as u8]);
        let mut abs = [0u8; 28];
        tab.read_config(0, &mut abs);
        assert_eq!(abs[2], 20);
        assert_eq!(
            u32::from_le_bytes(abs[12..16].try_into().unwrap()),
            TABLET_ABS_MAX
        );
    }
}
