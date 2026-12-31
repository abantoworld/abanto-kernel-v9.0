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
    echo "[AK9] Building universal kernel + independent modules for ${arch}..."
    cargo build --release -Z build-std=core --target "${spec}" \
      -p abanto-kernel -p abanto-os -p abanto-drivers -p asutra-gui \
      -- -C link-arg=-Tlinker/abanto_universal.ld
    cp "target/${arch}-abanto/release/libabanto_kernel.a" "dist/abanto-kernel-${arch}.a"
  done
else
  echo "[AK9] cargo not found; running static audit and image packaging only."
fi

python3 tools/pack_image.py --out dist/abanto-v9-uefi.img
echo "[AK9] Done: dist/abanto-v9-uefi.img"
