#!/usr/bin/env python3
"""Adversarial BareBoot-I2C lockout hunt on FishyServo (STM32H503KB @ 0x40).

Goal: FIND states where the bootloader stops listening on I2C and cannot be
recovered without SWD (production has no SWD -> fatal).  SWD is used ONLY
(a) to simulate power-cycle/reset between scenarios, (b) to recover/reflash
after a proven lockout, (c) read-only diagnostics after the fact.  SWD is
never part of a passing update cycle.

Usage:
    python3 stress_i2c_lockout_hunt.py [A B C D E F G H ...]   # default: all
Results are printed per scenario and saved to /tmp/opencode/lockout_results.json.
Fault test apps are generated with arm-none-eabi-gcc into /tmp/opencode/lockout_apps/.
"""
import sys, os, time, struct, subprocess, threading, random, json, glob
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rocky_passthrough import Passthrough, OP_READ, OP_ENTER, OP_EXIT, OP_WRITE

REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
REG = 0x0188
NODE = 0x40
BLOCK = 64
BASE = 0x08004000
APP_END = 0x0801A000
COMMIT = 0x0801A000
I2C2_BASE = 0x40005800
PROBE = "1a86:8012"
CHIP = "STM32H503KB"
BOUNCE = "/tmp/opencode/bounce_app.bin"
BLINK = os.path.join(SCRIPT_DIR, "..", "test-firmware", "blink-h503", "blink-h503.bin")
FRESH_BL = "/tmp/opencode/bareboot-i2c-fresh.bin"
FLASHER = os.path.join(SCRIPT_DIR, "flash_stm32h503_pyocd.py")
APPS_DIR = "/tmp/opencode/lockout_apps"
RESULTS = []
RESULTS_PATH = "/tmp/opencode/lockout_results.json"

CMD_CONNECT, CMD_RX_BLOCK, CMD_RX_EOF, CMD_REQ_BLOCK, CMD_COMPLETE, CMD_GETID, CMD_DIAG = 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17
ACK, NACK, CMDERR = 0xA0, 0xA1, 0xA2  # responses (best-effort labels)


_ROCKY_CACHE = None


def _is_rocky_tty(tty):
    """True iff this ttyACM hangs off a USB device with VID:PID 1209:524b."""
    name = os.path.basename(tty)
    try:
        node = os.path.realpath(f"/sys/class/tty/{name}/device")
    except Exception:
        return False
    for _ in range(8):
        try:
            with open(os.path.join(node, "idVendor")) as f:
                vend = f.read().strip().lower()
            with open(os.path.join(node, "idProduct")) as f:
                prod = f.read().strip().lower()
            return vend == "1209" and prod == "524b"
        except Exception:
            node = os.path.dirname(node)
    return False


def _probe_passthrough(port):
    """True iff `port` answers a passthrough OP_PING with a valid Ok frame."""
    try:
        p = Passthrough(port, timeout=1.0)
        try:
            r = p.ping()
            return bool(r and r.get("status") == "Ok")
        finally:
            p.close()
    except Exception:
        return False


def find_rocky(refresh=False):
    """Locate the Rocky Control passthrough ttyACM node.

    The Rocky exposes TWO CDC interfaces (observed: ACM2 + ACM3); only one
    speaks the passthrough protocol.  Candidates are restricted strictly to
    ttyACM nodes under USB VID:PID 1209:524b, /dev/ttyACM3 preferred, and
    confirmed by a real OP_PING.  Never touches any other USB device.
    """
    global _ROCKY_CACHE
    if not refresh and _ROCKY_CACHE and os.path.exists(_ROCKY_CACHE):
        return _ROCKY_CACHE
    cands = [t for t in sorted(glob.glob("/dev/ttyACM*")) if _is_rocky_tty(t)]
    cands.sort(key=lambda t: (t != "/dev/ttyACM3", t))
    for t in cands:
        if _probe_passthrough(t):
            _ROCKY_CACHE = t
            return t
    _ROCKY_CACHE = "/dev/ttyACM3"
    return _ROCKY_CACHE


class RobustPassthrough(Passthrough):
    def _reopen(self):
        try:
            self.ser.close()
        except Exception:
            pass
        for _ in range(100):
            port = find_rocky(refresh=True)
            if os.path.exists(port):
                break
            time.sleep(0.2)
        time.sleep(0.5)
        self.port = find_rocky(refresh=True)
        self.ser = __import__("serial").Serial(self.port, self.baud, timeout=0.35)
        self.buf = bytearray()
        time.sleep(0.05)
        try:
            self.ser.reset_input_buffer()
        except Exception:
            pass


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


def body_custom(cmd, wc, payload, crc_ok=True, trailer=(0x99, 0x03), extra=b""):
    b = bytes([cmd, wc]) + payload
    c = crc16p(b)
    if not crc_ok:
        c ^= 0x5A5A
    return b + bytes([c & 0xFF, (c >> 8) & 0xFF, trailer[0], trailer[1]]) + extra


def parse_frame(data):
    if not data:
        return None
    i = data.find(b"\x01\x88")
    if i < 0 or len(data) < i + 8:
        return None
    wc = data[i + 3]
    pay = data[i + 4:i + 4 + wc * 4]
    return data[i + 2], pay


def pad64(img):
    return img + b"\xff" * ((-len(img)) % BLOCK)


