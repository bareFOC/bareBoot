#!/usr/bin/env python3
"""Flash STM32H503 via pyOCD with core halted (bootloader ensure can't interfere).

Safety features:
- Detects WCH-LinkE (1a86:8012) CMSIS-DAP probes, warns about the known
  0x01000000 -> 0x01000041 one-shot AP_DRW rewrite bug, and consumes the
  latch via a dummy scratch-SRAM write after halting.
  (See reports/wchlinke_stm32h503_flash_corruption_rca.md.)
- Uses sector-selective erase by default so Sector 15 calibration NVM
  (0x0801E000..0x0801FFFF) is preserved. Pass --mass-erase for a full wipe.
- Verifies full readback + CRC32 and refuses to reset running on mismatch.
"""
import os, sys, time, struct, zlib
from pyocd.core.helpers import ConnectHelper

FLASH_BASE = 0x40022000
NSKEYR = FLASH_BASE+0x04; OPTKEYR = FLASH_BASE+0x0C; OPTCR = FLASH_BASE+0x1C
NSSR = FLASH_BASE+0x20; NSCR = FLASH_BASE+0x28; NSCCR = FLASH_BASE+0x30
OPTSR_CUR = FLASH_BASE+0x50
WRP1R_CUR = FLASH_BASE+0xE8; WRP1R_PRG = FLASH_BASE+0xEC
WRP2R_CUR = FLASH_BASE+0x1E8; WRP2R_PRG = FLASH_BASE+0x1EC
HDP1R_CUR = FLASH_BASE+0xF8; HDP1R_PRG = FLASH_BASE+0xFC
HDP2R_CUR = FLASH_BASE+0x1F8; HDP2R_PRG = FLASH_BASE+0x1FC

FLASH_ORIGIN = 0x08000000
SECTOR_SIZE = 0x2000  # 8 KiB per sector on STM32H503 (16 sectors total: 0..15)
NVM_SECTOR = 15
SCRATCH_SRAM = 0x20000000

def is_wch_linke(probe):
    desc = " ".join([
        str(getattr(probe, "vendor_name", "") or ""),
        str(getattr(probe, "product_name", "") or ""),
        str(getattr(probe, "unique_id", "") or ""),
    ]).lower()
    return ("wch" in desc) or ("1a86" in desc) or ("8012" in desc)

