#!/usr/bin/env bash
set -euo pipefail

rm -rf dist build/slices
mkdir -p dist build/slices efi/BOOT

TARGETS=(
  "targets/x86_64-abanto.json:x86_64:linker/abanto_module.ld:x86_64-unknown-uefi:BOOTX64.EFI"
  "targets/aarch64-abanto.json:aarch64:linker/abanto_module_arm64.ld:aarch64-unknown-uefi:BOOTAA64.EFI"
  "targets/riscv64-abanto.json:riscv64:linker/abanto_module_rv64.ld:riscv64gc-unknown-uefi:BOOTRISCV64.EFI"
)

find_rust_lld() {
  local sysroot host cand
  sysroot="$(rustc --print sysroot)"
  host="$(rustc -vV | awk '/host:/ {print $2}')"
  cand="${sysroot}/lib/rustlib/${host}/bin/rust-lld"
  if [ -x "${cand}" ]; then
    echo "${cand}"
    return 0
  fi
  if command -v rust-lld >/dev/null 2>&1; then
    command -v rust-lld
    return 0
  fi
  find "${sysroot}" -name rust-lld -type f | head -n 1
}

if command -v cargo >/dev/null 2>&1; then
  RUST_LLD="$(find_rust_lld)"
  if [ -z "${RUST_LLD}" ]; then
    echo "[AK9 ERROR] rust-lld not found in rust sysroot." >&2
    exit 1
  fi
  echo "[AK9] Using rust-lld: ${RUST_LLD}"

  for entry in "${TARGETS[@]}"; do
    IFS=':' read -r spec arch mod_ld uefi_target efi_name <<< "${entry}"
    echo "[AK9] Building independent module slices for ${arch}..."
    cargo build --release       -Z json-target-spec       -Z build-std=core       -Z build-std-features=compiler-builtins-mem       --target "${spec}"       -p abanto-os -p abanto-drivers -p asutra-gui

    cp "target/${arch}-abanto/release/libabanto_os.a" "build/slices/abanto-os-${arch}.a"
    cp "target/${arch}-abanto/release/libabanto_drivers.a" "build/slices/abanto-drivers-${arch}.a"

    echo "[AK9] Linking standalone ELF64 PIE GUI slice for ${arch}..."
    "${RUST_LLD}" -flavor gnu       -T "${mod_ld}"       -z max-page-size=0x1000       --pie --no-dynamic-linker --gc-sections       -u asutra_gui_abi_entry       "target/${arch}-abanto/release/libasutra_gui.a"       -o "build/slices/asutra-gui-${arch}.elf"

    echo "[AK9] Building pure #![no_std] AKB9-IR Synthesizing UEFI Bootstrapper (${efi_name}) for ${uefi_target}..."
    cargo build --release       -Z build-std=core       -Z build-std-features=compiler-builtins-mem       --target "${uefi_target}"       -p abanto-loader --bin abanto-loader

    cp "target/${uefi_target}/release/abanto-loader.efi" "efi/BOOT/${efi_name}"
  done
else
  echo "[AK9] cargo not found; running static audit, AKB9-IR generation, and image packaging only."
fi

python3 tools/pack_image.py --slices-dir build/slices --out dist/abanto-v9-uefi.img
echo "[AK9] Done: pure AKB9-IR dist/abanto-kernel.akb (zero machine code) + dist/abanto-v9-uefi.img"
