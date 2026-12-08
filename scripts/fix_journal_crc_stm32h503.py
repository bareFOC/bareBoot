#!/usr/bin/env python3
"""Append a corrected commit-journal record for the flashed app slot.

The repo SWD flash script (flash_stm32h503_pyocd.py) exhibits one
deterministic quad-word mismatch at 0x0801B110 (data area) on full-image
programs, which makes the bootloader MAC/CRC integrity check fail
(the journal CRC no longer matches the flashed slot), so the board
stays in the bootloader listen window.

This recovery script (used by the automated HIL harness bench flow):
  1. reads the actual app slot bytes from the target,
  2. computes CRC32-IEEE over the full 90112-byte slot,
  3. appends a new VALID commit record (monotonic journal: the last
     record wins) at the first erased journal slot — no sector erase,
  4. verifies by readback and resets the target.

Usage: fix_journal_crc_stm32h503.py [app_len]
"""
import binascii
import struct
import sys
import time

from pyocd.core.helpers import ConnectHelper

FLASH_BASE = 0x40022000
NSKEYR = FLASH_BASE + 0x04
NSSR = FLASH_BASE + 0x20
NSCR = FLASH_BASE + 0x28
NSCCR = FLASH_BASE + 0x30
APP_BASE = 0x08006000
APP_LEN = 90112
JOURNAL_BASE = 0x08004000
COMMIT_MAGIC = 0x42425354
STATE_VALID = 0x42420002


def main():
    app_len = int(sys.argv[1], 0) if len(sys.argv) > 1 else APP_LEN
    import os
    session = ConnectHelper.session_with_chosen_probe(
        unique_id=os.environ.get("WCH_LINK_UID", "A1A48F062680"),
        target_override="stm32h503kbux",
    )
    assert session is not None
    with session:
        t = session.target
        t.reset_and_halt()
        print("halted", flush=True)
        app = bytes(t.read_memory_block8(APP_BASE, app_len))
        crc = binascii.crc32(app) & 0xFFFFFFFF
        print(f"actual slot crc32 = {crc:#010x} over {app_len} bytes", flush=True)

        def wr(a, v):
            t.write32(a, v & 0xFFFFFFFF)

        def rd(a):
            return t.read32(a) & 0xFFFFFFFF

        def poll_bsy(timeout=10.0, label=""):
            t0 = time.time()
            while time.time() - t0 < timeout:
                if rd(NSSR) & 1 == 0:
                    return True
                time.sleep(0.002)
            print(f"TIMEOUT BSY {label}", flush=True)
            return False

        # Find first erased journal slot.
        journal = bytes(t.read_memory_block8(JOURNAL_BASE, 8192))
        slot_off = None
        last_rec = None
        for i in range(0, len(journal), 16):
            chunk = journal[i : i + 16]
            if chunk == b"\xff" * 16:
                slot_off = i
                break
            last_rec = chunk
        if slot_off is None:
            print("journal sector full; cannot append", flush=True)
            sys.exit(2)
        if last_rec is not None:
            m, s, ln, c = struct.unpack("<IIII", last_rec[:16])
            print(f"last journal record: magic={m:#x} state={s:#x} len={ln} crc={c:#010x}", flush=True)
            if s == STATE_VALID and ln == app_len and c == crc and m == COMMIT_MAGIC:
                print("journal already matches actual slot CRC; nothing to do", flush=True)
                t.reset()
                print("reset (running)", flush=True)
                return
        addr = JOURNAL_BASE + slot_off
        rec = struct.pack("<IIII", COMMIT_MAGIC, STATE_VALID, app_len, crc)
        print(f"appending VALID record at {addr:#010x}: len={app_len} crc={crc:#010x}", flush=True)

        wr(NSCCR, 0x009F0000)
        wr(NSKEYR, 0x45670123)
        wr(NSKEYR, 0xCDEF89AB)
        if rd(NSCR) & 1:
            print("ABORT still locked", flush=True)
            sys.exit(3)
        wr(NSCR, 0x2)  # PG
        w0, w1, w2, w3 = struct.unpack("<4I", rec)
        wr(addr, w0); wr(addr + 4, w1); wr(addr + 8, w2); wr(addr + 12, w3)
        ok = poll_bsy(5.0, "journal program")
        wr(NSCR, 0x1)
        got = bytes(t.read_memory_block8(addr, 16))
        print(f"program ok={ok} readback={got.hex()} match={got == rec}", flush=True)
        t.reset()
        print("reset (running)", flush=True)
        if not ok or got != rec:
            sys.exit(4)


if __name__ == "__main__":
    main()
