//! Minimal 16550A UART (COM1 at 0x3F8..0x3FF) with FIFO, loopback probe support,
//! and IRQ 4 signaling.

use std::collections::VecDeque;

pub const COM1_BASE: u16 = 0x03F8;
pub const COM1_END: u16 = 0x03FF;
pub const COM1_IRQ: u8 = 4;

const IER_RDI: u8 = 1 << 0; // Received Data Available
const IER_THRI: u8 = 1 << 1; // Transmitter Holding Register Empty

const IIR_NO_INT: u8 = 0x01;
const IIR_THRI: u8 = 0x02;
const IIR_RDI: u8 = 0x04;
const IIR_FIFO_ENABLED: u8 = 0xC0;

const LCR_DLAB: u8 = 1 << 7;

const MCR_DTR: u8 = 1 << 0;
const MCR_RTS: u8 = 1 << 1;
const MCR_OUT1: u8 = 1 << 2;
const MCR_OUT2: u8 = 1 << 3;
const MCR_LOOP: u8 = 1 << 4;

const LSR_DR: u8 = 1 << 0;
const LSR_THRE: u8 = 1 << 5;
const LSR_TEMT: u8 = 1 << 6;

const MSR_CTS: u8 = 1 << 4;
const MSR_DSR: u8 = 1 << 5;
const MSR_RI: u8 = 1 << 6;
const MSR_DCD: u8 = 1 << 7;

pub type TxSink = Box<dyn FnMut(&[u8]) + Send>;

pub struct Serial16550 {
    ier: u8,
    fcr: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    rx_queue: VecDeque<u8>,
    thri_pending: bool,
    tx_sink: TxSink,
}

impl Serial16550 {
    pub fn new(tx_sink: TxSink) -> Self {
        Self {
            ier: 0,
            fcr: 0,
            lcr: 0x03, // 8N1
            mcr: 0,
            scr: 0,
            dll: 0x01, // 115200 baud divisor
            dlm: 0x00,
            rx_queue: VecDeque::with_capacity(256),
            thri_pending: false,
            tx_sink,
        }
    }

    pub fn irq_pending(&self) -> bool {
        let rx = (self.ier & IER_RDI) != 0 && !self.rx_queue.is_empty();
        let tx = (self.ier & IER_THRI) != 0 && self.thri_pending;
        rx || tx
    }

    /// Enqueues host input bytes into the UART RX buffer.
    /// Returns `true` if COM1 IRQ should be asserted.
    pub fn enqueue_rx(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        // Cap queue to prevent unbounded memory growth if guest isn't reading.
        const MAX_RX: usize = 4096;
        for &b in bytes {
            if self.rx_queue.len() < MAX_RX {
                self.rx_queue.push_back(b);
            }
        }
        (self.ier & IER_RDI) != 0
    }

    /// Reads a COM1 register (`offset` in `0..=7`).
    pub fn read(&mut self, offset: u16) -> u8 {
        match offset {
            0 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dll
                } else {
                    self.rx_queue.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                // IIR: prioritize RDI over THRI per 16550A spec.
                let fifo_bits = if (self.fcr & 0x01) != 0 {
                    IIR_FIFO_ENABLED
                } else {
                    0
                };
                if (self.ier & IER_RDI) != 0 && !self.rx_queue.is_empty() {
                    fifo_bits | IIR_RDI
                } else if (self.ier & IER_THRI) != 0 && self.thri_pending {
                    // Reading IIR clears pending THRI interrupt.
                    self.thri_pending = false;
                    fifo_bits | IIR_THRI
                } else {
                    fifo_bits | IIR_NO_INT
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let mut lsr = LSR_THRE | LSR_TEMT;
                if !self.rx_queue.is_empty() {
                    lsr |= LSR_DR;
                }
                lsr
            }
            6 => {
                if (self.mcr & MCR_LOOP) != 0 {
                    // In loopback mode, MCR outputs feed back into MSR modem status inputs.
                    let mut msr = 0u8;
                    if (self.mcr & MCR_RTS) != 0 {
                        msr |= MSR_CTS;
                    }
                    if (self.mcr & MCR_DTR) != 0 {
                        msr |= MSR_DSR;
                    }
                    if (self.mcr & MCR_OUT1) != 0 {
                        msr |= MSR_RI;
                    }
                    if (self.mcr & MCR_OUT2) != 0 {
                        msr |= MSR_DCD;
                    }
                    msr
                } else {
                    MSR_CTS | MSR_DSR | MSR_DCD
                }
            }
            7 => self.scr,
            _ => 0xFF,
        }
    }

