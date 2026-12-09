#!/usr/bin/env python3
"""Flash STM32H503 via pyOCD/WCH-LinkE with core halted (bootloader ensure can't interfere)."""
import sys, time, struct
from pyocd.core.helpers import ConnectHelper

FLASH_BASE = 0x40022000
NSKEYR = FLASH_BASE+0x04; OPTKEYR = FLASH_BASE+0x0C; OPTCR = FLASH_BASE+0x1C
NSSR = FLASH_BASE+0x20; NSCR = FLASH_BASE+0x28; NSCCR = FLASH_BASE+0x30
OPTSR_CUR = FLASH_BASE+0x50
WRP1R_CUR = FLASH_BASE+0xE8; WRP1R_PRG = FLASH_BASE+0xEC
WRP2R_CUR = FLASH_BASE+0x1E8; WRP2R_PRG = FLASH_BASE+0x1EC
HDP1R_CUR = FLASH_BASE+0xF8; HDP1R_PRG = FLASH_BASE+0xFC
HDP2R_CUR = FLASH_BASE+0x1F8; HDP2R_PRG = FLASH_BASE+0x1FC

def main():
    argv = sys.argv[1:]
    patch_addr = None
    if '--addr' in argv:
        i = argv.index('--addr')
        patch_addr = int(argv[i+1], 0)
        argv = argv[:i] + argv[i+2:]
        assert 0x08 <= patch_addr <= 0x77, f"--addr out of range: {patch_addr:#x}"
    probe_uid = None
    if '--probe' in argv:
        i = argv.index('--probe')
        probe_uid = argv[i+1]
        argv = argv[:i] + argv[i+2:]
    else:
        import os
        probe_uid = os.environ.get('WCH_LINK_UID')
    freq = None
    if '--freq' in argv:
        i = argv.index('--freq')
        freq = int(argv[i+1], 0)
        argv = argv[:i] + argv[i+2:]
    img = open(argv[0],'rb').read()
    base = int(argv[1],0) if len(argv)>1 else 0x08000000
    if patch_addr is not None:
        # Patch the BBADDR01 static-address slot (magic + attached byte), as
        # flash_bareboot_swd.py --addr did, so one binary serves every joint.
        idx = img.find(b"BBADDR01")
        assert idx >= 0, "BBADDR01 slot not found in image"
        img = bytearray(img); img[idx+8] = patch_addr; img = bytes(img)
        print(f"patched BBADDR01 slot at image offset {idx:#x} -> addr {patch_addr:#04x}", flush=True)
    if len(img)%16: img += b'\xff'*(16-len(img)%16)
    session = ConnectHelper.session_with_chosen_probe(
        unique_id=probe_uid, target_override='stm32h503kbux',
        options={'frequency': freq} if freq else None)
    assert session is not None
    with session:
        t = session.target
        t.reset_and_halt()
        print("halted at reset vector", flush=True)
        def wr(a,v): t.write32(a,v & 0xFFFFFFFF)
        def rd(a): return t.read32(a) & 0xFFFFFFFF
        def poll_bsy(timeout=30.0, label=''):
            t0=time.time()
            while time.time()-t0 < timeout:
                if rd(NSSR) & 1 == 0: return True
                time.sleep(0.005)
            print(f"TIMEOUT BSY {label} NSSR={rd(NSSR):08x}", flush=True); return False

        # 1. clear WRP/HDP option bytes
        wr(NSCCR,0x009F0000)
        wr(OPTKEYR,0x08192A3B); wr(OPTKEYR,0x4C5D6E7F)
        print(f"OPTCR after OPTKEYR unlock = {rd(OPTCR):08x} (bit0 OPTLOCK should be 0)", flush=True)
        wr(WRP1R_PRG,0xFFFFFFFF); wr(WRP2R_PRG,0xFFFFFFFF)
        wr(HDP1R_PRG,0x00000001); wr(HDP2R_PRG,0x00000001)
        wr(OPTCR, rd(OPTCR) | 0x2)
        ok = poll_bsy(30,'optstrt')
        wr(OPTCR, rd(OPTCR) | 0x1)
        print(f"opt done ok={ok} WRP1R_CUR={rd(WRP1R_CUR):08x} WRP2R_CUR={rd(WRP2R_CUR):08x} "
              f"HDP1R_CUR={rd(HDP1R_CUR):08x} HDP2R_CUR={rd(HDP2R_CUR):08x} NSSR={rd(NSSR):08x} OPTSR={rd(OPTSR_CUR):08x}", flush=True)
        if not ok: sys.exit(2)

        # 2. mass erase
        wr(NSCCR,0x009F0000)
        wr(NSKEYR,0x45670123); wr(NSKEYR,0xCDEF89AB)
        nscr = rd(NSCR)
        print(f"NSCR after unlock = {nscr:08x} (bit0 LOCK should be 0)", flush=True)
        if nscr & 1: print("ABORT still locked"); sys.exit(3)
        wr(NSCR,0x8000); wr(NSCR,0x8020)
        ok = poll_bsy(60,'masserase')
        wr(NSCR,0x1)
        print(f"erase done ok={ok} NSSR={rd(NSSR):08x} 0x08000000={rd(0x08000000):08x} 0x08004000={rd(0x08004000):08x} 0x0801A000={rd(0x0801A000):08x}", flush=True)
        if not ok or rd(0x08000000)!=0xFFFFFFFF: sys.exit(4)

        # 3. program quad-words
        wr(NSCCR,0x009F0000)
        wr(NSKEYR,0x45670123); wr(NSKEYR,0xCDEF89AB)
        if rd(NSCR) & 1: print("ABORT unlock2 locked"); sys.exit(5)
        wr(NSCR,0x2)  # PG
        nq=len(img)//16; t0=time.time()
        for i in range(nq):
            a = base+i*16
            w0,w1,w2,w3 = struct.unpack('<4I', img[i*16:(i+1)*16])
            wr(a,w0); wr(a+4,w1); wr(a+8,w2); wr(a+12,w3)
            if not poll_bsy(2.0, f'quad{i}'):
                print(f"ABORT quad {i}"); sys.exit(6)
            if i%50==0: print(f"  quad {i}/{nq} ({time.time()-t0:.1f}s)", flush=True)
        wr(NSCR,0x1)
        print(f"programmed {nq} quads in {time.time()-t0:.1f}s", flush=True)

        # 4. verify
        bad=0
        for i in range(nq):
            a=base+i*16
            got = [rd(a),rd(a+4),rd(a+8),rd(a+12)]
            exp = list(struct.unpack('<4I', img[i*16:(i+1)*16]))
            if got!=exp:
                bad+=1
                if bad<=5: print(f"MISMATCH q{i} got {[hex(x) for x in got]} exp {[hex(x) for x in exp]}", flush=True)
        print("VERIFY", f"OK all {nq} quads" if bad==0 else f"FAIL {bad}", flush=True)
        t.reset()
        print("reset (running)", flush=True)
        if bad: sys.exit(7)

if __name__=='__main__': main()