class Client:
    def __init__(self):
        self.p = RobustPassthrough(find_rocky())
        self.p.ser.timeout = 0.35  # fast failure detection (Rocky wedges return None, not errors)

    def reopen(self):
        try:
            self.p.close()
        except Exception:
            pass
        # refresh=True: Rocky may re-enumerate with swapped ACM numbers; the
        # cached node must be re-verified by ping, not just existence.
        self.p = RobustPassthrough(find_rocky(refresh=True))
        self.p.ser.timeout = 0.35

    def enter(self):
        try:
            return self.p.transact(OP_ENTER, 0xFF, 0, timeout=2.0)
        except Exception:
            self.reopen()
            return self.p.transact(OP_ENTER, 0xFF, 0, timeout=2.0)

    def exit_pt(self):
        try:
            return self.p.transact(OP_EXIT, 0xFF, 0, timeout=1.0)
        except Exception:
            return None

    def wf(self, cmd, payload=b""):
        """BareBoot frame via reg-prefix trick. Returns passthrough status str."""
        try:
            w = self.p.write(0, NODE, REG, body(cmd, payload))
        except Exception:
            self.reopen()
            w = self.p.write(0, NODE, REG, body(cmd, payload))
        return w["status"] if w else "NONE"

    def raw(self, data, reg=REG):
        """Write raw bytes after the 2-byte reg prefix (reg=0x0188 default)."""
        try:
            w = self.p.write(0, NODE, reg, bytes(data))
        except Exception:
            self.reopen()
            w = self.p.write(0, NODE, reg, bytes(data))
        return w["status"] if w else "NONE"

    def read_resp(self, n=160):
        try:
            r = self.p.transact(OP_READ, 0, NODE, 0, 0, b"\x00" * n, timeout=2.0)
        except Exception:
            self.reopen()
            r = self.p.transact(OP_READ, 0, NODE, 0, 0, b"\x00" * n, timeout=2.0)
        if not r or r["status"] != "Ok":
            return None
        return r["payload"]

    def connect_poll(self, timeout=10.0, interval=0.03):
        """Poll CONNECT (re-entering passthrough periodically). -> (ok, elapsed)

        Uses short transact timeouts and forces a ping-verified reopen after
        consecutive failures: after a Rocky USB re-enumeration the cached
        tty node can silently become the *other* CDC interface (writes time
        out with no exception), which must not starve the poll.
        """
        t0 = time.time()
        n = 0
        fails = 0
        self.enter()
        while time.time() - t0 < timeout:
            try:
                w = self.p.transact(OP_WRITE, 0, NODE, (REG >> 8) & 0xFF, REG & 0xFF,
                                     body(CMD_CONNECT), timeout=0.7)
            except Exception:
                try:
                    self.reopen()
                except Exception:
                    pass
                w = None
            if w and w["status"] == "Ok":
                # Write-ACK alone is insufficient (peripheral ACKs even if the
                # core is dead/halted or mid-jump-teardown): require an actual
                # CONNECT ack response queued by dispatch.
                time.sleep(0.05)
                data = self.read_resp(160)
                fr = parse_frame(data) if data else None
                if fr and len(fr[1]) >= 4 and struct.unpack("<I", fr[1][:4])[0] == CMD_CONNECT:
                    return True, time.time() - t0
                # no/invalid response yet: keep polling (re-dispatch CONNECT)
            n += 1
            fails += 1
            if fails >= 3:
                try:
                    self.reopen()
                    self.exit_pt()   # unwedge a Rocky stuck mid-I2C-transaction
                    self.enter()
                except Exception:
                    pass
                fails = 0
            elif n % 10 == 0:
                self.enter()
            time.sleep(interval)
        return False, time.time() - t0

    def req_block(self, addr):
        self.enter()
        st = self.wf(CMD_REQ_BLOCK, struct.pack("<I", addr))
        if st != "Ok":
            return None
        # Target dispatch can lag the host read right after a flash flush:
        # an early OP_READ returns Ok/0-bytes.  Retry reads before rewriting.
        for _ in range(4):
            time.sleep(0.2)
            data = self.read_resp()
            if not data:
                continue
            fr = parse_frame(data)
            if not fr:
                continue
            cmd, pay = fr
            if len(pay) < 8:
                continue
            orig, raddr = struct.unpack("<II", pay[:8])
            if orig != CMD_REQ_BLOCK or raddr != addr:
                continue  # stale ack (e.g. EOF ack still in TX buffer); re-read
            return pay[8:8 + BLOCK]
        return None

    def update(self, img, verify=False, stop_after_block=None):
        """Full CONNECT-less update (caller connected). stop_after_block=N sends
        N blocks then returns 'PARTIAL' (abandoned-session tests)."""
        img = pad64(img)
        nb = len(img) // BLOCK
        self.enter()
        for i in range(nb):
            w = self.p.write(0, NODE, REG, body(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK]))
            if not w or w["status"] != "Ok":
                return f"BLK{i}:{w['status'] if w else 'NONE'}"
            if stop_after_block is not None and i + 1 >= stop_after_block:
                return "PARTIAL"
        if self.wf(CMD_RX_EOF) != "Ok":
            return "EOF"
        if verify:
            for blk in (0, nb - 1):
                got = None
                for _ in range(4):
                    got = self.req_block(BASE + blk * BLOCK)
                    if got == img[blk * BLOCK:(blk + 1) * BLOCK]:
                        break
                if got != img[blk * BLOCK:(blk + 1) * BLOCK]:
                    return f"REQBLK{blk}:{'NONE' if got is None else 'MISMATCH'}"
        if self.wf(CMD_COMPLETE) != "Ok":
            return "COMPLETE"
        return "OK"

    def diag(self, payload=b""):
        self.enter()
        st = self.wf(CMD_DIAG, payload)
        time.sleep(0.1)
        data = self.read_resp()
        fr = parse_frame(data) if data else None
        return st, fr


C = Client()
BOUNCE_IMG = open(BOUNCE, "rb").read()
BLINK_IMG = open(BLINK, "rb").read()


def record(sid, scenario, result, evidence=""):
    RESULTS.append({"id": sid, "scenario": scenario, "result": result, "evidence": str(evidence)})
    print(f"[{sid}] {result}: {scenario} :: {evidence}", flush=True)
    try:
        with open(RESULTS_PATH, "w") as f:
            json.dump(RESULTS, f, indent=1)
    except Exception:
        pass


def swd_reset():
    try:
        subprocess.run(["probe-rs", "reset", "--probe", PROBE, "--chip", CHIP], capture_output=True, timeout=20)
    except Exception as e:
        print(f"  swd_reset failed: {e}", flush=True)


def swd_read(addr, nwords):
    try:
        o = subprocess.run(["probe-rs", "read", "--probe", PROBE, "--chip", CHIP, "b32", hex(addr), str(nwords)],
                           capture_output=True, text=True, timeout=25)
        vals = [int(x, 16) for x in o.stdout.split()]
        return vals
    except Exception:
        return []


