#!/usr/bin/env python3
"""Dump the full STM32H503 flash image via pyOCD/WCH-LinkE (recovery snapshot).

Companion to flash_stm32h503_pyocd.py: halts the core at reset, bulk-reads
the whole 128 KiB flash, resumes. Used by the automated HIL harness to
snapshot a shared bench board's found state before flashing a candidate
(and to restore it afterwards with flash_stm32h503_pyocd.py).

Usage: dump_stm32h503_recovery.py <out.bin> [base_hex] [len_hex]
Defaults: base 0x08000000, len 0x20000 (128 KiB, STM32H503KB).
"""
import sys

from pyocd.core.helpers import ConnectHelper


def main():
    out_path = sys.argv[1]
    base = int(sys.argv[2], 0) if len(sys.argv) > 2 else 0x08000000
    length = int(sys.argv[3], 0) if len(sys.argv) > 3 else 0x20000
    session = ConnectHelper.session_with_chosen_probe(
        unique_id="A1A48F062680", target_override="stm32h503kbux"
    )
    assert session is not None
    with session:
        t = session.target
        t.reset_and_halt()
        print("halted at reset vector", flush=True)
        data = bytes(t.read_memory_block8(base, length))
        # First words: bootloader and app vector SP/PC (sanity evidence).
        import struct

        for label, off in (("bootloader", 0x00000), ("app", 0x06000)):
            sp, pc = struct.unpack_from("<II", data, off)
            print(f"{label} vector @{base + off:#010x}: SP={sp:#010x} PC={pc:#010x}", flush=True)
        with open(out_path, "wb") as f:
            f.write(data)
        print(f"dumped {len(data)} bytes -> {out_path}", flush=True)
        t.resume()
        print("resumed", flush=True)


if __name__ == "__main__":
    main()
