#!/usr/bin/env bash
# CI gate for bareBoot: host tests + cross-compile all sync targets + size-regression check.
#
# Usage: scripts/ci_check.sh
# Exit 0 = pass, non-zero = fail.
set -euo pipefail
cd "$(dirname "$0")/.."

fail=0
note() { echo "[ci] $*"; }

# --- 1. Host tests (core + framing + protocol) ---
note "host tests"
cargo test -p bareboot-core -p bareboot-framing -p bareboot-protocol || fail=1

# --- 2. Cross-compile sync targets ---
note "cross-compile stm32h503 (thumbv8m.main-none-eabihf)"
( cd platforms/stm32h503 && BAREBOOT_CONFIG=../../configs/stm32h503-i2c2.cfg cargo build --release ) || fail=1

note "cross-compile py32f072 (thumbv6m-none-eabi)"
( cd platforms/py32f072 && cargo build --release ) || fail=1

note "cross-compile stm32g4 (thumbv7em-none-eabihf, FDCAN)"
( cd platforms/stm32g4 && BAREBOOT_CONFIG=../../configs/bareboot-stm32g4.cfg cargo build --release ) || fail=1

# --- 3. Size-regression gate (vs recorded baselines) ---
# Baselines: stm32h503 (i2c2) and py32f072. Fail if current exceeds baseline.
check_size() {
    local elf="$1" baseline="$2" name="$3"
    local cur
    cur=$(arm-none-eabi-size "$elf" | awk 'NR==2{print $1+$2}')
    note "$name: text+data=$cur bytes (baseline=$baseline)"
    if [ "$cur" -gt "$baseline" ]; then
        echo "[ci] FAIL: $name size $cur > baseline $baseline"
        fail=1
    fi
}
check_size platforms/stm32h503/target/thumbv8m.main-none-eabihf/release/bareboot-stm32h503 12000 stm32h503-i2c2
check_size platforms/py32f072/target/thumbv6m-none-eabi/release/bareboot-py32f072 8000 py32f072
check_size platforms/stm32g4/target/thumbv7em-none-eabihf/release/bareboot-stm32g4 12000 stm32g4-can

# --- 3b. USB build (must fit the 16 KiB slot) ---
note "cross-compile stm32h503 USB (host-usb, diag off)"
( cd platforms/stm32h503 && BAREBOOT_CONFIG=../../configs/stm32h503-usb.cfg cargo build --release --no-default-features --features host-usb ) || fail=1
check_size platforms/stm32h503/target/thumbv8m.main-none-eabihf/release/bareboot-stm32h503 16384 stm32h503-usb

# --- 4. Katapult wire-compat (protocol byte test) ---
note "katapult wire-compat"
cargo test -p bareboot-protocol katapult_wire_compat || fail=1

if [ "$fail" -ne 0 ]; then
    echo "[ci] RESULT: FAIL"
    exit 1
fi
echo "[ci] RESULT: PASS"