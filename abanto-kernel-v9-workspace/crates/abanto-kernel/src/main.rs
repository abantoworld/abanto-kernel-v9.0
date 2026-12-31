#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Real ELF64 kernel executable entry point linked via `rust-lld` and
//! `linker/abanto_universal*.ld` for the Limine Boot Protocol.

use abanto_kernel::hal;
use core::panic::PanicInfo;

pub use abanto_kernel::bootstrap::{
    abanto_limine_entry, abanto_uefi_entry, AKB9_IMAGE_HEADER, LIMINE_BASE_REV, LIMINE_DTB_REQ,
    LIMINE_FB_REQ, LIMINE_HHDM_REQ, LIMINE_MEMMAP_REQ, LIMINE_MODULE_REQ, LIMINE_REQ_END,
    LIMINE_REQ_START, LIMINE_RSDP_REQ,
};

#[panic_handler]
fn abanto_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        hal::cpu_relax_wait();
    }
}
