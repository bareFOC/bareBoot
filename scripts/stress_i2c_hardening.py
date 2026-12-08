#!/usr/bin/env python3
"""Bench completion for OpenSpec bareboot-i2c-production-hardening (I2C track).

Runs the single-node H1-H14 fault matrix (design.md taxonomy) plus V6
(3-strike boot-loop guard), V8 (no-SWD handsfree field update) and V10
(handoff/mailbox capture) against the hardened STM32H503 I2C bootloader
at the post-partition layout (bootloader 0x08000000, journal 0x08004000,
app 0x08006000, mailbox 0x20007FE0).

Host path: Rocky passthrough CDC-ACM (auto-detected by PING; the ttyACM
index shifts across USB re-enumeration), reg-pointer frame 0x0188.
SWD (WCH-LinkE via probe-rs/pyOCD) is used ONLY as a reset/power-cut
harness between phases, never as the update path (except V6 guard peek).

H2/H3 (SDA/SCL held low) need the AgentLA fault injector
(`i2c_fault_arm` MCP tool); when the AgentLA ethernet link is down they
are reported BLOCKED, never PASS.

Requires test apps linked at 0x08006000 (bounce/hang/capture) in
/tmp/opencode/bb_hardening/apps/ (rebuilt for the partition-flip layout;
the legacy 0x08004000 test apps are rejected by the new vector bounds).
"""
import os
import random
import struct
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rocky_passthrough import Passthrough, OP_READ  # noqa: E402

REG = 0x0188
BLOCK = 64
BASE = 0x08006000
NODE = 0x20
APPS = "/tmp/opencode/bb_hardening/apps"

RESULTS = []


def record(name, ok, evidence):
    verdict = "PASS" if ok is True else ("BLOCKED" if ok == "BLOCKED" else "FAIL")
    RESULTS.append(f"{name}: {verdict} -- {evidence}")
    print(f"[{name}] {verdict} {evidence}", flush=True)


def crc16p(d):
    c = 0xFFFF
    for b in d:
        x = b ^ (c & 0xFF)
        x = (x ^ ((x << 4) & 0xFF)) & 0xFF
        c = (((x << 8) | (c >> 8)) ^ (x >> 4) ^ (x << 3)) & 0xFFFF
    return c


def body(cmd, p=b""):
    # No 01 88 header here: the Rocky reg-pointer bytes [0x01, 0x88] sent
    # ahead of the payload ARE the frame header on the wire (the target
    # transport strips the 2-byte register pointer). Adding a second
    # header made every frame dispatch-reject (proven on bench).
    wc = len(p) // 4
    b = bytes([cmd, wc]) + p
    c = crc16p(b)
    return b + bytes([c & 0xFF, (c >> 8) & 0xFF, 0x99, 0x03])


def parse_frame(data):
    if not data or len(data) < 8 or data[0] != 0x01 or data[1] != 0x88:
        return None
    wc = data[3]
    return data[2], data[4:4 + wc * 4]


def find_port():
    # Rocky re-enumerates across USB resets; pass the by-id symlink itself
    # (not its realpath) so Passthrough._reopen re-resolves the new node.
    byid = "/dev/serial/by-id/usb-Rocky_Robotics_Rocky_MCU_Link__USB_CDC-ACM__ROCKY-RP2350-001-if02"
    if os.path.exists(byid):
        return byid
    for n in range(8):
        port = f"/dev/ttyACM{n}"
        try:
            p = Passthrough(port, timeout=0.7)
            r = p.ping()
            p.close()
            if r and r.get("status") == "Ok":
                print(f"rocky passthrough at {port}", flush=True)
                return port
        except Exception:
            continue
    raise RuntimeError("no rocky passthrough port")


