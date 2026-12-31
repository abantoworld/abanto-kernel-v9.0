#!/usr/bin/env bash
set -euo pipefail

mkdir -p dist

TARGETS=(
  "targets/x86_64-abanto.json:x86_64:linker/abanto_module.ld"
  "targets/aarch64-abanto.json:aarch64:linker/abanto_module_arm64.ld"
  "targets/riscv64-abanto.json:riscv64:linker/abanto_module_rv64.ld"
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
    IFS=':' read -r spec arch mod_ld <<< "${entry}"
    echo "[AK9] Building UI-free Limine ELF64 PIE kernel binary for ${arch}..."
    cargo build --release       -Z json-target-spec       -Z build-std=core       -Z build-std-features=compiler-builtins-mem       --target "${spec}"       -p abanto-kernel --bin abanto-kernel

    cp "target/${arch}-abanto/release/abanto-kernel" "dist/abanto-kernel-${arch}.akb"

    echo "[AK9] Building independent Ring-3 modules for ${arch}..."
    cargo build --release       -Z json-target-spec       -Z build-std=core       -Z build-std-features=compiler-builtins-mem       --target "${spec}"       -p abanto-os -p abanto-drivers -p asutra-gui

    cp "target/${arch}-abanto/release/libabanto_os.a" "dist/abanto-os-${arch}.aos"
    cp "target/${arch}-abanto/release/libabanto_drivers.a" "dist/abanto-drivers-${arch}.adm"

    echo "[AK9] Linking standalone ELF64 PIE GUI module (asutra-gui-${arch}.aui)..."
    "${RUST_LLD}" -flavor gnu       -T "${mod_ld}"       -z max-page-size=0x1000       --pie --no-dynamic-linker --gc-sections       -u asutra_gui_abi_entry       "target/${arch}-abanto/release/libasutra_gui.a"       -o "dist/asutra-gui-${arch}.aui"
  done

  cp "dist/abanto-kernel-x86_64.akb" "dist/abanto-kernel.akb"
  cp "dist/abanto-os-x86_64.aos" "dist/abanto-os.aos"
  cp "dist/abanto-drivers-x86_64.adm" "dist/abanto-drivers.adm"
  cp "dist/asutra-gui-x86_64.aui" "dist/asutra-gui.aui"
else
  echo "[AK9] cargo not found; running static audit and image packaging only."
fi

python3 tools/pack_image.py --out dist/abanto-v9-uefi.img
echo "[AK9] Done: dist/abanto-v9-uefi.img"