def journal_parse(words):
    """Parse up to 32 commit slots (16B) from word list; stop at first erased."""
    out = []
    for s in range(len(words) // 4):
        m, st, ln, crc = words[s * 4:s * 4 + 4]
        if (m, st, ln, crc) == (0xFFFFFFFF,) * 4:
            break
        out.append({"slot": s, "magic": hex(m), "state": hex(st), "len": ln, "crc": hex(crc)})
    return out


def swd_diag(label):
    d = {"label": label}
    d["i2c2_CR1_OAR1_TIMINGR_ISR"] = [hex(x) for x in swd_read(I2C2_BASE, 8)]
    scb = swd_read(0xE000ED08, 12)
    if len(scb) >= 12:
        d["VTOR"] = hex(scb[0]); d["SHCSR"] = hex(scb[7]); d["CFSR"] = hex(scb[8]); d["HFSR"] = hex(scb[9])
    d["RCC_RSR"] = [hex(x) for x in swd_read(0x44020CF4, 1)]
    d["IWDG_KR_PR_RLR_SR"] = [hex(x) for x in swd_read(0x40003000, 4)]
    d["FLASH_NSCR_OPTSR_CUR_WRP1R_CUR"] = [hex(x) for x in swd_read(0x40022028, 1)] + \
        [hex(x) for x in swd_read(0x40022050, 1)] + [hex(x) for x in swd_read(0x400220E8, 1)]
    d["app_vector"] = [hex(x) for x in swd_read(BASE, 2)]
    d["bootloader_vector"] = [hex(x) for x in swd_read(0x08000000, 2)]
    d["sram_guard_mailbox_0x20007FC0"] = [hex(x) for x in swd_read(0x20007FC0, 16)]
    d["commit_journal_first32slots"] = journal_parse(swd_read(COMMIT, 128))
    print(f"  SWD-DIAG {label}: {json.dumps(d)}", flush=True)
    return d


def recover_catch_window(timeout=20.0):
    """Poll CONNECT in a thread and SWD-reset (simulated power-cycle) so the
    poll lands inside the 1.5 s boot window. Returns (ok, elapsed).

    Retries with a client reopen between attempts: a Rocky wedge caused by
    resetting the target mid-transaction can eat a whole 1.5 s window.
    """
    per = min(6.0, timeout)
    attempts = max(1, int(timeout // per))
    res = {}
    for a in range(attempts):
        def poller():
            res["ok"], res["t"] = C.connect_poll(per)
        th = threading.Thread(target=poller, daemon=True)
        th.start()
        time.sleep(0.3)
        swd_reset()
        th.join(per + 5)
        if res.get("ok"):
            return True, res.get("t", -1)
        try:
            C.reopen(); C.exit_pt(); C.enter()
        except Exception:
            pass
    return False, res.get("t", -1)


def install_bounce(verify=True):
    ok, _ = C.connect_poll(6.0)
    if not ok:
        return "NO-CONNECT"
    r = C.update(BOUNCE_IMG, verify=verify)
    if r != "OK":
        return f"UPDATE-{r}"
    time.sleep(0.4)
    ok2, _ = C.connect_poll(10.0)
    return "OK" if ok2 else "NO-RETURN"


def ensure_clean(tag):
    """Restore a known-good state: bootloader listening + bounce app installed.
    Uses SWD reset+poll (power-cycle simulation), escalating to pyOCD reflash."""
    ok, _ = C.connect_poll(4.0)
    if not ok:
        ok, t = recover_catch_window(20.0)
        print(f"  ensure_clean({tag}): reset+poll ok={ok} t={t}", flush=True)
    if not ok:
        print(f"  ensure_clean({tag}): pyOCD recovery flash...", flush=True)
        try:
            subprocess.run(["python3", FLASHER, FRESH_BL, "0x08000000"], capture_output=True, timeout=180)
        except Exception as e:
            print(f"  pyocd failed: {e}", flush=True)
        ok, _ = C.connect_poll(15.0)
    if not ok:
        return False
    r = install_bounce(verify=False)
    print(f"  ensure_clean({tag}): install_bounce={r}", flush=True)
    if r != "OK":
        ok2, _ = recover_catch_window(15.0)
        if ok2:
            r = install_bounce(verify=False)
            print(f"  ensure_clean({tag}) retry install_bounce={r}", flush=True)
    return r == "OK"


def expect_listen(sid, scenario, timeout=10.0, poll=True):
    if poll:
        ok, t = C.connect_poll(timeout)
    else:
        ok, t = False, timeout
    record(sid, scenario, "PASS" if ok else "LOCKOUT", f"connect_ok={ok} after={t:.2f}s poll_timeout={timeout}")
    return ok


def build_fault_apps():
    os.makedirs(APPS_DIR, exist_ok=True)
    ld = os.path.join(APPS_DIR, "link.ld")
    with open(ld, "w") as f:
        f.write("MEMORY { FLASH (rx) : ORIGIN = 0x08004000, LENGTH = 0x1000 }\n"
                "SECTIONS { .vectors 0x08004000 : { *(.vectors) } .text 0x08004040 : { *(.text) } }\n")
    iwdg_start = """
    ldr r0, =0x40003000
    ldr r1, =0x0000CCCC
    str r1, [r0]
    ldr r1, =0x00005555
    str r1, [r0]
    movs r1, #3
    str r1, [r0, #4]
    ldr r1, =2000
    str r1, [r0, #8]
    2: ldr r1, [r0, #12]
    tst r1, #3
    bne 2b
    ldr r1, =0x0000AAAA
    str r1, [r0]
    """
    scribble = """
    ldr r0, =0x20007FC0
    ldr r1, =0xFFFFFFFF
    movs r2, #16
    1: str r1, [r0], #4
    subs r2, #1
    bne 1b
    ldr r0, =0xE000ED0C
    ldr r1, =0x05FA0004
    str r1, [r0]
    3: b 3b
    """
    apps = {
        # name: (sp, pc, body)
        "hf_noiwdg":    (0x20008000, 0x08004041, "udf #0\n1: b 1b"),
        "hf_iwdg":      (0x20008000, 0x08004041, iwdg_start + "    udf #0\n1: b 1b"),
        "evil_feed":    (0x20008000, 0x08004041, iwdg_start + "    cpsid i\n1: ldr r1, =0x0000AAAA\n    ldr r0, =0x40003000\n    str r1, [r0]\n    b 1b"),
        "nofeed_loop":  (0x20008000, 0x08004041, "cpsid i\n1: b 1b"),
        "badsp_zero":   (0x00000000, 0x08004041, "1: b 1b"),
        "badsp_flash":  (0x08004000, 0x08004041, "1: b 1b"),
        "badpc_even":   (0x20008000, 0x08004040, "1: b 1b"),
        "badpc_ram":    (0x20008000, 0x20000001, "1: b 1b"),
        "scribble_soft": (0x20008000, 0x08004041, scribble),
    }
    built = {}
    for name, (sp, pc, code) in apps.items():
        src = os.path.join(APPS_DIR, name + ".s")
        elf = os.path.join(APPS_DIR, name + ".elf")
        binp = os.path.join(APPS_DIR, name + ".bin")
        vecs = "\n".join(["    .word 0x%08X" % sp, "    .word 0x%08X" % pc] + ["    .word 0x08004041"] * 14)
        with open(src, "w") as f:
            f.write('.syntax unified\n.cpu cortex-m33\n.thumb\n'
                    '.section .vectors,"a",%progbits\n' + vecs + '\n'
                    '.section .text,"ax",%progbits\n.global _start\n.thumb_func\n_start:\n    ' + code.replace("\n", "\n    ") + "\n")
        r = subprocess.run(["arm-none-eabi-gcc", "-nostdlib", "-T", ld, src, "-o", elf], capture_output=True, text=True)
        if r.returncode != 0:
            print(f"  BUILD FAIL {name}: {r.stderr[:300]}", flush=True)
            continue
        subprocess.run(["arm-none-eabi-objcopy", "-O", "binary", elf, binp], check=True)
        data = open(binp, "rb").read()
        built[name] = data
        two = struct.unpack("<II", data[:8])
        print(f"  built {name}: {len(data)}B SP={two[0]:08x} PC={two[1]:08x}", flush=True)
    return built


# ---------------------------------------------------------------- phases

def phase_A():
    print("=== PHASE A: malformed frames ===", flush=True)
    # A1-A4 CRC/trailer/word_count defects (each followed by CONNECT probe)
    cases = [
        ("A1-badcrc-connect", body_custom(CMD_CONNECT, 0, b"", crc_ok=False)),
        ("A1-badcrc-rxblock", body_custom(CMD_RX_BLOCK, 17, struct.pack("<I", BASE) + BOUNCE_IMG[:64], crc_ok=False)),
        ("A2-badtrailer", body_custom(CMD_CONNECT, 0, b"", trailer=(0x99, 0x04))),
        ("A2-badtrailer2", body_custom(CMD_CONNECT, 0, b"", trailer=(0x00, 0x00))),
        ("A3-wc0-payload", body_custom(CMD_CONNECT, 0, b"\xde\xad\xbe\xef\x01\x02\x03\x04")),
        ("A4-wcbig250", body_custom(CMD_CONNECT, 250, b"\x00" * 8)),
        ("A4-wc46-trunc", body_custom(CMD_CONNECT, 46, b"\x00" * 8)),
        ("A4-wc255", body_custom(CMD_RX_BLOCK, 255, struct.pack("<I", BASE) + b"\xaa" * 64)),
    ]
    for sid, fr in cases:
        C.enter(); st = C.raw(fr)
        ok, t = C.connect_poll(5.0)
        record(sid, f"malformed {sid} write_status={st}", "PASS" if ok else "LOCKOUT", f"relisten={ok} in {t:.2f}s")
        if not ok: ensure_clean(sid)

    # A5 truncated at every length 1..15 (CONNECT frame and RX_BLOCK frame prefixes)
    cf = body(CMD_CONNECT)
    rb = body(CMD_RX_BLOCK, struct.pack("<I", BASE) + BOUNCE_IMG[:64])
    allok = True
    ev = []
    for ln in range(1, 16):
        C.enter(); C.raw(rb[:ln]); time.sleep(0.03)
        ok, _ = C.connect_poll(3.0)
        ev.append(f"rxblk@{ln}={ok}")
        allok &= ok
        if not ok: ensure_clean(f"A5-{ln}"); break
    for ln in range(1, 9):
        C.enter(); C.raw(cf[:ln]); time.sleep(0.03)
        ok, _ = C.connect_poll(3.0)
        ev.append(f"conn@{ln}={ok}")
        allok &= ok
        if not ok: ensure_clean(f"A5c-{ln}"); break
    record("A5-truncated-1..15", "truncated frames every length 1..15", "PASS" if allok else "LOCKOUT", " ".join(ev))

    # A6 split header/body across two I2C transactions with delays.
    for delay in (0.0, 0.1, 2.0, 10.0):
        C.enter()
        # txn1: 01 88 11  (header+cmd via reg prefix + 1 data byte)
        C.p.write(0, NODE, REG, bytes([CMD_CONNECT]))
        time.sleep(delay)
        # txn2: 00 <crcL crcH 99 03>  (wc=0 byte encoded as reg low byte)
        crc = crc16p(bytes([CMD_CONNECT, 0]))
        C.p.write(0, NODE, 0x0000, bytes([crc & 0xFF, (crc >> 8) & 0xFF, 0x99, 0x03]))
        ok, t = C.connect_poll(5.0)
        record(f"A6-split-delay{delay}", f"header split across txns, delay={delay}s", "PASS" if ok else "LOCKOUT",
               f"relisten={ok} in {t:.2f}s ( halves individually invalid by design; full CONNECT after works)")

    # A7 garbage floods
    ev = []
    allok = True
    for trial in range(4):
        C.enter()
        if trial == 0:
            data = bytes(random.randrange(256) for _ in range(250))
        elif trial == 1:
            data = b"\x01\x88" + bytes(random.randrange(256) for _ in range(100))
        elif trial == 2:
            data = bytes([0x01]) * 200
        else:
            data = b"\xff" * 250
        st = C.raw(data)
        ok, _ = C.connect_poll(5.0)
        ev.append(f"t{trial}(st={st},listen={ok})")
        allok &= ok
        if not ok: ensure_clean(f"A7-{trial}")
    record("A7-garbage-flood", "garbage floods x4 (250B random/header+garbage/0x01x200/0xFF)", "PASS" if allok else "LOCKOUT", " ".join(ev))

    # A8 RX_BLOCK address attacks (bootloader & commit regions must be protected)
    bl_vec_before = swd_read(0x08000000, 2)
    commit_before = swd_read(COMMIT, 8)
    ev = []
    allok = True
    for addr in (0x08000000, BASE - 64, BASE + 2, APP_END - 32, APP_END, APP_END + 64, 0xFFFFFFFF, 0x00000000):
        okc, _ = C.connect_poll(5.0)
        if not okc: ensure_clean("A8"); continue
        C.enter()
        st = C.wf(CMD_RX_BLOCK, struct.pack("<I", addr) + BOUNCE_IMG[:64])
        ok, _ = C.connect_poll(5.0)
        ev.append(f"addr={addr:08x}:wst={st},listen={ok}")
        allok &= ok
        if not ok: ensure_clean("A8b")
    bl_vec_after = swd_read(0x08000000, 2)
    commit_after = swd_read(COMMIT, 8)
    protected = (bl_vec_before == bl_vec_after) and (commit_before == commit_after)
    ev.append(f"bootloader_vector_unchanged={bl_vec_before == bl_vec_after} commit_first8words_unchanged={commit_before == commit_after}")
    record("A8-bad-addresses", "RX_BLOCK addr below/base-64/unaligned(2)/END-32/END/END+64/FFFFFFFF/0", "PASS" if (allok and protected) else ("NEAR" if allok else "LOCKOUT"), "; ".join(ev))

    # A9 wrong RX_BLOCK data lengths (+ wc=0)
    ev = []; allok = True
    for ln in (0, 4, 32, 60, 68, 128):
        okc, _ = C.connect_poll(5.0)
        if not okc: ensure_clean("A9"); continue
        pay = struct.pack("<I", BASE) + bytes(ln)
        C.enter(); st = C.wf(CMD_RX_BLOCK, pay)
        ok, _ = C.connect_poll(5.0)
        ev.append(f"datalen={ln}:wst={st},listen={ok}")
        allok &= ok
    record("A9-bad-rxblock-lengths", "RX_BLOCK data len 0/4/32/60/68/128 (expect reject, session not started)", "PASS" if allok else "LOCKOUT", "; ".join(ev))

    # A10 out-of-order / duplicate blocks, then complete the in-order image
    img = pad64(BOUNCE_IMG)
    C.connect_poll(5.0); C.enter()
    sts = []
    sts.append(C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + BLOCK) + img[BLOCK:2 * BLOCK]))          # blk1 first -> reject
    sts.append(C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + img[0:BLOCK]))                            # blk0 ok
    sts.append(C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + img[0:BLOCK]))                            # dup blk0 -> reject
    sts.append(C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + 2 * BLOCK) + img[2 * BLOCK:3 * BLOCK]))    # blk2 early -> reject
    sts.append(C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + BLOCK) + img[BLOCK:2 * BLOCK]))            # blk1 ok
    sts.append(C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + 2 * BLOCK) + img[2 * BLOCK:3 * BLOCK]))    # blk2 ok
    sts.append(C.wf(CMD_RX_EOF))
    sts.append(C.wf(CMD_COMPLETE))
    time.sleep(0.5)
    ok, _ = C.connect_poll(10.0)
    record("A10-out-of-order-dup", "out-of-order/duplicate RX_BLOCK then in-order completion (bounce returns)", "PASS" if ok else "LOCKOUT", f"statuses={sts} relisten={ok}")

    # A11 EOF/COMPLETE with no blocks against blank app (force blank via bounce-less state is
    # destructive to set up; instead: start 1 FF block (in-progress), CONNECT resets, then EOF+COMPLETE zero)
    C.connect_poll(5.0); C.enter()
    C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + b"\xff" * 64)   # starts update, kills existing valid
    okc, _ = C.connect_poll(5.0)                                  # CONNECT resets session
    C.enter()
    st_eof = C.wf(CMD_RX_EOF)
    st_cmp = C.wf(CMD_COMPLETE)                                   # expect COMMAND_ERROR at protocol level (write still Ok)
    time.sleep(0.2)
    data = C.read_resp()
    fr = parse_frame(data) if data else None
    ok, _ = C.connect_poll(5.0)
    record("A11-eof-complete-noblocks-torn", "EOF+COMPLETE with 0 blocks after aborted FF block (must NOT jump/commit)", "PASS" if ok else "LOCKOUT",
           f"connect_reset_listen={okc} eof_wst={st_eof} complete_wst={st_cmp} last_resp_cmd={fr[0] if fr else None} relisten={ok}")
    ensure_clean("A11")  # reinstall bounce (previous valid app was invalidated by the FF block)

    # A12 COMPLETE twice back-to-back; RX_BLOCK raced immediately after COMPLETE
    C.connect_poll(5.0)
    r = C.update(BOUNCE_IMG, stop_after_block=None) if False else None
    img = pad64(BOUNCE_IMG)
    C.enter()
    for i in range(len(img) // BLOCK):
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK])
    C.wf(CMD_RX_EOF)
    s1 = C.wf(CMD_COMPLETE)
    s2 = C.wf(CMD_COMPLETE)   # immediate second COMPLETE (may race jump/bounce)
    s3 = C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + len(img)) + b"\xaa" * 64)  # raced RX_BLOCK after COMPLETE
    time.sleep(0.6)
    ok, _ = C.connect_poll(10.0)
    d = swd_diag("A12-after")
    record("A12-complete-twice-rx-after", "COMPLETE x2 immediate + RX_BLOCK raced after COMPLETE", "PASS" if ok else "LOCKOUT",
           f"complete1={s1} complete2={s2} rx_after={s3} relisten={ok} journal_tail={d['commit_journal_first32slots'][-3:]}")
    ensure_clean("A12")

    # A13 DIAG abuse + stale first-record evidence
    ev = []; allok = True
    for pay in (b"", b"\xde\xad\xbe\xef", b"\x00" * 16, bytes(range(16))):
        st, fr = C.diag(pay)
        ev.append(f"paylen={len(pay)}:wst={st},resp={fr[0] if fr else None}")
    for _ in range(5):
        st, fr = C.diag(b"")
    ok, _ = C.connect_poll(5.0)
    d = swd_diag("A13-after-diag")
    record("A13-diag-abuse", "DIAG garbage payloads x4 + x5 rapid (note: DIAG reads commit slot0 only)", "PASS" if ok else "LOCKOUT",
           "; ".join(ev) + f" relisten={ok} journal={d['commit_journal_first32slots'][:4]}")

    # A14 0xF0 strobe variants (2-byte reg pointer is the passthrough minimum)
    ev = []
    C.enter(); ev.append(f"[F0,00]={C.p.write(0, NODE, 0xF000, b'')['status']}")
    C.enter(); ev.append(f"[00,F0]={C.p.write(0, NODE, 0x00F0, b'')['status']}")
    C.enter(); ev.append(f"[01,88,F0]={C.raw(bytes([0xF0]))}")
    C.enter(); ev.append(f"[F0,00,00]={C.p.write(0, NODE, 0xF000, b'\x00')['status']}")
    ok, _ = C.connect_poll(5.0)
    record("A14-f0-strobes", "0xF0 strobe variants via reg tricks ([F0,00],[00,F0],[01 88 F0],[F0 00 00])", "PASS" if ok else "LOCKOUT",
           "; ".join(ev) + f" relisten={ok}")

    # A15 unknown commands / payloads on no-payload commands
    ev = []; allok = True
    for cmd in (0x00, 0x10, 0x99, 0xFF):
        C.enter(); st = C.wf(cmd)
        time.sleep(0.08); data = C.read_resp(); fr = parse_frame(data) if data else None
        ev.append(f"cmd={cmd:02x}:wst={st},resp_cmd={fr[0] if fr else None}")
    C.enter(); st = C.wf(CMD_CONNECT, b"\xaa" * 8)
    ok, _ = C.connect_poll(5.0)
    ev.append(f"CONNECT+payload:wst={st},listen={ok}")
    record("A15-unknown-cmds", "unknown cmds 00/10/99/FF + CONNECT with garbage payload", "PASS" if ok else "LOCKOUT", "; ".join(ev))


