#!/usr/bin/env python3
"""HANDSFREE I2C-only stress: no SWD during cycles (one SWD reset only to install bounce app).
Bounce app returns target to bootloader by itself after every COMPLETE (mailbox + SYSRESETREQ).
Verification is I2C-only: REQ_BLOCK readback + next CONNECT."""
import sys, os, time, struct, subprocess, random
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rocky_passthrough import *

REG=0x0188; BLOCK=64; BASE=0x08004000
BLINK='/home/sun/Filelink/Firmwares/bareFOC/bareBoot/test-firmware/blink-h503/blink-h503.bin'
BOUNCE='/tmp/opencode/bounce_app.bin'

def crc16p(d):
    c=0xFFFF
    for b in d:
        x=b^(c&0xFF); x=(x^((x<<4)&0xFF))&0xFF
        c=(((x<<8)|(c>>8))^(x>>4)^(x<<3))&0xFFFF
    return c
def body(cmd,p=b''):
    wc=len(p)//4; b=bytes([cmd,wc])+p; c=crc16p(b)
    return b+bytes([c&0xff,(c>>8)&0xff,0x99,0x03])
def parse_frame(data):
    if len(data)<8 or data[0]!=0x01 or data[1]!=0x88: return None
    wc=data[3]; pay=data[4:4+wc*4]
    # verify trailer/crc loosely
    return data[2], pay

def connect(p, timeout=10.0):
    p.enter(); t0=time.time(); n=0
    while time.time()-t0<timeout:
        w=p.write(0,0x40,REG,body(0x11))
        if w and w['status']=='Ok': return True
        time.sleep(0.02); n+=1
        if n%25==0: p.enter()
    return False

def read_resp(p, n=128):
    r=p.transact(OP_READ,0,0x40,0,0,b'\x00'*n,timeout=2.0)
    if not r or r['status']!='Ok': return None
    return r['payload']

def update(p, img, verify=True):
    if len(img)%BLOCK: img+=b'\xff'*(BLOCK-len(img)%BLOCK)
    nb=len(img)//BLOCK
    for i in range(nb):
        w=p.write(0,0x40,REG,body(0x12,struct.pack('<I',BASE+i*BLOCK)+img[i*BLOCK:(i+1)*BLOCK]))
        if not w or w['status']!='Ok': return f'BLK{i}:{w["status"] if w else "NONE"}'
    if p.write(0,0x40,REG,body(0x13))['status']!='Ok': return 'EOF'
    if verify:
        for blk in (0, nb-1):
            ok=False
            for attempt in range(4):
                w=p.write(0,0x40,REG,body(0x14,struct.pack('<I',BASE+blk*BLOCK)))
                time.sleep(0.1)
                data=read_resp(p)
                fr=parse_frame(data) if data else None
                if not fr: continue
                _,pay=fr
                if len(pay)<8: continue
                orig,addr=struct.unpack('<II',pay[:8])
                if orig!=0x14 or addr!=BASE+blk*BLOCK: continue  # stale ack, retry
                got=pay[8:8+BLOCK]
                if got!=img[blk*BLOCK:(blk+1)*BLOCK]: return f'REQBLK{blk}:MISMATCH got={got[:16].hex()} exp={img[blk*BLOCK:blk*BLOCK+16].hex()}'
                ok=True; break
            if not ok: return f'REQBLK{blk}:no-resp'
    if p.write(0,0x40,REG,body(0x15))['status']!='Ok': return 'COMPLETE'
    return 'OK'

def main():
    cycles=int(sys.argv[1]) if len(sys.argv)>1 else 20
    bounce=open(BOUNCE,'rb').read()
    big8=bounce+b'\xff'*(8192-len(bounce))
    big32=bounce+b'\xff'*(32768-len(bounce))
    blink=open(BLINK,'rb').read()
    imgs=[big8,big32,bounce]
    p=Passthrough('/dev/ttyACM3')
    # one-time install of bounce app (single SWD reset harness)
    subprocess.run(['probe-rs','reset','--probe','1a86:8012','--chip','STM32H503KB'],capture_output=True,timeout=15)
    if not connect(p,15.0): print("INSTALL: bootloader not reachable"); return
    r=update(p,bounce,verify=False)
    print(f"INSTALL bounce app: {r}",flush=True)
    time.sleep(0.5)
    if not connect(p,15.0): print("INSTALL: bounce did not return to bootloader!"); return
    print("INSTALL ok: bounce returned handsfree (no SWD)",flush=True)

    results=[]
    for c in range(cycles):
        img=imgs[c%len(imgs)]
        if not connect(p,15.0):
            results.append(f"cycle{c}: CONNECT-FAIL"); continue
        r=update(p,img,verify=True)
        tag=''
        if r=='OK':
            time.sleep(0.4)
            back=connect(p,15.0)
            tag=f" return={back}"
            ok = back
        else:
            ok=False
        results.append(f"cycle{c}: {r}{tag}")
        # fault injections (no SWD)
        if c%5==2:
            garbage=bytes(random.randrange(256) for _ in range(32))
            p.write(0,0x40,REG,garbage)
            p.write(0,0x40,REG,body(0x11)[:4])  # truncated frame
            time.sleep(0.2)
            rec=connect(p,15.0)
            results.append(f"  cycle{c} fault(garbage+trunc): relisten={rec}")
        if c%5==4:
            # abandoned partial update: 5 blocks of blink, no EOF/COMPLETE
            if connect(p,15.0):
                bim=blink+b'\xff'*((-len(blink))%BLOCK)
                for i in range(5):
                    p.write(0,0x40,REG,body(0x12,struct.pack('<I',BASE+i*BLOCK)+bim[i*BLOCK:(i+1)*BLOCK]))
                time.sleep(0.2)
                rec=connect(p,15.0)
                results.append(f"  cycle{c} fault(abandoned): relisten={rec}")
                # restore a valid bounce app so next cycle starts clean
                r2=update(p,bounce,verify=False)
                time.sleep(0.4); connect(p,15.0)
                results.append(f"  cycle{c} restore bounce: {r2}")
        print(f"cycle {c}: {r}{tag}",flush=True)
    p.close()
    print("\n=== HANDSFREE STRESS RESULTS ===")
    for x in results: print(" ",x)
    fails=[x for x in results if 'FAIL' in x or 'MISMATCH' in x or 'return=False' in x or 'relisten=False' in x or (': BLK' in x) or ': EOF' in x or ': COMPLETE' in x or 'no-resp' in x]
    print(f"\nVERDICT: {'PASS %d cycles, no lockouts, zero SWD'%cycles if not fails else 'FAIL: '+str(fails)}")

if __name__=='__main__': main()
