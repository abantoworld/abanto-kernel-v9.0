//! Zero-Heap Ring-3 Network Stack (Ethernet/ARP/IPv4/UDP framing rings).

use abanto_abi::SpscRing;

pub const MAX_FRAME_BYTES: usize = 1536;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct NetFrame {
    pub len: u16,
    pub _pad: [u8; 6],
    pub data: [u8; MAX_FRAME_BYTES],
}

impl NetFrame {
    pub const fn empty() -> Self {
        Self { len: 0, _pad: [0; 6], data: [0; MAX_FRAME_BYTES] }
    }
}

pub static RX_QUEUE: SpscRing<NetFrame, 16> = SpscRing::new();
pub static TX_QUEUE: SpscRing<NetFrame, 16> = SpscRing::new();

pub fn init() {
    while RX_QUEUE.pop().is_some() {}
    while TX_QUEUE.pop().is_some() {}
}

pub fn submit_tx_frame(frame: NetFrame) -> bool {
    TX_QUEUE.push(frame).is_ok()
}

pub fn poll_rx_frame() -> Option<NetFrame> {
    RX_QUEUE.pop()
}
