#!/usr/bin/env python3
"""Hardware regression for lockout fixes: bad-vector rejection, DIAG latest, IWDG trap.

Requires: WCH-LinkE (1a86:8012) for SWD reset harness + pyOCD-free reset via
probe-rs, Rocky passthrough on /dev/ttyACM* (auto-detected by PING), and the
hardened bootloader already flashed. SWD is used only to simulate power-cycle
between phases; all update paths are I2C-only.
"""
import sys, os, time, struct, subprocess
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rocky_passthrough import *

REG=0x0188; BLOCK=64; BASE=0x08004000
def crc16p(d):
    c=0xFFFF
    for b in d:
        x=b^(c&0xFF); x=(x^((x<<4)&0xFF))&0xFF
        c=(((x<<8)|(c>>8))^(x>>4)^(x<<3))&0xFFFF
    return c
def body(cmd,p=b''):
    wc=len(p)//4; b=bytes([cmd,wc])+p; c=crc16p(b)
    return b+bytes([c&0xff,(c>>8)&0xff,0x99,0x03])

def _build_hang_app():
    import subprocess as _sp, tempfile, os
    src = '.syntax unified\n.section .text, "ax"\n.global reset\nreset:\n  .word 0x20008000\n  .word 0x08004041\n  .word 0,0,0,0,0,0,0,0,0,0,0,0,0,0\n  .word 0x08004041\nhang:\n  b hang\n'
    d = tempfile.mkdtemp()
    open(os.path.join(d,'h.s'),'w').write(src)
    _sp.run(['arm-none-eabi-gcc','-mcpu=cortex-m33','-mthumb','-nostdlib','-Ttext=0x08004000','-Wl,--build-id=none',
             os.path.join(d,'h.s'),'-o',os.path.join(d,'h.elf')],check=True,capture_output=True)
    _sp.run(['arm-none-eabi-objcopy','-O','binary',os.path.join(d,'h.elf'),os.path.join(d,'h.bin')],check=True)
    return open(os.path.join(d,'h.bin'),'rb').read()

def find_port():
    for n in range(6):
        port=f'/dev/ttyACM{n}'
        try:
            p=Passthrough(port, timeout=0.7)
            r=p.ping()
            p.close()
            if r and r.get('status')=='Ok':
                print(f"passthrough at {port}"); return port
        except Exception:
            continue
    raise RuntimeError("no passthrough port")

PORT=find_port()
p=Passthrough(PORT)

def read_frame(n=96):
    r=p.transact(OP_READ,0,0x40,0,0,b'\x00'*n,timeout=2.0)
    if not r or r['status']!='Ok': return None
    d=r['payload']
    if len(d)<8 or d[0]!=0x01 or d[1]!=0x88: return None
    wc=d[3]; pay=d[4:4+wc*4]
    return d[2], pay

def connect(timeout=6.0):
    p.enter(); t0=time.time()
    while time.time()-t0<timeout:
        w=p.write(0,0x40,REG,body(0x11))
        if w and w['status']=='Ok': return True
        time.sleep(0.05)
    return False

def update(img, expect_cmd):
    """Returns COMPLETE response cmd byte."""
    if len(img)%BLOCK: img+=b'\xff'*(BLOCK-len(img)%BLOCK)
    assert connect(), "CONNECT failed"
    time.sleep(0.1)
    _=read_frame(64)  # drain CONNECT response
    for i in range(len(img)//BLOCK):
        w=p.write(0,0x40,REG,body(0x12,struct.pack('<I',BASE+i*BLOCK)+img[i*BLOCK:(i+1)*BLOCK]))
        assert w and w['status']=='Ok', f"RX_BLOCK {i}: {w}"
    assert p.write(0,0x40,REG,body(0x13))['status']=='Ok'
    assert p.write(0,0x40,REG,body(0x15))['status']=='Ok'
    fr=read_frame(64)
    return fr[0] if fr else None

def diag():
    p.write(0,0x40,REG,body(0x17))
    time.sleep(0.15)
    fr=read_frame(96)
    return fr

def swd_reset():
    subprocess.run(['probe-rs','reset','--probe','1a86:8012','--chip','STM32H503KB'],capture_output=True,timeout=30)

results=[]
swd_reset()
# Phase 1: bad-vector apps must be REJECTED (COMMAND_ERROR 0xF2), still listening
def _mkimg(sp, pc):
    b = bytearray(b'\xff'*64)
    b[0:4] = struct.pack('<I', sp); b[4:8] = struct.pack('<I', pc)
    b[0x10:0x14] = bytes([0x80,0xB5,0x00,0xAF])
    return bytes(b)
_apps = {
    'badsp': _mkimg(0, 0x08004011),
    'badpc': _mkimg(0x20008000, 0x20000011),
    'allff': b'\xff'*64,
}
for name in ('badsp','badpc','allff'):
    img=_apps[name]
    cmd=update(img, 0xF2)
    ok = (cmd==0xF2)
    listen = connect()
    results.append(f"{name}: COMPLETE cmd={cmd:#x} expect=0xf2 relisten={listen} -> {'PASS' if ok and listen else 'FAIL'}")

# Phase 2: valid blink update ACK, then SWD-reset into window for DIAG
blink=open('/home/sun/Filelink/Firmwares/bareFOC/bareBoot/test-firmware/blink-h503/blink-h503.bin','rb').read()
cmd=update(blink, 0xA0)
results.append(f"blink update: COMPLETE cmd={cmd if cmd is None else hex(cmd)} expect=0xa0 -> {'PASS' if cmd in (0xA0, None) else 'FAIL'}")
time.sleep(0.5)
subprocess.run(['probe-rs','reset','--probe','1a86:8012','--chip','STM32H503KB'],capture_output=True,timeout=30)
assert connect(timeout=3.0), "no boot window for DIAG"
time.sleep(0.1)
_ = read_frame(64)  # drain CONNECT response
fr=diag()
if fr and fr[0]==0xA0:
    words=struct.unpack('<6I', fr[1][:24])
    state=words[2]; match=fr[1][24]
    results.append(f"DIAG: state={state:#010x} expect=0x42420002 crc_match={match} -> {'PASS' if state==0x42420002 and match==1 else 'FAIL'}")
else:
    results.append(f"DIAG: no ACK response ({fr}) -> FAIL")

# Phase 3: hang app -> IWDG reset trap -> stable listening without SWD
# (need bootloader session: reset via SWD into window, install hang app)
subprocess.run(['probe-rs','reset','--probe','1a86:8012','--chip','STM32H503KB'],capture_output=True,timeout=30)
time.sleep(0.3)
hang=_build_hang_app()
cmd=update(hang, 0xA0)
results.append(f"hang app install: COMPLETE cmd={cmd if cmd is None else hex(cmd)} (jumps to hang loop, IWDG from bootloader running)")
print("waiting 16s silent for watchdog/boot-loop trap...", flush=True)
time.sleep(16)
oks=0; polls=0
for wait in (0,6,6,6):
    time.sleep(wait)
    polls+=1
    if connect(timeout=3.0): oks+=1
    print(f"  poll {polls}: {'OK' if oks and polls else ''} cumulative_ok={oks}", flush=True)
results.append(f"IWDG trap: stable CONNECT probes {oks}/{polls} -> {'PASS' if oks>=3 else 'FAIL'}")

p.close()
print("\n=== REGRESSION RESULTS ===")
for r in results: print(" ",r, flush=True)
