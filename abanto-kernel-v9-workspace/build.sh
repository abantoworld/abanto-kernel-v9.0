#!/usr/bin/env bash
set -euo pipefail

mkdir -p dist

TARGETS=(
  "targets/x86_64-abanto.json:x86_64"
  "targets/aarch64-abanto.json:aarch64"
  "targets/riscv64-abanto.json:riscv64"
)

if command -v cargo >/dev/null 2>&1; then
  for entry in "${TARGETS[@]}"; do
    spec="${entry%%:*}"
    arch="${entry##*:}"
    echo "[AK9] Building Limine ELF64 kernel binary for ${arch}..."
    cargo build --release       -Z json-target-spec       -Z build-std=core       -Z build-std-features=compiler-builtins-mem       --target "${spec}"       -p abanto-kernel --bin abanto-kernel

    cp "target/${arch}-abanto/release/abanto-kernel" "dist/abanto-kernel-${arch}.akb"

    echo "[AK9] Building independent Ring-3 modules for ${arch}..."
    cargo build --release       -Z json-target-spec       -Z build-std=core       -Z build-std-features=compiler-builtins-mem       --target "${spec}"       -p abanto-os -p abanto-drivers -p asutra-gui

    cp "target/${arch}-abanto/release/libabanto_os.a" "dist/abanto-os-${arch}.aos"
    cp "target/${arch}-abanto/release/libabanto_drivers.a" "dist/abanto-drivers-${arch}.adm"
    cp "target/${arch}-abanto/release/libasutra_gui.a" "dist/asutra-gui-${arch}.aui"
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
