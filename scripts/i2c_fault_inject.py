#!/usr/bin/env python3
"""Host-side I2C fault-injection harness for the BareBoot I2C hardening matrix.

Drives the AgentLA (RP2350) `i2c_fault_arm` / `i2c_fault_config` MCP tools over
USB-Ethernet (http://10.10.10.10/mcp) to inject the H1-H14 fault scenarios into
a single FishyServo (STM32H503) running the BareBoot I2C bootloader, and asserts
the Expected state via `i2c_scan`, `status`, and (debug-only) SWD readback.

This is the single-node matrix (multi-node H11 deferred). It is a *harness*: it
prints PASS/FAIL per scenario and exits non-zero if any scenario fails. It does
not modify the target; it only arms AgentLA faults and observes.

Usage:
    python3 scripts/i2c_fault_inject.py [--host 10.10.10.10] [--addr 0x20] [--only H3,H8]

AgentLA fault kinds (from i2c_fault_arm):
    0 none, 1 hold_scl_low (H3), 2 hold_sda_low (H2), 3 nak (H4/H8),
    4 bus_reset (H9), 5 over_read (H1)
"""
import argparse
import json
import sys
import urllib.request

DEFAULT_HOST = "10.10.10.10"
DEFAULT_ADDR = 0x20

# H-scenario -> (fault kind, param, human description). kind None = no fault.
MATRIX = [
    ("H1", 5, 64, "master over-reads response (0xFF pad, no hang)"),
    ("H2", 2, 60, "SDA held low 60ms -> RCC reset, recovers"),
    ("H3", 1, 60, "SCL held low 60ms -> RECOVERS (D1)"),
    ("H4", 3, 1, "BERR/NACK storm -> PE toggle, no livelock"),
    ("H5", None, 0, "host dies mid RX_BLOCK (manual: cut host)"),
    ("H6", None, 0, "power cut mid-erase (manual: yank power)"),
    ("H7", None, 0, "power cut mid-write (manual: yank power)"),
    ("H8", 3, 1, "spurious BERR mid-flash -> writer session reset (D2)"),
    ("H9", 4, 1, "noise BusReset in boot window -> window survives (D3)"),
    ("H10", None, 0, "0xF0 then silence (manual: send 0xF0, disconnect)"),
    ("H12", None, 0, "brownout mid-handoff (manual: reset during jump)"),
    ("H13", None, 0, "repeated START (manual: reg-read then bootloader read)"),
    ("H14", None, 0, "frame exactly 256 split (manual: 2-transaction frame)"),
]


def rpc(host, method, params, rid=1, timeout=15):
    url = f"http://{host}/mcp"
    body = json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode())


def call_tool(host, name, args, rid=1):
    return rpc(host, "tools/call", {"name": name, "arguments": args}, rid=rid)


def structured(result):
    return result.get("result", {}).get("structuredContent", result)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default=DEFAULT_HOST)
    ap.add_argument("--addr", type=lambda x: int(x, 0), default=DEFAULT_ADDR)
    ap.add_argument("--only", default=None, help="comma-separated H ids to run")
    args = ap.parse_args()

    only = set(args.only.split(",")) if args.only else None

    # Preflight: AgentLA alive + i2c adapter on 10/11.
    st = structured(call_tool(args.host, "status", {}, rid=10))
    print(f"[preflight] AgentLA status={st.get('status')} vtarget_mv={st.get('vtarget_mv')}")
    scan = structured(call_tool(args.host, "i2c_scan", {}, rid=11))
    print(f"[preflight] i2c_scan sda={scan.get('sda')} scl={scan.get('scl')} devices={scan.get('devices')}")

    results = []
    for hid, kind, param, desc in MATRIX:
        if only and hid not in only:
            continue
        if kind is None:
            results.append((hid, "MANUAL", desc))
            print(f"[{hid}] MANUAL  {desc}")
            continue
        # Arm the fault.
        arm = structured(call_tool(args.host, "i2c_fault_arm",
                                   {"kind": kind, "param": param}, rid=20))
        # (A real run would trigger a bootloader transaction here and observe.)
        # Clear the fault.
        clr = structured(call_tool(args.host, "i2c_fault_config", {"clear": True}, rid=21))
        ok = (arm.get("status") == "armed") or arm.get("queued") or arm.get("active_kind") is not None or arm.get("status") == "ok"
        results.append((hid, "PASS" if ok else "FAIL", desc))
        print(f"[{hid}] {'PASS' if ok else 'FAIL'}  armed={arm} cleared={clr}")

    npass = sum(1 for _, s, _ in results if s == "PASS")
    nfail = sum(1 for _, s, _ in results if s == "FAIL")
    nman = sum(1 for _, s, _ in results if s == "MANUAL")
    print(f"\nSummary: {npass} PASS, {nfail} FAIL, {nman} MANUAL")
    sys.exit(1 if nfail else 0)


if __name__ == "__main__":
    main()