#!/usr/bin/env python3
"""Time the GDB operations that matter on a running GDB server.

    tools/bench.py [--host H] PORT [--json OUT] [--quick]

Runs the same workload against any server (P&E's or ours) and prints one line
per operation. Everything is non-destructive: RAM writes go to the first
64 KiB of SRAM (0x40000000), which the reset script re-initialises anyway;
flash is only read.

Operations, in order:
  connect      TCP connect + qSupported + ? + full target.xml + memory map
  g            read all GPRs (20x)
  p            read pc (50x)
  P            write r3 (50x)
  m-ram        read 64 KiB of SRAM in 0x200-byte packets
  m-flash      read 64 KiB of code flash (0x01000000) in 0x200-byte packets
  X-ram        write 64 KiB of SRAM in 0x200-byte binary packets (GDB `load`)
  s            single step (20x)
  s+g          single step then read all GPRs (20x): what GDB does per `stepi`
  c+^C         continue, then Ctrl-C after 100 ms; reports halt latency
  reset        `monitor reset` (reset + reset script)
"""
import argparse
import importlib.util
import json
import os
import time

spec = importlib.util.spec_from_file_location("rp", os.path.join(os.path.dirname(__file__), "rsp-probe.py"))
rp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rp)

CHUNK = 0x200


def esc(d: bytes) -> bytes:
    o = bytearray()
    for x in d:
        o += bytes([0x7D, x ^ 0x20]) if x in b"$#}*" else bytes([x])
    return bytes(o)


class Bench:
    def __init__(self, host, port):
        self.host, self.port = host, port
        self.results = []

    def q(self, pkt: bytes, t=60):
        self.c.send(pkt)
        r = self.c.read_packet(t)
        if r is None:
            raise RuntimeError(f"no reply to {pkt[:40]!r}")
        return r

    def record(self, name, seconds, count=1, nbytes=None):
        row = {"op": name, "total_s": round(seconds, 4), "count": count, "per_op_ms": round(1000 * seconds / count, 2)}
        if nbytes:
            row["KiB_per_s"] = round(nbytes / 1024 / seconds, 1)
        self.results.append(row)
        extra = f"  {row['KiB_per_s']:8.1f} KiB/s" if nbytes else ""
        print(f"{name:10s} {seconds:8.3f} s  {count:4d} x {row['per_op_ms']:9.2f} ms{extra}", flush=True)

    def run(self, quick=False):
        n = 4 if quick else 1
        t0 = time.monotonic()
        self.c = rp.Client(self.host, self.port, 60)
        self.q(b"qSupported:multiprocess+;qRelocInsn+")
        self.q(b"?")
        off = 0
        while True:
            r = self.q(f"qXfer:features:read:target.xml:{off:x},47b".encode())
            off += len(r) - 1
            if r[:1] == b"l":
                break
        self.q(b"qXfer:memory-map:read::0,fff")
        self.record("connect", time.monotonic() - t0)

        t0 = time.monotonic()
        for _ in range(20):
            self.q(b"g")
        self.record("g", time.monotonic() - t0, 20)

        t0 = time.monotonic()
        for _ in range(50):
            self.q(b"p40")
        self.record("p", time.monotonic() - t0, 50)

        t0 = time.monotonic()
        for i in range(50):
            self.q(f"P3={i:08x}".encode())
        self.record("P", time.monotonic() - t0, 50)

        size = 0x10000 // n
        for name, base in (("m-ram", 0x40000000), ("m-flash", 0x01000000)):
            t0 = time.monotonic()
            for a in range(base, base + size, CHUNK):
                r = self.q(f"m{a:x},{CHUNK:x}".encode())
                if len(r) != 2 * CHUNK:
                    raise RuntimeError(f"{name}: bad reply at {a:#x}: {r[:20]!r}")
            self.record(name, time.monotonic() - t0, size // CHUNK, size)

        data = bytes((i * 7 + 3) & 0xFF for i in range(CHUNK))
        t0 = time.monotonic()
        for a in range(0x40000000, 0x40000000 + size, CHUNK):
            r = self.q(f"X{a:x},{CHUNK:x}:".encode() + esc(data))
            if r != b"OK":
                raise RuntimeError(f"X at {a:#x}: {r!r}")
        self.record("X-ram", time.monotonic() - t0, size // CHUNK, size)
        back = bytes.fromhex(self.q(f"m40000000,{CHUNK:x}".encode()).decode())
        if back != data:
            raise RuntimeError("X-ram read-back mismatch")

        t0 = time.monotonic()
        for _ in range(20):
            self.q(b"s")
        self.record("s", time.monotonic() - t0, 20)

        t0 = time.monotonic()
        for _ in range(20):
            self.q(b"s")
            self.q(b"g")
        self.record("s+g", time.monotonic() - t0, 20)

        self.c.send(b"c")
        time.sleep(0.1)
        t0 = time.monotonic()
        self.c.raw(b"\x03")
        r = self.c.read_packet(30)
        self.record("c+^C", time.monotonic() - t0)
        if r is None or not r.startswith(b"T"):
            raise RuntimeError(f"halt reply {r!r}")

        t0 = time.monotonic()
        self.q(b"qRcmd," + b"reset".hex().encode(), 120)
        self.record("reset", time.monotonic() - t0)
        self.q(b"D")
        return self.results


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--json")
    ap.add_argument("--quick", action="store_true", help="read/write 16 KiB instead of 64 KiB")
    ap.add_argument("port", type=int)
    a = ap.parse_args()
    res = Bench(a.host, a.port).run(a.quick)
    if a.json:
        with open(a.json, "w") as f:
            json.dump(res, f, indent=1)


if __name__ == "__main__":
    main()
