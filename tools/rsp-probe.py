#!/usr/bin/env python3
"""Replay a scripted GDB remote-protocol session and print a transcript.

    tools/rsp-probe.py [--host H] PORT SCRIPT [OUT]

Runs the same packet sequence against any GDB server so two servers (P&E's and
ours) can be compared with a plain `diff`. SCRIPT has one step per line:

    qSupported:multiprocess+    send this packet, record the reply
    monitor help                send qRcmd with hex-encoded text, collect O output
    ^C                          send a Ctrl-C (0x03) byte
    sleep 0.5                   wait
    noack                       switch to QStartNoAckMode
    raw $junk#00                write bytes as-is
    # comment                   ignored (blank lines too)

A packet ending in `!` is sent and its reply is not awaited (for `c`, `s` and
`vCont;c` the reply arrives after a later `^C`, which collects it).

Each transcript entry is `> request` followed by one `< reply` line per packet
the server sent, with O-packets decoded as `<O text`. The line `= timeout` marks
no reply within --timeout seconds.
"""
import argparse
import socket
import sys
import time


def checksum(b: bytes) -> int:
    return sum(b) & 0xFF


def frame(body: bytes) -> bytes:
    return b"$" + body + b"#%02x" % checksum(body)


def unescape(b: bytes) -> bytes:
    out = bytearray()
    i = 0
    while i < len(b):
        if b[i] == 0x7D and i + 1 < len(b):
            out.append(b[i + 1] ^ 0x20)
            i += 2
        else:
            out.append(b[i])
            i += 1
    return bytes(out)


def show(b: bytes) -> str:
    return "".join(chr(c) if 0x20 <= c < 0x7F and c != 0x5C else f"\\x{c:02x}" for c in b)


class Client:
    def __init__(self, host, port, timeout):
        self.s = socket.create_connection((host, port), timeout=10)
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = bytearray()
        self.ack = True
        self.timeout = timeout

    def fill(self, deadline):
        left = deadline - time.monotonic()
        if left <= 0:
            return False
        self.s.settimeout(left)
        try:
            d = self.s.recv(65536)
        except socket.timeout:
            return False
        if not d:
            raise EOFError
        self.buf += d
        return True

    def read_packet(self, timeout):
        """Next packet body (unescaped) or None on timeout. Acks are skipped."""
        deadline = time.monotonic() + timeout
        while True:
            while self.buf and self.buf[0] != ord("$"):
                del self.buf[0]
            h = self.buf.find(b"#")
            if self.buf and h >= 0 and len(self.buf) >= h + 3:
                body = bytes(self.buf[1:h])
                del self.buf[: h + 3]
                if self.ack:
                    self.s.sendall(b"+")
                return unescape(body)
            if not self.fill(deadline):
                return None

    def send(self, body: bytes):
        self.s.sendall(frame(body))

    def raw(self, b: bytes):
        self.s.sendall(b)


def run(args):
    c = Client(args.host, args.port, args.timeout)
    out = open(args.out, "w") if args.out else sys.stdout

    def w(line):
        out.write(line + "\n")
        out.flush()

    def mark(step):
        if args.mark:
            with open(args.mark, "a") as m:
                m.write(f"### MARK {step}\n")

    def replies(first_timeout, until_final):
        """Collect replies; O-packets are console output and are not final."""
        t = first_timeout
        while True:
            p = c.read_packet(t)
            if p is None:
                w("= timeout")
                return
            if p.startswith(b"O") and p != b"OK" and until_final:
                try:
                    w("<O " + show(bytes.fromhex(p[1:].decode())).rstrip())
                except ValueError:
                    w("< " + show(p))
                t = args.timeout
                continue
            w("< " + show(p))
            return

    for line in open(args.script):
        line = line.rstrip("\n")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        step = line.strip()
        mark(step)
        if step.startswith("sleep "):
            time.sleep(float(step.split()[1]))
            continue
        if step == "^C":
            w("> ^C")
            c.raw(b"\x03")
            replies(args.timeout, True)
            continue
        if step.startswith("raw "):
            w("> " + step)
            c.raw(step[4:].encode())
            replies(args.timeout, True)
            continue
        if step == "noack":
            w("> QStartNoAckMode")
            c.send(b"QStartNoAckMode")
            replies(args.timeout, False)
            c.ack = False
            continue
        nowait = step.endswith("!")
        if nowait:
            step = step[:-1]
        if step.startswith("monitor "):
            text = step[len("monitor "):]
            body = b"qRcmd," + text.encode().hex().encode()
            w("> " + step)
        else:
            body = step.encode().decode("unicode_escape").encode("latin-1")
            w("> " + show(body))
        c.send(body)
        if not nowait:
            replies(args.timeout, True)
    try:
        c.s.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--timeout", type=float, default=10.0)
    ap.add_argument("--mark", help="append '### MARK <step>' to this file before each step (e.g. a pe-usbshim log)")
    ap.add_argument("port", type=int)
    ap.add_argument("script")
    ap.add_argument("out", nargs="?")
    run(ap.parse_args())


if __name__ == "__main__":
    main()