def full_update_expect_return(img, verify=True):
    okc, _ = C.connect_poll(8.0)
    if not okc:
        return "NO-CONNECT"
    r = C.update(img, verify=verify)
    if r != "OK":
        return r
    time.sleep(0.4)
    ok, _ = C.connect_poll(10.0)
    return "OK+RETURN" if ok else "OK-NORETURN"


def phase_B():
    print("=== PHASE B: reset/power-cycle timing sweep ===", flush=True)
    img = pad64(BOUNCE_IMG)

    # B1 reset during CONNECT poll (thread polls, reset lands mid-poll) x3
    ev = []
    for trial in range(3):
        ok, t = recover_catch_window(10.0)
        ev.append(f"trial{trial}:ok={ok}@{t:.1f}s")
    record("B1-reset-during-connect", "SWD reset while CONNECT-poll thread active x3", "PASS" if all("ok=True" in e for e in ev) else "LOCKOUT", "; ".join(ev))
    ensure_clean("B1")

    def trial(mid_fn, sid, desc):
        okc, _ = C.connect_poll(8.0)
        if not okc:
            record(sid, desc, "NEAR", "pre-CONNECT failed; ensure_clean"); ensure_clean(sid); return
        mid_fn()
        ok, t = C.connect_poll(10.0)
        record(sid, desc, "PASS" if ok else "LOCKOUT", f"relisten={ok} in {t:.2f}s")
        if not ok:
            d = swd_diag(sid); ensure_clean(sid)
        else:
            # normalize: reinstall bounce so next trial starts from a valid app
            r = install_bounce(verify=False)
            if r != "OK": ensure_clean(sid)

    def send_blocks(n):
        C.enter()
        for i in range(n):
            C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK])

    trial(lambda: (send_blocks(1), swd_reset()), "B2-reset-after-blk0", "reset after RX_BLOCK #0 (192B img)")
    trial(lambda: (send_blocks(len(img) // BLOCK), swd_reset()), "B3-reset-after-lastblk", "reset after last RX_BLOCK, before EOF")

    for delay in (0.0, 0.01, 0.05):
        def mk(d=delay):
            def f():
                send_blocks(len(img) // BLOCK)
                C.wf(CMD_RX_EOF)
                time.sleep(d)
                swd_reset()
            return f
        trial(mk(), f"B4-reset-after-eof-{delay}", f"reset {delay}s after RX_EOF write returns")

    # B5 COMPLETE-commit window hammer: reset at many delays after COMPLETE write, x2 each
    ev_all = []; fails = 0
    for delay in (0.0, 0.001, 0.003, 0.006, 0.01, 0.02, 0.05, 0.1, 0.2):
        for rep in range(2):
            okc, _ = C.connect_poll(8.0)
            if not okc:
                ensure_clean("B5"); okc, _ = C.connect_poll(8.0)
            C.enter()
            for i in range(len(img) // BLOCK):
                C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK])
            C.wf(CMD_RX_EOF)
            C.wf(CMD_COMPLETE)
            time.sleep(delay)
            swd_reset()
            ok, t = C.connect_poll(10.0)
            ev_all.append(f"d={delay}r{rep}:{'LISTEN' if ok else 'FAIL'}@{t:.1f}s")
            if not ok:
                fails += 1
                swd_diag(f"B5-fail-d{delay}r{rep}")
                ensure_clean("B5fail")
            else:
                r = install_bounce(verify=False)
                if r != "OK": ensure_clean("B5norm")
    record("B5-reset-at-complete-x18", "reset hammered at COMPLETE commit window (9 delays x2)", "PASS" if fails == 0 else "LOCKOUT",
           "; ".join(ev_all))

    # B6 reset during jump (after COMPLETE tx-drain)
    for delay in (0.15, 0.3):
        def mk(d=delay):
            def f():
                send_blocks(len(img) // BLOCK)
                C.wf(CMD_RX_EOF); C.wf(CMD_COMPLETE)
                time.sleep(d); swd_reset()
            return f
        trial(mk(), f"B6-reset-at-jump-{delay}", f"reset {delay}s after COMPLETE (jump window; bounce app)")

    # B7 reset during 8KiB sector erase (first block of a page) and during page flush
    big = pad64(BOUNCE_IMG + b"\xff" * (8192 - len(BOUNCE_IMG)))
    ev = []
    for delay in (0.0, 0.01, 0.03):
        okc, _ = C.connect_poll(8.0)
        if not okc: ensure_clean("B7"); continue
        C.enter()
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + big[:BLOCK])  # triggers 8K erase in target
        time.sleep(delay)
        swd_reset()
        ok, t = C.connect_poll(10.0)
        ev.append(f"erase-reset d={delay}:listen={ok}@{t:.1f}s")
        if not ok: swd_diag("B7-erase"); ensure_clean("B7")
        else:
            r = install_bounce(verify=False)
            if r != "OK": ensure_clean("B7n")
    record("B7-reset-during-erase", "reset 0/10/30ms after first block (8KiB sector erase in flight)", "PASS" if all("listen=True" in e for e in ev) else "LOCKOUT", "; ".join(ev))

    ev = []
    for delay in (0.0, 0.005, 0.02):
        okc, _ = C.connect_poll(8.0)
        if not okc: ensure_clean("B7f"); continue
        C.enter()
        for i in range(127):
            C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + big[i * BLOCK:(i + 1) * BLOCK])
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + 127 * BLOCK) + big[127 * BLOCK:128 * BLOCK])  # fills page -> flush
        time.sleep(delay)
        swd_reset()
        ok, t = C.connect_poll(10.0)
        ev.append(f"flush-reset d={delay}:listen={ok}@{t:.1f}s")
        if not ok: swd_diag("B7-flush"); ensure_clean("B7f")
        else:
            r = install_bounce(verify=False)
            if r != "OK": ensure_clean("B7fn")
    record("B7-reset-during-flush", "reset 0/5/20ms after page-filling block (8KiB program in flight)", "PASS" if all("listen=True" in e for e in ev) else "LOCKOUT", "; ".join(ev))


