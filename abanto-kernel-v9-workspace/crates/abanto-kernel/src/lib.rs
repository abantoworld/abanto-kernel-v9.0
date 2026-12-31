#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO-KERNEL v9.0 (abanto-kernel.akb) — Independent Core 01.
//! Zero-heap, zero-prior-knowledge, capability-based multi-ISA Ring-0 kernel.

pub mod bootstrap;
pub mod capability;
pub mod discovery;
pub mod hal;
pub mod hotplug;
pub mod ipc;
pub mod memory;
pub mod profile;
pub mod scheduler;

use core::panic::PanicInfo;

#[cfg(not(test))]
#[panic_handler]
fn abanto_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        hal::cpu_relax_wait();
    }
}