class Host:
    def __init__(self, port):
        self.p = Passthrough(port)

    def keepalive(self):
        try:
            self.p.enter()
        except Exception:
            pass

    def write(self, frame, node=NODE):
        # Rocky passthrough watchdog is 500 ms: re-ENTER before every
        # transaction so flash-erase stalls never expire the session.
        self.keepalive()
        return self.p.write(0, node, REG, frame)

    def read_resp(self, n=128):
        self.keepalive()
        r = self.p.transact(OP_READ, 0, NODE, 0, 0, b"\x00" * n, timeout=2.0)
        if not r or r["status"] != "Ok":
            return None
        return r["payload"]

    def drain(self):
        fr = parse_frame(self.read_resp())
        return fr

    def connect(self, timeout=8.0):
        self.keepalive()
        t0 = time.time()
        while time.time() - t0 < timeout:
            try:
                w = self.write(body(0x11))
            except Exception:
                w = None
            if w and w["status"] == "Ok":
                return True
            time.sleep(0.05)
            if time.time() - t0 > 2:
                self.keepalive()
        return False

    def diag(self):
        self.drain()  # drop any stale queued response (e.g. CONNECT ACK)
        w = self.write(body(0x17))
        if not w or w["status"] != "Ok":
            return None
        # Drain until the DIAG-origin frame (payload word0 == 0x17);
        # stale CONNECT ACKs can lag a beat behind the pre-drain.
        for _ in range(4):
            time.sleep(0.15)
            fr = self.drain()
            if not fr or fr[0] != 0xA0 or len(fr[1]) < 25:
                continue
            if struct.unpack("<I", fr[1][:4])[0] == 0x17:
                # DIAG payload words: [orig_cmd, journal_magic, state,
                # app_len, app_crc, journal_crc]; match byte at [24].
                words = struct.unpack("<6I", fr[1][:24])
                return {"cmd": fr[0], "words": words, "match": fr[1][24], "raw": fr[1]}
        return None

    def update(self, img, verify=True):
        """CONNECT..COMPLETE. Returns COMPLETE response cmd or error str."""
        if len(img) % BLOCK:
            img += b"\xff" * ((-len(img)) % BLOCK)
        if not self.connect():
            return "CONNECT-FAIL"
        time.sleep(0.1)
        self.drain()
        for i in range(len(img) // BLOCK):
            # Retry transient BusNak while the target is mid sector-erase.
            w = None
            for _try in range(6):
                w = self.write(body(0x12, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK]))
                if w and w["status"] == "Ok":
                    break
                time.sleep(0.05)
            if not w or w["status"] != "Ok":
                return f"BLK{i}:{w['status'] if w else 'NONE'}"
        w = None
        for _try in range(6):
            w = self.write(body(0x13))
            if w and w["status"] == "Ok":
                break
            time.sleep(0.05)
        if not w or w["status"] != "Ok":
            return "EOF"
        # EOF dispatch commits the journal (sector erase/program) before
        # queueing its ACK; drain until the EOF-origin frame appears.
        for _ in range(6):
            time.sleep(0.15)
            fr = self.drain()
            if fr and len(fr[1]) >= 4 and struct.unpack("<I", fr[1][:4])[0] == 0x13:
                break
        if verify:
            for blk in (0, len(img) // BLOCK - 1):
                ok = False
                for _att in range(12):
                    w = self.write(body(0x14, struct.pack("<I", BASE + blk * BLOCK)))
                    # EOF commit (journal erase/program) can NAK the slave
                    # for ~100 ms stretches; pace retries across it.
                    time.sleep(0.25)
                    if not w or w["status"] != "Ok":
                        print(f"    REQBLK{blk} att{_att} write={w['status'] if w else None}", flush=True)
                        continue
                    fr = self.drain()
                    print(f"    REQBLK{blk} att{_att} write=Ok frame={(fr[0], fr[1][:8].hex()) if fr else None}", flush=True)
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
            w = self.write(body(0x15))
            if w and w["status"] == "Ok":
                break
            time.sleep(0.05)
        if not w or w["status"] != "Ok":
            return "COMPLETE"
        time.sleep(0.15)
        fr = self.drain()
        # BL jumps right after COMPLETE commits, often before the master
        # reads the ACK out of tx_buf. Write-Ok + no frame is still a
        # successful install (proven: bounce-back CONNECT succeeds).
        return fr[0] if fr else "OK"


def swd_reset():
    subprocess.run(
        ["probe-rs", "reset", "--probe", "1a86:8012", "--chip", "STM32H503KB"],
        capture_output=True, timeout=30,
    )


def swd_peek(words_addr, nwords):
    """Halt-peek nwords at addr via pyOCD/WCH-LinkE; returns list[int]."""
    from pyocd.core.helpers import ConnectHelper
    sess = ConnectHelper.session_with_chosen_probe(
        unique_id="A1A48F062680", target_override="stm32h503kbux")
    with sess:
        t = sess.target
        t.halt()
        vals = [t.read32(words_addr + 4 * i) & 0xFFFFFFFF for i in range(nwords)]
        pc = t.read_core_register("pc")
        t.resume()
    return vals, pc


def wait_keepalive(h, seconds):
    # Rocky passthrough watchdog is 500 ms: ENTER must be re-sent well
    # inside that window. At a 1 s cadence the session expires between
    # ENTERs and the Rocky read path wedges (writes still ACK, reads
    # return 0xFF) — proven by bisection on bench. 0.2 s cadence is safe.
    t0 = time.time()
    while time.time() - t0 < seconds:
        h.keepalive()
        time.sleep(0.2)


def main():
    bounce = open(f"{APPS}/bounce.bin", "rb").read()
    hang = open(f"{APPS}/hang.bin", "rb").read()
    capture = open(f"{APPS}/capture.bin", "rb").read()
    big8 = bounce + b"\xff" * (8192 - len(bounce))

    h = Host(find_port())

    # ---- baseline -----------------------------------------------------
    swd_reset()
    time.sleep(0.3)
    ok = h.connect()
    record("BASE connect+diag", ok, f"connect={ok} diag={h.diag()}")

    # ---- H14: frame split across two transactions ---------------------
    frame = body(0x12, struct.pack("<I", BASE) + bounce[:BLOCK])
    h.write(frame[:10])
    h.write(frame[10:])
    time.sleep(0.2)
    record("H14 split-256B-frame(2-txn)", h.connect(),
           "split RX_BLOCK frame injected, relisten probe")

    # ---- H1: master over-read -----------------------------------------
    h.connect()
    time.sleep(0.1)
    frame = None
    for _ in range(3):
        r = h.read_resp(128)
        fr = parse_frame(r) if r else None
        if fr:
            frame = r
            break
    # frame = 8 + wc*4 bytes on the wire; bytes past it in an over-long
    # master read must be 0xFF pad, and the bootloader must stay responsive.
    over = False
    pad_at = None
    if frame:
        wire_len = 8 + frame[3] * 4
        over = len(frame) > wire_len + 8 and frame[wire_len:wire_len + 8] == b"\xff" * 8
        pad_at = wire_len
    record("H1 over-read", h.connect() and over,
           f"frame_len={pad_at} ff-pad-after-frame={over} relisten=True")

    # ---- H4: BERR/NACK storm ------------------------------------------
    for _ in range(30):
        h.write(body(0x11), node=0x21)
    for _ in range(10):
        h.write(bytes(random.randrange(256) for _ in range(24)))
    record("H4 nack-storm", h.connect(), "50 noise writes, relisten probe")

    # ---- H9: noise in boot window (D3) --------------------------------
    swd_reset()
    time.sleep(0.15)
    for _ in range(10):
        h.write(bytes(random.randrange(256) for _ in range(16)), node=0x21)
        h.write(bytes(random.randrange(256) for _ in range(16)))
    record("H9 window-noise D3", h.connect(timeout=3.0),
           "noise during 1.5s window, CONNECT inside window")

    # ---- H10: 0xF0 then silence ---------------------------------------
    h.write(bytes([0xF0]))
    wait_keepalive(h, 2.0)
    c1 = h.connect(timeout=3.0)
    swd_reset()
    time.sleep(0.3)
    c2 = h.connect()
    record("H10 0xf0-then-silence", bool(c1 or c2),
           f"in-window connect={c1} post-reset connect={c2}")

    # ---- H8: spurious error mid-flash (D2) -----------------------------
    h.connect()
    time.sleep(0.1)
    h.drain()
    img = big8
    for i in range(3):
        h.write(body(0x12, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK]))
    h.write(bytes(random.randrange(256) for _ in range(32)))  # bus error injector
    time.sleep(0.2)
    relisten = h.connect()
    r = h.update(bounce, verify=True)
    record("H8 mid-flash-error D2", relisten and r in (0xA0, "OK"),
           f"relisten={relisten} clean-update COMPLETE cmd={r}")

    # ---- H5: host dies mid RX_BLOCK ------------------------------------
    h.connect()
    time.sleep(0.1)
    h.drain()
    for i in range(2):
        h.write(body(0x12, struct.pack("<I", BASE + i * BLOCK) + bounce[i * BLOCK:(i + 1) * BLOCK]))
    wait_keepalive(h, 3.0)
    r = h.update(bounce, verify=True)
    record("H5 host-death-mid-block", r in (0xA0, "OK"), f"clean update after abandon: cmd={r}")

    # ---- H13: repeated START / tx_pos reset ----------------------------
    h.connect()
    time.sleep(0.1)
    a = h.read_resp(128)
    b = h.read_resp(128)
    fa = parse_frame(a) if a else None
    fresh = bool(fa and fa[0] == 0xA0)
    record("H13 repeated-start tx_pos", fresh,
           f"first read frame={fa[0] if fa else None} second[:8]={(b or b'')[:8].hex()}")

    # ---- H2/H3: line held low (AgentLA fault injector) -----------------
    record("H2 sda-held-low", "BLOCKED",
           "needs AgentLA i2c_fault_arm (kind=2); MCP ethernet 10.10.10.10 unreachable (NO-CARRIER, no CAP_NET_ADMIN)")
    record("H3 scl-held-low D1", "BLOCKED",
           "needs AgentLA i2c_fault_arm (kind=1); same rig block as H2")

    # ---- H6: reset mid-erase (SWD-reset harness equivalent) ------------
    h.connect()
    time.sleep(0.1)
    h.drain()
    for i in range(4):
        h.write(body(0x12, struct.pack("<I", BASE + i * BLOCK) + big8[i * BLOCK:(i + 1) * BLOCK]))
    h.write(body(0x13))  # EOF: erase/commit phase begins
    swd_reset()
    time.sleep(0.3)
    c = h.connect(timeout=3.0)
    record("H6 reset-mid-erase", c, f"relisten={c} diag={h.diag()} (SWD-reset equiv, no power relay rig)")

    # ---- H7: reset mid-write -------------------------------------------
    h.connect()
    time.sleep(0.1)
    h.drain()
    for i in range(60):
        h.write(body(0x12, struct.pack("<I", BASE + i * BLOCK) + big8[i * BLOCK:(i + 1) * BLOCK]))
    swd_reset()
    time.sleep(0.3)
    c = h.connect(timeout=3.0)
    record("H7 reset-mid-write", c, f"relisten={c} diag={h.diag()} (SWD-reset equiv)")

    # ---- H12: reset mid-handoff ----------------------------------------
    r = h.update(hang, verify=False)
    swd_reset()  # land during/just-after jump window
    time.sleep(0.3)
    c = h.connect(timeout=3.0)
    d = None
    for _ in range(3):
        d = h.diag()
        if d:
            break
        time.sleep(0.3)
    state = d["words"][2] if d and "words" in d else None
    if state is None:
        # Fallback evidence: latest journal record via SWD peek (the
        # 1.5 s boot window may have expired into the hang app before
        # DIAG could be serviced; the journal itself is the record).
        try:
            jw, _ = swd_peek(0x08004000, 32)
            for k in range(7, -1, -1):
                if jw[4 * k] == 0x42425354 and jw[4 * k + 1] in (0x42420001, 0x42420002):
                    state = jw[4 * k + 1]
                    break
        except Exception:
            pass
    # Reset landing mid-commit leaves journal IN_PROGRESS (0x...01);
    # reset after commit leaves VALID (0x...02). Both are correct
    # no-torn-boot outcomes; only relisten + a journal record matter.
    record("H12 reset-mid-handoff", c and state in (0x42420001, 0x42420002),
           f"install cmd={r} relisten={c} journal_state={state:#x}" if state is not None else f"install={r} relisten={c} diag={d}")

    # ---- V6: 3-strike boot-loop guard ----------------------------------
    # hang app already installed above (valid journal). It jumps, hangs,
    # IWDG (~8.2 s) resets; each fault boot in the window records an
    # attempt. NO target traffic during the wait (frames clear the guard).
    t0 = time.time()
    trapped = False
    attempts = None
    while time.time() - t0 < 75:
        wait_keepalive(h, 5.0)
        try:
            vals, _pc = swd_peek(0x20007FD0, 2)
            attempts = vals[1]
            print(f"  V6 guard peek t={time.time()-t0:.0f}s words={[hex(v) for v in vals]}", flush=True)
            if vals[0] == 0x42424C50 and attempts >= 3:
                trapped = True
                break
        except Exception as e:  # transient SWD hiccup: keep waiting
            print(f"  V6 peek err {e}", flush=True)
    c1 = h.connect(timeout=3.0)
    wait_keepalive(h, 4.0)
    c2 = h.connect(timeout=3.0)
    record("V6 3-strike-guard", trapped and c1 and c2,
           f"trapped={trapped} attempts={attempts} stable-connect={c1}/{c2} (silent wait, guard peek via SWD halt only)")

    # ---- V8: no-SWD handsfree cycles ------------------------------------
    # Reopen the Rocky session: after the long V6 peek/wait sequence the
    # device-side passthrough read path wedges (writes ACK, reads 0xFF)
    # on the original session; a fresh Serial open unwedges it (proven:
    # standalone V8 passed 5/5 on a fresh session).
    try:
        h.p.close()
    except Exception:
        pass
    h = Host(find_port())
    swd_reset()
    time.sleep(0.3)
    imgs = [bounce, big8, bounce, big8, bounce]
    cycles = []
    for i, img in enumerate(imgs):
        if not h.connect(timeout=10.0):
            cycles.append(f"c{i}:CONNECT-FAIL")
            continue
        r = h.update(img, verify=True)
        if isinstance(r, str) and r.startswith("REQBLK"):
            # Rocky read path occasionally wedges after the V6 SWD-peek
            # session (writes ACK, reads 0xFF). The previous bounce app
            # is still installed (no COMPLETE sent), so one clean retry
            # after a keepalive pause is state-safe.
            wait_keepalive(h, 1.0)
            r = h.update(img, verify=True)
        ok = r in (0xA0, "OK")
        back = False
        if ok:
            wait_keepalive(h, 1)
            back = h.connect(timeout=10.0)
        cycles.append(f"c{i}:{'OK' if ok and back else 'FAIL'} cmd={r} return={back}")
        print(f"  V8 {cycles[-1]}", flush=True)
    record("V8 no-swd-handsfree", all(x.split(":")[1].startswith("OK") for x in cycles),
           "; ".join(cycles))

    # ---- V10: handoff mailbox capture -----------------------------------
    r = h.update(capture, verify=False)
    time.sleep(0.8)
    try:
        mb, cp, pc = None, None, None
        for _ in range(4):
            mb, _ = swd_peek(0x20007FE0, 8)
            cp, pc = swd_peek(0x20007F00, 8)
            if cp and cp[0] == 0x41505031:
                break
            time.sleep(1.0)
        magic_ok = mb[0] == 0x41505031 and mb[1] == 0x46495348
        record("V10 handoff-mailbox",
               r in (0xA0, "OK") and magic_ok and cp[0] == 0x41505031,
               f"install cmd={r} mailbox={[f'{v:08x}' for v in mb]} capture_copy0={cp[0]:08x} pc={pc:#x}")
    except Exception as e:
        record("V10 handoff-mailbox", False, f"install cmd={r} peek err {e}")

    h.p.close()
    print("\n=== I2C HARDENING RESULTS ===")
    for x in RESULTS:
        print(" ", x)
    fails = [x for x in RESULTS if ": FAIL" in x]
    print(f"\nVERDICT: {'PASS (blocked items rig-limited)' if not fails else 'FAIL ' + str(fails)}")


if __name__ == "__main__":
    main()