    /// Writes a COM1 register (`offset` in `0..=7`).
    /// Returns `true` if the guest write should raise COM1 IRQ.
    pub fn write(&mut self, offset: u16, value: u8) -> bool {
        match offset {
            0 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dll = value;
                    false
                } else if (self.mcr & MCR_LOOP) != 0 {
                    self.rx_queue.push_back(value);
                    self.thri_pending = true;
                    self.irq_pending()
                } else {
                    (self.tx_sink)(&[value]);
                    self.thri_pending = true;
                    (self.ier & IER_THRI) != 0
                }
            }
            1 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dlm = value;
                    false
                } else {
                    let prev = self.ier;
                    self.ier = value & 0x0F;
                    if (prev & IER_THRI) == 0 && (self.ier & IER_THRI) != 0 {
                        // Enabling THRI while THR is empty immediately triggers THRI.
                        self.thri_pending = true;
                    } else if (self.ier & IER_THRI) == 0 {
                        self.thri_pending = false;
                    }
                    self.irq_pending()
                }
            }
            2 => {
                // FCR
                self.fcr = value;
                if (value & 0x02) != 0 {
                    self.rx_queue.clear();
                }
                false
            }
            3 => {
                self.lcr = value;
                false
            }
            4 => {
                self.mcr = value & 0x1F;
                false
            }
            7 => {
                self.scr = value;
                false
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn serial_tx_rx_and_loopback_work() {
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let out_clone = Arc::clone(&out);
        let mut uart = Serial16550::new(Box::new(move |bytes| {
            out_clone.lock().unwrap().extend_from_slice(bytes);
        }));

        // Enable FIFO & verify IIR advertises 16550A FIFO bits
        uart.write(2, 0x01);
        assert_eq!(uart.read(2), IIR_FIFO_ENABLED | IIR_NO_INT);

        // Scratch register probe
        uart.write(7, 0xA5);
        assert_eq!(uart.read(7), 0xA5);

        // Enabling THRI raises IRQ and reading IIR clears THRI
        assert!(uart.write(1, IER_THRI));
        assert_eq!(uart.read(2), IIR_FIFO_ENABLED | IIR_THRI);
        assert_eq!(uart.read(2), IIR_FIFO_ENABLED | IIR_NO_INT);

        // Writing TX emits to sink and re-raises THRI
        assert!(uart.write(0, b'H'));
        assert!(uart.write(0, b'i'));
        assert_eq!(&*out.lock().unwrap(), b"Hi");

        // Loopback test (used by Linux 8250 autoconfig)
        uart.write(4, MCR_LOOP | MCR_RTS | MCR_OUT2);
        assert_eq!(uart.read(6), MSR_CTS | MSR_DCD);
        uart.write(0, 0x5A);
        assert_eq!(uart.read(0), 0x5A);
        uart.write(4, MCR_DTR | MCR_RTS | MCR_OUT2);

        // Host RX raises RDI when enabled
        uart.write(1, IER_RDI);
        assert!(uart.enqueue_rx(b"x"));
        assert_eq!(uart.read(2), IIR_FIFO_ENABLED | IIR_RDI);
        assert_eq!(uart.read(0), b'x');
        assert_eq!(uart.read(2), IIR_FIFO_ENABLED | IIR_NO_INT);
    }
}