def phase_C():
    print("=== PHASE C: host stalls ===", flush=True)
    img = pad64(BOUNCE_IMG)
    # C1 mid-update stall 35 s between blocks (journal IN_PROGRESS; integrity already false)
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter()
        for i in range(len(img) // BLOCK):
            if i == 1:
                print("  C1 stalling 35s mid-update...", flush=True)
                time.sleep(35)
                C.enter()
            C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK])
        C.wf(CMD_RX_EOF); C.wf(CMD_COMPLETE)
        time.sleep(0.5)
        ok, _ = C.connect_poll(10.0)
        record("C1-stall35-midupdate", "35s host stall between RX_BLOCKs then finish (bounce return)", "PASS" if ok else "LOCKOUT", f"relisten={ok}")
    else:
        record("C1-stall35-midupdate", "35s host stall between RX_BLOCKs", "NEAR", "pre-CONNECT failed"); ensure_clean("C1")

    # C2 stall 35 s after CONNECT with valid *bounce* app (idle-timeout jump to cooperative app)
    okc, _ = C.connect_poll(8.0)
    if okc:
        # single CONNECT already done by poll; now silence 35s (passthrough will expire on Rocky side)
        print("  C2 stalling 35s after CONNECT (bounce app valid)...", flush=True)
        time.sleep(35)
        ok, t = C.connect_poll(12.0)
        record("C2-stall35-after-connect-bounce", "35s stall after CONNECT, valid bounce app (30s idle-jump -> app bounces back)", "PASS" if ok else "LOCKOUT", f"relisten={ok} in {t:.1f}s")
    else:
        record("C2-stall35-after-connect-bounce", "35s stall after CONNECT, valid bounce app", "NEAR", "pre-stall CONNECT poll failed (host path?)")
        ensure_clean("C2pre")

    # C4 passthrough exit/re-enter mid-transfer
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter()
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + img[:BLOCK])
        C.exit_pt()
        time.sleep(2.0)
        C.enter()
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + BLOCK) + img[BLOCK:2 * BLOCK])
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + 2 * BLOCK) + img[2 * BLOCK:3 * BLOCK])
        C.wf(CMD_RX_EOF); C.wf(CMD_COMPLETE)
        time.sleep(0.5)
        ok, _ = C.connect_poll(10.0)
        record("C4-passthrough-exit-midupdate", "OP_EXIT passthrough mid-transfer, wait 2s, re-enter, finish", "PASS" if ok else "LOCKOUT", f"relisten={ok}")
    else:
        record("C4-passthrough-exit-midupdate", "OP_EXIT passthrough mid-transfer, wait 2s, re-enter, finish", "NEAR", "pre-CONNECT failed")
        ensure_clean("C4")

    # C5 kill/reopen host client mid-transfer (simulates host process death)
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter()
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + img[:BLOCK])
        C.reopen()  # abrupt: serial closed & reopened, no protocol goodbye
        time.sleep(1.0)
        C.enter()
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + BLOCK) + img[BLOCK:2 * BLOCK])
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + 2 * BLOCK) + img[2 * BLOCK:3 * BLOCK])
        C.wf(CMD_RX_EOF); C.wf(CMD_COMPLETE)
        time.sleep(0.5)
        ok, _ = C.connect_poll(10.0)
        record("C5-client-kill-midupdate", "host client serial killed/reopened mid-transfer, then finish", "PASS" if ok else "LOCKOUT", f"relisten={ok}")
    else:
        ensure_clean("C5")

    # C6 rapid-fire CONNECT x30 then a full update
    ev = []
    C.connect_poll(8.0)
    C.enter()
    t0 = time.time()
    for _ in range(30):
        ev.append(C.wf(CMD_CONNECT))
    dt = time.time() - t0
    r = full_update_expect_return(BOUNCE_IMG, verify=True)
    record("C6-connect-storm-x30", "30 CONNECTs back-to-back then verified bounce update", "PASS" if (r == "OK+RETURN" and ev.count("Ok") >= 25) else "NEAR",
           f"connect_ok={ev.count('Ok')}/30 in {dt:.1f}s update={r}")


