#!/usr/bin/env python3
"""Rocky Control I2C passthrough host client.

Speaks the BareFOC passthrough framing protocol (barefoc-master) over the
Rocky Control's I2C-passthrough CDC-ACM interface (ttyACM3).

Frame layout (8B header + payload + 2B CRC):
  [0]=0xA5 sync
  [1]=version (0x01)
  [2]=opcode
  [3]=bus
  [4]=node
  [5]=hi   (request: reg>>8 ; response: status)
  [6]=lo   (request: reg&0xff; response: flags)
  [7]=payload_len
  [8..8+len]=payload
  [..]=crc16-ccitt (LE) over header+payload
"""
import sys, serial, struct, time

PT_SYNC = 0xA5
PROTOCOL_VERSION = 0x01
PT_HEADER_LEN = 8
PT_CRC_LEN = 2
PT_OVERHEAD = 10
RESPONSE_FLAG = 0x80

OP_PING = 0x01
OP_ENTER = 0x02
OP_EXIT = 0x03
OP_GET_INFO = 0x04
OP_READ = 0x10
OP_WRITE = 0x11
OP_SCAN_BUS = 0x20
OP_KEEPALIVE = 0x30
OP_EMERGENCY_STOP = 0x31

BUS_I2C_BASE = 0x00
BUS_LOCAL = 0xF0
BUS_BROADCAST_ALL = 0xFF

STATUS = {
    0x00: "Ok", 0x01: "NotDisarmed", 0x02: "NotInPassthrough",
    0x03: "InvalidBus", 0x04: "BusNak", 0x05: "BusTimeout",
    0x06: "BusBusy", 0x07: "InvalidLength", 0x08: "InvalidCrc",
    0x09: "UnsupportedOpcode", 0x0A: "UnsupportedVersion",
    0x0B: "ExecutionFault",
}

def crc16_ccitt(data: bytes) -> int:
    crc = 0xFFFF
    for b in data:
        crc ^= (b << 8)
        for _ in range(8):
            if crc & 0x8000:
                crc = ((crc << 1) ^ 0x1021) & 0xFFFF
            else:
                crc = (crc << 1) & 0xFFFF
    return crc

def encode(opcode, bus, node, hi, lo, payload=b""):
    hdr = bytes([PT_SYNC, PROTOCOL_VERSION, opcode, bus, node, hi, lo, len(payload)])
    body = hdr + payload
    crc = crc16_ccitt(body)
    return body + struct.pack("<H", crc)

def decode(buf):
    if len(buf) < PT_OVERHEAD or buf[0] != PT_SYNC:
        return None
    if buf[1] != PROTOCOL_VERSION:
        return None
    ln = buf[7]
    total = PT_OVERHEAD + ln
    if len(buf) < total:
        return None
    frame = buf[:total]
    exp = struct.unpack("<H", frame[8+ln:10+ln])[0]
    if crc16_ccitt(frame[:8+ln]) != exp:
        return None
    return {
        "version": frame[1], "opcode": frame[2], "bus": frame[3],
        "node": frame[4], "hi": frame[5], "lo": frame[6],
        "payload": frame[8:8+ln],
        "status": STATUS.get(frame[5], f"?{frame[5]:02x}"),
    }

class Passthrough:
    def __init__(self, port, baud=115200, timeout=2.0):
        self.port=port; self.baud=baud; self.timeout=timeout
        self.ser = serial.Serial(port, baud, timeout=timeout)
        self.buf = bytearray()
        time.sleep(0.05)
        self.ser.reset_input_buffer()

    def _read_frame(self, timeout=2.0):
        t0 = time.time()
        while time.time() - t0 < timeout:
            b = self.ser.read(1)
            if not b:
                continue
            self.buf += b
            f = decode(bytes(self.buf))
            if f is not None:
                # consume
                ln = f["payload"].__len__()
                total = PT_OVERHEAD + ln
                del self.buf[:total]
                return f
        return None

    def _reopen(self):
        try: self.ser.close()
        except Exception: pass
        import os
        for _ in range(75):
            if os.path.exists(self.port): break
            time.sleep(0.2)
        time.sleep(0.5)
        self.ser = serial.Serial(self.port, self.baud, timeout=self.timeout)
        self.buf = bytearray()
        time.sleep(0.05)
        try: self.ser.reset_input_buffer()
        except Exception: pass
    def transact(self, opcode, bus, node, hi=0, lo=0, payload=b"", timeout=2.0):
        try:
            self.ser.write(encode(opcode, bus, node, hi, lo, payload))
            self.ser.flush()
            return self._read_frame(timeout)
        except serial.SerialException:
            self._reopen()
            self.ser.write(encode(opcode, bus, node, hi, lo, payload))
            self.ser.flush()
            return self._read_frame(timeout)

    def ping(self):
        return self.transact(OP_PING, BUS_LOCAL, 0, timeout=1.0)

    def get_info(self):
        return self.transact(OP_GET_INFO, BUS_LOCAL, 0, timeout=1.0)

    def enter(self):
        return self.transact(OP_ENTER, BUS_BROADCAST_ALL, 0, timeout=2.0)

    def scan(self, bus=BUS_I2C_BASE):
        return self.transact(OP_SCAN_BUS, bus, 0, timeout=3.0)

    def read(self, bus, node, reg, length):
        # hi/lo = reg pointer; payload empty; response payload = bytes
        return self.transact(OP_READ, bus, node, (reg >> 8) & 0xFF, reg & 0xFF, b"", timeout=2.0)

    def write(self, bus, node, reg, data):
        return self.transact(OP_WRITE, bus, node, (reg >> 8) & 0xFF, reg & 0xFF, bytes(data), timeout=2.0)

    def close(self):
        self.ser.close()

if __name__ == "__main__":
    port = sys.argv[1] if len(sys.argv) > 1 else "/dev/ttyACM3"
    p = Passthrough(port)
    print("PING:", p.ping())
    print("GET_INFO:", p.get_info())
    p.close()