#!/usr/bin/env bash
set -euo pipefail

rm -rf dist images build/slices
mkdir -p dist dist/driver dist/app build/slices efi/BOOT images

TARGETS=(
  "targets/x86_64-abanto.json:x86_64:linker/abanto_module.ld:x86_64-unknown-uefi:BOOTX64.EFI"
  "targets/aarch64-abanto.json:aarch64:linker/abanto_module_arm64.ld:aarch64-unknown-uefi:BOOTAA64.EFI"
  "targets/riscv64-abanto.json:riscv64:linker/abanto_module_rv64.ld:targets/riscv64-abanto-loader.json:BOOTRISCV64.EFI"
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
    cargo build --release \
      -Z json-target-spec \
      -Z build-std=core \
      -Z build-std-features=compiler-builtins-mem \
      --target "${spec}" \
      -p abanto-os -p abanto-drivers -p asutra-gui \
      -p abanto-drv-hybrid-input \
      -p abanto-drv-usb-xhci-hid -p abanto-drv-ps2-i8042 -p abanto-drv-i2c-touchpad \
      -p abanto-drv-storage-nvme-ahci -p abanto-drv-net-eth-wifi \
      -p abanto-drv-audio-hda -p abanto-drv-gpu-display \
      -p abanto-app-terminal -p abanto-app-firefox -p abanto-app-filemanager -p abanto-app-settings

    echo "[AK9] Linking standalone ELF64 PIE slices (OS + Drivers + GUI + Apps) for ${arch}..."
    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_os_abi_entry -u abanto_os_abi_entry \
      "target/${arch}-abanto/release/libabanto_os.a" \
      -o "build/slices/abanto-os-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drivers_abi_entry -u abanto_drivers_abi_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drivers.a" \
      -o "build/slices/abanto-drivers-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e asutra_gui_abi_entry -u asutra_gui_abi_entry \
      "target/${arch}-abanto/release/libasutra_gui.a" \
      -o "build/slices/asutra-gui-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_hybrid_input_entry -u abanto_drv_hybrid_input_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_hybrid_input.a" \
      -o "build/slices/hybrid-input-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_usb_xhci_hid_entry -u abanto_drv_usb_xhci_hid_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_usb_xhci_hid.a" \
      -o "build/slices/usb-xhci-hid-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_ps2_i8042_entry -u abanto_drv_ps2_i8042_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_ps2_i8042.a" \
      -o "build/slices/ps2-i8042-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_i2c_touchpad_entry -u abanto_drv_i2c_touchpad_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_i2c_touchpad.a" \
      -o "build/slices/i2c-touchpad-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_storage_entry -u abanto_drv_storage_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_storage_nvme_ahci.a" \
      -o "build/slices/storage-nvme-ahci-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_net_entry -u abanto_drv_net_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_net_eth_wifi.a" \
      -o "build/slices/net-eth-wifi-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_audio_entry -u abanto_drv_audio_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_audio_hda.a" \
      -o "build/slices/audio-hda-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_drv_gpu_display_entry -u abanto_drv_gpu_display_entry -u adm_module_init -u adm_device_detach \
      "target/${arch}-abanto/release/libabanto_drv_gpu_display.a" \
      -o "build/slices/gpu-display-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_app_terminal_entry -u abanto_app_terminal_entry \
      "target/${arch}-abanto/release/libabanto_app_terminal.a" \
      -o "build/slices/terminal-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_app_firefox_entry -u abanto_app_firefox_entry \
      "target/${arch}-abanto/release/libabanto_app_firefox.a" \
      -o "build/slices/firefox-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_app_filemanager_entry -u abanto_app_filemanager_entry \
      "target/${arch}-abanto/release/libabanto_app_filemanager.a" \
      -o "build/slices/filemanager-${arch}.elf"

    "${RUST_LLD}" -flavor gnu \
      -T "${mod_ld}" \
      -z max-page-size=0x1000 \
      --pie --no-dynamic-linker --gc-sections \
      -e abanto_app_settings_entry -u abanto_app_settings_entry \
      "target/${arch}-abanto/release/libabanto_app_settings.a" \
      -o "build/slices/settings-${arch}.elf"

    echo "[AK9] Building pure #![no_std] AKB9-IR Synthesizing UEFI Bootstrapper (${efi_name}) for ${uefi_target}..."
    rm -f "efi/BOOT/${efi_name}"
    touch crates/abanto-loader/src/main.rs crates/abanto-loader/src/scan.rs
    if [ "${arch}" = "riscv64" ]; then
      rm -f "target/riscv64-abanto-loader/release/abanto-loader"
      cargo build --release \
        -Z json-target-spec \
        -Z build-std=core \
        -Z build-std-features=compiler-builtins-mem \
        --target "${uefi_target}" \
        -p abanto-loader --bin abanto-loader
      python3 tools/elf2efi_rv64.py "target/riscv64-abanto-loader/release/abanto-loader" "efi/BOOT/${efi_name}"
    else
      rm -f "target/${uefi_target}/release/abanto-loader.efi"
      cargo build --release \
        -Z build-std=core \
        -Z build-std-features=compiler-builtins-mem \
        --target "${uefi_target}" \
        -p abanto-loader --bin abanto-loader
      cp -f "target/${uefi_target}/release/abanto-loader.efi" "efi/BOOT/${efi_name}"
    fi
    test -s "efi/BOOT/${efi_name}"
    sha256sum "efi/BOOT/${efi_name}"
  done
else
  echo "[AK9] cargo not found; running static audit, AKB9-IR generation, and image packaging only."
fi

python3 tools/pack_image.py --slices-dir build/slices --out dist/abanto-v9-uefi.img --bundle-out dist/abanto-bundle.img --images-dir images
echo "[AK9] Done: pure AKB9-IR dist/abanto-kernel.akb + dist/abanto-bundle.img + dist/abanto-v9-uefi.img (direct images in images/)"