def phase_D():
    print("=== PHASE D: abandoned sessions ===", flush=True)
    img = pad64(BOUNCE_IMG)
    blink = pad64(BLINK_IMG)
    # D1 abandoned partial blink update, then CONNECT, then second update over it
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter()
        for i in range(5):
            C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + blink[i * BLOCK:(i + 1) * BLOCK])
        ok, _ = C.connect_poll(8.0)
        r = full_update_expect_return(BOUNCE_IMG, verify=True)
        record("D1-abandon-then-second-update", "abandon 5-block blink update; CONNECT; second (bounce) update over it", "PASS" if (ok and r == "OK+RETURN") else "LOCKOUT",
               f"relisten_after_abandon={ok} second_update={r}")
    else:
        record("D1-abandon-then-second-update", "abandon 5-block blink update; CONNECT; second update over it", "NEAR", "pre-CONNECT failed")
        ensure_clean("D1")

    # D2 start, walk away 5s, CONNECT again, complete a *different* image
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter()
        C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + img[:BLOCK])
        time.sleep(5)
        ok, _ = C.connect_poll(8.0)
        r = full_update_expect_return(pad64(BOUNCE_IMG + b"\x42" * 512), verify=True)
        record("D2-abandon5s-reconnect-newimg", "abandon after blk0, 5s silence, CONNECT, different image to completion", "PASS" if (ok and r == "OK+RETURN") else ("NEAR" if ok else "LOCKOUT"),
               f"relisten={ok} update={r}")
    else:
        record("D2-abandon5s-reconnect-newimg", "abandon after blk0, 5s silence, CONNECT, different image", "NEAR", "pre-CONNECT failed")
        ensure_clean("D2")

    # D3 EOF then abandon (no COMPLETE) repeatedly x3, then finish properly
    ev = []; allok = True
    for trial in range(3):
        okc, _ = C.connect_poll(8.0)
        if not okc: allok = False; ensure_clean("D3"); continue
        C.enter()
        for i in range(len(img) // BLOCK):
            C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + img[i * BLOCK:(i + 1) * BLOCK])
        C.wf(CMD_RX_EOF)
        time.sleep(1.0)
        ok, _ = C.connect_poll(8.0)
        ev.append(f"trial{trial}:listen_after_EOF_abandon={ok}")
        allok &= ok
    r = full_update_expect_return(BOUNCE_IMG, verify=True)
    record("D3-abandon-after-eof-x3", "abandon after RX_EOF (no COMPLETE) x3, then clean verified update", "PASS" if (allok and r == "OK+RETURN") else ("NEAR" if allok else "LOCKOUT"),
           "; ".join(ev) + f" final_update={r}")


def fault_case(sid, name, img, poll_timeout, expect, note, silent=0.0):
    okc, _ = C.connect_poll(8.0)
    if not okc:
        ensure_clean(sid)
        okc, _ = C.connect_poll(8.0)
    C.enter()
    r = C.update(img, verify=False)
    # CRITICAL: let the COMPLETE jump actually happen.  A CONNECT poll in the
    # <=100 ms TX-drain window would dispatch CONNECT -> reset_session(),
    # cancelling the pending jump so the fault app never executes.
    time.sleep(2.5 + silent)
    t0 = time.time()
    ok, t = C.connect_poll(poll_timeout)
    dt = time.time() - t0
    if ok:
        result = "PASS"
        ev = f"install={r} relisten={ok} after_poll={t:.1f}s ({note})"
        # prove a fresh update still succeeds from here
        r2 = install_bounce(verify=True)
        ev += f" subsequent_bounce_update={r2}"
        if r2 != "OK":
            result = "NEAR"
    else:
        result = expect  # LOCKOUT or NEAR per expectation set by caller after evidence
        d = swd_diag(sid)
        ev = f"install={r} relisten={ok} poll={poll_timeout}s journal={d['commit_journal_first32slots'][-2:]} VTOR={d.get('VTOR')} appvec={d.get('app_vector')} ({note})"
    record(sid, f"faulting app {name}", result, ev)
    if not ok or result == "NEAR":
        # recovery path: simulated power-cycle + immediate poll (timed race), then bounce.
        # Two attempts with a client reopen between (a Rocky wedge from a
        # reset-mid-transaction can eat the first 1.5 s boot window).
        ok2, t2 = recover_catch_window(7.0)
        ev2 = f"reset+immediate-poll#1 ok={ok2}@{t2:.1f}s"
        if not ok2:
            try:
                C.reopen(); C.exit_pt(); C.enter()
            except Exception:
                pass
            ok2, t2 = recover_catch_window(7.0)
            ev2 += f" #2(after reopen) ok={ok2}@{t2:.1f}s"
        if ok2:
            r3 = install_bounce(verify=True)
            ev2 += f" bounce_install={r3}"
        else:
            ensure_clean(sid)
            ev2 += " (pyOCD recovery used)"
        print(f"  [{sid}] recovery: {ev2}", flush=True)
        RESULTS[-1]["evidence"] += " | recovery: " + ev2


