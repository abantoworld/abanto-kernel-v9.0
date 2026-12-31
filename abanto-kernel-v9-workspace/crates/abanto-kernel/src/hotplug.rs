//! Live Hot-Plug Interrupt Monitor & Atomic Hardware Profile Updater.
//! Watches xHCI Port Status Change, PCIe Hot-Plug, Display HPD, and Network PHY Link.
//! On attach: mints fresh `CapabilityToken`, dispatches to `.adm` via SPSC ring,
//! updates `SavedHardwareProfile`, and signals `abanto-os.aos` to execute atomic
//! two-phase write + CRC32 verify + rename at `abanto://system/hardware.profile`.

use crate::{capability, ipc, profile};
use abanto_abi::{
    CapPerm, DeviceClass, HardwareNode, HotPlugEvent, HotPlugKind, IpcMessage, SpscRing,
    MAX_HARDWARE_NODES,
};

pub const OP_ATOMIC_PROFILE_SAVE: u32 = 0x4148_5750; // "AHWP"

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawIrqHotPlug {
    pub kind: HotPlugKind,
    pub attached: u8,
    pub port_id: u16,
    pub class: DeviceClass,
    pub mmio_base: u64,
    pub mmio_size: u64,
    pub irq_vector: u32,
}

static PENDING_IRQS: SpscRing<RawIrqHotPlug, 32> = SpscRing::new();

pub fn init_monitor() {
    while PENDING_IRQS.pop().is_some() {}
}

/// Called from Ring-0 IRQ handler when firmware/hardware raises a hot-plug interrupt.
pub fn submit_hotplug_irq(ev: RawIrqHotPlug) -> bool {
    PENDING_IRQS.push(ev).is_ok()
}

/// Drains pending hot-plug events, mints capabilities, dispatches to drivers, and
/// queues atomic profile persistence to `abanto://system/hardware.profile`.
pub fn poll_and_dispatch() {
    while let Some(raw) = PENDING_IRQS.pop() {
        let mut minted = abanto_abi::CapabilityToken::empty();
        let updated = profile::commit_node_update(|prof| {
            if raw.attached != 0 {
                if (prof.node_count as usize) < MAX_HARDWARE_NODES {
                    let idx = prof.node_count as usize;
                    let tok = capability::mint_for_node(
                        idx as u16,
                        raw.class,
                        raw.mmio_base,
                        raw.mmio_size,
                        raw.irq_vector,
                        CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT,
                    );
                    let mut node = HardwareNode::empty();
                    node.logical_class = raw.class;
                    node.present = 1;
                    node.port_id = raw.port_id;
                    node.irq_vector = raw.irq_vector;
                    node.cap = tok;
                    prof.nodes[idx] = node;
                    prof.node_count += 1;
                    minted = tok;
                }
            } else {
                let mut i = 0;
                while i < prof.node_count as usize {
                    if prof.nodes[i].port_id == raw.port_id && prof.nodes[i].present != 0 {
                        let _ = capability::revoke(prof.nodes[i].cap.slot_id);
                        prof.nodes[i].present = 0;
                        break;
                    }
                    i += 1;
                }
            }
        });

        let ev = HotPlugEvent {
            kind: raw.kind,
            attached: raw.attached,
            port_id: raw.port_id,
            generation: updated.generation,
            token: minted,
        };
        let _ = ipc::DRIVER_HOTPLUG_RING.push(ev);

        if profile::take_persist_dirty() {
            let mut msg = IpcMessage::empty();
            msg.opcode = OP_ATOMIC_PROFILE_SAVE;
            msg.src_pid = 0;
            msg.dst_pid = 1;
            msg.cap_slot = minted.slot_id;
            msg.token = minted;
            msg.payload = [updated.generation as u64, updated.crc32 as u64, updated.node_count as u64];
            let _ = ipc::OS_PERSIST_RING.push(msg);
        }
    }
}
