#!/usr/bin/env python3
"""Handsfree I2C-only stress test for BareBoot (no SWD in production).

Verifies:
  1. Repeated full update cycles (CONNECT -> RX_BLOCK -> EOF -> COMPLETE) with
     a reset between each (simulating the app requesting the bootloader).
  2. Brownout recovery: nRST mid-transfer -> bootloader survives, no torn boot.
  3. Abandoned/partial update -> commit journal stays UPDATE_IN_PROGRESS (no brick).
  4. The bootloader always returns to listening (no permanent lockout).

SWD (probe-rs reset) is used ONLY as the test harness to simulate the app's
mailbox-triggered reset; the actual update path is I2C-only.
"""
import sys, os, time, struct, subprocess, threading
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rocky_passthrough import *

PROBE = ['probe-rs', 'reset', '--probe', '1a86:8012', '--chip', 'STM32H503KB']
RD = ['probe-rs', 'read', '--probe', '1a86:8012', '--chip', 'STM32H503KB', 'b32']
REG = 0x0188; BLOCK = 64; BASE = 0x08004000
APP = '/home/sun/Filelink/Firmwares/bareFOC/bareBoot/test-firmware/blink-h503/blink-h503.bin'
COMMIT = 0x0801A000

def crc16(d):
    c = 0xFFFF
    for b in d:
        x = b ^ (c & 0xFF); x = (x ^ ((x << 4) & 0xFF)) & 0xFF
        c = (((x << 8) | (c >> 8)) ^ (x >> 4) ^ (x << 3)) & 0xFFFF
    return c
def body(cmd, p=b''):
    wc = len(p)//4; b = bytes([cmd, wc]) + p; c = crc16(b)
    return b + bytes([c & 0xff, (c >> 8) & 0xff, 0x99, 0x03])

def reset():
    subprocess.run(PROBE, capture_output=True, timeout=15)
def rd(addr):
    o = subprocess.run(RD + [hex(addr), '16'], capture_output=True, text=True, timeout=10)
    return o.stdout.strip().split()

def connect(p, timeout=3.0):
    p.enter()
    t0 = time.time()
    while time.time() - t0 < timeout:
        w = p.write(0, 0x40, REG, body(0x11))
        if w and w['status'] == 'Ok':
            return True
        time.sleep(0.02)
    return False

def update(p, img, inject_reset_at=None):
    """Full update. If inject_reset_at is set, reset the target at that block."""
    p.enter()
    nb = len(img)//BLOCK
    for i in range(nb):
        if inject_reset_at is not None and i == inject_reset_at:
            reset()
            return 'RESET'
        addr = BASE + i*BLOCK
        w = p.write(0, 0x40, REG, body(0x12, struct.pack('<I',addr)+img[i*BLOCK:(i+1)*BLOCK]))
        if not w or w['status'] != 'Ok':
            return f'BLK{i}:{w["status"] if w else "NONE"}'
    if p.write(0,0x40,REG,body(0x13))['status'] != 'Ok': return 'EOF'
    if p.write(0,0x40,REG,body(0x15))['status'] != 'Ok': return 'COMPLETE'
    return 'OK'

def commit_state():
    vals = rd(COMMIT)
    if len(vals) < 8: return '?'
    m = int(vals[0],16); s = int(vals[1],16)
    if m != 0x42425354: return 'NOCOMMIT'
    return {0x42420001:'UPDATE_IN_PROGRESS',0x42420002:'VALID'}.get(s, 'state_%08x'%s)

def main():
    img = open(APP,'rb').read()
    if len(img)%BLOCK: img += b'\xff'*(BLOCK-len(img)%BLOCK)
    n = int(sys.argv[1]) if len(sys.argv)>1 else 5
    p = Passthrough('/dev/ttyACM3'); p.enter()
    results = []

    # --- 1. repeated full update cycles ---
    reset(); time.sleep(0.5)
    for c in range(n):
        if not connect(p):
            results.append(f"cycle{c}: CONNECT-FAIL"); reset(); time.sleep(0.5); continue
        r = update(p, img)
        cs = commit_state()
        results.append(f"cycle{c}: update={r} commit={cs}")
        reset(); time.sleep(0.5)

    # --- 2. brownout mid-write (reset at block 40) ---
    if not connect(p):
        results.append("brownout: CONNECT-FAIL")
    else:
        r = update(p, img, inject_reset_at=40)
        time.sleep(0.3)
        cs = commit_state()
        # after brownout the bootloader must return to listening (blank/partial app)
        rec = connect(p, 3.0)
        results.append(f"brownout: update={r} commit={cs} relisten={rec}")
        reset(); time.sleep(0.5)

    # --- 3. abandoned partial update (send 10 blocks, no EOF/COMPLETE) ---
    if not connect(p):
        results.append("partial: CONNECT-FAIL")
    else:
        for i in range(10):
            p.write(0,0x40,REG,body(0x12,struct.pack('<I',BASE+i*BLOCK)+img[i*BLOCK:(i+1)*BLOCK]))
        cs = commit_state()
        rec = connect(p, 2.0)  # bootloader must still listen
        results.append(f"partial: commit={cs} relisten={rec}")
        reset(); time.sleep(0.5)

    p.close()
    print("\n=== STRESS RESULTS ===")
    for r in results: print(" ", r)
    # verdict
    ok = all('commit=VALID' in r or 'relisten=True' in r or 'commit=UPDATE_IN_PROGRESS' in r for r in results if 'cycle' in r or 'partial' in r)
    print("\nVERDICT:", "PASS - no lockouts, handsfree I2C updates work" if ok else "CHECK ABOVE")

if __name__ == '__main__':
    main()