def phase_E(apps):
    print("=== PHASE E: faulting apps ===", flush=True)
    ensure_clean("E-start")
    # order: invalid-vector apps first, then crashers (no-IWDG cases expected to lock out)
    fault_case("E1-badsp-zero", "badsp_zero (SP=0)", apps["badsp_zero"], 8, "LOCKOUT", "invalid SP: boot-time vector check should refuse jump; COMPLETE jump loads SP=0")
    ensure_clean("E1")
    fault_case("E2-badsp-flash", "badsp_flash (SP=flash)", apps["badsp_flash"], 8, "LOCKOUT", "SP in flash: stack pushes fault")
    ensure_clean("E2")
    fault_case("E3-badpc-even", "badpc_even (PC thumb bit clear)", apps["badpc_even"], 8, "LOCKOUT", "even PC: INVSTATE on bx")
    ensure_clean("E3")
    fault_case("E4-badpc-ram", "badpc_ram (PC=RAM)", apps["badpc_ram"], 8, "LOCKOUT", "PC in SRAM (zeros slide)")
    ensure_clean("E4")
    fault_case("E5-hf-noiwdg", "hf_noiwdg (UDF loop, IWDG never started)", apps["hf_noiwdg"], 12, "LOCKOUT", "valid vector + HardFault loop; bootloader enters app with IWDG OFF on POR/COMPLETE path")
    ensure_clean("E5")
    fault_case("E6-hf-iwdg", "hf_iwdg (starts IWDG then UDF loop)", apps["hf_iwdg"], 6, "LOCKOUT", "IWDG fires -> watchdog-reset boots -> 3-strike trap should listen (silent-wait proves trap, not window-catch)", silent=22.0)
    ensure_clean("E6")
    fault_case("E7-nofeed-loop", "nofeed_loop (cpsid i, spin, no IWDG)", apps["nofeed_loop"], 10, "LOCKOUT", "interrupts off spin; no watchdog running")
    ensure_clean("E7")
    fault_case("E8-evil-feed", "evil_feed (feeds IWDG forever, IRQ off)", apps["evil_feed"], 12, "LOCKOUT", "feeds watchdog so no reset ever; bootloader never regains control")
    ensure_clean("E8")
    fault_case("E9-scribble-soft", "scribble_soft (garbage mailbox/guard + SW reset loop)", apps["scribble_soft"], 12, "LOCKOUT", "recurring software resets recur boot windows; continuous poll should catch one")
    ensure_clean("E9")
    # E10 all-0xFF and E11 all-0x00 images via COMPLETE
    fault_case("E10-all-ff", "all-0xFF 8KiB image", b"\xff" * 8192, 12, "LOCKOUT", "SP=PC=0xFFFFFFFF committed by COMPLETE (no vector validation at commit)")
    ensure_clean("E10")
    fault_case("E11-all-zero", "all-0x00 8KiB image", b"\x00" * 8192, 12, "LOCKOUT", "SP=PC=0 committed by COMPLETE")
    ensure_clean("E11")
    # E12 corrupt-vector bounce: bounce code prog with broken PC
    bad = bytearray(pad64(BOUNCE_IMG))
    struct.pack_into("<I", bad, 4, 0x08004040)  # even PC into bounce entry area
    fault_case("E12-bounce-badpc", "bounce code with even PC", bytes(bad), 10, "LOCKOUT", "production-like app with corrupt vector entry")
    ensure_clean("E12")


def phase_F():
    print("=== PHASE F: boot-window / idle-jump with non-cooperative app (blink) ===", flush=True)
    # install blink (valid vector/CRC; app has no I2C at 0x40, no bootloader entry)
    okc, _ = C.connect_poll(8.0)
    if not okc: ensure_clean("F")
    r = C.update(BLINK_IMG, verify=False)
    print(f"  F installed blink: {r}", flush=True)
    time.sleep(0.5)
    # not listening now expected (blink running); no poll needed
    # F1: SWD reset, wait 2.5s (>1.5s boot window), then poll 10s
    swd_reset()
    time.sleep(2.5)
    ok, t = C.connect_poll(10.0)
    if ok:
        record("F1-bootwindow-missed", "blink app; reset+2.5s wait (>boot window) then CONNECT poll", "NEAR", f"listened unexpectedly after={t:.1f}s")
        ensure_clean("F1")
    else:
        d = swd_diag("F1-missed-window")
        record("F1-bootwindow-missed", "blink app; reset+2.5s wait (>1.5s boot window) then CONNECT poll 10s", "LOCKOUT",
               f"relisten={ok} (bootloader jumped to blink; blink has no I2C/entry) VTOR={d.get('VTOR')} I2C2={d.get('i2c2_CR1_OAR1_TIMINGR_ISR')}")
        ok2, t2 = recover_catch_window(15.0)
        print(f"  F1 recovery reset+immediate-poll ok={ok2}@{t2:.1f}s", flush=True)
        RESULTS[-1]["evidence"] += f" | recovery reset+immediate-poll ok={ok2}@{t2:.1f}s"
        if ok2:
            r2 = install_bounce(verify=False)
            print(f"  F1 bounce reinstall={r2}", flush=True)
        else:
            ensure_clean("F1")
    # F2: reinstall blink, CONNECT (catch window via poll thread + reset), stall 35s -> idle jump to blink
    okc, _ = C.connect_poll(8.0)
    if not okc: ensure_clean("F2")
    r = C.update(BLINK_IMG, verify=True)
    print(f"  F2 installed blink verify={r}", flush=True)
    time.sleep(0.3)
    okc, t = recover_catch_window(18.0)  # catch boot window right after reset (multi-attempt)
    print(f"  F2 catch window ok={okc}@{t:.1f}s", flush=True)
    if okc:
        print("  F2 stalling 35s after CONNECT (blink valid, idle timeout 30s)...", flush=True)
        time.sleep(35)
        ok, t = C.connect_poll(12.0)
        if ok:
            record("F2-idle35-blink", "blink app; CONNECT then 35s stall (idle-jump to blink)", "NEAR", f"still listening after={t:.1f}s (unexpected)")
            ensure_clean("F2")
        else:
            d = swd_diag("F2-idle-jumped")
            record("F2-idle35-blink", "blink app; CONNECT then 35s stall -> 30s idle timeout jumps to app, bootloader stops listening", "LOCKOUT",
                   f"relisten={ok} VTOR={d.get('VTOR')}")
            ok2, t2 = recover_catch_window(15.0)
            print(f"  F2 recovery reset+immediate-poll ok={ok2}@{t2:.1f}s", flush=True)
            RESULTS[-1]["evidence"] += f" | recovery reset+immediate-poll ok={ok2}@{t2:.1f}s"
            if ok2:
                install_bounce(verify=False)
            else:
                ensure_clean("F2")
    else:
        record("F2-idle35-blink", "blink app; CONNECT then 35s stall", "NEAR", "could not catch boot window for setup")
        ensure_clean("F2")