def main():
    argv = sys.argv[1:]
    mass_erase = False
    if '--mass-erase' in argv:
        mass_erase = True
        argv.remove('--mass-erase')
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
        probe_uid = os.environ.get('WCH_LINK_UID')
    freq = None
    if '--freq' in argv:
        i = argv.index('--freq')
        freq = int(argv[i+1], 0)
        argv = argv[:i] + argv[i+2:]
    img = open(argv[0],'rb').read()
    base = int(argv[1],0) if len(argv)>1 else FLASH_ORIGIN
    if patch_addr is not None:
        # Patch the BBADDR01 static-address slot (magic + attached byte), as
        # flash_bareboot_swd.py --addr did, so one binary serves every joint.
        idx = img.find(b"BBADDR01")
        assert idx >= 0, "BBADDR01 slot not found in image"
        img = bytearray(img); img[idx+8] = patch_addr; img = bytes(img)
        print(f"patched BBADDR01 slot at image offset {idx:#x} -> addr {patch_addr:#04x}", flush=True)
    if len(img)%16: img += b'\xff'*(16-len(img)%16)
    exp_crc = zlib.crc32(img) & 0xFFFFFFFF
    start_sec = (base - FLASH_ORIGIN) // SECTOR_SIZE
    end_sec = (base + len(img) - 1 - FLASH_ORIGIN) // SECTOR_SIZE
    if not mass_erase:
        assert 0 <= start_sec <= end_sec < 16, f"address range out of 128 KiB flash: S{start_sec}..S{end_sec}"
        assert end_sec < NVM_SECTOR, f"refusing to erase NVM sector {NVM_SECTOR} without --mass-erase"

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

        # 0. WCH-LinkE CMSIS-DAP 0x01000000 -> 0x01000041 one-shot rewrite mitigation
        if is_wch_linke(session.probe):
            print("WARNING: WCH-LinkE detected (known 0x01000000 -> 0x01000041 firmware bug!).", flush=True)
            print("         Prefer ST-LINK/V2 (0483:3748 @ 480 kHz) or AgentLA CMSIS-DAP.", flush=True)
            print("         Consuming one-shot latch via dummy SRAM write...", flush=True)
            saved = rd(SCRATCH_SRAM)
            wr(SCRATCH_SRAM, 0x01000000)
            rb1 = rd(SCRATCH_SRAM)
            wr(SCRATCH_SRAM, 0x01000000)
            rb2 = rd(SCRATCH_SRAM)
            wr(SCRATCH_SRAM, saved)
            print(f"         latch consume check: first=0x{rb1:08x}, second=0x{rb2:08x}", flush=True)
            if rb2 != 0x01000000:
                print("ABORT: WCH-LinkE latch still corrupting 0x01000000 after consume!", flush=True)
                sys.exit(8)

        # 1. clear WRP/HDP option bytes (only when touching protected boot sectors S0-S1)
        if mass_erase or start_sec <= 1:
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

        # 2. erase (sector-selective by default to preserve Sector 15 NVM)
        wr(NSCCR,0x009F0000)
        wr(NSKEYR,0x45670123); wr(NSKEYR,0xCDEF89AB)
        nscr = rd(NSCR)
        print(f"NSCR after unlock = {nscr:08x} (bit0 LOCK should be 0)", flush=True)
        if nscr & 1: print("ABORT still locked"); sys.exit(3)
        if mass_erase:
            wr(NSCR,0x8000); wr(NSCR,0x8020)
            ok = poll_bsy(60,'masserase')
            wr(NSCR,0x1)
            print(f"mass erase done ok={ok} NSSR={rd(NSSR):08x} 0x08000000={rd(0x08000000):08x} 0x08004000={rd(0x08004000):08x} 0x0801A000={rd(0x0801A000):08x}", flush=True)
            if not ok or rd(0x08000000)!=0xFFFFFFFF: sys.exit(4)
        else:
            for s in range(start_sec, end_sec + 1):
                bank = 0 if s < 8 else 1
                snb = s & 7
                val = (1 << 2) | (snb << 6) | (bank << 31)
                wr(NSCR, val); wr(NSCR, val | (1 << 5))
                if not poll_bsy(30, f'erase_s{s}'):
                    wr(NSCR, 0x1); sys.exit(4)
                wr(NSCCR, 1 << 16)
            wr(NSCR, 0x1)
            print(f"erased sectors S{start_sec}..S{end_sec} (preserved S15 NVM)", flush=True)
            if rd(base) != 0xFFFFFFFF: sys.exit(4)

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

        # 4. verify (quad-by-quad + CRC32); never reset running on failure
        bad=0
        rb = bytearray()
        for i in range(nq):
            a=base+i*16
            got = [rd(a),rd(a+4),rd(a+8),rd(a+12)]
            rb.extend(struct.pack('<4I', *got))
            exp = list(struct.unpack('<4I', img[i*16:(i+1)*16]))
            if got!=exp:
                bad+=1
                if bad<=5: print(f"MISMATCH q{i} @ 0x{a:08x} got {[hex(x) for x in got]} exp {[hex(x) for x in exp]}", flush=True)
        got_crc = zlib.crc32(rb) & 0xFFFFFFFF
        crc_ok = (got_crc == exp_crc)
        print(f"VERIFY {'OK' if (bad==0 and crc_ok) else 'FAIL'} all {nq} quads (crc got=0x{got_crc:08x} exp=0x{exp_crc:08x})", flush=True)
        if bad or not crc_ok:
            print("ABORT: leaving target halted due to verify mismatch!", flush=True)
            sys.exit(7)
        t.reset()
        print("reset (running)", flush=True)

if __name__=='__main__': main()
