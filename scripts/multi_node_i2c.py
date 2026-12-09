#!/usr/bin/env python3
"""Multi-node I2C verification over Rocky passthrough (parameterized node).

Katapult-over-Rocky pattern from bareBoot/scripts/stress_i2c_hardening.py:
frame header 01 88 is supplied by the Rocky reg-pointer (0x0188), Rocky
ENTER re-fed before every transaction (500 ms watchdog).
"""
import struct
import sys
import time

sys.path.insert(0, "/home/sun/Filelink/Firmwares/bareFOC/bareBoot/scripts")
from rocky_passthrough import Passthrough, OP_READ  # noqa: E402

REG = 0x0188
BLOCK = 64
BASE = 0x08006000
PORT = "/dev/serial/by-id/usb-Rocky_Robotics_Rocky_MCU_Link__USB_CDC-ACM__ROCKY-RP2350-001-if02"


def crc16p(d):
    c = 0xFFFF
    for b in d:
        x = b ^ (c & 0xFF)
        x = (x ^ ((x << 4) & 0xFF)) & 0xFF
        c = (((x << 8) | (c >> 8)) ^ (x >> 4) ^ (x << 3)) & 0xFFFF
    return c


def body(cmd, p=b""):
    wc = len(p) // 4
    b = bytes([cmd, wc]) + p
    c = crc16p(b)
    return b + bytes([c & 0xFF, (c >> 8) & 0xFF, 0x99, 0x03])


def parse_frame(data):
    if not data or len(data) < 8 or data[0] != 0x01 or data[1] != 0x88:
        return None
    wc = data[3]
    return data[2], data[4:4 + wc * 4]


class Host:
    def __init__(self, port=PORT):
        self.p = Passthrough(port)

    def keepalive(self):
        try:
            self.p.enter()
        except Exception:
            pass

    def write(self, frame, node):
        self.keepalive()
        return self.p.write(0, node, REG, frame)

    def read_resp(self, node, n=128):
        self.keepalive()
        r = self.p.transact(OP_READ, 0, node, 0, 0, b"\x00" * n, timeout=2.0)
        if not r or r["status"] != "Ok":
            return None
        return r["payload"]

    def drain(self, node):
        return parse_frame(self.read_resp(node))

    def connect(self, node, timeout=8.0):
        self.keepalive()
        t0 = time.time()
        while time.time() - t0 < timeout:
            try:
                w = self.write(body(0x11), node)
            except Exception:
                w = None
            if w and w["status"] == "Ok":
                return True
            time.sleep(0.05)
            if time.time() - t0 > 2:
                self.keepalive()
        return False

    def diag(self, node):
        self.drain(node)
        w = self.write(body(0x17), node)
        if not w or w["status"] != "Ok":
            return None
        for _ in range(4):
            time.sleep(0.15)
            fr = self.drain(node)
            if not fr or fr[0] != 0xA0 or len(fr[1]) < 25:
                continue
            if struct.unpack("<I", fr[1][:4])[0] == 0x17:
                words = struct.unpack("<6I", fr[1][:24])
                return {"words": words, "match": fr[1][24], "raw": fr[1].hex()}
        return None

    def update(self, node, img, verify=True):
        if len(img) % BLOCK:
            img += b"\xff" * ((-len(img)) % BLOCK)
        if not self.connect(node):
            return "CONNECT-FAIL"
        time.sleep(0.1)
        self.drain(node)
        for i in range(len(img) // BLOCK):
            w = None
            for _try in range(6):
                w = self.write(body(0x12, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK]), node)
                if w and w["status"] == "Ok":
                    break
                time.sleep(0.05)
            if not w or w["status"] != "Ok":
                return f"BLK{i}:{w['status'] if w else 'NONE'}"
        w = None
        for _try in range(6):
            w = self.write(body(0x13), node)
            if w and w["status"] == "Ok":
                break
            time.sleep(0.05)
        if not w or w["status"] != "Ok":
            return "EOF"
        for _ in range(6):
            time.sleep(0.15)
            fr = self.drain(node)
            if fr and len(fr[1]) >= 4 and struct.unpack("<I", fr[1][:4])[0] == 0x13:
                break
        if verify:
            for blk in (0, len(img) // BLOCK - 1):
                ok = False
                for _att in range(12):
                    w = self.write(body(0x14, struct.pack("<I", BASE + blk * BLOCK)), node)
                    time.sleep(0.25)
                    if not w or w["status"] != "Ok":
                        continue
                    fr = self.drain(node)
                    if not fr or len(fr[1]) < 8 + BLOCK:
                        continue
                    orig, addr = struct.unpack("<II", fr[1][:8])
                    if orig != 0x14 or addr != BASE + blk * BLOCK:
                        continue
                    if fr[1][8:8 + BLOCK] != img[blk * BLOCK:(blk + 1) * BLOCK]:
                        return f"REQBLK{blk}:MISMATCH"
                    ok = True
                    break
                if not ok:
                    return f"REQBLK{blk}:no-resp"
        w = None
        for _try in range(6):
            w = self.write(body(0x15), node)
            if w and w["status"] == "Ok":
                break
            time.sleep(0.05)
        if not w or w["status"] != "Ok":
            return "COMPLETE"
        time.sleep(0.15)
        fr = self.drain(node)
        return fr[0] if fr else "OK"

    def app_read(self, node, reg, n):
        self.keepalive()
        r = self.p.transact(OP_READ, 0, node, (reg >> 8) & 0xFF, reg & 0xFF, b"\x00" * n, timeout=2.0)
        if not r or r["status"] != "Ok":
            return None
        return r["payload"]

    def app_write(self, node, reg, data):
        self.keepalive()
        return self.p.write(0, node, reg, bytes(data))

    def regs(self, node):
        out = {}
        for name, reg, n in [("MODEL", 0x00, 2), ("FW+PROTO", 0x02, 2), ("UID_LO", 0x04, 4), ("NODE_ID", 0x06, 1)]:
            out[name] = self.app_read(node, reg, n)
        return out

    def scan(self):
        self.keepalive()
        r = self.p.scan()
        if not r or not r.get("payload"):
            return []
        pl = r["payload"]
        return [i * 8 + bit for i in range(len(pl)) for bit in range(8) if pl[i] >> bit & 1]


def main():
    cmd = sys.argv[1]
    h = Host()
    if cmd == "scan":
        print("devices:", [hex(a) for a in h.scan()])
    elif cmd == "diag":
        node = int(sys.argv[2], 0)
        print(f"diag @{node:#04x}:", h.diag(node))
    elif cmd == "regs":
        node = int(sys.argv[2], 0)
        for k, v in h.regs(node).items():
            print(f"@{node:#04x} {k}:", None if v is None else v.hex())
    elif cmd == "flash":
        node = int(sys.argv[2], 0)
        img = open(sys.argv[3], "rb").read()
        print(f"flash @{node:#04x} {len(img)}B ->", h.update(node, img), flush=True)
        time.sleep(1.0)
        print("diag after:", h.diag(node))
    elif cmd == "strobe":
        node = int(sys.argv[2], 0)
        r = h.app_write(node, 0x0063, b"\xf0")
        print(f"strobe @{node:#04x}:", r["status"] if r else None)
    h.p.close()


if __name__ == "__main__":
    main()