def phase_G():
    print("=== PHASE G: size extremes ===", flush=True)
    cap = APP_END - BASE
    big = BOUNCE_IMG + b"\xff" * (cap - len(BOUNCE_IMG))
    t0 = time.time()
    r = full_update_expect_return(big, verify=True)
    record("G1-max-size-app", f"max-size app {cap}B (to APP_END) verified first/last block", "PASS" if r == "OK+RETURN" else "LOCKOUT",
           f"update={r} took={time.time()-t0:.1f}s")
    if r != "OK+RETURN": ensure_clean("G1")

    # G2 oversize attempts must reject without starting a session
    ev = []; allok = True
    for addr in (APP_END - 32, APP_END, APP_END + BLOCK):
        okc, _ = C.connect_poll(8.0)
        if not okc: ensure_clean("G2"); continue
        C.enter()
        st = C.wf(CMD_RX_BLOCK, struct.pack("<I", addr) + b"\xaa" * 64)
        ok, _ = C.connect_poll(5.0)
        ev.append(f"addr={addr:08x}:wst={st},listen={ok}")
        allok &= ok
    r2 = full_update_expect_return(BOUNCE_IMG, verify=True)
    record("G2-oversize-rejects", "RX_BLOCK at/above APP_END rejected; subsequent bounce update clean", "PASS" if (allok and r2 == "OK+RETURN") else "LOCKOUT",
           "; ".join(ev) + f" bounce_update={r2}")

    # G3 zero-length image behaviours
    # (a) with valid app present: CONNECT+EOF+COMPLETE(0 blocks) -> jump existing app (bounce returns)
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter(); C.wf(CMD_RX_EOF); s = C.wf(CMD_COMPLETE)
        time.sleep(0.5)
        ok, _ = C.connect_poll(10.0)
        record("G3a-zero-complete-valid", "zero-block EOF+COMPLETE with valid bounce present (expect jump to app, bounce returns)", "PASS" if ok else "LOCKOUT",
               f"complete_wst={s} relisten={ok}")
    # (b) after torn session: 1 FF block, CONNECT, EOF+COMPLETE -> reject, stay listening
    okc, _ = C.connect_poll(8.0)
    if okc:
        C.enter(); C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE) + b"\xff" * 64)
        C.connect_poll(5.0)
        C.enter(); C.wf(CMD_RX_EOF); s = C.wf(CMD_COMPLETE)
        time.sleep(0.2)
        ok, _ = C.connect_poll(5.0)
        record("G3b-zero-complete-torn", "zero-block COMPLETE after aborted session (expect reject, listen)", "PASS" if ok else "LOCKOUT",
               f"complete_wst={s} relisten={ok}")
        ensure_clean("G3b")


def phase_H(cycles=30):
    print(f"=== PHASE H: soak x{cycles} random sizes + random faults ===", flush=True)
    rng = random.Random(20261206)
    sizes = [192, 512, 1024, 4096, 8192, 16384, 32768]
    fails = []
    for c in range(cycles):
        sz = rng.choice(sizes)
        img = BOUNCE_IMG + b"\xff" * (sz - len(BOUNCE_IMG)) if sz >= len(BOUNCE_IMG) else BOUNCE_IMG[:sz]
        fault = rng.choice(["none", "none", "garbage", "truncated", "abandon", "stall2s", "badcrc-retry", "reset-mid"])
        okc, _ = C.connect_poll(10.0)
        if not okc:
            fails.append(f"cycle{c}: NO-CONNECT sz={sz} fault={fault}")
            ensure_clean(f"H{c}")
            continue
        try:
            if fault == "garbage":
                C.raw(bytes(rng.randrange(256) for _ in range(48)))
                time.sleep(0.1)
            elif fault == "truncated":
                fr = body(CMD_RX_BLOCK, struct.pack("<I", BASE) + img[:64])
                C.raw(fr[:rng.randrange(1, 20)])
                time.sleep(0.1)
            if fault == "reset-mid":
                # send half the blocks then SWD-reset, expect relisten, then clean update
                C.enter()
                half = max(1, (len(pad64(img)) // BLOCK) // 2)
                for i in range(half):
                    C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + pad64(img)[i * BLOCK:(i + 1) * BLOCK])
                swd_reset()
                ok, _ = C.connect_poll(10.0)
                if not ok:
                    fails.append(f"cycle{c}: reset-mid NO-RELCISTEN sz={sz}")
                    ensure_clean(f"H{c}")
                    continue
                r = full_update_expect_return(img, verify=True)
            elif fault == "abandon":
                r0 = C.update(img, verify=False, stop_after_block=2)
                ok, _ = C.connect_poll(8.0)
                if not ok:
                    fails.append(f"cycle{c}: abandon NO-RELISTEN sz={sz}")
                    ensure_clean(f"H{c}")
                    continue
                r = full_update_expect_return(img, verify=True)
            elif fault == "badcrc-retry":
                fr = bytearray(body(CMD_RX_BLOCK, struct.pack("<I", BASE) + pad64(img)[:64]))
                fr[-3] ^= 0xFF
                C.raw(bytes(fr))
                time.sleep(0.1)
                r = full_update_expect_return(img, verify=True)  # CONNECT reset session first inside
            elif fault == "stall2s":
                C.enter()
                pimg = pad64(img)
                for i in range(len(pimg) // BLOCK):
                    if i == 1: time.sleep(2)
                    C.wf(CMD_RX_BLOCK, struct.pack("<I", BASE + i * BLOCK) + pimg[i * BLOCK:(i + 1) * BLOCK])
                C.wf(CMD_RX_EOF)
                v = C.req_block(BASE) == pimg[:64]
                C.wf(CMD_COMPLETE)
                time.sleep(0.4)
                ok, _ = C.connect_poll(10.0)
                r = "OK+RETURN" if (v and ok) else f"STALL2S verify={v} relisten={ok}"
            else:
                r = full_update_expect_return(img, verify=True)
        except Exception as e:
            r = f"EXC:{e}"
            ensure_clean(f"H{c}exc")
        tag = f"cycle{c}: sz={sz} fault={fault} -> {r}"
        print("  " + tag, flush=True)
        if r != "OK+RETURN":
            fails.append(tag)
    record("H-soak-30", "30 cycles random sizes 192B..32KiB + random fault injection (garbage/trunc/abandon/stall/badcrc/reset-mid)",
           "PASS" if not fails else "LOCKOUT", f"fails={len(fails)} " + ("; ".join(fails[:8]) if fails else "all cycles OK+RETURN"))


def main():
    phases = [a.upper() for a in sys.argv[1:] if a.upper() in "ABCDEFGH"] or list("ABCDEFGH")
    print(f"phases={phases} rocky={find_rocky()} repo={REPO}", flush=True)
    ok, t = C.connect_poll(10.0)
    print(f"preflight CONNECT ok={ok} in {t:.2f}s", flush=True)
    if not ok:
        print("preflight failed; attempting reset+poll recovery", flush=True)
        ok, t = recover_catch_window(15.0)
        print(f"recover ok={ok}", flush=True)
    apps = {}
    if "E" in phases:
        apps = build_fault_apps()
        if len(apps) < 9:
            print("WARNING: some fault apps failed to build", flush=True)
    dispatch = {"A": phase_A, "B": phase_B, "C": phase_C, "D": phase_D, "F": phase_F, "G": phase_G}
    for ph in phases:
        try:
            if ph == "E":
                phase_E(apps)
            elif ph == "H":
                phase_H(30)
            else:
                dispatch[ph]()
        except Exception as e:
            import traceback
            traceback.print_exc()
            record(f"PHASE{ph}-EXC", f"phase {ph} crashed: {e}", "NEAR", "see traceback above")
        # normalize state between phases
        try:
            if not ensure_clean(f"after-{ph}"):
                record(f"after-{ph}", "ensure_clean between phases", "LOCKOUT", "could not restore bootloader+bounce")
        except Exception as e:
            print(f"  ensure_clean after {ph} raised: {e}", flush=True)
    # final state: fresh bootloader + blank app is restored by outer report step; here leave bounce listening
    ok, t = C.connect_poll(10.0)
    print(f"final CONNECT ok={ok} in {t:.2f}s", flush=True)
    print("\n=== SUMMARY ===", flush=True)
    for r in RESULTS:
        print(f"[{r['id']}] {r['result']}: {r['scenario']}", flush=True)
    counts = {}
    for r in RESULTS:
        counts[r["result"]] = counts.get(r["result"], 0) + 1
    print("counts:", counts, flush=True)
    with open(RESULTS_PATH, "w") as f:
        json.dump(RESULTS, f, indent=1)


if __name__ == "__main__":
    main()
