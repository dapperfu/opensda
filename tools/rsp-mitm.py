#!/usr/bin/env python3
"""Log every GDB remote-protocol byte between a GDB client and a GDB server.

    tools/rsp-mitm.py LISTEN_PORT SERVER_PORT LOG [--once]

GDB connects to LISTEN_PORT; the proxy connects to SERVER_PORT on localhost and
relays both directions untouched. Each line of LOG is

    <seconds> <dir> <payload>

with dir `->` (GDB to server) or `<-` (server to GDB). Packets are logged with
their framing (`$...#cs`), and acks, NAKs and Ctrl-C as `+`, `-`, `^C`. Bytes
outside the printable range are escaped as \\xNN. With --once the proxy exits
after the first session closes.
"""
import socket
import sys
import threading
import time

T0 = time.monotonic()
LOCK = threading.Lock()


def fmt(b: bytes) -> str:
    out = []
    for c in b:
        if c == 3:
            out.append("^C")
        elif 0x20 <= c < 0x7F and c != 0x5C:
            out.append(chr(c))
        else:
            out.append(f"\\x{c:02x}")
    return "".join(out)


class Splitter:
    """Split a byte stream into RSP units: packets, acks and interrupts."""

    def __init__(self, log, tag):
        self.buf = bytearray()
        self.log = log
        self.tag = tag

    def feed(self, data: bytes):
        self.buf += data
        while self.buf:
            c = self.buf[0]
            if c == ord("$") or c == ord("%"):
                h = self.buf.find(b"#")
                if h < 0 or len(self.buf) < h + 3:
                    return
                unit, self.buf = bytes(self.buf[: h + 3]), self.buf[h + 3 :]
            else:
                unit, self.buf = bytes(self.buf[:1]), self.buf[1:]
            self.emit(unit)

    def emit(self, unit: bytes):
        with LOCK:
            self.log.write(f"{time.monotonic() - T0:10.4f} {self.tag} {fmt(unit)}\n")
            self.log.flush()


def pump(src, dst, splitter, done):
    try:
        while True:
            d = src.recv(65536)
            if not d:
                break
            splitter.feed(d)
            dst.sendall(d)
    except OSError:
        pass
    finally:
        done.set()
        for s in (src, dst):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    lport, sport, path = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    once = "--once" in sys.argv
    log = open(path, "a", buffering=1)
    ls = socket.socket()
    ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    ls.bind(("127.0.0.1", lport))
    ls.listen(1)
    print(f"rsp-mitm: 127.0.0.1:{lport} -> 127.0.0.1:{sport}, log {path}", flush=True)
    while True:
        c, _ = ls.accept()
        s = socket.create_connection(("127.0.0.1", sport))
        for x in (c, s):
            x.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        log.write(f"{time.monotonic() - T0:10.4f} ## session open\n")
        done = threading.Event()
        a = threading.Thread(target=pump, args=(c, s, Splitter(log, "->"), done), daemon=True)
        b = threading.Thread(target=pump, args=(s, c, Splitter(log, "<-"), done), daemon=True)
        a.start()
        b.start()
        a.join()
        b.join()
        log.write(f"{time.monotonic() - T0:10.4f} ## session closed\n")
        if once:
            return


if __name__ == "__main__":
    main()
