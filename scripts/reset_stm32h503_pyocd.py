#!/usr/bin/env python3
"""Reset the STM32H503 target via pyOCD/WCH-LinkE and let it run.

Companion to flash_stm32h503_pyocd.py / dump_stm32h503_recovery.py.
`probe-rs reset` leaves the core halted on this setup, which wedges
the bootloader listen window; this script resets and resumes so the
BareBoot boot window / idle-jump flow proceeds normally. Used as the
hil-runner persistence-stage reset command on the FishyServo bench.
"""
from pyocd.core.helpers import ConnectHelper


def main():
    import os
    session = ConnectHelper.session_with_chosen_probe(
        unique_id=os.environ.get("WCH_LINK_UID", "A1A48F062680"),
        target_override="stm32h503kbux",
    )
    assert session is not None
    with session:
        t = session.target
        # pyOCD reset() halts at the reset vector; resume explicitly so
        # the bootloader boot flow actually proceeds.
        t.reset()
        t.resume()
        print("reset (running)", flush=True)


if __name__ == "__main__":
    main()
